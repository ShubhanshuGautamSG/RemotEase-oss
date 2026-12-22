//! Platform-agnostic helpers for the desktop shell: locating the
//! `remotease` binary, spawning `remotease serve`, waiting for its loopback
//! health endpoint, and building the localStorage bootstrap for the webview.
//!
//! This file is the crate's library root — it must stay free of `tauri`
//! imports so `cargo test` runs on headless machines without webview deps.

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{bail, Context, Result};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio::process::{Child, Command};

/// Running `remotease serve` child + its bind/token.
pub struct ServeChild {
    pub child: Child,
    pub url: String,
    pub token: String,
}

/// Longest we wait for `serve` to print its markers and answer health.
const BOOT_BUDGET: Duration = Duration::from_secs(30);
/// `remotease --print-token` prints this line before serving.
const TOKEN_PREFIX: &str = "session token: ";
/// `remotease serve` prints this once the API is bound.
const LISTEN_PREFIX: &str = "listening on ";

/// Make `command`'s child exit when this process dies, however it dies
/// (crash, SIGKILL, SIGTERM, logout). Without it a crashed desktop app left
/// its `remotease serve` running, still holding the data directory's
/// secrets lock — so the next launch failed with "secrets store is already
/// open". The child gets SIGINT, the same graceful signal `shutdown` uses.
///
/// Linux-only (`PR_SET_PDEATHSIG`); macOS and Windows have no equivalent
/// one-liner and still rely on `kill_on_drop` plus the quit paths. The
/// signal is tied to the *thread* that spawns the child, so callers spawn
/// from the long-lived main thread (setup, tray and retry handlers all do).
#[cfg(target_os = "linux")]
fn exit_with_parent(command: &mut Command) {
    // SAFETY: the closure only calls async-signal-safe libc functions
    // between fork and exec.
    unsafe {
        let parent = libc::getpid();
        command.pre_exec(move || {
            if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGINT as libc::c_ulong) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            // The parent may have died between fork and prctl.
            if libc::getppid() != parent {
                libc::_exit(1);
            }
            Ok(())
        });
    }
}

#[cfg(not(target_os = "linux"))]
fn exit_with_parent(_command: &mut Command) {}

/// The page URL to open for a `listening on` URL: same port, but on
/// `localhost`, because WebAuthn (passkey approvals) rejects IP-address
/// origins. Health checks keep using the loopback IP.
pub fn page_url(listen_url: &str) -> String {
    listen_url.replacen("://127.0.0.1:", "://localhost:", 1)
}
/// Most recent child-output lines kept for boot-failure diagnostics.
const MAX_OUTPUT_LINES: usize = 50;

type OutputTail = std::sync::Arc<std::sync::Mutex<std::collections::VecDeque<String>>>;

/// Format the captured child output for an error message — `; output: …`
/// or `""` when nothing was captured. The session token is redacted if it
/// somehow appears in a captured line.
async fn output_tail(output: &OutputTail, token: Option<&str>) -> String {
    let buf = output.lock().unwrap_or_else(|e| e.into_inner());
    if buf.is_empty() {
        return String::new();
    }
    let mut joined = buf.iter().cloned().collect::<Vec<_>>().join(" | ");
    if let Some(t) = token.filter(|t| !t.is_empty()) {
        joined = joined.replace(t, "[redacted]");
    }
    format!("; output: {joined}")
}

fn push_output(buf: &mut std::collections::VecDeque<String>, line: String) {
    if buf.len() >= MAX_OUTPUT_LINES {
        buf.pop_front();
    }
    buf.push_back(line);
}

/// Spawn `exe` (`--data-dir <data_dir> serve`), health-poll
/// `http://127.0.0.1:<port>/api/health` up to 30s, return handle or error.
///
/// `--print-token` makes the child print `session token: <tok>` then
/// `listening on http://<bind>` on stdout — both are parsed, never logged.
/// The returned child is `kill_on_drop`, so an `Err` here (or a dropped
/// `ServeChild`) never leaves an orphaned loopback server.
pub async fn spawn_serve(exe: &Path, data_dir: &Path) -> Result<ServeChild> {
    let mut command = Command::new(exe);
    exit_with_parent(&mut command);
    let mut child = command
        .arg("--print-token")
        .arg("--data-dir")
        .arg(data_dir)
        .arg("serve")
        // Managed-file root override is for tests only; the desktop shell
        // must inherit the user's real HOME.
        .env_remove("REMOTEASE_HOME")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .with_context(|| format!("spawning {}", exe.display()))?;

    let stdout = child
        .stdout
        .take()
        .context("serve child stdout was not piped")?;
    let stderr = child
        .stderr
        .take()
        .context("serve child stderr was not piped")?;
    let mut lines = BufReader::new(stdout).lines();

    // The token parsed so far — kept outside the marker loop so a marker
    // timeout can still redact it from the diagnostics tail.
    let seen_token: std::sync::Arc<std::sync::Mutex<Option<String>>> = Default::default();

    // Bounded tail of child output for boot-failure diagnostics. stderr is
    // drained on a task so the child never blocks on a full pipe (and keeps
    // draining for the child's lifetime — a verbose serve can't wedge).
    let output: OutputTail = Default::default();
    let mut stderr_drain = {
        let output = output.clone();
        tokio::spawn(async move {
            let mut err_lines = BufReader::new(stderr).lines();
            while let Ok(Some(line)) = err_lines.next_line().await {
                let line = line.trim().to_string();
                if !line.is_empty() {
                    let mut buf = output.lock().unwrap_or_else(|e| e.into_inner());
                    push_output(&mut buf, format!("stderr: {line}"));
                }
            }
        })
    };

    let markers = async {
        let mut token: Option<String> = None;
        let mut url = None;
        // Serve-mode logging also goes to stdout — scan every line for the
        // two markers rather than assuming fixed positions.
        while token.is_none() || url.is_none() {
            match lines.next_line().await {
                Ok(Some(line)) => {
                    let line = line.trim();
                    if let Some(rest) = line.strip_prefix(TOKEN_PREFIX) {
                        token = Some(rest.trim().to_string());
                        *seen_token.lock().unwrap_or_else(|e| e.into_inner()) = token.clone();
                    } else {
                        if let Some(rest) = line.strip_prefix(LISTEN_PREFIX) {
                            url = Some(rest.trim().to_string());
                        }
                        // Non-token stdout is serve's own logging — keep it so
                        // a boot failure reports what the child said, not just
                        // "exit status N". The token line is never captured:
                        // secrets don't go into errors.
                        let mut buf = output.lock().unwrap_or_else(|e| e.into_inner());
                        push_output(&mut buf, format!("stdout: {line}"));
                    }
                }
                Ok(None) => {
                    let status = child
                        .wait()
                        .await
                        .map(|s| format!("exit status {s}"))
                        .unwrap_or_else(|e| format!("wait error {e}"));
                    // The dead child's stderr is at EOF, so the drain task
                    // finishes promptly — join it (bounded, in case a
                    // grandchild holds the fd) or last-moment diagnostics
                    // are lost to a read race.
                    let _ = tokio::time::timeout(Duration::from_secs(2), &mut stderr_drain).await;
                    let tail = output_tail(&output, token.as_deref()).await;
                    bail!("serve exited during boot ({status}) before announcing bind/token{tail}");
                }
                Err(e) => return Err(e).context("reading serve stdout"),
            }
        }
        Ok((token.unwrap(), url.unwrap()))
    };

    let (token, url) = match tokio::time::timeout(BOOT_BUDGET, markers).await {
        Ok(res) => res?,
        Err(_) => {
            let tail = output_tail(
                &output,
                seen_token
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .as_deref(),
            )
            .await;
            bail!("timed out waiting for serve to announce its token/bind{tail}");
        }
    };

    if let Err(e) = poll_health(&url, BOOT_BUDGET).await {
        let tail = output_tail(&output, Some(&token)).await;
        bail!("{e:#}{tail}");
    }

    // Keep draining stdout for the child's lifetime — like stderr. serve
    // logs to stdout; a full, unread pipe would EPIPE-block the child.
    {
        let output = output.clone();
        tokio::spawn(async move {
            while let Ok(Some(line)) = lines.next_line().await {
                let line = line.trim().to_string();
                if !line.is_empty() {
                    let mut buf = output.lock().unwrap_or_else(|e| e.into_inner());
                    push_output(&mut buf, format!("stdout: {line}"));
                }
            }
        });
    }

    Ok(ServeChild { child, url, token })
}

/// GET `{url}/api/health` until a 200 answer or `budget` runs out.
async fn poll_health(url: &str, budget: Duration) -> Result<()> {
    let deadline = tokio::time::Instant::now() + budget;
    loop {
        if health_ok(url).await {
            return Ok(());
        }
        if tokio::time::Instant::now() >= deadline {
            bail!(
                "{url}/api/health did not answer within {}s",
                budget.as_secs()
            );
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

/// Minimal loopback HTTP probe — no TLS, no client dep, just a status line.
async fn health_ok(url: &str) -> bool {
    let Some(addr) = url.strip_prefix("http://") else {
        return false;
    };
    let Ok(mut stream) = TcpStream::connect(addr).await else {
        return false;
    };
    let request = "GET /api/health HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n";
    if stream.write_all(request.as_bytes()).await.is_err() {
        return false;
    }
    let mut buf = [0u8; 512];
    match stream.read(&mut buf).await {
        Ok(0) | Err(_) => false,
        Ok(n) => {
            let head = String::from_utf8_lossy(&buf[..n]);
            head.starts_with("HTTP/")
                && head
                    .split_whitespace()
                    .nth(1)
                    .is_some_and(|code| code == "200")
        }
    }
}

/// Gracefully stop the `remotease serve` child and reap it. Used by tray
/// Quit and app exit — idempotent: calling it on an already-exited or
/// already-shut-down child is a no-op.
pub async fn shutdown(serve: &mut ServeChild) -> Result<()> {
    // A cached exit status means the child is already gone and reaped.
    if matches!(serve.child.try_wait(), Ok(Some(_))) {
        return Ok(());
    }
    // Ask `serve` to take its graceful shutdown path first. That drains
    // managed SSH forwards and lets the web server finish in-flight work.
    #[cfg(unix)]
    if let Some(pid) = serve.child.id() {
        // SAFETY: pid comes from this still-managed child process.
        unsafe { libc::kill(pid as libc::pid_t, libc::SIGINT) };
        if matches!(
            tokio::time::timeout(Duration::from_secs(5), serve.child.wait()).await,
            Ok(Ok(_))
        ) {
            return Ok(());
        }
    }
    match serve.child.kill().await {
        // kill() is SIGKILL + wait: the child is reaped on success.
        Ok(()) => Ok(()),
        Err(e) => {
            // The only expected failure is a race with the child's own
            // exit ("can't kill an exited process"). Reap whatever remains
            // so no zombie or lock-holding process lingers.
            serve
                .child
                .wait()
                .await
                .with_context(|| format!("reaping serve child after kill failed: {e}"))?;
            Ok(())
        }
    }
}

/// Locate the platform binary: bundled sidecar dir → `remotease`/`remotease.exe`
/// next to current_exe → PATH.
pub fn find_binary(bundled: Option<&Path>) -> Option<PathBuf> {
    bundled
        .and_then(binary_in)
        .or_else(|| {
            std::env::current_exe()
                .ok()
                .and_then(|p| p.parent().map(Path::to_path_buf))
                .and_then(|dir| binary_in(&dir))
        })
        .or_else(path_binary)
}

/// Candidate executable names, most likely first.
fn exe_names() -> [&'static str; 2] {
    if cfg!(windows) {
        ["remotease.exe", "remotease"]
    } else {
        ["remotease", "remotease.exe"]
    }
}

fn is_executable(path: &Path) -> bool {
    if !path.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        path.metadata()
            .map(|m| m.permissions().mode() & 0o111 != 0)
            .unwrap_or(false)
    }
    #[cfg(not(unix))]
    {
        true
    }
}

/// `remotease`/`remotease.exe` or a tauri sidecar `remotease-<triple>[.exe]`
/// in `dir`.
fn binary_in(dir: &Path) -> Option<PathBuf> {
    for name in exe_names() {
        let candidate = dir.join(name);
        if is_executable(&candidate) {
            return Some(candidate);
        }
    }
    // Bundled sidecars arrive target-triple-suffixed (`remotease-x86_64-…`).
    // Exclude the desktop app itself (`remotease-desktop`, or whatever the
    // current executable is called) — picking it would re-launch the GUI
    // recursively instead of spawning `serve`.
    let self_path = std::env::current_exe().ok();
    let mut prefixed: Vec<PathBuf> = std::fs::read_dir(dir)
        .ok()?
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("remotease-") && !n.starts_with("remotease-desktop"))
                && self_path.as_deref() != Some(p.as_path())
        })
        .collect();
    prefixed.sort();
    prefixed.into_iter().find(|p| is_executable(p))
}

fn path_binary() -> Option<PathBuf> {
    let paths = std::env::var_os("PATH")?;
    find_in_path(std::env::split_paths(&paths))
}

/// Hand-rolled PATH scan — checks both exec names per dir, exec bit on unix.
fn find_in_path(dirs: impl Iterator<Item = PathBuf>) -> Option<PathBuf> {
    for dir in dirs {
        for name in exe_names() {
            let candidate = dir.join(name);
            if is_executable(&candidate) {
                return Some(candidate);
            }
        }
    }
    None
}

/// Link on the error page that asks the shell to start again. The shell
/// intercepts the navigation; it never reaches the network.
pub const RETRY_URL: &str = "remotease-retry://now";
/// Link on the error page that quits the app.
pub const QUIT_URL: &str = "remotease-quit://now";

fn percent_encode(text: &str) -> String {
    text.bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() || b"-_.".contains(&b) {
                (b as char).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect()
}

fn html_escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// Plain-words headline and next step for a start-up failure, so the error
/// page does not open with a raw process dump.
pub fn describe_start_error(message: &str) -> (&'static str, &'static str) {
    let lower = message.to_lowercase();
    if lower.contains("already open") || lower.contains("address already in use") {
        (
            "Remotease is already running",
            "Another Remotease, or a background server left over from an earlier run, is \
             using your data folder. Quit it, then press Retry. If it keeps happening, \
             end the \u{201c}remotease\u{201d} process in your task manager.",
        )
    } else if lower.contains("binary not found") {
        (
            "Remotease could not find its server",
            "Reinstall the desktop app, or install the remotease command-line tool, \
             then press Retry.",
        )
    } else {
        (
            "Remotease could not start",
            "Press Retry. If it fails again, the details below say why.",
        )
    }
}

/// The start-up error page as a `data:` URL: a headline, what to do, Retry
/// and Quit buttons, and the raw error under a Details fold.
pub fn error_page_url(message: &str) -> String {
    let (title, hint) = describe_start_error(message);
    let html = format!(
        "<!doctype html><meta charset=\"utf-8\"><title>Remotease</title>\
         <style>body{{font:15px/1.5 system-ui,sans-serif;margin:0;padding:24px;color:#1f2937}}\
         h1{{font-size:20px;margin:0 0 8px}}p{{margin:0 0 16px}}\
         a.b{{display:inline-block;margin-right:8px;padding:8px 16px;border-radius:8px;\
         border:1px solid #6366f1;text-decoration:none;color:#6366f1}}\
         a.p{{background:#6366f1;color:#fff}}\
         pre{{white-space:pre-wrap;background:#f3f4f6;padding:8px;border-radius:6px;font-size:12px}}\
         </style><h1>{}</h1><p>{}</p>\
         <p><a class=\"b p\" href=\"{RETRY_URL}\">Retry</a><a class=\"b\" href=\"{QUIT_URL}\">Quit</a></p>\
         <details><summary>Details</summary><pre>{}</pre></details>",
        html_escape(title),
        html_escape(hint),
        html_escape(message),
    );
    format!("data:text/html;charset=utf-8,{}", percent_encode(&html))
}

/// Where a download should land: `dir/<file name>`, or `dir/<stem> (n).<ext>`
/// when that name is taken, so a second backup never overwrites the first.
/// Only the final path component of `requested` is used — a name the page
/// chose can never point outside `dir`.
pub fn unique_download_path(
    dir: &Path,
    requested: &Path,
    exists: impl Fn(&Path) -> bool,
) -> PathBuf {
    let name = requested
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|n| !n.is_empty() && *n != "." && *n != "..")
        .unwrap_or("download");
    let first = dir.join(name);
    if !exists(&first) {
        return first;
    }
    // `.tar.gz` stays together: split at the first dot (not a leading one).
    let split = name[1..].find('.').map_or(name.len(), |i| i + 1);
    let (stem, ext) = name.split_at(split);
    (1u32..)
        .map(|n| dir.join(format!("{stem} ({n}){ext}")))
        .find(|candidate| !exists(candidate))
        .expect("an unused name exists")
}

/// The notice for a finished download. macOS reports success without a path
/// (`path` is `None` there), so fall back to the destination chosen when the
/// download started; failure is decided by `success` alone.
pub fn download_notice(success: bool, path: Option<&Path>, chosen: Option<&Path>) -> String {
    match (success, path.or(chosen)) {
        (true, Some(path)) => format!("Saved to {}", path.display()),
        (true, None) => "Saved to your Downloads folder".to_string(),
        (false, _) => "The download did not finish.".to_string(),
    }
}

/// Script that shows a small self-dismissing notice in the page, since a
/// download in the desktop window gives no other sign it happened.
pub fn notice_script(message: &str) -> String {
    let text = serde_json::to_string(message).unwrap_or_else(|_| "\"\"".to_string());
    format!(
        "(()=>{{const d=document.createElement('div');d.setAttribute('role','status');\
         d.textContent={text};\
         d.style.cssText='position:fixed;right:16px;bottom:16px;max-width:60ch;z-index:2147483647;\
         padding:10px 14px;border-radius:8px;background:#1f2937;color:#fff;font:14px system-ui;\
         box-shadow:0 4px 16px rgba(0,0,0,.3);word-break:break-all';\
         document.body.appendChild(d);setTimeout(()=>d.remove(),8000);}})();"
    )
}

/// localStorage init script that seeds `remotease.session_token` — the key
/// `ui/src/api.ts` reads. The token goes into the page's localStorage via
/// this script, never into the URL and never into logs.
pub fn init_script(token: &str) -> String {
    // JSON-encode so any byte sequence is a safe single-quoted-free literal.
    let escaped = serde_json::to_string(token).unwrap_or_else(|_| "\"\"".to_string());
    format!("localStorage.setItem('remotease.session_token', {escaped});")
}

/// What the desktop window does with a link the page asked to follow.
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum LinkAction {
    /// Navigate inside the app window.
    Allow,
    /// Hand the URL to the system browser; the app window stays put.
    OpenExternal,
    /// Do nothing (unsupported scheme, unparsable URL).
    Block,
}

fn is_loopback_host(host: &str) -> bool {
    matches!(host, "localhost" | "127.0.0.1" | "[::1]" | "::1")
}

/// Decide a top-level navigation of the app window. The app's own origin
/// (same loopback port) and the in-memory pages the UI makes (`about:`,
/// `data:`, `blob:`) stay in the window; any other `http(s)` URL — a docs
/// link, the IDE tunnel on another port — goes to the system browser so
/// the app window never turns into a browser. Everything else (`file:`,
/// custom schemes) is blocked.
pub fn navigation_action(app_url: &str, target: &str) -> LinkAction {
    let Ok(target) = url::Url::parse(target) else {
        return LinkAction::Block;
    };
    match target.scheme() {
        "about" | "data" | "blob" => LinkAction::Allow,
        "http" | "https" => {
            let same_origin = url::Url::parse(app_url).is_ok_and(|app| {
                let same_port = target.scheme() == app.scheme()
                    && target.port_or_known_default() == app.port_or_known_default();
                // Exact host first: `serve` accepts any loopback bind (say
                // 127.0.0.2), and the app's own URL must always load. The
                // loopback aliases (127.0.0.1 -> localhost, see `page_url`)
                // count as one host.
                same_port
                    && (target.host_str() == app.host_str()
                        || (target.host_str().is_some_and(is_loopback_host)
                            && app.host_str().is_some_and(is_loopback_host)))
            });
            if same_origin {
                LinkAction::Allow
            } else {
                LinkAction::OpenExternal
            }
        }
        _ => LinkAction::Block,
    }
}

/// Decide a `window.open` / `target="_blank"` request. The webview cannot
/// host extra windows here, so `http(s)` URLs open in the system browser
/// (`Some(url)`); the blank `about:blank` the UI opens before an async URL
/// arrives, and anything else, is denied (`None`) — the UI then falls back
/// to a visible link, which lands here as a real URL.
pub fn new_window_target(target: &str) -> Option<String> {
    let url = url::Url::parse(target).ok()?;
    matches!(url.scheme(), "http" | "https").then(|| url.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[cfg(unix)]
    fn make_executable(path: &Path) {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = fs::metadata(path).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(path, perms).unwrap();
    }

    #[cfg(not(unix))]
    fn make_executable(_path: &Path) {}

    /// A fake `remotease` binary filename for this platform.
    fn exe_name() -> &'static str {
        exe_names()[0]
    }

    #[test]
    fn find_binary_prefers_bundled_dir() {
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join(exe_name());
        fs::write(&exe, b"fake").unwrap();
        make_executable(&exe);

        assert_eq!(find_binary(Some(dir.path())), Some(exe));
    }

    #[test]
    fn binary_in_accepts_triple_suffixed_sidecar() {
        // Tauri externalBin sidecars arrive as `remotease-<target-triple>[.exe]`.
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("remotease-x86_64-test-triple");
        fs::write(&exe, b"fake").unwrap();
        make_executable(&exe);

        assert_eq!(binary_in(dir.path()), Some(exe));
    }

    #[test]
    fn binary_in_prefers_plain_name_over_sidecar() {
        let dir = tempfile::tempdir().unwrap();
        let plain = dir.path().join(exe_name());
        let sidecar = dir.path().join("remotease-x86_64-test-triple");
        for p in [&plain, &sidecar] {
            fs::write(p, b"fake").unwrap();
            make_executable(p);
        }

        assert_eq!(binary_in(dir.path()), Some(plain));
    }

    #[test]
    fn binary_in_empty_dir_is_none() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(binary_in(dir.path()), None);
    }

    #[test]
    fn binary_in_never_picks_remotease_desktop() {
        // The desktop app's own binary (and its sidecar-suffixed form) must
        // never be returned — spawning it would re-launch the GUI
        // recursively instead of running `serve`.
        let dir = tempfile::tempdir().unwrap();
        for name in ["remotease-desktop", "remotease-desktop-x86_64-t"] {
            let p = dir.path().join(name);
            fs::write(&p, b"fake").unwrap();
            make_executable(&p);
        }
        assert_eq!(binary_in(dir.path()), None);

        // …but a real suffixed platform binary alongside them still wins.
        let exe = dir.path().join("remotease-x86_64-test-triple");
        fs::write(&exe, b"fake").unwrap();
        make_executable(&exe);
        assert_eq!(binary_in(dir.path()), Some(exe));
    }

    #[cfg(unix)]
    #[test]
    fn binary_in_rejects_non_executable_file() {
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join(exe_name());
        fs::write(&exe, b"fake").unwrap(); // 0644 — no exec bit
        assert_eq!(binary_in(dir.path()), None);
    }

    #[test]
    fn find_in_path_scans_each_dir() {
        let empty = tempfile::tempdir().unwrap();
        let bin_dir = tempfile::tempdir().unwrap();
        let exe = bin_dir.path().join(exe_name());
        fs::write(&exe, b"fake").unwrap();
        make_executable(&exe);

        let dirs = vec![empty.path().to_path_buf(), bin_dir.path().to_path_buf()];
        assert_eq!(find_in_path(dirs.into_iter()), Some(exe));
        assert_eq!(find_in_path(std::iter::empty()), None);
    }

    fn decode_data_url(url: &str) -> String {
        let body = url
            .strip_prefix("data:text/html;charset=utf-8,")
            .expect("html data url");
        let bytes = body.as_bytes();
        let mut out = Vec::new();
        let mut i = 0;
        while i < bytes.len() {
            if bytes[i] == b'%' {
                out.push(u8::from_str_radix(&body[i + 1..i + 3], 16).unwrap());
                i += 3;
            } else {
                out.push(bytes[i]);
                i += 1;
            }
        }
        String::from_utf8(out).unwrap()
    }

    #[test]
    fn error_page_has_retry_quit_and_escaped_details() {
        let url = error_page_url("remotease binary not found — <b>x</b> & more");
        let html = decode_data_url(&url);
        assert!(html.contains(RETRY_URL), "{html}");
        assert!(html.contains(QUIT_URL), "{html}");
        // UTF-8 survives the round trip (the em-dash used to corrupt).
        assert!(html.contains("not found — "), "{html}");
        // The raw message is escaped, never interpreted as markup.
        assert!(html.contains("&lt;b&gt;x&lt;/b&gt; &amp; more"), "{html}");
        assert!(!html.contains("<b>x</b>"), "{html}");
    }

    #[test]
    fn start_error_descriptions_are_plain_words() {
        let (t, h) = describe_start_error(
            "serve exited during boot: secrets store is already open in another SecretStore instance or process",
        );
        assert_eq!(t, "Remotease is already running");
        assert!(h.contains("Retry"));
        let (t, _) = describe_start_error("listen: Address already in use (os error 98)");
        assert_eq!(t, "Remotease is already running");
        let (t, _) = describe_start_error("remotease binary not found — reinstall");
        assert_eq!(t, "Remotease could not find its server");
        let (t, _) = describe_start_error("boom");
        assert_eq!(t, "Remotease could not start");
    }

    #[test]
    fn init_script_sets_session_token_key() {
        let script = init_script("token-123");
        assert!(
            script.contains("localStorage.setItem('remotease.session_token'"),
            "unexpected init script: {script}"
        );
        assert!(script.contains("\"token-123\""), "missing token: {script}");
        assert!(!script.contains('\n'), "init script must be one line");
    }

    #[test]
    fn init_script_escapes_token() {
        // A quote in the token must not break out of the JS string literal.
        let script = init_script("a\"b\\c");
        assert!(script.contains(r#"a\"b\\c"#), "unescaped token: {script}");
    }

    /// Write an executable fixture script (unix) that emulates
    /// `remotease --print-token serve`: prints the token + bind markers on
    /// stdout like `main.rs` does, then serves a stub `/api/health`.
    #[cfg(unix)]
    fn fake_serve(dir: &Path, port: u16, token: &str) -> PathBuf {
        let www = dir.join("www");
        fs::create_dir_all(www.join("api")).unwrap();
        fs::write(www.join("api").join("health"), "{\"ok\":true}").unwrap();

        let script = dir.join("remotease");
        fs::write(
            &script,
            format!(
                "#!/bin/sh\n\
                 echo \"session token: {token}\"\n\
                 echo \"listening on http://127.0.0.1:{port}\"\n\
                 exec python3 -m http.server {port} --bind 127.0.0.1 --directory \"{}\"\n",
                www.display()
            ),
        )
        .unwrap();
        make_executable(&script);
        script
    }

    #[cfg(unix)]
    fn free_port() -> u16 {
        std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port()
    }

    #[cfg(unix)]
    fn have_python3() -> bool {
        std::process::Command::new("python3")
            .arg("--version")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn spawn_serve_returns_token_and_ready_url() {
        if !have_python3() {
            eprintln!("python3 missing — skipping spawn fixture test");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let port = free_port();
        let exe = fake_serve(dir.path(), port, "cafef00d123");
        let data_dir = tempfile::tempdir().unwrap();

        let mut serve = spawn_serve(&exe, data_dir.path()).await.unwrap();
        assert_eq!(serve.token, "cafef00d123");
        assert_eq!(serve.url, format!("http://127.0.0.1:{port}"));

        serve.child.kill().await.unwrap();
        serve.child.wait().await.unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn spawn_serve_eof_during_boot_is_error() {
        // A binary that exits before printing markers must error, not hang.
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("remotease");
        fs::write(&exe, "#!/bin/sh\nexit 1\n").unwrap();
        make_executable(&exe);
        let data_dir = tempfile::tempdir().unwrap();

        let result = spawn_serve(&exe, data_dir.path()).await;
        let err = result.err().expect("exiting binary must not spawn_serve");
        assert!(
            format!("{err:#}").contains("exit"),
            "error should mention the exit: {err:#}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn spawn_serve_error_includes_child_output() {
        // A failed serve must surface what the child said, not just
        // "exit status N" — stdout AND stderr both carry diagnostics.
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("remotease");
        fs::write(
            &exe,
            "#!/bin/sh\n\
             echo \"could not bind port\"\n\
             echo \"secrets store locked\" >&2\n\
             exit 1\n",
        )
        .unwrap();
        make_executable(&exe);
        let data_dir = tempfile::tempdir().unwrap();

        let err = spawn_serve(&exe, data_dir.path())
            .await
            .err()
            .expect("exiting binary must not spawn_serve");
        let msg = format!("{err:#}");
        assert!(
            msg.contains("could not bind port"),
            "missing stdout diagnostics: {msg}"
        );
        assert!(
            msg.contains("secrets store locked"),
            "missing stderr diagnostics: {msg}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn spawn_serve_error_never_contains_token() {
        // Diagnostics must not leak the session token into an error string
        // that main.rs renders into a webview error page.
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("remotease");
        fs::write(
            &exe,
            "#!/bin/sh\n\
             echo \"session token: supersecret123\"\n\
             echo \"disk full\" >&2\n\
             exit 1\n",
        )
        .unwrap();
        make_executable(&exe);
        let data_dir = tempfile::tempdir().unwrap();

        let err = spawn_serve(&exe, data_dir.path())
            .await
            .err()
            .expect("exiting binary must not spawn_serve");
        let msg = format!("{err:#}");
        assert!(msg.contains("disk full"), "missing diagnostics: {msg}");
        assert!(
            !msg.contains("supersecret123"),
            "token must not leak into the error: {msg}"
        );
    }

    /// A `ServeChild` wrapping a long-lived dummy process — the shape
    /// `spawn_serve` returns, without needing a health endpoint.
    #[cfg(unix)]
    fn sleeping_serve() -> ServeChild {
        let child = Command::new("sleep")
            .arg("60")
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        ServeChild {
            child,
            url: String::new(),
            token: String::new(),
        }
    }

    /// Whether the OS pid is gone or a zombie (killed, awaiting reap) —
    /// `kill -0` alone cannot tell a zombie from a live process.
    #[cfg(unix)]
    fn pid_is_dead(pid: u32) -> bool {
        match fs::read_to_string(format!("/proc/{pid}/stat")) {
            Err(_) => true,
            Ok(stat) => {
                // Fields after the last ')': `state ppid …` — comm may hold
                // spaces/parens, so the state is the first token after it.
                stat.rsplit(')')
                    .next()
                    .map(|rest| rest.trim_start())
                    .is_some_and(|rest| rest.starts_with('Z') || rest.starts_with('X'))
            }
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn shutdown_kills_child() {
        let mut serve = sleeping_serve();
        shutdown(&mut serve).await.unwrap();
        assert!(
            serve.child.try_wait().unwrap().is_some(),
            "shutdown must leave the child reaped"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn shutdown_idempotent() {
        // Every quit path (window destroy, tray Quit, ExitRequested) calls
        // shutdown — calling it twice must be harmless.
        let mut serve = sleeping_serve();
        shutdown(&mut serve).await.unwrap();
        shutdown(&mut serve).await.unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn dropped_serve_child_kills_process() {
        // kill_on_drop proof: a ServeChild dropped without shutdown (panic
        // path, early return) must not leave an orphan `remotease serve`
        // holding the data-dir lock.
        let serve = sleeping_serve();
        let pid = serve.child.id().unwrap();
        drop(serve);

        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while std::time::Instant::now() < deadline {
            if pid_is_dead(pid) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("pid {pid} still running after ServeChild was dropped");
    }

    /// Updater scaffolding must stay inert until real signing keys are
    /// wired into release CI — this pins the `plugins.updater` stub in
    /// `tauri.conf.json` so it can't silently go active, lose its
    /// release-asset endpoints, or lose the pubkey placeholder. Parsed
    /// with json5 because the file carries `//` comments (the app builds
    /// with tauri's `config-json5` feature).
    #[test]
    fn updater_stub_is_inactive_and_points_at_release_assets() {
        let conf: serde_json::Value = json5::from_str(include_str!("../tauri.conf.json")).unwrap();
        let updater = &conf["plugins"]["updater"];
        assert!(
            updater.is_object(),
            "tauri.conf.json must carry a plugins.updater stub"
        );
        assert_eq!(
            updater["active"],
            serde_json::json!(false),
            "updater must stay disabled until signing keys exist"
        );
        let endpoints = updater["endpoints"]
            .as_array()
            .expect("plugins.updater.endpoints must be an array");
        assert!(
            endpoints.iter().any(|e| e.as_str().is_some_and(
                |u| u.starts_with("https://github.com/ShubhanshuGautamSG/RemotEase-oss/releases/")
            )),
            "endpoints must point at GitHub release assets: {endpoints:?}"
        );
        assert!(
            updater["pubkey"].as_str().is_some_and(|k| !k.is_empty()),
            "pubkey placeholder must be present (real key set at signing time)"
        );
    }

    #[test]
    fn page_url_moves_loopback_ip_to_localhost() {
        assert_eq!(page_url("http://127.0.0.1:7480"), "http://localhost:7480");
        assert_eq!(page_url("http://localhost:7480"), "http://localhost:7480");
    }

    #[test]
    fn navigation_keeps_app_origin_in_window() {
        let app = "http://localhost:7480";
        for ok in [
            "http://localhost:7480/#/jobs",
            "http://127.0.0.1:7480/api/x",
            "about:blank",
            "data:text/html,hi",
            "blob:http://localhost:7480/abc",
        ] {
            assert_eq!(navigation_action(app, ok), LinkAction::Allow, "{ok}");
        }
    }

    #[test]
    fn navigation_allows_the_app_url_on_any_loopback_bind() {
        // `serve` accepts a configured bind like 127.0.0.2; the window must
        // still load its own start URL instead of bouncing it to a browser.
        assert_eq!(
            navigation_action("http://127.0.0.2:7480", "http://127.0.0.2:7480/"),
            LinkAction::Allow
        );
        assert_eq!(
            navigation_action("http://[::1]:7480", "http://[::1]:7480/#/jobs"),
            LinkAction::Allow
        );
        // ...but another port on that host is still "another app".
        assert_eq!(
            navigation_action("http://127.0.0.2:7480", "http://127.0.0.2:8443/"),
            LinkAction::OpenExternal
        );
    }

    #[test]
    fn navigation_sends_other_http_to_browser() {
        let app = "http://localhost:7480";
        for ext in [
            "https://signup.cloud.oracle.com/",
            "http://localhost:8443/?folder=/home",
            "http://127.0.0.1:7481/",
            "http://evil.localhost.example.com:7480/",
        ] {
            assert_eq!(
                navigation_action(app, ext),
                LinkAction::OpenExternal,
                "{ext}"
            );
        }
    }

    #[test]
    fn navigation_blocks_other_schemes() {
        let app = "http://localhost:7480";
        for bad in [
            "file:///etc/passwd",
            "javascript:alert(1)",
            "tauri://x",
            "not a url",
        ] {
            assert_eq!(navigation_action(app, bad), LinkAction::Block, "{bad}");
        }
    }

    #[test]
    fn new_window_opens_only_http_urls_externally() {
        assert_eq!(
            new_window_target("https://example.com/a?b=1").as_deref(),
            Some("https://example.com/a?b=1")
        );
        assert_eq!(
            new_window_target("http://localhost:8443/").as_deref(),
            Some("http://localhost:8443/")
        );
        assert_eq!(new_window_target("about:blank"), None);
        assert_eq!(new_window_target("file:///etc/passwd"), None);
        assert_eq!(new_window_target("nonsense"), None);
    }

    /// Helper half of `serve_child_exits_when_parent_dies`: spawn a serve
    /// child, print its pid, then die abruptly (no drop, no shutdown) — the
    /// crash case. Does nothing unless the parent test sets the env var.
    #[cfg(target_os = "linux")]
    #[test]
    fn helper_spawn_then_die() {
        let Ok(dir) = std::env::var("REMOTEASE_TEST_SPAWN_DIR") else {
            return;
        };
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let dir = PathBuf::from(dir);
        let port: u16 = std::env::var("REMOTEASE_TEST_PORT")
            .unwrap()
            .parse()
            .unwrap();
        let exe = fake_serve(&dir, port, "tok");
        let data = dir.join("data");
        fs::create_dir_all(&data).unwrap();
        let serve = rt.block_on(spawn_serve(&exe, &data)).unwrap();
        println!("CHILD_PID={}", serve.child.id().unwrap());
        std::process::exit(0); // no destructors: kill_on_drop never runs
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn serve_child_exits_when_parent_dies() {
        if !have_python3() {
            eprintln!("python3 missing — skipping");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "tests::helper_spawn_then_die", "--nocapture"])
            .env("REMOTEASE_TEST_SPAWN_DIR", dir.path())
            .env("REMOTEASE_TEST_PORT", free_port().to_string())
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout);
        let pid: u32 = stdout
            .lines()
            .find_map(|l| l.strip_prefix("CHILD_PID="))
            .unwrap_or_else(|| panic!("no pid in helper output: {stdout}"))
            .trim()
            .parse()
            .unwrap();

        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while std::time::Instant::now() < deadline {
            if pid_is_dead(pid) {
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        // Clean up before failing so the test never leaks the server.
        unsafe { libc::kill(pid as libc::pid_t, libc::SIGKILL) };
        panic!("serve child {pid} survived its parent");
    }

    #[test]
    fn download_path_uses_dir_and_name() {
        let p = unique_download_path(Path::new("/dl"), Path::new("/cwd/backup.tar.gz"), |_| false);
        assert_eq!(p, Path::new("/dl/backup.tar.gz"));
    }

    #[test]
    fn download_path_never_overwrites() {
        let taken = [
            PathBuf::from("/dl/backup.tar.gz"),
            PathBuf::from("/dl/backup (1).tar.gz"),
        ];
        let p = unique_download_path(Path::new("/dl"), Path::new("backup.tar.gz"), |c| {
            taken.iter().any(|t| t == c)
        });
        assert_eq!(p, Path::new("/dl/backup (2).tar.gz"));
        let q = unique_download_path(Path::new("/dl"), Path::new("notes"), |c| {
            c == Path::new("/dl/notes")
        });
        assert_eq!(q, Path::new("/dl/notes (1)"));
    }

    #[test]
    fn download_path_cannot_escape_dir() {
        for hostile in ["../../etc/passwd", "/etc/cron.d/x", "..", ""] {
            let p = unique_download_path(Path::new("/dl"), Path::new(hostile), |_| false);
            assert_eq!(p.parent(), Some(Path::new("/dl")), "{hostile}");
        }
        assert_eq!(
            unique_download_path(Path::new("/dl"), Path::new("../../x"), |_| false),
            Path::new("/dl/x")
        );
    }

    #[test]
    fn notice_script_escapes_message() {
        let script = notice_script("Saved to /home/a\"b</script>\n");
        assert!(
            script.contains("\\\"b<\\/script>") || script.contains("\\\"b</script>"),
            "{script}"
        );
        assert!(!script.contains("\n\")"), "raw newline in script: {script}");
        assert!(script.contains("textContent="));
    }

    #[test]
    fn download_notice_trusts_success_not_the_path() {
        let chosen = Path::new("/dl/a.md");
        assert_eq!(
            download_notice(true, Some(Path::new("/dl/b.md")), Some(chosen)),
            "Saved to /dl/b.md"
        );
        // macOS: success with no path reported.
        assert_eq!(
            download_notice(true, None, Some(chosen)),
            "Saved to /dl/a.md"
        );
        assert_eq!(
            download_notice(true, None, None),
            "Saved to your Downloads folder"
        );
        assert_eq!(
            download_notice(false, Some(chosen), Some(chosen)),
            "The download did not finish."
        );
    }
}
