# Telemetry: the decision

**Remotease collects no telemetry remotely — nothing ever leaves your
machine.** There is no endpoint, no upload, no analytics SDK, and there
never will be by default; the spec's "no telemetry, no phoning home"
invariant stands.

What exists instead is an **opt-in, local-only event sink** whose single
purpose is giving you a file you can attach to a bug report. It is off
unless you turn it on, and "off" means the `telemetry/` directory is not
even created — no file, no dir, no background anything.

## Turning it on

In `<data-dir>/config.json`:

```json
{"telemetry": {"enabled": true}}
```

or per-process, without touching the file:

```bash
REMOTEASE_TELEMETRY=1 remotease serve   # 0/false/no/off also accepted
```

The env var wins over the file value for that process only; it is never
persisted.

## What is emitted

One JSON object per line, appended to
`<data-dir>/telemetry/events.jsonl` (mode `0600` on Unix; on other
platforms the file gets the OS default permissions):

```json
{"ts": 1760000000, "kind": "capability_error", "capability": "provider.create", "code": "permission_denied"}
{"ts": 1760000005, "kind": "job_finished", "capability": "provider.create", "state": "done"}
```

Two event kinds, both emitted host-side — never inside a plugin:

- `capability_error{capability, code}` — a capability call failed at the
  registry boundary. `code` is the stable outcome code
  (`not_found`/`permission_denied`/`invalid_input`/`rate_limited`/`internal`),
  the same code the audit table records. `capability` is present only
  for registered capabilities: the name a caller passes is arbitrary
  text until the lookup succeeds, so a `not_found` event carries the
  code alone.
- `job_finished{capability, state}` — a durable job reached a terminal
  state (`done`/`failed`/`interrupted`). Exactly one event per job
  finish.

## What can never be emitted

The event schema is the privacy boundary, and it is structural — the
emitters only have names and codes to give:

- no input or output payloads (inputs are hashed, never stored raw —
  same rule as the audit table)
- no secret refs, secret values, tokens, or key material
- no IP addresses, hostnames, VPS ids, or inventory names
- no actor identities (no `agent:<id>` session strings, no users)
- no log lines, file paths, error messages, or job ids

If a bug report needs more than these events carry, add it by hand when
you file the report — the file is yours, it stays on your disk, and you
choose when (or whether) to share it.

Related: [docs/getting-started.md](getting-started.md) for the config
keys, and [docs/troubleshooting.md](troubleshooting.md) for the
enable-and-attach flow when something breaks.
