//! What the SSH pool does when the network, the box or the credentials are
//! wrong. Every case must end in a typed error within seconds — never a
//! hang, a panic, or another box's commands stalling behind it.

use std::net::{IpAddr, Ipv4Addr};
use std::sync::Arc;
use std::time::{Duration, Instant};

use remotease_inventory::{Inventory, NewVps};
use remotease_secrets::{SecretKind, SecretRef, SecretStore};
use remotease_ssh::testserver::TestServer;
use remotease_ssh::{SshError, SshPool, Timeouts};
use secrecy::SecretString;
use tokio::io::AsyncWriteExt;
use tokio::net::TcpListener;

/// Healthy-path timeouts: tight keepalive/inactivity, but a connect budget
/// generous enough for a loaded CI box.
const FAST: Timeouts = Timeouts {
    connect: Duration::from_secs(5),
    inactivity: Duration::from_millis(1000),
    keepalive: Duration::from_millis(200),
};

struct Rig {
    _dir: tempfile::TempDir,
    store: Arc<SecretStore>,
    inventory: Inventory,
}

async fn rig() -> Rig {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().to_path_buf();
    let store = tokio::task::spawn_blocking(move || {
        SecretStore::open(&path, &SecretString::from("test-passphrase"))
    })
    .await
    .unwrap()
    .unwrap();
    let inventory = Inventory::open(&dir.path().join("inv.db")).await.unwrap();
    Rig {
        _dir: dir,
        store: Arc::new(store),
        inventory,
    }
}

impl Rig {
    fn secret(&self, kind: SecretKind, material: &[u8]) -> SecretRef {
        self.store.put(kind, material).unwrap()
    }

    fn pool(&self) -> SshPool {
        SshPool::new(self.store.clone(), self.inventory.clone()).with_timeouts(FAST)
    }

    async fn add(
        &self,
        name: &str,
        port: u16,
        key: Option<SecretRef>,
        pw: Option<SecretRef>,
    ) -> i64 {
        self.inventory
            .add_vps(NewVps {
                name: name.into(),
                provider: None,
                ip: IpAddr::V4(Ipv4Addr::LOCALHOST),
                ssh_port: port,
                ssh_user: "root".into(),
                key_ref: key,
                password_ref: pw,
                external_id: None,
            })
            .await
            .unwrap()
            .id
    }
}

/// A TCP listener that accepts and then does whatever `serve` says.
async fn rogue<F, Fut>(serve: F) -> u16
where
    F: Fn(tokio::net::TcpStream) -> Fut + Send + Sync + 'static,
    Fut: std::future::Future<Output = ()> + Send + 'static,
{
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        loop {
            let Ok((sock, _)) = listener.accept().await else {
                return;
            };
            tokio::spawn(serve(sock));
        }
    });
    port
}

#[tokio::test]
async fn a_closed_port_fails_fast_with_an_error() {
    let r = rig().await;
    let free = {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        l.local_addr().unwrap().port()
    };
    let pw = r.secret(SecretKind::Password, b"x");
    let id = r.add("closed", free, None, Some(pw)).await;
    let t = Instant::now();
    let err = r.pool().exec(id, "true").await.unwrap_err();
    assert!(
        t.elapsed() < Duration::from_secs(3),
        "took {:?}",
        t.elapsed()
    );
    assert!(matches!(err, SshError::Russh(_)), "{err:?}");
}

#[tokio::test]
async fn wrong_password_and_wrong_key_are_auth_failures() {
    let r = rig().await;
    let server = TestServer::start().await;
    let bad_pw = r.secret(SecretKind::Password, b"not-the-password");
    let id = r.add("badpw", server.addr.port(), None, Some(bad_pw)).await;
    let err = r.pool().exec(id, "true").await.unwrap_err();
    assert!(matches!(err, SshError::AuthFailed { .. }), "{err:?}");

    let other = russh::keys::PrivateKey::random(&mut rand::rng(), russh::keys::Algorithm::Ed25519)
        .unwrap()
        .to_openssh(russh::keys::ssh_key::LineEnding::LF)
        .unwrap()
        .to_string();
    let bad_key = r.secret(SecretKind::SshKey, other.as_bytes());
    let id = r
        .add("badkey", server.addr.port(), Some(bad_key), None)
        .await;
    let err = r.pool().exec(id, "true").await.unwrap_err();
    assert!(matches!(err, SshError::AuthFailed { .. }), "{err:?}");
}

#[tokio::test]
async fn unusable_credentials_are_typed_errors_not_panics() {
    let r = rig().await;
    let server = TestServer::start().await;
    let port = server.addr.port();
    let pool = r.pool();

    let none = r.add("nocreds", port, None, None).await;
    assert!(matches!(
        pool.exec(none, "true").await.unwrap_err(),
        SshError::NoCredentials(_)
    ));

    let gone = r.secret(SecretKind::Password, b"x");
    let id = r.add("gone", port, None, Some(gone.clone())).await;
    r.store.delete(&gone).unwrap();
    assert!(matches!(
        pool.exec(id, "true").await.unwrap_err(),
        SshError::Secrets(_)
    ));

    for (name, material) in [
        (
            "garbage-key",
            b"-----BEGIN OPENSSH PRIVATE KEY-----\nnot a key\n".to_vec(),
        ),
        ("empty-key", vec![]),
        ("binary-key", vec![0xff, 0xfe, 0x00, 0x80]),
    ] {
        let key = r.secret(SecretKind::SshKey, &material);
        let id = r.add(name, port, Some(key), None).await;
        let err = pool.exec(id, "true").await.unwrap_err();
        assert!(
            matches!(err, SshError::Key(_) | SshError::InvalidSecret(_)),
            "{name}: {err:?}"
        );
    }

    let bin_pw = r.secret(SecretKind::Password, &[0xff, 0xfe]);
    let id = r.add("binary-pw", port, None, Some(bin_pw)).await;
    assert!(matches!(
        pool.exec(id, "true").await.unwrap_err(),
        SshError::InvalidSecret(_)
    ));

    assert!(pool.exec(9_999, "true").await.is_err(), "unknown vps id");
}

#[tokio::test]
async fn a_server_that_is_not_ssh_is_an_error() {
    let r = rig().await;
    let http = rogue(|mut s| async move {
        let _ = s.write_all(b"HTTP/1.1 400 Bad Request\r\n\r\n").await;
    })
    .await;
    let eof = rogue(|s| async move { drop(s) }).await;
    for (name, port) in [("http", http), ("eof", eof)] {
        let pw = r.secret(SecretKind::Password, b"x");
        let id = r.add(name, port, None, Some(pw)).await;
        let t = Instant::now();
        assert!(r.pool().exec(id, "true").await.is_err(), "{name}");
        assert!(
            t.elapsed() < Duration::from_secs(3),
            "{name} took {:?}",
            t.elapsed()
        );
    }
}

#[tokio::test]
async fn a_silent_host_times_out() {
    let r = rig().await;
    let port = rogue(|s| async move {
        tokio::time::sleep(Duration::from_secs(30)).await;
        drop(s);
    })
    .await;
    let pw = r.secret(SecretKind::Password, b"x");
    let id = r.add("silent", port, None, Some(pw)).await;
    let t = Instant::now();
    let pool = SshPool::new(r.store.clone(), r.inventory.clone()).with_timeouts(Timeouts {
        connect: Duration::from_millis(800),
        ..FAST
    });
    let err = pool.exec(id, "true").await.unwrap_err();
    assert!(
        matches!(err, SshError::Protocol(m) if m.contains("timed out")),
        "{err:?}"
    );
    assert!(
        t.elapsed() < Duration::from_secs(3),
        "took {:?}",
        t.elapsed()
    );
}

/// The pool used to hold one lock across every connect, so a single dead
/// box froze `ssh.exec` for the whole fleet until its timeout.
#[tokio::test]
async fn a_dead_box_does_not_stall_a_healthy_one() {
    let r = rig().await;
    let server = TestServer::start().await;
    let silent = rogue(|s| async move {
        tokio::time::sleep(Duration::from_secs(30)).await;
        drop(s);
    })
    .await;
    let pw = r.secret(SecretKind::Password, b"x");
    let dead = r.add("dead", silent, None, Some(pw)).await;
    let good_pw = r.secret(SecretKind::Password, server.password.as_bytes());
    let good = r.add("good", server.addr.port(), None, Some(good_pw)).await;

    let pool = Arc::new(
        SshPool::new(r.store.clone(), r.inventory.clone()).with_timeouts(Timeouts {
            connect: Duration::from_secs(10),
            ..FAST
        }),
    );
    let stuck = {
        let pool = pool.clone();
        tokio::spawn(async move { pool.exec(dead, "true").await })
    };
    tokio::time::sleep(Duration::from_millis(150)).await;
    let out = pool.exec(good, "echo alive").await.unwrap();
    assert_eq!(out.stdout.trim_end(), "alive");
    // Independent of how fast the machine is: the healthy box finished
    // while the dead box was still waiting out its 10 s connect timeout.
    assert!(
        !stuck.is_finished(),
        "the dead box returned first — the test proves nothing"
    );
    stuck.abort();
}

/// A command that prints nothing for longer than the inactivity timeout
/// must survive: keepalives prove the peer is still there.
#[tokio::test]
async fn a_long_silent_command_is_not_mistaken_for_a_dead_connection() {
    let r = rig().await;
    let server = TestServer::start().await;
    let pw = r.secret(SecretKind::Password, server.password.as_bytes());
    let id = r.add("slow", server.addr.port(), None, Some(pw)).await;
    // 3.5 s of silence against a 2 s inactivity timeout.
    let pool = SshPool::new(r.store.clone(), r.inventory.clone()).with_timeouts(Timeouts {
        connect: Duration::from_secs(5),
        inactivity: Duration::from_secs(2),
        keepalive: Duration::from_millis(250),
    });
    let out = pool
        .exec(id, "sleep 3500")
        .await
        .expect("silent command died");
    assert_eq!(out.stdout.trim_end(), "woke");
    assert_eq!(out.exit, 0);
}

/// A TCP relay in front of a server that can be cut (RST) or turned into a
/// black hole (packets vanish, sockets stay open) — the two ways a link dies.
struct Relay {
    port: u16,
    blackhole: Arc<std::sync::atomic::AtomicBool>,
    cut: Arc<tokio::sync::Notify>,
}

async fn relay(upstream: u16) -> Relay {
    use std::sync::atomic::{AtomicBool, Ordering};
    use tokio::io::AsyncReadExt;
    use tokio::net::TcpStream;
    use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};

    async fn pump(mut r: OwnedReadHalf, mut w: OwnedWriteHalf, hole: Arc<AtomicBool>) {
        let mut buf = [0u8; 16 * 1024];
        loop {
            match r.read(&mut buf).await {
                Ok(0) | Err(_) => return,
                Ok(n) => {
                    if !hole.load(Ordering::SeqCst) && w.write_all(&buf[..n]).await.is_err() {
                        return;
                    }
                }
            }
        }
    }

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let blackhole = Arc::new(AtomicBool::new(false));
    let cut = Arc::new(tokio::sync::Notify::new());
    let (hole, kill) = (blackhole.clone(), cut.clone());
    tokio::spawn(async move {
        loop {
            let Ok((client, _)) = listener.accept().await else {
                return;
            };
            let (hole, kill) = (hole.clone(), kill.clone());
            tokio::spawn(async move {
                let Ok(up) = TcpStream::connect(("127.0.0.1", upstream)).await else {
                    return;
                };
                let (cr, cw) = client.into_split();
                let (ur, uw) = up.into_split();
                tokio::select! {
                    () = pump(cr, uw, hole.clone()) => {}
                    () = pump(ur, cw, hole) => {}
                    () = kill.notified() => {}
                }
            });
        }
    });
    Relay {
        port,
        blackhole,
        cut,
    }
}

#[tokio::test]
async fn a_link_that_is_cut_mid_command_errors_and_the_next_call_reconnects() {
    let r = rig().await;
    let server = TestServer::start().await;
    let link = relay(server.addr.port()).await;
    let pw = r.secret(SecretKind::Password, server.password.as_bytes());
    let id = r.add("cut", link.port, None, Some(pw)).await;
    let pool = Arc::new(r.pool());
    assert_eq!(pool.exec(id, "echo up").await.unwrap().exit, 0);

    let running = {
        let pool = pool.clone();
        tokio::spawn(async move { pool.exec(id, "sleep 20000").await })
    };
    tokio::time::sleep(Duration::from_millis(400)).await;
    link.cut.notify_waiters();
    let res = tokio::time::timeout(Duration::from_secs(8), running)
        .await
        .expect("exec hung after the link was cut")
        .unwrap();
    assert!(res.is_err(), "{res:?}");

    // The dead cached session is dropped: the next call opens a new one.
    assert_eq!(
        pool.exec(id, "echo again").await.unwrap().stdout.trim_end(),
        "again"
    );
}

#[tokio::test]
async fn a_black_holed_link_is_detected_by_keepalives_not_left_hanging() {
    use std::sync::atomic::Ordering;
    let r = rig().await;
    let server = TestServer::start().await;
    let link = relay(server.addr.port()).await;
    let pw = r.secret(SecretKind::Password, server.password.as_bytes());
    let id = r.add("hole", link.port, None, Some(pw)).await;
    let pool = Arc::new(r.pool());
    assert_eq!(pool.exec(id, "echo up").await.unwrap().exit, 0);

    let running = {
        let pool = pool.clone();
        tokio::spawn(async move { pool.exec(id, "sleep 60000").await })
    };
    tokio::time::sleep(Duration::from_millis(400)).await;
    link.blackhole.store(true, Ordering::SeqCst);
    let t = Instant::now();
    let res = tokio::time::timeout(Duration::from_secs(10), running)
        .await
        .expect("exec hung on a black-holed link")
        .unwrap();
    assert!(res.is_err(), "{res:?}");
    assert!(
        t.elapsed() < Duration::from_secs(8),
        "took {:?}",
        t.elapsed()
    );

    link.blackhole.store(false, Ordering::SeqCst);
    assert_eq!(
        pool.exec(id, "echo back").await.unwrap().stdout.trim_end(),
        "back"
    );
}

async fn sqlx_set_port(r: &Rig, id: i64, port: u16) {
    // The host-key pin from server A makes server B a mismatch, which is
    // exactly what the pool must report rather than silently trusting.
    let pool = sqlx::SqlitePool::connect_with(
        sqlx::sqlite::SqliteConnectOptions::new().filename(r._dir.path().join("inv.db")),
    )
    .await
    .unwrap();
    sqlx::query("UPDATE vps SET ssh_port = ? WHERE id = ?")
        .bind(i64::from(port))
        .bind(id)
        .execute(&pool)
        .await
        .unwrap();
    pool.close().await;
}

#[tokio::test]
async fn a_new_host_key_on_a_moved_box_is_refused() {
    let r = rig().await;
    let a = TestServer::start().await;
    let b = TestServer::start().await;
    let pw = r.secret(SecretKind::Password, a.password.as_bytes());
    let id = r.add("moves", a.addr.port(), None, Some(pw)).await;
    let pool = r.pool();
    pool.exec(id, "echo one").await.unwrap();
    sqlx_set_port(&r, id, b.addr.port()).await;
    let err = pool.exec(id, "echo two").await.unwrap_err();
    assert!(matches!(err, SshError::HostKeyChanged { .. }), "{err:?}");
    assert!(
        b.executed_commands().is_empty(),
        "nothing ran on the impostor"
    );
}
