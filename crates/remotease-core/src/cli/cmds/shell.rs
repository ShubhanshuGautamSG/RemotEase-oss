//! `remotease shell` — open an agent shell (local or on a managed host)
//! and bridge the terminal to its PTY over `/ws/shells/{id}`. Bridged
//! only: the PTY machinery lives in `remotease serve`.

use std::io::Write;
use std::path::PathBuf;

use anyhow::Result;
use crossterm::terminal::{disable_raw_mode, enable_raw_mode};
use futures_util::{SinkExt, StreamExt};
use remotease_core::config::Config;
use serde_json::json;
use tokio_tungstenite::tungstenite::Message;

use crate::cli::args::ShellCommands;
use crate::cli::out::Out;
use crate::cli::table;
use crate::cli::transport::Transport;

pub async fn shell(
    config: &Config,
    out: &Out,
    command: Option<ShellCommands>,
    vps: Option<String>,
    cli_kind: String,
    cwd: Option<PathBuf>,
) -> Result<()> {
    match command {
        Some(ShellCommands::List) => return shell_list(config, out).await,
        Some(ShellCommands::Close { id }) => return shell_close(config, out, &id).await,
        None => {}
    }

    // Attach — raw terminal required; anything else is a script bug.
    if !out.tty_in || !out.tty_out {
        anyhow::bail!(
            "`remotease shell` needs an interactive terminal — use `remotease exec <host> <cmd>` for scripts"
        )
    }
    let client = Transport::bridged_only(config, "remotease shell").await?;

    // `vps` names resolve through inventory on the bridged serve.
    let vps_id = match &vps {
        Some(v) => {
            let t = Transport::resolve(config, out, false).await?;
            Some(crate::cli::resolve_vps(&t, v).await?)
        }
        None => None,
    };

    let mut body = json!({ "cli": cli_kind });
    if let Some(c) = &cwd {
        body["cwd"] = json!(c.display().to_string());
    }
    if let Some(id) = vps_id {
        body["vps_id"] = json!(id);
    }
    let out_open = client.post("/api/shells", body).await?;
    let shell_id = out_open["id"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("open-shell returned no id"))?
        .to_string();

    let ws = match client.ws_connect(&format!("/ws/shells/{shell_id}")).await {
        Ok(ws) => ws,
        Err(e) => {
            // The shell we just opened would orphan — kill it before
            // reporting the attach failure.
            let _ = client.delete(&format!("/api/shells/{shell_id}")).await;
            return Err(e);
        }
    };
    out.note(format!(
        "attached to {cli_kind}{} — Ctrl-] detaches, the shell keeps running",
        vps.as_ref().map(|v| format!(" on {v}")).unwrap_or_default()
    ));

    let res = bridge(ws).await;

    // The shell may outlive the detach — tell the user how to get back
    // or kill it.
    out.note(format!(
        "shell {shell_id} — reattach via the UI, or close with `remotease shell close {shell_id}`"
    ));
    res
}

/// stdin → ws (typed input), ws binary frames → stdout (PTY output).
/// Ctrl-] (GS, 0x1d) detaches without killing the remote process.
async fn bridge(
    ws: tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >,
) -> Result<()> {
    use crossterm::event::{Event, EventStream, KeyCode, KeyEventKind, KeyModifiers};
    enable_raw_mode()?;
    // Whatever happens below, the caller's terminal must come back —
    // the guard disarms only on clean exit.
    struct RawGuard;
    impl Drop for RawGuard {
        fn drop(&mut self) {
            let _ = disable_raw_mode();
        }
    }
    let _guard = RawGuard;

    let (mut sink, mut stream) = ws.split();
    let mut events = EventStream::new();
    let mut stdout = std::io::stdout();

    loop {
        tokio::select! {
            ev = events.next() => {
                if let Some(Ok(Event::Key(k))) = ev {
                    if k.kind != KeyEventKind::Press && k.kind != KeyEventKind::Repeat {
                        continue;
                    }
                    // Ctrl-] — the detach chord.
                    if k.modifiers.contains(KeyModifiers::CONTROL)
                        && k.code == KeyCode::Char(']')
                    {
                        let _ = sink.send(Message::Close(None)).await;
                        return Ok(());
                    }
                    if let Some(bytes) = key_bytes(&k) {
                        sink.send(Message::Binary(bytes.into())).await?;
                    }
                }
            }
            msg = stream.next() => {
                match msg {
                    Some(Ok(Message::Binary(b))) => {
                        stdout.write_all(&b)?;
                        stdout.flush()?;
                    }
                    Some(Ok(Message::Text(t))) => {
                        stdout.write_all(t.as_bytes())?;
                        stdout.flush()?;
                    }
                    Some(Ok(Message::Close(_))) | None | Some(Err(_)) => return Ok(()),
                    Some(Ok(_)) => {}
                }
            }
        }
    }
}

/// Map a crossterm key event to the bytes the PTY expects. Special
/// keys send their escape sequences; control chars map to C0 codes.
fn key_bytes(k: &crossterm::event::KeyEvent) -> Option<Vec<u8>> {
    use crossterm::event::{KeyCode, KeyModifiers};
    let mods = k.modifiers;
    match k.code {
        KeyCode::Char(c) => {
            if mods.contains(KeyModifiers::CONTROL) {
                // Ctrl-A..Z → 0x01..0x1a; Ctrl-@ → 0.
                match c {
                    'a'..='z' => Some(vec![c as u8 - b'a' + 1]),
                    '@' => Some(vec![0]),
                    '[' => Some(vec![0x1b]),
                    '\\' => Some(vec![0x1c]),
                    ']' => Some(vec![0x1d]),
                    _ => None,
                }
            } else if mods.contains(KeyModifiers::ALT) {
                let mut v = vec![0x1b];
                v.extend(c.to_string().as_bytes());
                Some(v)
            } else {
                Some(c.to_string().into_bytes())
            }
        }
        KeyCode::Enter => Some(vec![b'\r']),
        KeyCode::Backspace => Some(vec![0x7f]),
        KeyCode::Tab => Some(vec![b'\t']),
        KeyCode::BackTab => Some(b"\x1b[Z".to_vec()),
        KeyCode::Esc => Some(vec![0x1b]),
        KeyCode::Up => Some(b"\x1b[A".to_vec()),
        KeyCode::Down => Some(b"\x1b[B".to_vec()),
        KeyCode::Right => Some(b"\x1b[C".to_vec()),
        KeyCode::Left => Some(b"\x1b[D".to_vec()),
        KeyCode::Home => Some(b"\x1b[H".to_vec()),
        KeyCode::End => Some(b"\x1b[F".to_vec()),
        KeyCode::PageUp => Some(b"\x1b[5~".to_vec()),
        KeyCode::PageDown => Some(b"\x1b[6~".to_vec()),
        KeyCode::Delete => Some(b"\x1b[3~".to_vec()),
        KeyCode::Insert => Some(b"\x1b[2~".to_vec()),
        KeyCode::F(n) => Some(match n {
            1 => b"\x1bOP".to_vec(),
            2 => b"\x1bOQ".to_vec(),
            3 => b"\x1bOR".to_vec(),
            4 => b"\x1bOS".to_vec(),
            // xterm skips 16 and 22, so F5..F12 aren't `n + 10`.
            5 => b"\x1b[15~".to_vec(),
            6 => b"\x1b[17~".to_vec(),
            7 => b"\x1b[18~".to_vec(),
            8 => b"\x1b[19~".to_vec(),
            9 => b"\x1b[20~".to_vec(),
            10 => b"\x1b[21~".to_vec(),
            11 => b"\x1b[23~".to_vec(),
            12 => b"\x1b[24~".to_vec(),
            _ => return None,
        }),
        _ => None,
    }
}

async fn shell_list(config: &Config, out: &Out) -> Result<()> {
    let client = Transport::bridged_only(config, "shell list").await?;
    let v = client.get("/api/shells").await?;
    out.emit(&v, |o, v| {
        let rows: Vec<Vec<String>> = v["shells"]
            .as_array()
            .map(|ss| {
                ss.iter()
                    .map(|s| {
                        vec![
                            s["id"].as_str().unwrap_or("").to_string(),
                            s["cli"].as_str().unwrap_or("").to_string(),
                            s["vps_id"]
                                .as_i64()
                                .map(|i| i.to_string())
                                .unwrap_or_else(|| "local".into()),
                            if s["exited"].as_bool().unwrap_or(false) {
                                "exited".into()
                            } else {
                                o.state_text("live")
                            },
                        ]
                    })
                    .collect()
            })
            .unwrap_or_default();
        table::render_or_empty(
            o,
            &["ID", "CLI", "HOST", "STATE"],
            rows,
            "no live shells — `remotease shell` opens one",
        );
    });
    Ok(())
}

async fn shell_close(config: &Config, out: &Out, id: &str) -> Result<()> {
    let client = Transport::bridged_only(config, "shell close").await?;
    // Resolve the id — a full ULID or a unique prefix (k9s-style short
    // ids); anything else fails with a list of what actually exists.
    let v = client.get("/api/shells").await?;
    let live: Vec<String> = v["shells"]
        .as_array()
        .map(|ss| {
            ss.iter()
                .filter_map(|s| s["id"].as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    let full = if live.iter().any(|s| s == id) {
        id.to_string()
    } else {
        let matches: Vec<&String> = live.iter().filter(|s| s.starts_with(id)).collect();
        match matches.as_slice() {
            [one] => (*one).clone(),
            [] => {
                anyhow::bail!(
                    "no shell {id:?} — `remotease shell list` shows live ids{}",
                    if live.is_empty() {
                        " (none right now)".to_string()
                    } else {
                        format!(": {}", live.join(", "))
                    }
                )
            }
            many => anyhow::bail!(
                "{id:?} is ambiguous — matches {}: {}",
                many.len(),
                many.iter()
                    .map(|s| s.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        }
    };
    client.delete(&format!("/api/shells/{full}")).await?;
    out.success(format!("shell {full} closed"));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::key_bytes;
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

    fn f(n: u8) -> Option<Vec<u8>> {
        key_bytes(&KeyEvent::new(KeyCode::F(n), KeyModifiers::NONE))
    }

    #[test]
    fn function_keys_use_xterm_codes() {
        assert_eq!(f(1).unwrap(), b"\x1bOP");
        assert_eq!(f(4).unwrap(), b"\x1bOS");
        let tilde = [
            (5, 15),
            (6, 17),
            (7, 18),
            (8, 19),
            (9, 20),
            (10, 21),
            (11, 23),
            (12, 24),
        ];
        for (n, code) in tilde {
            assert_eq!(f(n).unwrap(), format!("\x1b[{code}~").into_bytes(), "F{n}");
        }
        // Keys xterm has no sequence for send nothing rather than a wrong code.
        assert_eq!(f(13), None);
    }
}
