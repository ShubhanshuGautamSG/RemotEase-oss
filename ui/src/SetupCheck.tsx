import { useCallback, useEffect, useState } from 'react'
import { api, ApiError, type CliKind, type CliStatus, type LocalVmDetect, type SetupHost } from './api'
import { Badge, Button } from './ui'

interface Row {
  key: string
  label: string
  ok: boolean
  /** Plain-words explanation shown when the check fails. */
  fix: string
  /** Command to copy, when there is one. */
  command?: string | null
  /** One-click fix, when Remotease can do it itself. */
  action?: { label: string; run: () => Promise<void> }
}

const CLI_LABELS: Record<string, string> = {
  claude: 'Claude Code',
  devin: 'Devin',
  codex: 'Codex',
  gemini: 'Gemini CLI',
}

/** Setup check: is this computer ready — ssh client, agent CLIs, Claude
 * login, QEMU for local VMs. Each failing row says what to do, with a
 * one-click install where Remotease can do it. `only` narrows the list
 * (Ask AI only needs the Claude rows). */
export function SetupCheck({ only }: { only?: 'claude' }) {
  const [host, setHost] = useState<SetupHost | null>(null)
  const [cli, setCli] = useState<CliStatus | null>(null)
  const [vm, setVm] = useState<LocalVmDetect | null>(null)
  const [loaded, setLoaded] = useState(false)
  const [msg, setMsg] = useState<string | null>(null)
  const [busy, setBusy] = useState<string | null>(null)

  const load = useCallback(async () => {
    const [h, c, v] = await Promise.allSettled([
      api.setupHost(),
      only ? Promise.resolve(null) : api.cliStatus(),
      only ? Promise.resolve(null) : api.localvmDetect(),
    ])
    setHost(h.status === 'fulfilled' ? h.value : null)
    setCli(c.status === 'fulfilled' ? c.value : null)
    setVm(v.status === 'fulfilled' ? v.value : null)
    setLoaded(true)
  }, [only])

  useEffect(() => {
    void load()
  }, [load])

  const install = (kind: CliKind) => async () => {
    setBusy(kind)
    setMsg(null)
    try {
      const id = await api.cliBootstrap(kind)
      setMsg(`Installing ${CLI_LABELS[kind] ?? kind} (job #${id}). Press Check again in a minute.`)
    } catch (err) {
      setMsg(err instanceof ApiError ? err.message : 'could not start the install')
    } finally {
      setBusy(null)
    }
  }

  const rows: Row[] = []
  if (host) {
    if (!only) {
      rows.push({
        key: 'ssh',
        label: 'SSH client',
        ok: host.ssh_client,
        fix: 'Remotease talks to your boxes over SSH. Install the OpenSSH client (Debian/Ubuntu below; macOS and Windows ship with it).',
        command: 'sudo apt install openssh-client',
      })
    }
    rows.push({
      key: 'claude-login',
      label: 'Claude login',
      ok: host.claude.installed && host.claude.logged_in,
      fix: host.claude.installed
        ? 'Claude Code is installed but not signed in. Run it once in a terminal and sign in with your Claude account — Ask AI uses that login.'
        : 'Ask AI needs Claude Code. Install it, then run it once in a terminal and sign in.',
      command: host.claude.installed ? 'claude' : null,
      action: host.claude.installed
        ? undefined
        : { label: 'Install Claude Code', run: install('claude') },
    })
  }
  if (!only && cli) {
    for (const k of ['devin', 'codex', 'gemini'] as const) {
      rows.push({
        key: `cli-${k}`,
        label: `${CLI_LABELS[k]} (optional)`,
        ok: cli.clis[k],
        fix: cli.node
          ? `Not installed. Remotease can install it for you.`
          : 'Needs Node.js first — install Node.js, then come back.',
        action: cli.node ? { label: `Install ${CLI_LABELS[k]}`, run: install(k) } : undefined,
      })
    }
  }
  if (!only && vm) {
    rows.push({
      key: 'qemu',
      label: 'QEMU (for Local VMs, optional)',
      ok: vm.available,
      fix: vm.hint ?? 'QEMU is needed to run virtual machines on this computer.',
      command: vm.fix_command,
    })
  }

  return (
    <div className="stack setup-check" aria-label="Setup check">
      {!loaded && <p className="notice loading" role="status">Checking this computer…</p>}
      {loaded && rows.length === 0 && (
        <p className="notice">Could not check this computer right now.</p>
      )}
      {rows.map((r) => (
        <div className="setup-row" key={r.key} data-ok={r.ok}>
          <div>
            <strong>{r.label}</strong>{' '}
            <Badge tone={r.ok ? 'ok' : 'warn'}>{r.ok ? 'ready' : 'needs setup'}</Badge>
          </div>
          {!r.ok && (
            <div className="stack">
              <p className="notice">{r.fix}</p>
              {r.command && <code className="setup-cmd">{r.command}</code>}
              {r.action && (
                <div className="actions">
                  <Button size="sm" title={r.action.label} disabled={busy !== null} onClick={() => void r.action!.run()}>
                    {r.action.label}
                  </Button>
                </div>
              )}
            </div>
          )}
        </div>
      ))}
      {msg && <p className="notice" role="status">{msg}</p>}
      {loaded && (
        <div className="actions">
          <Button size="sm" variant="ghost" title="Run the check again" onClick={() => void load()}>
            Check again
          </Button>
        </div>
      )}
    </div>
  )
}
