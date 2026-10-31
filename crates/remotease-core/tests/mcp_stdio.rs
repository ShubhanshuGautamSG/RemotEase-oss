//! `remotease mcp` must serve the capability spine over stdio — the
//! `remotease.mcp.json` fragment written for spawned agent CLIs points at
//! exactly this invocation.

use std::io::{BufRead, BufReader, Write};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::Duration;

#[test]
fn mcp_subcommand_answers_initialize_over_stdio() {
    let tmp = tempfile::tempdir().unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_remotease"))
        .arg("--data-dir")
        .arg(tmp.path())
        .arg("mcp")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        // Avoid an interactive macOS Keychain prompt in this headless child.
        .env("REMOTEASE_SECRETS_BACKEND", "file")
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn remotease mcp");

    let mut stdin = child.stdin.take().unwrap();
    let stdout = child.stdout.take().unwrap();
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines() {
            match line {
                Ok(line) => {
                    if tx.send(line).is_err() {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
    });

    let initialize = serde_json::json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": "2024-11-05",
            "capabilities": {},
            "clientInfo": {"name": "test", "version": "0"},
        }
    });
    writeln!(stdin, "{initialize}").unwrap();
    stdin.flush().unwrap();

    let line = rx
        .recv_timeout(Duration::from_secs(30))
        .expect("remotease mcp never answered initialize");
    let response: serde_json::Value = serde_json::from_str(&line).unwrap();
    assert_eq!(response["id"], 1, "unexpected response: {line}");
    assert!(
        response["result"]["capabilities"]["tools"].is_object(),
        "mcp server did not advertise tools: {line}"
    );

    let _ = child.kill();
    let _ = child.wait();
}
