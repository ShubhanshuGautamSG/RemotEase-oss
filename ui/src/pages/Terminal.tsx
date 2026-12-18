import { useEffect, useRef, useState } from 'react'
import { Terminal as XTerm } from '@xterm/xterm'
import { FitAddon } from '@xterm/addon-fit'
import { SearchAddon } from '@xterm/addon-search'
import '@xterm/xterm/css/xterm.css'
import {
  ApiError,
  api,
  getToken,
  type CliKind,
  type CliStatus,
  type OperatorInfo,
  type VpsUser,
} from '../api'
import { Badge, Button, ErrorNote, Input, PageHeader, Spinner } from '../ui'

const CLIS: { kind: CliKind; label: string }[] = [
  { kind: 'claude', label: 'Claude Code' },
  { kind: 'devin', label: 'Devin' },
  { kind: 'codex', label: 'Codex' },
  { kind: 'gemini', label: 'Gemini CLI' },
  { kind: 'sh', label: 'sh' },
]

/** CLIs `cli.bootstrap` can install (npm-managed). `devin`/`sh`
 * keep their manual install hints. */
const NPM_MANAGED = new Set<CliKind>(['claude', 'codex', 'gemini'])

function cliLabel(kind: CliKind): string {
  return CLIS.find((c) => c.kind === kind)?.label ?? kind
}

/** Install-state chip on a picker row. `sh` is the host's own shell, so
 * it is always available; the rest come from `cli.status` (absent reply
 * → no badge rather than a wrong one). */
function CliBadge({ kind, status }: { kind: CliKind; status: CliStatus | null }) {
  const installed = kind === 'sh' ? true : status?.clis?.[kind]
  if (installed === undefined) return null
  return (
    <Badge tone={installed ? 'ok' : 'muted'}>
      {installed ? 'installed' : 'not installed'}
    </Badge>
  )
}

type ConnState = 'idle' | 'connecting' | 'connected' | 'closed'

// A submitted `cli.bootstrap` job. Module scope — the SPA tears the page
// down when the user navigates to Jobs to approve, and the install must
// resume its poll (and auto-open) when they come back.
let pendingInstall: { kind: CliKind; jobId: number } | null = null

/** A remote shell target handed in from the Fleet page — the shell
 * runs on the managed box (`vps_id` on the POST) instead of locally. */
export interface RemoteTarget {
  vpsId: number
  cli: CliKind
  boxName?: string
}

interface TerminalProps {
  remote?: RemoteTarget | null
  /** Bumped by "Ask Remotease" entry points: switch to operator mode on
   * this host and start the session right away. */
  ask?: number
  /** Opens a job on the Jobs page (the install approval link). */
  onOpenJob?: (id: number) => void
}

/** Keys the CLI menus need (trust prompt, pickers) that a phone keyboard or
 * a mouse click can't send. */
const KEY_BAR = [
  { label: '↑', name: 'Up', seq: '\x1b[A' },
  { label: '↓', name: 'Down', seq: '\x1b[B' },
  { label: '←', name: 'Left', seq: '\x1b[D' },
  { label: '→', name: 'Right', seq: '\x1b[C' },
  { label: 'Enter', name: 'Enter', seq: '\r' },
  { label: 'Esc', name: 'Escape', seq: '\x1b' },
  { label: 'Tab', name: 'Tab', seq: '\t' },
  { label: 'Ctrl+C', name: 'Control C', seq: '\x03' },
]

/** Agent shell: pick a CLI, `POST /api/shells` spawns it under a PTY, and
 * `WS /ws/shells/{id}` bridges binary frames to xterm.js. A missing CLI
 * comes back `cli_not_installed` with an install hint. With a remote
 * target the POST carries `vps_id` and the CLI runs on that box via the
 * managed `ssh -tt` path instead of spawning locally. */
export function Terminal({ remote, ask = 0, onOpenJob }: TerminalProps) {
  const [cli, setCli] = useState<CliKind>('claude')
  const [remoteTarget, setRemoteTarget] = useState<RemoteTarget | null>(
    null,
  )
  const [shellId, setShellId] = useState<string | null>(null)
  // "Ask Remotease": launch the CLI as a Remotease operator (local only).
  const [operatorMode, setOperatorMode] = useState(false)
  const [operatorInfo, setOperatorInfo] = useState<OperatorInfo | null>(null)
  const [error, setError] = useState<string | null>(null)
  const [hint, setHint] = useState<string | null>(null)
  /** The install job parked at an approval gate, shown as a link to it. */
  const [approvalJob, setApprovalJob] = useState<number | null>(null)
  // Missing npm-managed CLI → offer a one-click `cli.bootstrap`.
  const [installable, setInstallable] = useState<CliKind | null>(null)
  const [installing, setInstalling] = useState<CliKind | null>(null)
  const [installJob, setInstallJob] = useState<number | null>(null)
  // `cli.status` snapshot → installed/not-installed badges in the picker.
  const [cliStatus, setCliStatus] = useState<CliStatus | null>(null)
  // WS bridge state → status pill while attached, banner when it dies.
  const [conn, setConn] = useState<ConnState>('idle')
  // Users discovered on the current remote target's box, and which one
  // a new remote session should open as — '' means the orchestration
  // identity (today's default).
  const [remoteUsers, setRemoteUsers] = useState<VpsUser[]>([])
  const [osUser, setOsUser] = useState('')
  const [searchOpen, setSearchOpen] = useState(false)
  const [searchQuery, setSearchQuery] = useState('')
  const hostRef = useRef<HTMLDivElement>(null)
  const termRef = useRef<XTerm | null>(null)
  const socketRef = useRef<WebSocket | null>(null)
  const searchRef = useRef<SearchAddon | null>(null)
  // What the last successful open spawned, so the reconnect banner can
  // re-open the same cli/box even after the selection changed.
  const lastOpenRef = useRef<{
    kind: CliKind
    vpsId?: number
    operator?: boolean
  } | null>(null)
  // Generation of the latest open() call — a superseded open closes the
  // shell it spawned instead of leaking it (StrictMode double-mount).
  const openGenRef = useRef(0)
  // The live shell, as a ref so unmount cleanup can reach it: `shellId`
  // state is stale inside the []-effect closure. A remote shell with no
  // close stays alive on the box until its ssh dies — the terminal must
  // never leave one behind.
  const shellIdRef = useRef<string | null>(null)
  // The token the live shell was opened with — Sign out clears
  // localStorage before unmount cleanup runs, and without this the
  // closeShell DELETE goes out unauthenticated and orphans the PTY.
  const openTokenRef = useRef<string | null>(null)
  // False between unmount and remount — a late-resolving async callback
  // (e.g. the install-job poll) must not open a shell with no mounted
  // owner. Reset in the effect body so StrictMode's remount restores it.
  const mountedRef = useRef(false)

  // A plain local shell survives view navigation so returning to Terminal can
  // rediscover and reattach to it. Remote and operator shells are deliberately
  // still closed on unmount: leaving either running would orphan a session on
  // a managed box or an operator-scoped workspace. Opening another shell also
  // always closes the old one below.
  useEffect(() => {
    mountedRef.current = true
    return () => {
      mountedRef.current = false
      // Bump the generation first so an in-flight open closes its own
      // shell when it lands, instead of racing this close.
      openGenRef.current += 1
      const retainLocalShell =
        lastOpenRef.current?.vpsId === undefined &&
        !lastOpenRef.current?.operator
      if (shellIdRef.current && !retainLocalShell) {
        void api
          .closeShell(shellIdRef.current, openTokenRef.current ?? undefined)
          .catch(() => {})
      }
      shellIdRef.current = null
      socketRef.current?.close()
      socketRef.current = null
      termRef.current?.dispose()
      termRef.current = null
    }
  }, [])

  // An install submitted before navigation resumes polling here — the
  // job itself is durable server-side, so it may already be done.
  useEffect(() => {
    if (pendingInstall !== null) {
      const p = pendingInstall
      setInstalling(p.kind)
      setInstallJob(p.jobId)
    }
  }, [])

  // Rediscover a still-live local shell from a prior mount (the view was
  // left and come back to, or the page reloaded) instead of always
  // landing on the empty "Open shell" state while the server still has a
  // perfectly good session running — `GET /api/shells` carries `seq`
  // for exactly this (commit 3764b94). A remote target or "Ask
  // Remotease" already opens its own session right away, so neither
  // should race this.
  useEffect(() => {
    if (remote || ask) return
    let alive = true
    ;(async () => {
      try {
        const shells = await api.listShells()
        const live = shells.filter(
          (s) => !s.exited && s.vps_id === null && !s.operator,
        )
        const latest = live.at(-1)
        if (!alive || !latest || !mountedRef.current) return
        setCli(latest.cli)
        openTokenRef.current = getToken()
        const socket = await api.shellSocket(latest.id)
        if (!alive || !mountedRef.current) return
        shellIdRef.current = latest.id
        setShellId(latest.id)
        lastOpenRef.current = { kind: latest.cli }
        attach(socket)
      } catch {
        // No live session to resume — stay on the empty picker.
      }
    })()
    return () => {
      alive = false
    }
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [])

  // A remote target handed in from Fleet selects its CLI and opens the
  // remote shell right away; it stays the target until the view is left,
  // the prop clears, or "local host" is picked.
  useEffect(() => {
    if (remote) {
      setRemoteTarget(remote)
      setCli(remote.cli)
      void open(remote.cli, remote.vpsId)
    } else {
      setRemoteTarget(null)
    }
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [remote])

  // "Ask Remotease" from elsewhere in the app: local operator session with
  // the picked CLI (a plain shell can't be an operator, so fall back to
  // Claude Code).
  useEffect(() => {
    if (!ask) return
    const kind: CliKind = cli === 'sh' ? 'claude' : cli
    setRemoteTarget(null)
    setCli(kind)
    setOperatorMode(true)
    void open(kind, undefined, true)
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [ask])

  // Remote target's discovered OS users, for the "as user" picker —
  // reset to the orchestration default whenever the target box changes.
  useEffect(() => {
    setOsUser('')
    if (!remoteTarget) {
      setRemoteUsers([])
      return
    }
    let alive = true
    api
      .listUsers(remoteTarget.vpsId)
      .then((users) => {
        if (alive) setRemoteUsers(users)
      })
      .catch(() => {
        if (alive) setRemoteUsers([])
      })
    return () => {
      alive = false
    }
  }, [remoteTarget])

  // Picker badges: one `cli.status` probe on mount. A missing reply
  // just leaves the rows unbadged.
  useEffect(() => {
    let alive = true
    api
      .cliStatus()
      .then((s) => {
        if (alive) setCliStatus(s)
      })
      .catch(() => {})
    return () => {
      alive = false
    }
  }, [])

  // Poll a running `cli.bootstrap` job. Done → the shell opens itself;
  // awaiting → surface the approval wait; failed/interrupted/gone → the
  // error line.
  useEffect(() => {
    if (installJob === null || installing === null) return
    const kind = installing
    const jobId = installJob
    // Responses in flight when the effect tears down (unmount, or the
    // job cleared on another path) must not touch state or open a shell.
    let cancelled = false
    const t = window.setInterval(() => {
      void api
        .getJob(jobId)
        .then((job) => {
          if (cancelled) return
          if (job.state.state !== 'awaiting') setApprovalJob(null)
          if (job.state.state === 'done') {
            pendingInstall = null
            setInstallJob(null)
            setInstalling(null)
            setHint(null)
            // The badge set just changed — refresh before the reopen.
            void api.cliStatus().then(setCliStatus).catch(() => {})
            void open(kind)
          } else if (job.state.state === 'failed') {
            pendingInstall = null
            setInstallJob(null)
            setInstalling(null)
            setError(`install failed: ${job.state.error}`)
          } else if (job.state.state === 'interrupted') {
            pendingInstall = null
            setInstallJob(null)
            setInstalling(null)
            setError(
              'install interrupted — the server restarted; try the install again',
            )
          } else if (job.state.state === 'awaiting') {
            setApprovalJob(jobId)
          }
        })
        .catch((e) => {
          if (cancelled) return
          // The job itself is gone — a transient server restart answers
          // 'interrupted' instead, so 404 means it can never finish.
          if (e instanceof ApiError && e.status === 404) {
            pendingInstall = null
            setInstallJob(null)
            setInstalling(null)
            setError(`install job #${jobId} no longer exists`)
          }
        })
    }, 500)
    return () => {
      cancelled = true
      window.clearInterval(t)
    }
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [installJob, installing])

  async function bootstrap(kind: CliKind) {
    setError(null)
    setHint(null)
    setInstallable(null)
    setInstalling(kind)
    try {
      const jobId = await api.cliBootstrap(kind)
      pendingInstall = { kind, jobId }
      setInstallJob(jobId)
    } catch (e) {
      setInstalling(null)
      setError(e instanceof ApiError ? e.message : String(e))
    }
  }

  async function open(
    kind: CliKind = cli,
    vpsId?: number,
    operator: boolean = operatorMode,
  ) {
    const asOperator = operator && vpsId === undefined && kind !== 'sh'
    // A late-resolving callback must not spawn a shell with no mounted
    // owner — it would orphan the server-side shell and its stream.
    if (!mountedRef.current) return
    setError(null)
    setHint(null)
    setInstallable(null)
    setSearchOpen(false)
    searchRef.current = null
    socketRef.current?.close()
    // Detach before the old socket's async onclose lands — otherwise it
    // reads as still-live and re-flags 'closed' over this open's idle.
    socketRef.current = null
    termRef.current?.dispose()
    termRef.current = null
    setConn('idle')
    if (shellIdRef.current) {
      void api
        .closeShell(shellIdRef.current, openTokenRef.current ?? undefined)
        .catch(() => {})
      shellIdRef.current = null
      setShellId(null)
    }
    const gen = ++openGenRef.current
    try {
      openTokenRef.current = getToken()
      const { id, operator: info } = await api.openShell(
        kind,
        vpsId,
        asOperator,
        vpsId !== undefined ? osUser || undefined : undefined,
      )
      if (gen !== openGenRef.current) {
        // A newer open (or unmount) superseded this one — close the
        // stray shell so it can't orphan a remote session + WS.
        void api
          .closeShell(id, openTokenRef.current ?? undefined)
          .catch(() => {})
        return
      }
      // If the WS attach throws (ticket mint 401 on an expiring
      // session, network error), the shell openShell() just spawned is
      // still alive server-side — delete it like the superseded path
      // does, or the PTY/remote session is orphaned.
      const socket = await api.shellSocket(id).catch((e) => {
        void api
          .closeShell(id, openTokenRef.current ?? undefined)
          .catch(() => {})
        throw e
      })
      if (gen !== openGenRef.current) {
        // Superseded while the ws ticket minted — drop both halves so
        // neither the socket nor the shell session leaks.
        socket.close()
        void api
          .closeShell(id, openTokenRef.current ?? undefined)
          .catch(() => {})
        return
      }
      shellIdRef.current = id
      setShellId(id)
      setOperatorInfo(asOperator ? (info ?? null) : null)
      lastOpenRef.current = { kind, vpsId, operator: asOperator }
      attach(socket)
    } catch (e) {
      if (gen !== openGenRef.current) return
      if (e instanceof ApiError) {
        setError(e.message)
        if (e.code === 'cli_not_installed' && typeof e.details.install_hint === 'string') {
          setHint(e.details.install_hint)
        }
        // Local shells of npm-managed CLIs get a one-click install;
        // remote shells and pip/manual installs keep the hint only.
        if (e.code === 'cli_not_installed' && vpsId === undefined && NPM_MANAGED.has(kind)) {
          setInstallable(kind)
        }
      } else {
        setError(String(e))
      }
    }
  }

  function attach(socket: WebSocket) {
    const host = hostRef.current
    if (!host) return
    const term = new XTerm({
      convertEol: true,
      screenReaderMode: true,
      fontFamily: "'JetBrains Mono Variable', ui-monospace, Menlo, Consolas, monospace",
      fontSize: 13.5,
      lineHeight: 1.25,
      cursorBlink: true,
      // A terminal stays dark in every theme; this matches the Midnight surface.
      theme: {
        background: '#16151f',
        foreground: '#e8e6f2',
        cursor: '#b9a7ff',
        selectionBackground: '#4b4570',
      },
    })
    const fit = new FitAddon()
    const search = new SearchAddon()
    term.loadAddon(fit)
    term.loadAddon(search)
    term.open(host)
    fit.fit()
    termRef.current = term
    searchRef.current = search
    // Ctrl/Cmd+F opens the in-terminal search instead of forwarding ^F
    // to the pty. Returning false keeps xterm from handling the key.
    term.attachCustomKeyEventHandler((ev) => {
      // F6 is the keyboard way out: Tab belongs to the shell (completion),
      // so without an escape a keyboard user would be trapped here
      // (WCAG 2.1.2). Focus returns to the shell picker above.
      if (ev.type === 'keydown' && ev.key === 'F6') {
        ev.preventDefault()
        document
          .querySelector<HTMLElement>('.terminal-picker input:checked, .terminal-picker button')
          ?.focus()
        return false
      }
      if (
        ev.type === 'keydown' &&
        (ev.ctrlKey || ev.metaKey) &&
        ev.key.toLowerCase() === 'f'
      ) {
        // preventDefault stops the browser's own find bar too —
        // returning false only keeps xterm from seeing the key.
        ev.preventDefault()
        setSearchOpen(true)
        return false
      }
      return true
    })

    socket.binaryType = 'arraybuffer'
    setConn('connecting')
    // Events from a superseded socket still land after open() swaps in a
    // fresh one — a real browser dispatches the old socket's close/error
    // asynchronously. They must not touch state or the (now disposed)
    // old xterm.
    const live = () => socketRef.current === socket
    socket.onmessage = (ev) => {
      if (!live()) return
      if (typeof ev.data === 'string') {
        term.write(ev.data)
      } else {
        term.write(new Uint8Array(ev.data as ArrayBuffer))
      }
    }
    socket.onclose = () => {
      if (!live()) return
      term.write('\r\n[connection closed]\r\n')
      setConn('closed')
      setShellId(null)
      setSearchOpen(false)
    }
    socket.onerror = () => {
      if (live()) setError('terminal connection failed')
    }
    term.onData((data) => socket.send(data))
    socketRef.current = socket

    const sendSize = () => {
      if (socket.readyState === WebSocket.OPEN) {
        socket.send(JSON.stringify({ resize: { cols: term.cols, rows: term.rows } }))
      }
    }
    const onResize = () => {
      fit.fit()
      sendSize()
    }
    socket.onopen = () => {
      if (!live()) return
      setConn('connected')
      sendSize()
    }
    window.addEventListener('resize', onResize)
    socket.addEventListener('close', () => window.removeEventListener('resize', onResize))
  }

  function search(forward: boolean) {
    const addon = searchRef.current
    if (!addon || !searchQuery) return
    if (forward) addon.findNext(searchQuery)
    else addon.findPrevious(searchQuery)
  }

  return (
    <div className="stack">
      <PageHeader title="Agent shell" subtitle="A live shell, right where your agent works." />
      <div className="terminal-picker">
        <div
          className="terminal-picker-clis"
          role="radiogroup"
          aria-label="Agent CLI"
        >
          {CLIS.map((c) => (
            <label key={c.kind}>
              <input
                type="radio"
                name="cli"
                value={c.kind}
                checked={cli === c.kind}
                onChange={() => setCli(c.kind)}
              />
              {c.label}
              {/* `cli.status` probes the host — against a remote box the
                  badges would report local installs, not what the VPS can
                  actually run. */}
              {!remoteTarget && (
                <CliBadge kind={c.kind} status={cliStatus} />
              )}
            </label>
          ))}
        </div>
        <Button
          variant="primary"
          title={shellId ? 'Reconnect this shell session' : 'Open a live shell for the selected agent CLI'}
          onClick={() => void open(cli, remoteTarget?.vpsId)}
        >
          {shellId ? 'Reconnect' : 'Open shell'}
        </Button>
        <label
          className="operator-toggle"
          title="Start the CLI as a Remotease operator: it gets the platform's capabilities and the rules for using them, and you just say what you want."
        >
          <input
            type="checkbox"
            checked={operatorMode && !remoteTarget && cli !== 'sh'}
            disabled={!!remoteTarget || cli === 'sh'}
            onChange={(e) => setOperatorMode(e.target.checked)}
          />
          Ask Remotease
        </label>
        {remoteTarget && (
          <>
            <label className="ui-field terminal-as-user">
              <span className="ui-field-label">As user</span>
              <select
                aria-label="As user"
                value={osUser}
                onChange={(e) => setOsUser(e.target.value)}
              >
                <option value="">orchestration identity</option>
                {remoteUsers.map((u) => (
                  <option key={u.name} value={u.name}>
                    {u.name}
                  </option>
                ))}
              </select>
            </label>
            <span className="notice">
              on {remoteTarget.boxName ?? `box #${remoteTarget.vpsId}`} —{' '}
              <Button
                variant="ghost"
                size="sm"
                title="Switch the shell target back to this local host"
                onClick={() => setRemoteTarget(null)}
              >
                use local host
              </Button>
            </span>
          </>
        )}
      </div>
      {error && (
        <ErrorNote message={error} onDismiss={() => setError(null)} />
      )}
      {hint && (
        <p className="notice" role="status">
          {hint}
        </p>
      )}
      {approvalJob !== null && (
        <p className="notice" role="status">
          The install is waiting for your approval.{' '}
          {onOpenJob ? (
            <Button variant="primary" size="sm" title="Open the install job so you can approve it" onClick={() => onOpenJob(approvalJob)}>
              Review and approve job #{approvalJob}
            </Button>
          ) : (
            <>Approve job #{approvalJob} on the Jobs page.</>
          )}
        </p>
      )}
      {installable && installing === null && (
        <Button variant="primary" title={`Install ${cliLabel(installable)} so it can be used here`} onClick={() => void bootstrap(installable)}>
          Install {cliLabel(installable)}
        </Button>
      )}
      {installing && (
        <p className="notice">
          <Spinner size={14} /> Installing {cliLabel(installing)}…
        </p>
      )}
      {conn === 'closed' && (
        <div className="conn-banner" role="status">
          connection closed — the shell stream ended
          <Button
            variant="primary"
            size="sm"
            title="Reconnect the shell stream"
            onClick={() => {
              const target = lastOpenRef.current
              if (target) void open(target.kind, target.vpsId, target.operator)
            }}
          >
            Reconnect
          </Button>
        </div>
      )}
      {shellId && (
        <div className="terminal-status">
          <Badge tone={conn === 'connected' ? 'ok' : 'info'}>{conn}</Badge>
          {operatorInfo && (
            <Badge
              tone={operatorInfo.restricted ? 'ok' : 'warn'}
              title={
                operatorInfo.restricted
                  ? 'The CLI’s own shell and file tools are switched off; it can only use Remotease capabilities.'
                  : 'Remotease cannot stop this CLI from using its own tools — it is guided to use Remotease, and every Remotease action is still gated and audited.'
              }
            >
              {operatorInfo.restricted
                ? 'Locked to Remotease tools'
                : operatorInfo.mcp
                  ? 'Guided · CLI keeps its own tools'
                  : 'Guided only · not attached to Remotease tools'}
            </Badge>
          )}
          {operatorInfo && (
            <Badge
              tone={operatorInfo.sandboxed ? 'ok' : 'muted'}
              title={
                operatorInfo.sandboxed
                  ? 'The kernel (Landlock) stops this CLI and anything it runs from reading Remotease’s data (session token, secrets, keys) or your ~/.ssh.'
                  : 'No filesystem sandbox here (needs Linux with Landlock): this CLI can read any file your user can.'
              }
            >
              {operatorInfo.sandboxed ? 'Sandboxed' : 'Not sandboxed'}
            </Badge>
          )}
          <Button
            variant="ghost"
            size="sm"
            title="Search the terminal output (Ctrl+F)"
            onClick={() => setSearchOpen(true)}
          >
            Search
          </Button>
          <span className="notice">Ctrl+F</span>
        </div>
      )}
      {searchOpen && (
        <div className="terminal-search">
          <Input
            label="Search"
            value={searchQuery}
            autoFocus
            onChange={(e) => setSearchQuery(e.target.value)}
            onKeyDown={(e) => {
              if (e.key === 'Enter') search(!e.shiftKey)
              else if (e.key === 'Escape') setSearchOpen(false)
            }}
          />
          <Button variant="secondary" size="sm" title="Jump to the next match" onClick={() => search(true)}>
            Next
          </Button>
          <Button variant="secondary" size="sm" title="Jump to the previous match" onClick={() => search(false)}>
            Previous
          </Button>
          <Button variant="ghost" size="sm" title="Close search" onClick={() => setSearchOpen(false)}>
            Close
          </Button>
        </div>
      )}
      <div className="terminal-wrap">
        <div
          ref={hostRef}
          className="terminal-host"
          role="application"
          aria-label="Terminal"
          aria-describedby="terminal-keys-hint"
        />
        {conn === 'idle' && (
          <p className="terminal-empty">Choose an agent, then “Open shell” to start.</p>
        )}
      </div>
      {conn === 'connected' && (
        <div className="terminal-keys" role="toolbar" aria-label="Terminal keys">
          {KEY_BAR.map((k) => (
            <Button
              key={k.label}
              variant="secondary"
              size="sm"
              aria-label={k.name}
              title={`Send ${k.name} to the shell`}
              onClick={() => {
                socketRef.current?.send(k.seq)
                termRef.current?.focus()
              }}
            >
              {k.label}
            </Button>
          ))}
        </div>
      )}
      <p id="terminal-keys-hint" className="terminal-hint">
        Tab goes to the shell. Press F6 to move keyboard focus out of the terminal.
      </p>
    </div>
  )
}
