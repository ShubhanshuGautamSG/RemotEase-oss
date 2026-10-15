//! `remotease backup` / `remotease restore`: one `.tar.gz` holding the
//! inventory database, the sealed secret store and (unless `--no-key`)
//! the file-backend master key.
//!
//! Deliberately excluded: `config.json` (it holds the session token,
//! which should never travel in a backup — a restored install gets a
//! fresh one), job logs and plugin binaries (re-creatable).
//!
//! The archive contains the master key by default, so the file is as
//! sensitive as the data dir itself: it is written mode 0600 and the CLI
//! says so. `restore` only accepts the fixed set of names below, so a
//! hostile archive cannot write outside the data dir.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use flate2::{Compression, read::GzDecoder, write::GzEncoder};

const DB: &str = "remotease.db";
const SECRETS: &str = "secrets/secrets.age";
const KEY: &str = "secrets.key";

/// What a backup wrote.
#[derive(Debug)]
pub struct BackupReport {
    pub files: Vec<String>,
    pub includes_key: bool,
}

/// Write a backup of `data_dir` to `out`. The database is snapshotted
/// with `VACUUM INTO`, so it is consistent even while `serve` is running.
pub async fn create(data_dir: &Path, out: &Path, include_key: bool) -> Result<BackupReport> {
    let db = data_dir.join(DB);
    if !db.is_file() {
        bail!("no {DB} in {} — nothing to back up", data_dir.display());
    }
    let tmp = tempfile::tempdir().context("creating scratch dir")?;
    let snapshot = tmp.path().join(DB);
    {
        use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(SqliteConnectOptions::new().filename(&db).read_only(true))
            .await
            .with_context(|| format!("opening {}", db.display()))?;
        sqlx::query("VACUUM INTO ?")
            .bind(snapshot.to_string_lossy().into_owned())
            .execute(&pool)
            .await
            .context("snapshotting the database")?;
        pool.close().await;
    }

    let mut entries: Vec<(&str, PathBuf)> = vec![(DB, snapshot)];
    let secrets = data_dir.join(SECRETS);
    if secrets.is_file() {
        entries.push((SECRETS, secrets));
    }
    let key = data_dir.join(KEY);
    let includes_key = include_key && key.is_file();
    if includes_key {
        entries.push((KEY, key));
    }

    let mut opts = fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let file = opts
        .open(out)
        .with_context(|| format!("creating {} (refusing to overwrite)", out.display()))?;
    let mut tar = tar::Builder::new(GzEncoder::new(file, Compression::default()));
    let mut names = Vec::new();
    for (name, path) in &entries {
        tar.append_path_with_name(path, name)
            .with_context(|| format!("adding {name}"))?;
        names.push((*name).to_owned());
    }
    tar.into_inner()?.finish()?.flush()?;
    Ok(BackupReport {
        files: names,
        includes_key,
    })
}

/// Restore `archive` into `data_dir`. Refuses to touch an existing
/// install unless `force`; then the old files are kept as `<name>.pre-restore`.
pub fn restore(archive: &Path, data_dir: &Path, force: bool) -> Result<Vec<String>> {
    let db = data_dir.join(DB);
    if db.exists() && !force {
        bail!(
            "{} already has data; pass --force to replace it (old files are kept as *.pre-restore)",
            data_dir.display()
        );
    }
    let file = fs::File::open(archive).with_context(|| format!("opening {}", archive.display()))?;
    let mut tar = tar::Archive::new(GzDecoder::new(file));

    // Read everything into memory first (the set is tiny and fixed) so a
    // bad archive fails before anything on disk is touched.
    let mut found: Vec<(String, Vec<u8>)> = Vec::new();
    for entry in tar.entries()? {
        use std::io::Read;
        let mut entry = entry?;
        let name = entry.path()?.to_string_lossy().into_owned();
        if ![DB, SECRETS, KEY].contains(&name.as_str()) || !entry.header().entry_type().is_file() {
            bail!("unexpected entry {name:?} in archive — not a Remotease backup");
        }
        let mut buf = Vec::new();
        entry.by_ref().take(1 << 30).read_to_end(&mut buf)?;
        found.push((name, buf));
    }
    if !found.iter().any(|(n, _)| n == DB) {
        bail!("archive has no {DB} — not a Remotease backup");
    }

    fs::create_dir_all(data_dir.join("secrets"))?;
    let mut written = Vec::new();
    for (name, bytes) in found {
        let dest = data_dir.join(&name);
        if dest.exists() {
            fs::rename(&dest, dest.with_extension("pre-restore"))
                .with_context(|| format!("preserving {}", dest.display()))?;
        }
        // The old WAL/SHM belong to the replaced database.
        if name == DB {
            for ext in ["remotease.db-wal", "remotease.db-shm"] {
                let _ = fs::remove_file(data_dir.join(ext));
            }
        }
        let mut opts = fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        opts.open(&dest)
            .with_context(|| format!("writing {}", dest.display()))?
            .write_all(&bytes)?;
        written.push(name);
    }
    Ok(written)
}
