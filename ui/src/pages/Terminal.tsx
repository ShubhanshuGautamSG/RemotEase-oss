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
  type ShellInfo,
  type VpsRow,
  type VpsUser,
} from '../api'
import { Badge, Button, Dialog, ErrorNote, Input, PageHeader, Spinner } from '../ui'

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

const OPERATOR_INFO_KEY = 'remotease.operator-info.'

/** The operator lock badge comes from the open response only, so keep it for
 * the lifetime of the tab: a reattach then still shows what the session is. */
function saveOperatorInfo(id: string, info: OperatorInfo) {
  try {
    sessionStorage.setItem(OPERATOR_INFO_KEY + id, JSON.stringify(info))
  } catch {
    // storage unavailable — the badge is cosmetic
  }
}

function readOperatorInfo(id: string): OperatorInfo | null {
  try {
    const raw = sessionStorage.getItem(OPERATOR_INFO_KEY + id)
    return raw ? (JSON.parse(raw) as OperatorInfo) : null
  } catch {
    return null
  }
}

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
  // Boxes a new session can target, for the host picker. Best-effort: with
  // none loaded the picker simply offers this computer.
  const [boxes, setBoxes] = useState<VpsRow[]>([])
  const [searchOpen, setSearchOpen] = useState(false)
  // Ending or replacing a live session asks first: it stops the agent mid-work.
  const [confirm, setConfirm] = useState<'end' | 'new' | null>(null)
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

  // Every session — plain, operator or remote — survives leaving this page.
  // Unmounting only drops the browser's socket and renderer; the shell keeps
  // running server-side and the next visit rediscovers and reattaches to it.
  // A session ends only when the user presses "End session" (or replaces it
  // with "New session"), or when its process exits.
  useEffect(() => {
    mountedRef.current = true
    return () => {
      mountedRef.current = false
      // Bump the generation first so an in-flight open sees it was
      // superseded when it lands.
      openGenRef.current += 1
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

  // Rediscover a still-live session from a prior visit (the view was left and
  // come back to, or the page reloaded) instead of landing on the empty
  // "Open shell" state while the server still has a perfectly good session
  // running — `GET /api/shells` carries `seq` for exactly this. Which session
  // wins depends on how the page was entered: a Fleet box target reattaches
  // to that box's shell, "Ask Remotease" to the operator session, a plain
  // visit to the most recent live one. Only when none exists is a new one
  // opened (for the two entries that asked for one).
  async function reattachOrOpen(
    match: (s: ShellInfo) => boolean,
    fallback?: () => void,
  ) {
    let live: ShellInfo | undefined
    try {
      live = (await api.listShells()).filter((s) => !s.exited && match(s)).at(-1)
    } catch {
      live = undefined
    }
    if (!mountedRef.current) return
    if (live && (await reattach(live))) return
    fallback?.()
  }

  async function reattach(info: ShellInfo): Promise<boolean> {
    const gen = ++openGenRef.current
    try {
      openTokenRef.current = getToken()
      const socket = await api.shellSocket(info.id)
      if (gen !== openGenRef.current || !mountedRef.current) {
        socket.close()
        return true // superseded by something newer — nothing more to do
      }
      socketRef.current?.close()
      socketRef.current = null
      termRef.current?.dispose()
      termRef.current = null
      shellIdRef.current = info.id
      setShellId(info.id)
      setCli(info.cli)
      setOperatorMode(info.operator)
      setRemoteTarget(
        info.vps_id === null ? null : { vpsId: info.vps_id, cli: info.cli },
      )
      setOperatorInfo(info.operator ? readOperatorInfo(info.id) : null)
      lastOpenRef.current = {
        kind: info.cli,
        vpsId: info.vps_id ?? undefined,
        operator: info.operator,
      }
      attach(socket)
      return true
    } catch {
      return false
    }
  }

  useEffect(() => {
    if (remote || ask) return
    void reattachOrOpen(() => true)
    return () => {
      openGenRef.current += 1
    }
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [])

  // A remote target handed in from Fleet selects its CLI and attaches to that
  // box's live shell, or opens one when there is none; it stays the target
  // until the view is left, the prop clears, or "local host" is picked.
  useEffect(() => {
    if (remote) {
      setRemoteTarget(remote)
      setCli(remote.cli)
      void reattachOrOpen(
        (s) => s.vps_id === remote.vpsId && s.cli === remote.cli && !s.operator,
        () => void open(remote.cli, remote.vpsId),
      )
    } else {
      setRemoteTarget(null)
    }
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [remote])

  // "Ask Remotease" from elsewhere in the app: the local operator session
  // (reattached when one is already running, started otherwise). A plain
  // shell can't be an operator, so fall back to Claude Code.
  useEffect(() => {
    if (!ask) return
    const kind: CliKind = cli === 'sh' ? 'claude' : cli
    setRemoteTarget(null)
    setCli(kind)
    setOperatorMode(true)
    void reattachOrOpen(
      (s) => s.operator && s.vps_id === null,
      () => void open(kind, undefined, true),
    )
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

  useEffect(() => {
    let alive = true
    api
      .listVps()
      .then((rows) => {
        if (alive) setBoxes(rows.filter((b) => b.status !== 'destroyed'))
      })
      .catch(() => {})
    return () => {
      alive = false
    }
  }, [])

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
        // Left the page while the shell was starting: it is a real session
        // the user asked for, so keep it for the next visit to reattach.
        // Superseded by a newer open on this page: close the stray shell so
        // it can't orphan a remote session + WS.
        if (mountedRef.current) {
          void api
            .closeShell(id, openTokenRef.current ?? undefined)
            .catch(() => {})
        }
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
        // Superseded while the ws ticket minted — drop the socket, and the
        // shell too unless the page was merely left (then it is kept).
        socket.close()
        if (mountedRef.current) {
          void api
            .closeShell(id, openTokenRef.current ?? undefined)
            .catch(() => {})
        }
        return
      }
      shellIdRef.current = id
      setShellId(id)
      setOperatorInfo(asOperator ? (info ?? null) : null)
      if (asOperator && info) saveOperatorInfo(id, info)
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

  /** Reattach to the session that is already running — never spawn a new
   * one. If the process is gone, say so and leave the choice to the user. */
  async function reconnect() {
    const id = shellIdRef.current
    if (!id) return
    setError(null)
    let info: ShellInfo | undefined
    try {
      info = (await api.listShells()).find((s) => s.id === id)
    } catch (e) {
      setError(`could not reach the server to reconnect: ${e instanceof Error ? e.message : String(e)}`)
      return
    }
    if (!info || info.exited) {
      shellIdRef.current = null
      setShellId(null)
      setError('That session has ended, so there is nothing to reconnect to. Press “Open shell” to start a new one.')
      return
    }
    if (!(await reattach(info))) {
      setError('Could not reattach to the session — try again.')
    }
  }

  /** Stop the running session for good. */
  async function endSession() {
    const id = shellIdRef.current
    setConfirm(null)
    openGenRef.current += 1
    socketRef.current?.close()
    socketRef.current = null
    termRef.current?.dispose()
    termRef.current = null
    searchRef.current = null
    setSearchOpen(false)
    shellIdRef.current = null
    setShellId(null)
    setOperatorInfo(null)
    setConn('idle')
    if (id) {
      try {
        await api.closeShell(id, openTokenRef.current ?? undefined)
      } catch {
        // already gone — the goal (no session) holds either way
      }
    }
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
        <label className="ui-field terminal-host-picker">
          <span className="ui-field-label">Host</span>
          <select
            aria-label="Host"
            value={remoteTarget ? String(remoteTarget.vpsId) : ''}
            onChange={(e) => {
              const id = e.target.value
              if (id === '') {
                setRemoteTarget(null)
                return
              }
              const box = boxes.find((b) => String(b.id) === id)
              setOperatorMode(false)
              setRemoteTarget({ vpsId: Number(id), cli, boxName: box?.name })
            }}
          >
            <option value="">This computer</option>
            {boxes.map((b) => (
              <option key={b.id} value={String(b.id)}>
                {b.name} ({b.ssh_user}@{b.ip})
              </option>
            ))}
            {remoteTarget && !boxes.some((b) => b.id === remoteTarget.vpsId) && (
              <option value={String(remoteTarget.vpsId)}>
                {remoteTarget.boxName ?? `box #${remoteTarget.vpsId}`}
              </option>
            )}
          </select>
        </label>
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
        {shellId ? (
          <>
            <Button
              variant="secondary"
              title="End this session and start a fresh one with the selected agent"
              onClick={() => setConfirm('new')}
            >
              New session
            </Button>
            <Button
              variant="danger"
              title="Stop this session. Whatever the agent is doing stops with it"
              onClick={() => setConfirm('end')}
            >
              End session
            </Button>
          </>
        ) : (
          <Button
            variant="primary"
            title="Open a live shell for the selected agent CLI"
            onClick={() => void open(cli, remoteTarget?.vpsId)}
          >
            Open shell
          </Button>
        )}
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
          connection closed — the session itself keeps running on the server
          <Button
            variant="primary"
            size="sm"
            title="Reattach to the running session (does not start a new one)"
            onClick={() => void reconnect()}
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
      {confirm && (
        <Dialog label={confirm === 'end' ? 'End session' : 'New session'} onClose={() => setConfirm(null)}>
          <h3>{confirm === 'end' ? 'End this session?' : 'Replace this session?'}</h3>
          <p>
            {confirm === 'end'
              ? 'The agent stops and anything it was doing is interrupted. Leaving this page does not do this — only this button does.'
              : 'The current session is ended (the agent stops mid-work) and a fresh one starts with the agent selected above.'}
          </p>
          <div className="actions">
            <Button variant="ghost" title="Keep the session running" onClick={() => setConfirm(null)}>
              Keep it running
            </Button>
            <Button
              variant="danger"
              title={confirm === 'end' ? 'Stop the session' : 'Stop the session and start a new one'}
              onClick={() => {
                const next = confirm
                setConfirm(null)
                if (next === 'end') void endSession()
                else void open(cli, remoteTarget?.vpsId)
              }}
            >
              {confirm === 'end' ? 'End session' : 'End it and start new'}
            </Button>
          </div>
        </Dialog>
      )}
    </div>
  )
}
