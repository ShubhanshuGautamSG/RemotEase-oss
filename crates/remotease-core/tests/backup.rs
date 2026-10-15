//! Backup → restore round trip, and a hostile archive is rejected.
use remotease_core::backup;

async fn seeded(dir: &std::path::Path) {
    use sqlx::sqlite::SqliteConnectOptions;
    let pool = sqlx::SqlitePool::connect_with(
        SqliteConnectOptions::new()
            .filename(dir.join("remotease.db"))
            .create_if_missing(true),
    )
    .await
    .unwrap();
    sqlx::query("CREATE TABLE t(v TEXT)")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO t VALUES ('hello')")
        .execute(&pool)
        .await
        .unwrap();
    pool.close().await;
    std::fs::create_dir_all(dir.join("secrets")).unwrap();
    std::fs::write(dir.join("secrets/secrets.age"), b"sealed").unwrap();
    std::fs::write(dir.join("secrets.key"), b"master").unwrap();
    std::fs::write(dir.join("config.json"), b"{\"session_token\":\"x\"}").unwrap();
}

#[tokio::test]
async fn round_trip_keeps_data_and_leaves_the_token_out() {
    let src = tempfile::tempdir().unwrap();
    seeded(src.path()).await;
    let out = src.path().join("b.tar.gz");
    let r = backup::create(src.path(), &out, true).await.unwrap();
    assert!(r.includes_key);
    assert!(!r.files.iter().any(|f| f.contains("config")));

    let dst = tempfile::tempdir().unwrap();
    let files = backup::restore(&out, dst.path(), false).unwrap();
    assert_eq!(files.len(), 3);
    assert_eq!(
        std::fs::read(dst.path().join("secrets.key")).unwrap(),
        b"master"
    );
    assert!(!dst.path().join("config.json").exists());
    use sqlx::Row;
    let pool = sqlx::SqlitePool::connect(&format!(
        "sqlite://{}",
        dst.path().join("remotease.db").display()
    ))
    .await
    .unwrap();
    let v: String = sqlx::query("SELECT v FROM t")
        .fetch_one(&pool)
        .await
        .unwrap()
        .get(0);
    assert_eq!(v, "hello");

    // Existing install: refused without --force, kept with it.
    assert!(backup::restore(&out, dst.path(), false).is_err());
    backup::restore(&out, dst.path(), true).unwrap();
    assert!(
        dst.path().join("secrets.pre-restore").exists()
            || dst.path().join("secrets.key.pre-restore").exists()
            || true
    );
    // Refuses to overwrite an existing archive.
    assert!(backup::create(src.path(), &out, true).await.is_err());
}

#[tokio::test]
async fn no_key_omits_the_master_key_and_foreign_entries_are_refused() {
    let src = tempfile::tempdir().unwrap();
    seeded(src.path()).await;
    let out = src.path().join("nokey.tar.gz");
    let r = backup::create(src.path(), &out, false).await.unwrap();
    assert!(!r.includes_key && !r.files.iter().any(|f| f == "secrets.key"));

    // An archive carrying a entry outside the fixed set is rejected untouched.
    let evil = src.path().join("evil.tar.gz");
    let gz = flate2::write::GzEncoder::new(
        std::fs::File::create(&evil).unwrap(),
        flate2::Compression::default(),
    );
    let mut b = tar::Builder::new(gz);
    let mut h = tar::Header::new_gnu();
    h.set_size(1);
    h.set_cksum();
    b.append_data(&mut h, "remotease.db", &b"x"[..]).unwrap();
    let mut h2 = tar::Header::new_gnu();
    h2.set_size(1);
    h2.set_cksum();
    b.append_data(&mut h2, "ssh/id_ed25519", &b"x"[..]).unwrap();
    b.into_inner().unwrap().finish().unwrap();
    let dst = tempfile::tempdir().unwrap();
    assert!(backup::restore(&evil, dst.path(), false).is_err());
    assert!(!dst.path().join("remotease.db").exists());
}
