//! `remotease update`: the signed-manifest self-update. On unix the
//! verified artifact swaps in via `.new`/`.bak` renames; on Windows a
//! running exe cannot self-replace, so it prints the manual path.

use anyhow::{Context, Result};

/// `remotease update` on unix: the verified manifest picks the artifact
/// for this triple; a download + sha check + `.new`/`.bak` rename swap
/// replaces the running binary.
#[cfg(unix)]
pub(crate) async fn update(dry_run: bool) -> Result<()> {
    let exe = std::env::current_exe().context("locating the running executable")?;
    use remotease_platform_caps::SelfUpdateOutcome as Outcome;
    let outcome = remotease_platform_caps::SelfUpdate::github()
        .run(&exe, dry_run)
        .await
        .map_err(anyhow::Error::from)?;
    match outcome {
        Outcome::UpToDate { current, latest } => {
            println!("remotease {current} is up to date (latest {latest})");
        }
        Outcome::Available {
            current,
            latest,
            artifact,
        } => {
            println!(
                "remotease {latest} available (current {current}, {artifact}) — \
                 run `remotease update` to install"
            );
        }
        Outcome::Updated { to, backup, .. } => {
            println!(
                "updated to {to} — restart remotease \
                 (previous binary kept at {})",
                backup.display()
            );
        }
    }
    Ok(())
}

/// `remotease update` off unix: self-replace is unsupported — a running
/// exe cannot be swapped — so print the manual path instead.
#[cfg(not(unix))]
pub(crate) async fn update(_dry_run: bool) -> Result<()> {
    println!(
        "self-update is not supported on this OS — download the .zip from \
         https://github.com/ShubhanshuGautamSG/RemotEase-oss/releases/latest and \
         replace remotease.exe"
    );
    Ok(())
}
