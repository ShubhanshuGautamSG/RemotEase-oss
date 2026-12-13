# Herdr plugin: persistent multi-agent sessions on any box

[herdr](https://herdr.dev) runs terminal coding agents (Claude Code, Codex,
anything with a TTY) under `herdr-core`, a small server that keeps them
running when your window closes, tracks whether each is working / blocked /
done, and lets agents start and steer helper agents. Remotease doesn't
reimplement that: the `herdr` **plugin** installs and manages `herdr-core`
(and its `hc` CLI) on inventory boxes.

It is a plugin-only app (`crates/apps/remotease-app-herdr`, a
`wasm32-wasip1` guest) — it has no in-tree registration, so it doubles as an
end-to-end check of the [plugin architecture](plugins.md).

## Install

```bash
cargo build --release --target wasm32-wasip1 -p remotease-app-herdr --bin herdr_plugin
remotease plugins install target/wasm32-wasip1/release/herdr_plugin.wasm
```

Release bundles ship it under `plugins/herdr_plugin.wasm`. It declares
`required_caps` (`ssh.exec`, `ssh.probe`, `inventory.vps.get`,
`inventory.vps.list`), so it appears on the **Plugins** page as *awaiting
consent* until a human clicks Approve (agents cannot grant it).

## Capabilities

| Capability | What it does | Gated |
|---|---|---|
| `herdr.status {vps_id, user?}` | Probes the box (`herdr-core --version`, `hc` on PATH); remembers the result | no |
| `herdr.recorded {vps_id?}` | Last observed state per box from the plugin's own kv — no SSH | no |
| `herdr.install {vps_id, user?, version?}` | Durable job: downloads herdr's core installer **on the box**, runs it with `HC_INSTALL_DIR=~/.local/bin` (it SHA256-checks the release itself), re-probes, persists `~/.local/bin` on PATH | no |
| `herdr.upgrade {vps_id, user?, version?}` | Same job; herdr swaps the binary in place so running terminals keep running | no |
| `herdr.remove {vps_id, user?}` | Destructive job parked at the `remove` approval step; removes `herdr-core` and the `hc` link only if it is herdr's | **yes** |

"Any inventory item" means anything with a `vps_id` and working SSH — VPSes,
imported boxes, and local VMs once they are in inventory.

```bash
curl -s http://127.0.0.1:7480/api/cap/herdr.install \
  -H "Authorization: Bearer $TOKEN" -H 'Content-Type: application/json' \
  -d '{"input": {"vps_id": 1}}'      # => {"job_id": 42}
```

## Trust notes

- The installer is fetched from `releases.herdr.dev` on the box, saved to a
  temp file, then run — never piped into `sh`. Its integrity check comes from
  the same server's manifest, so it is transport integrity, not an
  independent publisher signature. Pin `version` for reproducible rollouts.
- The guest never sees credentials; it has no network or filesystem.
- Install is user-space only (`~/.local/bin`), no root needed.
- herdr agents can drive herdr itself (`hc run --bg`). Anything started that
  way is outside Remotease's approval/audit spine — keep untrusted agents
  away from the box's herdr socket.
