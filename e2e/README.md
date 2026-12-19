# Browser E2E

Drives the **real `remotease` binary** and the **real built UI** in headless
Chrome over the DevTools protocol. No npm dependencies: Node 22 provides
`fetch` and `WebSocket`.

```sh
(cd ui && npm ci && npm run build)        # the UI the binary serves
cargo build -p remotease-core --bin remotease
node e2e/run.mjs                          # all scenarios
node e2e/run.mjs passkey                  # scenarios whose name contains "passkey"
```

Environment:

| Variable | Meaning |
| --- | --- |
| `REMOTEASE_BIN` | binary to test (default `target/debug/remotease`) |
| `CHROME_BIN` | Chrome/Chromium/chrome-headless-shell (default: `PATH`, then Playwright's cache) |
| `E2E_OUT` | where screenshots go (default `e2e/out`, git-ignored) |

Each scenario starts its own server on a free port with a throwaway data dir
and `HOME`, so nothing touches your keychain, `~/.ssh` or `~/.remotease`.

| Scenario | What it proves |
| --- | --- |
| `01-signin` | sign-in card, wrong token refused, first visit doesn't reload under the visitor, onboarding, sign-out |
| `02-views` | all 11 views, desktop and phone: renders, no console errors, no horizontal scroll, every control named |
| `03-passkey-approval` | enrolling a passkey (virtual authenticator) makes token-only approval a 403; the human path verifies |
| `04-token-rotation-backup` | rotation follows the new token, old one dies; passkey required once enrolled; the downloaded backup has no master key or token |
| `05-pwa` | manifest/installability, active worker, cached shell, no cached API, honest offline state |
| `06-import-ssh-key` | import against a private unprivileged `sshd`: rejected key keeps the form and explains; accepted key probes, pins the host key, runs a command |
| `20-long-names-layout` | a 78-character box name keeps every row action inside its card on Inventory and Dev (desktop, laptop, phone); every collapsible card carries a title next to its toggle |

A scenario that finds a bug should keep the failing check and fix the product;
add new scenarios as `scenarios/NN-name.mjs` exporting `{ name, run({ browser, check, skip }) }`.
