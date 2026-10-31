//! Backup → restore: the round trip, and every way an archive or a data
//! dir can be wrong. The rule under test: a failed restore changes nothing,
//! and a successful one is a database this build can open.
use std::path::{Path, PathBuf};

use flate2::{Compression, write::GzEncoder};
use remotease_core::backup;
use remotease_inventory::{AssistantMessageState, Inventory, NewVps};
use sqlx::Row;
use sqlx::sqlite::SqliteConnectOptions;

fn vps(name: &str) -> NewVps {
    NewVps {
        name: name.to_owned(),
        provider: Some("test".to_owned()),
        ip: "203.0.113.7".parse().unwrap(),
        ssh_port: 22,
        ssh_user: "root".to_owned(),
        key_ref: None,
        password_ref: None,
        external_id: None,
    }
}

/// A real install: migrated inventory with one box, a sealed store, a key
/// and a config.json that must never travel.
async fn seeded(dir: &Path, box_name: &str) {
    let inv = Inventory::open(&dir.join("remotease.db")).await.unwrap();
    inv.add_vps(vps(box_name)).await.unwrap();
    drop(inv);
    std::fs::create_dir_all(dir.join("secrets")).unwrap();
    std::fs::write(dir.join("secrets/secrets.age"), b"sealed").unwrap();
    std::fs::write(dir.join("secrets.key"), b"master").unwrap();
    std::fs::write(dir.join("config.json"), b"{\"session_token\":\"x\"}").unwrap();
}

fn tar_gz(path: &Path, entries: &[(&str, &[u8])]) {
    let gz = GzEncoder::new(std::fs::File::create(path).unwrap(), Compression::default());
    let mut b = tar::Builder::new(gz);
    for (name, bytes) in entries {
        let mut h = tar::Header::new_gnu();
        h.set_size(bytes.len() as u64);
        h.set_mode(0o600);
        // Write the name field directly: the builder refuses `..` and
        // absolute paths, which is exactly what a hostile archive carries.
        let field = &mut h.as_old_mut().name;
        field.fill(0);
        field[..name.len()].copy_from_slice(name.as_bytes());
        h.set_cksum();
        b.append(&h, *bytes).unwrap();
    }
    b.into_inner().unwrap().finish().unwrap();
}

async fn box_names(dir: &Path) -> Vec<String> {
    let inv = Inventory::open(&dir.join("remotease.db")).await.unwrap();
    inv.list_vps()
        .await
        .unwrap()
        .into_iter()
        .map(|v| v.name)
        .collect()
}

/// Everything in the data dir, name → bytes, for "nothing changed" checks.
fn snapshot(dir: &Path) -> Vec<(PathBuf, Vec<u8>)> {
    fn walk(d: &Path, out: &mut Vec<(PathBuf, Vec<u8>)>) {
        let mut es: Vec<_> = std::fs::read_dir(d).unwrap().map(|e| e.unwrap()).collect();
        es.sort_by_key(|e| e.path());
        for e in es {
            let p = e.path();
            if p.is_dir() {
                walk(&p, out);
            } else {
                out.push((p.clone(), std::fs::read(&p).unwrap()));
            }
        }
    }
    let mut out = Vec::new();
    walk(dir, &mut out);
    out
}

#[tokio::test]
async fn round_trip_keeps_the_inventory_and_leaves_the_token_out() {
    let src = tempfile::tempdir().unwrap();
    seeded(src.path(), "alpha").await;
    let out = src.path().join("b.tar.gz");
    let r = backup::create(src.path(), &out, true).await.unwrap();
    assert!(r.includes_key);
    assert!(!r.files.iter().any(|f| f.contains("config")));

    let dst = tempfile::tempdir().unwrap();
    let files = backup::restore(&out, dst.path(), false).await.unwrap();
    assert_eq!(files.len(), 3);
    assert_eq!(
        std::fs::read(dst.path().join("secrets.key")).unwrap(),
        b"master"
    );
    assert!(!dst.path().join("config.json").exists());
    assert_eq!(box_names(dst.path()).await, ["alpha"]);

    // Refuses to overwrite an existing archive.
    assert!(backup::create(src.path(), &out, true).await.is_err());
}

#[tokio::test]
async fn restored_page_chat_rebuilds_claude_context() {
    let src = tempfile::tempdir().unwrap();
    let db = src.path().join("remotease.db");
    {
        let inventory = Inventory::open(&db).await.unwrap();
        let store = inventory.page_chat();
        store
            .get_or_create("fleet", "saved-session", "/old/data/page-chat/fleet")
            .await
            .unwrap();
        store.mark_context_initialized("fleet").await.unwrap();
        store
            .record_user("fleet", "turn-one", "List the fleet")
            .await
            .unwrap();
        let assistant = store.begin_assistant("fleet", "turn-one").await.unwrap();
        store
            .append_assistant(assistant.id, "The fleet has two servers.")
            .await
            .unwrap();
        store
            .finish_assistant(assistant.id, AssistantMessageState::Complete)
            .await
            .unwrap();
    }
    let archive = src.path().join("chat-backup.tar.gz");
    backup::create(src.path(), &archive, false).await.unwrap();

    let dst = tempfile::tempdir().unwrap();
    backup::restore(&archive, dst.path(), false).await.unwrap();
    let restored = Inventory::open(&dst.path().join("remotease.db"))
        .await
        .unwrap();
    let store = restored.page_chat();
    let session = store.get("fleet").await.unwrap().unwrap();
    let messages = store.messages("fleet").await.unwrap();

    assert!(!session.context_initialized);
    assert_eq!(messages.len(), 2);
    assert_eq!(messages[1].content, "The fleet has two servers.");
}

#[tokio::test]
async fn force_restore_keeps_the_replaced_files_as_pre_restore() {
    let src = tempfile::tempdir().unwrap();
    seeded(src.path(), "from-backup").await;
    let out = src.path().join("b.tar.gz");
    backup::create(src.path(), &out, true).await.unwrap();

    let dst = tempfile::tempdir().unwrap();
    seeded(dst.path(), "current").await;
    std::fs::write(dst.path().join("secrets.key"), b"current-key").unwrap();

    // Without --force the existing install is untouched.
    let before = snapshot(dst.path());
    assert!(backup::restore(&out, dst.path(), false).await.is_err());
    assert_eq!(snapshot(dst.path()), before);

    backup::restore(&out, dst.path(), true).await.unwrap();
    assert_eq!(box_names(dst.path()).await, ["from-backup"]);
    assert_eq!(
        std::fs::read(dst.path().join("secrets.key")).unwrap(),
        b"master"
    );
    // The previous state is recoverable, byte for byte.
    assert_eq!(
        std::fs::read(dst.path().join("secrets.pre-restore")).unwrap(),
        b"current-key"
    );
    assert_eq!(
        std::fs::read(dst.path().join("secrets/secrets.pre-restore")).unwrap(),
        b"sealed"
    );
    let old_db = dst.path().join("remotease.pre-restore");
    assert!(old_db.is_file());
    // No staging leftovers.
    assert!(
        snapshot(dst.path())
            .iter()
            .all(|(p, _)| !p.to_string_lossy().ends_with(".restoring"))
    );
}

#[tokio::test]
async fn no_key_omits_the_master_key() {
    let src = tempfile::tempdir().unwrap();
    seeded(src.path(), "alpha").await;
    let out = src.path().join("nokey.tar.gz");
    let r = backup::create(src.path(), &out, false).await.unwrap();
    assert!(!r.includes_key && !r.files.iter().any(|f| f == "secrets.key"));
    let dst = tempfile::tempdir().unwrap();
    backup::restore(&out, dst.path(), false).await.unwrap();
    assert!(!dst.path().join("secrets.key").exists());
}

/// Every flavour of bad archive: restore errors, and an existing install
/// (restored with --force, the dangerous case) is byte-identical after.
#[tokio::test]
async fn bad_archives_fail_cleanly_and_change_nothing() {
    let work = tempfile::tempdir().unwrap();
    let good_src = tempfile::tempdir().unwrap();
    seeded(good_src.path(), "alpha").await;
    let good = work.path().join("good.tar.gz");
    backup::create(good_src.path(), &good, true).await.unwrap();
    let good_bytes = std::fs::read(&good).unwrap();
    let db_bytes = std::fs::read(good_src.path().join("remotease.db")).unwrap();

    let mut cases: Vec<(&str, PathBuf)> = Vec::new();
    let mut add = |name: &'static str, bytes: Vec<u8>| {
        let p = work.path().join(format!("{name}.tar.gz"));
        std::fs::write(&p, bytes).unwrap();
        cases.push((name, p));
    };
    add("empty", vec![]);
    add(
        "random-bytes",
        (0..4096u32).map(|i| (i * 31 % 251) as u8).collect(),
    );
    add("plain-text", b"hello, not an archive".to_vec());
    add(
        "truncated-half",
        good_bytes[..good_bytes.len() / 2].to_vec(),
    );
    add(
        "truncated-tail",
        good_bytes[..good_bytes.len() - 8].to_vec(),
    );
    let mut flipped = good_bytes.clone();
    let mid = flipped.len() / 2;
    flipped[mid] ^= 0xff;
    add("bit-flip", flipped);

    let mut tar_case = |name: &'static str, entries: &[(&str, &[u8])]| {
        let p = work.path().join(format!("{name}.tar.gz"));
        tar_gz(&p, entries);
        cases.push((name, p));
    };
    tar_case("db-is-junk", &[("remotease.db", b"this is not sqlite")]);
    tar_case("db-header-only", &[("remotease.db", b"SQLite format 3\0")]);
    tar_case(
        "db-cut-in-half",
        &[("remotease.db", &db_bytes[..db_bytes.len() / 2])],
    );
    tar_case("no-db", &[("secrets.key", b"k")]);
    tar_case(
        "duplicate-db",
        &[("remotease.db", &db_bytes), ("remotease.db", &db_bytes)],
    );
    tar_case(
        "foreign-entry",
        &[("remotease.db", &db_bytes), ("ssh/id_ed25519", b"x")],
    );
    tar_case(
        "path-traversal",
        &[("remotease.db", &db_bytes), ("../escape", b"x")],
    );
    tar_case("absolute-path", &[("/etc/passwd", b"x")]);
    tar_case("empty-tar", &[]);

    // A real SQLite file that is not a Remotease database.
    let foreign_dir = tempfile::tempdir().unwrap();
    let pool = sqlx::SqlitePool::connect_with(
        SqliteConnectOptions::new()
            .filename(foreign_dir.path().join("x.db"))
            .create_if_missing(true),
    )
    .await
    .unwrap();
    sqlx::query("CREATE TABLE unrelated(v TEXT)")
        .execute(&pool)
        .await
        .unwrap();
    pool.close().await;
    let foreign = std::fs::read(foreign_dir.path().join("x.db")).unwrap();
    let p = work.path().join("foreign-sqlite.tar.gz");
    tar_gz(&p, &[("remotease.db", &foreign)]);
    cases.push(("foreign-sqlite", p));

    // A directory and a missing path are not archives either.
    cases.push(("directory", work.path().to_path_buf()));
    cases.push(("missing", work.path().join("nope.tar.gz")));

    for (name, archive) in cases {
        let dst = tempfile::tempdir().unwrap();
        seeded(dst.path(), "precious").await;
        let before = snapshot(dst.path());
        let res = backup::restore(&archive, dst.path(), true).await;
        assert!(res.is_err(), "{name}: restore should have failed");
        assert_eq!(
            snapshot(dst.path()),
            before,
            "{name}: a failed restore changed the data dir"
        );
        assert_eq!(box_names(dst.path()).await, ["precious"], "{name}");

        // On an empty target nothing may appear either.
        let empty = tempfile::tempdir().unwrap();
        assert!(
            backup::restore(&archive, empty.path(), false)
                .await
                .is_err()
        );
        assert!(!empty.path().join("remotease.db").exists(), "{name}");
    }
}

#[tokio::test]
async fn a_backup_from_a_newer_schema_is_refused_with_a_clear_message() {
    let src = tempfile::tempdir().unwrap();
    seeded(src.path(), "alpha").await;
    let db = src.path().join("remotease.db");
    let pool = sqlx::SqlitePool::connect_with(SqliteConnectOptions::new().filename(&db))
        .await
        .unwrap();
    let next = Inventory::schema_version() + 1;
    sqlx::query(
        "INSERT INTO _sqlx_migrations(version, description, success, checksum, execution_time) \
         VALUES (?, 'from the future', 1, x'00', 0)",
    )
    .bind(next)
    .execute(&pool)
    .await
    .unwrap();
    pool.close().await;
    let out = src.path().join("future.tar.gz");
    backup::create(src.path(), &out, false).await.unwrap();

    let dst = tempfile::tempdir().unwrap();
    let err = backup::restore(&out, dst.path(), false)
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("newer Remotease"), "{err}");
    assert!(!dst.path().join("remotease.db").exists());
}

/// A database from before the latest migrations restores and then opens:
/// the upgrade runs on the restored file and the data survives.
#[tokio::test]
async fn an_older_schema_restores_and_upgrades_in_place() {
    let src = tempfile::tempdir().unwrap();
    let db = src.path().join("remotease.db");
    {
        // An install from several releases ago: only the first five
        // migrations were ever applied, and recorded as such.
        let pool = sqlx::SqlitePool::connect_with(
            SqliteConnectOptions::new()
                .filename(&db)
                .create_if_missing(true),
        )
        .await
        .unwrap();
        let old = tempfile::tempdir().unwrap();
        let migrations =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../remotease-inventory/migrations");
        let mut files: Vec<_> = std::fs::read_dir(&migrations)
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| p.extension().is_some_and(|x| x == "sql"))
            .collect();
        files.sort();
        assert!(files.len() > 5, "this test needs newer migrations to apply");
        for f in files.iter().take(5) {
            std::fs::copy(f, old.path().join(f.file_name().unwrap())).unwrap();
        }
        sqlx::migrate::Migrator::new(old.path())
            .await
            .unwrap()
            .run(&pool)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO vps(name, provider, ip, ssh_port, ssh_user, status, created_at) \
             VALUES ('legacy', 'x', '198.51.100.9', 22, 'root', 'imported', 1)",
        )
        .execute(&pool)
        .await
        .unwrap();
        pool.close().await;
    }
    let out = src.path().join("old.tar.gz");
    backup::create(src.path(), &out, false).await.unwrap();

    let dst = tempfile::tempdir().unwrap();
    backup::restore(&out, dst.path(), false).await.unwrap();
    // `Inventory::open` runs every newer migration over the restored data.
    assert_eq!(box_names(dst.path()).await, ["legacy"]);
    let pool = sqlx::SqlitePool::connect_with(
        SqliteConnectOptions::new().filename(dst.path().join("remotease.db")),
    )
    .await
    .unwrap();
    let newest: i64 = sqlx::query("SELECT max(version) FROM _sqlx_migrations")
        .fetch_one(&pool)
        .await
        .unwrap()
        .get(0);
    assert_eq!(newest, Inventory::schema_version());
}

#[tokio::test]
async fn create_refuses_without_a_database_and_leaves_no_partial_file() {
    let empty = tempfile::tempdir().unwrap();
    let out = empty.path().join("b.tar.gz");
    assert!(backup::create(empty.path(), &out, true).await.is_err());
    assert!(!out.exists());

    // Output in a directory that does not exist: error, nothing created.
    let src = tempfile::tempdir().unwrap();
    seeded(src.path(), "alpha").await;
    let bad = src.path().join("no-such-dir/b.tar.gz");
    assert!(backup::create(src.path(), &bad, true).await.is_err());
    assert!(!bad.exists());
}

#[cfg(unix)]
#[tokio::test]
async fn archives_are_owner_only() {
    use std::os::unix::fs::PermissionsExt;
    let src = tempfile::tempdir().unwrap();
    seeded(src.path(), "alpha").await;
    let out = src.path().join("b.tar.gz");
    backup::create(src.path(), &out, true).await.unwrap();
    let mode = std::fs::metadata(&out).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600, "the archive holds the master key");

    let dst = tempfile::tempdir().unwrap();
    backup::restore(&out, dst.path(), false).await.unwrap();
    for f in ["remotease.db", "secrets.key", "secrets/secrets.age"] {
        let m = std::fs::metadata(dst.path().join(f))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(m, 0o600, "{f}");
    }
}

/// A swap that fails half way (here: the secrets dir is read-only, so the
/// sealed store cannot be staged) leaves the old install exactly as it was.
#[cfg(unix)]
#[tokio::test]
async fn a_failure_while_installing_rolls_back() {
    use std::os::unix::fs::PermissionsExt;
    let src = tempfile::tempdir().unwrap();
    seeded(src.path(), "from-backup").await;
    let out = src.path().join("b.tar.gz");
    backup::create(src.path(), &out, true).await.unwrap();

    let dst = tempfile::tempdir().unwrap();
    seeded(dst.path(), "precious").await;
    let secrets = dst.path().join("secrets");
    std::fs::set_permissions(&secrets, std::fs::Permissions::from_mode(0o500)).unwrap();
    // Running as root ignores the mode; nothing to prove there.
    if std::fs::write(secrets.join("probe"), b"x").is_ok() {
        std::fs::set_permissions(&secrets, std::fs::Permissions::from_mode(0o700)).unwrap();
        return;
    }
    let before = snapshot(dst.path());
    let res = backup::restore(&out, dst.path(), true).await;
    std::fs::set_permissions(&secrets, std::fs::Permissions::from_mode(0o700)).unwrap();
    assert!(res.is_err());
    assert_eq!(snapshot(dst.path()), before);
    assert_eq!(box_names(dst.path()).await, ["precious"]);
}

/// `VACUUM INTO` takes a consistent snapshot while `serve` is writing.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_backup_taken_during_writes_is_a_consistent_database() {
    let src = tempfile::tempdir().unwrap();
    seeded(src.path(), "seed").await;
    let inv = Inventory::open(&src.path().join("remotease.db"))
        .await
        .unwrap();
    let writer = tokio::spawn(async move {
        for i in 0..150 {
            inv.add_vps(vps(&format!("w{i}"))).await.unwrap();
            tokio::task::yield_now().await;
        }
    });
    let mut archives = Vec::new();
    for n in 0..5 {
        let out = src.path().join(format!("b{n}.tar.gz"));
        backup::create(src.path(), &out, false).await.unwrap();
        archives.push(out);
        tokio::task::yield_now().await;
    }
    writer.await.unwrap();
    let mut last = 0;
    for a in archives {
        let dst = tempfile::tempdir().unwrap();
        backup::restore(&a, dst.path(), false).await.unwrap();
        let names = box_names(dst.path()).await;
        assert_eq!(names[0], "seed");
        // A prefix of the write sequence, never a torn state, and growing.
        for (i, n) in names.iter().skip(1).enumerate() {
            assert_eq!(*n, format!("w{i}"));
        }
        assert!(names.len() >= last);
        last = names.len();
    }
}
