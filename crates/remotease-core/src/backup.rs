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
    let written = (|| -> Result<Vec<String>> {
        let mut tar = tar::Builder::new(GzEncoder::new(file, Compression::default()));
        let mut names = Vec::new();
        for (name, path) in &entries {
            tar.append_path_with_name(path, name)
                .with_context(|| format!("adding {name}"))?;
            names.push((*name).to_owned());
        }
        tar.into_inner()?.finish()?.flush()?;
        Ok(names)
    })();
    match written {
        Ok(files) => Ok(BackupReport {
            files,
            includes_key,
        }),
        Err(e) => {
            // `create_new` above means this file is ours: never leave a
            // truncated archive that looks like a backup.
            let _ = fs::remove_file(out);
            Err(e)
        }
    }
}

/// Largest single entry `restore` will buffer. The set of entries is tiny
/// and fixed, so anything bigger is a bomb or not a Remotease backup.
const MAX_ENTRY_BYTES: u64 = 1 << 30;

/// Restore `archive` into `data_dir`. Refuses to touch an existing
/// install unless `force`; then the old files are kept as `<name>.pre-restore`.
///
/// Nothing on disk changes until the whole archive has been read and the
/// database inside it has been checked (it must be an intact SQLite file
/// with the Remotease schema, not newer than this build understands). The
/// new files are then staged beside their destinations and swapped in; if
/// a swap fails, the files already moved are put back.
pub async fn restore(archive: &Path, data_dir: &Path, force: bool) -> Result<Vec<String>> {
    restore_limited(archive, data_dir, force, MAX_ENTRY_BYTES).await
}

async fn restore_limited(
    archive: &Path,
    data_dir: &Path,
    force: bool,
    limit: u64,
) -> Result<Vec<String>> {
    let db = data_dir.join(DB);
    if db.exists() && !force {
        bail!(
            "{} already has data; pass --force to replace it (old files are kept as *.pre-restore)",
            data_dir.display()
        );
    }
    let file = fs::File::open(archive).with_context(|| format!("opening {}", archive.display()))?;
    let mut tar = tar::Archive::new(GzDecoder::new(file));

    // Read everything into memory first so a bad archive fails before
    // anything on disk is touched.
    let mut found: Vec<(String, Vec<u8>)> = Vec::new();
    for entry in tar
        .entries()
        .context("reading the archive — not a gzip tarball")?
    {
        use std::io::Read;
        let mut entry = entry.context("reading the archive — truncated or corrupt")?;
        let name = entry.path()?.to_string_lossy().into_owned();
        if ![DB, SECRETS, KEY].contains(&name.as_str()) || !entry.header().entry_type().is_file() {
            bail!("unexpected entry {name:?} in archive — not a Remotease backup");
        }
        if found.iter().any(|(n, _)| *n == name) {
            bail!("archive lists {name:?} twice — not a Remotease backup");
        }
        let mut buf = Vec::new();
        entry
            .by_ref()
            .take(limit + 1)
            .read_to_end(&mut buf)
            .with_context(|| format!("reading {name} — truncated or corrupt archive"))?;
        if buf.len() as u64 > limit {
            bail!("{name} in the archive is larger than {limit} bytes — not a Remotease backup");
        }
        found.push((name, buf));
    }
    // The tar's end marker comes before the gzip trailer; drain the rest so
    // the CRC is actually checked and a clipped download is rejected.
    let mut gz = tar.into_inner();
    std::io::copy(&mut gz, &mut std::io::sink())
        .context("reading the archive — truncated or corrupt")?;
    let Some((_, db_bytes)) = found.iter().find(|(n, _)| n == DB) else {
        bail!("archive has no {DB} — not a Remotease backup");
    };
    check_database(db_bytes).await?;
    let restored_db = reset_page_chat_context(db_bytes).await?;
    if let Some((_, db_bytes)) = found.iter_mut().find(|(name, _)| name == DB) {
        *db_bytes = restored_db;
    }

    fs::create_dir_all(data_dir.join("secrets"))?;

    // Stage next to the destinations so the final swap is a rename.
    let mut staged: Vec<(String, PathBuf, PathBuf)> = Vec::new();
    let staging = (|| -> Result<()> {
        for (name, bytes) in &found {
            let dest = data_dir.join(name);
            let tmp = dest.with_file_name(format!("{}.restoring", file_name(&dest)));
            let _ = fs::remove_file(&tmp);
            let mut opts = fs::OpenOptions::new();
            opts.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                opts.mode(0o600);
            }
            staged.push((name.clone(), tmp.clone(), dest));
            opts.open(&tmp)
                .with_context(|| format!("staging {}", tmp.display()))?
                .write_all(bytes)?;
        }
        Ok(())
    })();
    if let Err(e) = staging {
        for (_, tmp, _) in &staged {
            let _ = fs::remove_file(tmp);
        }
        return Err(e);
    }

    // Swap in. `moved` records (dest, preserved-original) for rollback.
    let mut moved: Vec<(PathBuf, Option<PathBuf>)> = Vec::new();
    let applied = (|| -> Result<()> {
        for (name, tmp, dest) in &staged {
            let kept = if dest.exists() {
                let kept = dest.with_extension("pre-restore");
                fs::rename(dest, &kept)
                    .with_context(|| format!("preserving {}", dest.display()))?;
                Some(kept)
            } else {
                None
            };
            moved.push((dest.clone(), kept));
            // The old WAL/SHM belong to the replaced database.
            if name == DB {
                for ext in ["remotease.db-wal", "remotease.db-shm"] {
                    let _ = fs::remove_file(data_dir.join(ext));
                }
            }
            fs::rename(tmp, dest).with_context(|| format!("installing {}", dest.display()))?;
        }
        Ok(())
    })();
    if let Err(e) = applied {
        for (dest, kept) in moved.into_iter().rev() {
            let _ = fs::remove_file(&dest);
            if let Some(kept) = kept {
                let _ = fs::rename(kept, dest);
            }
        }
        for (_, tmp, _) in &staged {
            let _ = fs::remove_file(tmp);
        }
        return Err(e);
    }
    Ok(staged.into_iter().map(|(name, ..)| name).collect())
}

async fn reset_page_chat_context(bytes: &[u8]) -> Result<Vec<u8>> {
    use sqlx::Row;
    use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};

    let tmp = tempfile::tempdir().context("creating chat-restore scratch dir")?;
    let path = tmp.path().join(DB);
    fs::write(&path, bytes)?;
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(SqliteConnectOptions::new().filename(&path))
        .await
        .context("opening database to reset restored Claude context")?;
    let has_sessions: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM sqlite_master
         WHERE type = 'table' AND name = 'page_chat_sessions'",
    )
    .fetch_one(&pool)
    .await?;
    if has_sessions != 0 {
        let columns = sqlx::query("PRAGMA table_info(page_chat_sessions)")
            .fetch_all(&pool)
            .await?;
        let has_context_marker = columns.iter().any(|row| {
            row.try_get::<String, _>("name")
                .is_ok_and(|name| name == "context_initialized")
        });
        if has_context_marker {
            sqlx::query("UPDATE page_chat_sessions SET context_initialized = 0")
                .execute(&pool)
                .await
                .context("resetting Claude context in restored page chats")?;
        }
    }
    pool.close().await;
    fs::read(&path).context("reading restored database after chat-context reset")
}

fn file_name(p: &Path) -> String {
    p.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// The database in an archive must be an intact Remotease database that
/// this build can open: restoring junk over a working install, or a schema
/// from a newer release, would otherwise only surface at the next start.
async fn check_database(bytes: &[u8]) -> Result<()> {
    use sqlx::Row;
    use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
    if !bytes.starts_with(b"SQLite format 3\0") {
        bail!("{DB} in the archive is not a SQLite database — not a Remotease backup");
    }
    let tmp = tempfile::tempdir().context("creating scratch dir")?;
    let path = tmp.path().join(DB);
    fs::write(&path, bytes)?;
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(SqliteConnectOptions::new().filename(&path).read_only(true))
        .await
        .context("the database in the archive cannot be opened")?;
    let verdict = async {
        let rows = sqlx::query("PRAGMA integrity_check")
            .fetch_all(&pool)
            .await
            .context("the database in the archive is damaged")?;
        let first: String = rows.first().map(|r| r.get(0)).unwrap_or_default();
        if first != "ok" {
            bail!("the database in the archive is damaged: {first}");
        }
        let has_vps: i64 =
            sqlx::query("SELECT count(*) FROM sqlite_master WHERE type='table' AND name='vps'")
                .fetch_one(&pool)
                .await?
                .get(0);
        if has_vps == 0 {
            bail!("the database in the archive has no Remotease tables — not a Remotease backup");
        }
        let newest: Option<i64> = sqlx::query("SELECT max(version) FROM _sqlx_migrations")
            .fetch_one(&pool)
            .await
            .ok()
            .and_then(|r| r.get(0));
        if let Some(v) = newest
            && v > remotease_inventory::Inventory::schema_version()
        {
            bail!(
                "this backup was made by a newer Remotease (schema {v}, this build knows {}) — upgrade before restoring",
                remotease_inventory::Inventory::schema_version()
            );
        }
        Ok(())
    }
    .await;
    pool.close().await;
    verdict
}

#[cfg(test)]
mod tests {
    use super::*;

    fn archive(dir: &Path, entries: &[(&str, &[u8])]) -> PathBuf {
        let out = dir.join("a.tar.gz");
        let gz = GzEncoder::new(fs::File::create(&out).unwrap(), Compression::default());
        let mut b = tar::Builder::new(gz);
        for (name, bytes) in entries {
            let mut h = tar::Header::new_gnu();
            h.set_size(bytes.len() as u64);
            h.set_mode(0o600);
            h.set_cksum();
            b.append_data(&mut h, name, *bytes).unwrap();
        }
        b.into_inner().unwrap().finish().unwrap();
        out
    }

    /// An entry past the limit is an error, never a silently truncated
    /// file written as if the restore had worked.
    #[tokio::test]
    async fn an_entry_over_the_limit_is_refused_not_truncated() {
        let dir = tempfile::tempdir().unwrap();
        let a = archive(dir.path(), &[(DB, &[7u8; 64])]);
        let dst = tempfile::tempdir().unwrap();
        let err = restore_limited(&a, dst.path(), false, 63)
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("larger than"), "{err}");
        assert!(!dst.path().join(DB).exists());
    }
}
