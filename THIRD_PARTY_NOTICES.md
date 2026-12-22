# Third-party notices

Remotease is MIT-licensed (see [LICENSE](LICENSE)). It builds on open-source
components under their own licences.

- **Rust dependencies** — every crate in `Cargo.lock` is checked against the
  allow-list in [`deny.toml`](deny.toml) (MIT, Apache-2.0, BSD, ISC, MPL-2.0,
  Zlib, Unicode-3.0 and similar permissive licences) by `cargo deny check` in
  CI. Run `cargo deny list` for the full inventory.
- **Web UI** (bundled into the binary) — React (MIT), xterm.js and its addons
  (MIT), noVNC (MPL-2.0, source at <https://github.com/novnc/noVNC>), and the
  Fontsource variable fonts Bricolage Grotesque, Figtree and JetBrains Mono
  (SIL Open Font License 1.1). Run `npm ls --prod` in `ui/` for the full tree.
- **Local-VM guest image** — the optional TinyCore live ISO downloaded on
  demand (not redistributed here) is under its own licences; see
  <http://tinycorelinux.net>.
- **Linux desktop shell** — Tauri (MIT / Apache-2.0).

If you redistribute a build, keep this file and the LICENSE alongside it.
