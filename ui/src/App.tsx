import { useCallback, useEffect, useState, type FormEvent } from 'react'
import { flushSync } from 'react-dom'
import {
  api,
  ApiError,
  clearToken,
  getToken,
  setToken,
  type CliKind,
  type ChatPageKey,
  type JobView as JobRow,
  type UpdateCheck,
  type VersionInfo,
} from './api'
import { CommandPalette, type PaletteCommand } from './CommandPalette'
import { ChatPanel } from './chat/ChatPanel'
import { Icon, type IconName } from './Icons'
import { Logo } from './Logo'
import { InstallApp } from './InstallApp'
import { needsOnboarding, Onboarding, type OnboardingDest } from './Onboarding'
import { Dev } from './pages/Dev'
import { Fleet } from './pages/Fleet'
import { Import } from './pages/Import'
import { Inventory } from './pages/Inventory'
import { JobView } from './pages/JobView'
import { Marketplace } from './pages/Marketplace'
import { fullTime, relativeTime } from './time'
import { ApprovalSecurity } from './ApprovalSecurity'
import { SessionToken } from './SessionToken'
import { Activity } from './pages/Activity'
import { Backlog } from './pages/Backlog'
import { Plugins } from './pages/Plugins'
import { Terminal, type RemoteTarget } from './pages/Terminal'
import { Vms } from './pages/Vms'
import { ACCENTS, useTheme, type ThemeMode } from './theme'
import { Badge, Button, Card, EmptyState, Input, PageHeader, toast } from './ui'

type View = ChatPageKey

/** Set once the first-run wizard finishes — or when inventory already
 * has content, which makes the wizard moot. */
const ONBOARDED_KEY = 'remotease.onboarded'

/** `primary` items live in the mobile bottom bar; the rest fold into the
 * "More" sheet. On wider screens every item shows in the sidebar. */
const NAV: { key: View; label: string; icon: IconName; primary?: boolean }[] = [
  { key: 'inventory', label: 'Inventory', icon: 'inventory', primary: true },
  { key: 'import', label: 'Import', icon: 'import' },
  { key: 'marketplace', label: 'Marketplace', icon: 'marketplace', primary: true },
  { key: 'dev', label: 'Dev', icon: 'dev' },
  { key: 'fleet', label: 'Fleet', icon: 'fleet', primary: true },
  { key: 'plugins', label: 'Plugins', icon: 'plugins' },
  { key: 'vms', label: 'Local VMs', icon: 'vms' },
  { key: 'jobs', label: 'Jobs', icon: 'jobs' },
  { key: 'terminal', label: 'Terminal', icon: 'terminal', primary: true },
  { key: 'activity', label: 'Activity', icon: 'activity' },
  { key: 'backlog', label: 'Backlog', icon: 'backlog' },
]

const MODES: { key: ThemeMode; label: string; icon: IconName }[] = [
  { key: 'system', label: 'Auto', icon: 'auto' },
  { key: 'light', label: 'Light', icon: 'sun' },
  { key: 'dark', label: 'Dark', icon: 'moon' },
]

/** Manifest shortcuts and deep links open the app on `/?view=<page>`. */
function initialView(): View {
  const v = new URLSearchParams(window.location.search).get('view')
  return NAV.some((n) => n.key === v) ? (v as View) : 'inventory'
}

const SIDEBAR_KEY = 'remotease.sidebar-collapsed'

function useOnline() {
  const [online, setOnline] = useState(() => navigator.onLine !== false)
  useEffect(() => {
    const on = () => setOnline(true)
    const off = () => setOnline(false)
    window.addEventListener('online', on)
    window.addEventListener('offline', off)
    return () => {
      window.removeEventListener('online', on)
      window.removeEventListener('offline', off)
    }
  }, [])
  return online
}


/** Token gate: the user pastes the token (`remotease token show`, or the
 * line `serve --print-token` prints) once and it lives in localStorage
 * afterwards. */
function TokenGate({ onReady }: { onReady: () => void }) {
  const [value, setValue] = useState('')
  const [checking, setChecking] = useState(false)
  const [error, setError] = useState<string | null>(null)

  async function submit(e: FormEvent) {
    e.preventDefault()
    const token = value.trim()
    if (!token || checking) return
    setChecking(true)
    setError(null)
    setToken(token)
    try {
      await api.capabilities()
      onReady()
    } catch (err) {
      clearToken()
      setError(
        err instanceof ApiError && err.status === 401
          ? 'That token was rejected — run `remotease token show` for the current one.'
          : 'Could not reach the remotease API.',
      )
    } finally {
      setChecking(false)
    }
  }
  return (
    <main className="token-gate">
      <div className="onboard">
      <Logo />
      <Card title="Sign in">
        <div className="stack">
          <p className="notice">
            Enter your session token. Run <code>remotease token show</code> in a terminal to see it.
          </p>
          <form onSubmit={submit} className="stack">
            <Input
              label="Session token"
              id="session-token"
              type="password"
              value={value}
              onChange={(e) => setValue(e.target.value)}
              error={error}
              autoFocus
            />
            <div className="actions">
              <Button variant="primary" type="submit" loading={checking} title="Verify the session token and sign in">
                {checking ? 'Checking…' : 'Connect'}
              </Button>
            </div>
          </form>
        </div>
      </Card>
      </div>
    </main>
  )
}

const JOB_TONE: Record<string, 'ok' | 'warn' | 'err' | 'info' | 'muted'> = {
  done: 'ok',
  failed: 'err',
  interrupted: 'err',
  awaiting: 'warn',
  running: 'info',
}

function Jobs({ onOpen }: { onOpen: (id: number) => void }) {
  const [jobs, setJobs] = useState<JobRow[] | null>(null)
  useEffect(() => {
    void api.listJobs().then(setJobs).catch(() => setJobs([]))
  }, [])
  if (jobs === null) return <p className="notice loading" role="status">Loading jobs…</p>
  if (jobs.length === 0)
    return (
      <EmptyState
        title="No jobs yet"
        hint="Jobs appear when you probe, install, or provision."
      />
    )
  return (
    <Card>
      <table className="inventory">
        <thead>
          <tr>
            <th scope="col">ID</th>
            <th scope="col">Capability</th>
            <th scope="col">State</th>
            <th scope="col">Actor</th>
            <th scope="col">When</th>
          </tr>
        </thead>
        <tbody>
          {jobs.map((j) => (
            <tr
              key={j.id}
              onClick={() => onOpen(j.id)}
              onKeyDown={(e) => {
                if (e.key === 'Enter' || e.key === ' ') {
                  e.preventDefault()
                  onOpen(j.id)
                }
              }}
              tabIndex={0}
              className="job-row"
            >
              <td>#{j.id}</td>
              <td>{j.capability}</td>
              <td>
                <Badge tone={JOB_TONE[j.state.state] ?? 'muted'}>
                  {j.state.state}
                </Badge>
              </td>
              <td>{j.actor}</td>
              <td title={fullTime(j.created_at)}>{relativeTime(j.created_at)}</td>
            </tr>
          ))}
        </tbody>
      </table>
    </Card>
  )
}

type Onboarded = 'checking' | 'needed' | 'done'

export function App() {
  const [ready, setReady] = useState(() => getToken() !== null)
  const [view, setView] = useState<View>(initialView)
  const [chatOpen, setChatOpen] = useState(false)
  const [jobId, setJobId] = useState<number | null>(null)
  const [shellTarget, setShellTarget] = useState<RemoteTarget | null>(null)
  const [fleetInitialBoxId, setFleetInitialBoxId] = useState<number | null>(null)
  // "Ask Remotease" nonce for the Terminal; `/?view=terminal&ask=1` (the
  // install shortcut) starts one on launch.
  const [askNonce, setAskNonce] = useState(() =>
    new URLSearchParams(window.location.search).get('ask') === '1' ? 1 : 0,
  )
  const [onboarded, setOnboarded] = useState<Onboarded>('checking')
  const [version, setVersion] = useState<VersionInfo | null>(null)
  const [update, setUpdate] = useState<UpdateCheck | null>(null)
  const [checkingUpdate, setCheckingUpdate] = useState(false)
  const [moreOpen, setMoreOpen] = useState(false)
  const [paletteOpen, setPaletteOpen] = useState(false)
  const [collapsed, setCollapsed] = useState(() => {
    try {
      return localStorage.getItem(SIDEBAR_KEY) === '1'
    } catch {
      return false
    }
  })
  const theme = useTheme()
  const online = useOnline()

  // One title per page: it shows in the window switcher and app history.
  useEffect(() => {
    const label = NAV.find((n) => n.key === view)?.label
    document.title = label ? `${label} · Remotease` : 'Remotease'
  }, [view])

  // Page changes cross-fade via the View Transitions API where it exists
  // (and the user hasn't asked for reduced motion); elsewhere it's a plain swap.
  const go = useCallback((next: View) => {
    setChatOpen(false)
    setMoreOpen(false)
    const reduce =
      typeof window.matchMedia === 'function' &&
      window.matchMedia('(prefers-reduced-motion: reduce)').matches
    const start = (
      document as Document & {
        startViewTransition?: (cb: () => void) => unknown
      }
    ).startViewTransition
    if (start && !reduce) start.call(document, () => flushSync(() => setView(next)))
    else setView(next)
    window.setTimeout(() => document.getElementById('app-main')?.focus(), 0)
  }, [])

  const closeChat = useCallback(() => {
    setChatOpen(false)
    window.setTimeout(
      () =>
        document
          .querySelector<HTMLButtonElement>('[data-magic-ai-trigger]')
          ?.focus(),
      0,
    )
  }, [])

  const toggleChat = useCallback(() => {
    if (chatOpen) {
      closeChat()
    } else {
      setMoreOpen(false)
      setChatOpen(true)
    }
  }, [chatOpen, closeChat])

  // Vms "Manage in Fleet": hand off to the Fleet page with that box
  // pre-selected rather than duplicating its GH-runner panel in Vms.
  const manageBoxInFleet = useCallback(
    (vpsId: number) => {
      setFleetInitialBoxId(vpsId)
      go('fleet')
    },
    [go],
  )

  // ⌘K / Ctrl+K opens the command palette from anywhere.
  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if ((e.metaKey || e.ctrlKey) && e.key.toLowerCase() === 'k') {
        e.preventDefault()
        setPaletteOpen((o) => !o)
      }
    }
    window.addEventListener('keydown', onKey)
    return () => window.removeEventListener('keydown', onKey)
  }, [])

  // Build identity for the sidebar footer — best-effort: a serve that
  // can't answer /api/version just leaves the footer bare.
  useEffect(() => {
    if (!ready) return
    let cancelled = false
    api
      .version()
      .then((v) => {
        if (!cancelled) setVersion(v)
      })
      .catch(() => {})
    return () => {
      cancelled = true
    }
  }, [ready])

  // First-run gate: with no onboarded flag, check whether there is
  // anything to manage — an empty inventory with no linked provider gets
  // the wizard; anything else (or an unreachable API, which must not
  // trap the user) goes straight to the app.
  useEffect(() => {
    if (!ready || onboarded !== 'checking') return
    if (localStorage.getItem(ONBOARDED_KEY) !== null) {
      setOnboarded('done')
      return
    }
    let cancelled = false
    ;(async () => {
      try {
        const [vps, providers] = await Promise.all([
          api.listVps(),
          api.listProviders(),
        ])
        if (cancelled) return
        if (
          needsOnboarding(
            vps.length,
            providers.filter((p) => p.linked).length,
          )
        ) {
          setOnboarded('needed')
        } else {
          localStorage.setItem(ONBOARDED_KEY, '1')
          setOnboarded('done')
        }
      } catch {
        if (!cancelled) setOnboarded('done')
      }
    })()
    return () => {
      cancelled = true
    }
  }, [ready, onboarded])

  if (!ready) {
    return <TokenGate onReady={() => setReady(true)} />
  }
  if (onboarded === 'checking') {
    return (
      <main className="token-gate">
        <p className="notice loading" role="status">Loading…</p>
      </main>
    )
  }
  if (onboarded === 'needed') {
    return (
      <Onboarding
        onDone={(dest: OnboardingDest) => {
          localStorage.setItem(ONBOARDED_KEY, '1')
          go(dest)
          setOnboarded('done')
        }}
      />
    )
  }

  const signOut = () => {
    clearToken()
    setReady(false)
  }

  const openJob = (id: number) => {
    setJobId(id)
    go('jobs')
  }

  // Fleet "Open shell": bind the terminal view to a remote shell on the
  // box — the POST carries vps_id so the CLI runs on the box.
  const openRemoteShell = (vpsId: number, cli: CliKind, boxName: string) => {
    setShellTarget({ vpsId, cli, boxName })
    go('terminal')
  }

  const askRemotease = () => {
    setShellTarget(null)
    setAskNonce((n) => n + 1)
    go('terminal')
  }

  // `update.check` verifies the signed release manifest server-side
  // before reporting — the UI only renders what came back verified.
  const checkForUpdates = async () => {
    setCheckingUpdate(true)
    try {
      const result = await api.checkUpdate()
      setUpdate(result)
      if (!result.update_available) toast('ok', 'Remotease is up to date')
    } catch (e) {
      setUpdate(null)
      toast(
        'err',
        e instanceof ApiError ? `Update check failed: ${e.message}` : 'Update check failed',
      )
    } finally {
      setCheckingUpdate(false)
    }
  }

  const toggleCollapsed = () => {
    setCollapsed((c) => {
      try {
        localStorage.setItem(SIDEBAR_KEY, c ? '0' : '1')
      } catch {
        /* ignore */
      }
      return !c
    })
  }

  const commands: PaletteCommand[] = [
    {
      id: 'ask-remotease',
      label: 'Ask Remotease… (start an operator session)',
      icon: 'terminal',
      run: askRemotease,
    },
    ...NAV.map((n) => ({
      id: `go-${n.key}`,
      label: `Go to ${n.label}`,
      icon: n.icon,
      run: () => {
        if (n.key !== 'jobs') setJobId(null)
        if (n.key === 'terminal') setShellTarget(null)
        go(n.key)
      },
    })),
    ...MODES.map((m) => ({
      id: `theme-${m.key}`,
      label: `Theme: ${m.label}`,
      icon: m.icon,
      run: () => theme.setMode(m.key),
    })),
    ...ACCENTS.map((a) => ({
      id: `accent-${a.key}`,
      label: `Accent: ${a.label}`,
      icon: 'palette' as IconName,
      run: () => theme.setAccent(a.key),
    })),
    {
      id: 'updates',
      label: 'Check for updates',
      icon: 'refresh',
      run: () => void checkForUpdates(),
    },
    { id: 'signout', label: 'Sign out', icon: 'signout', run: signOut },
  ]
  const pageLabel = NAV.find((item) => item.key === view)?.label ?? 'Remotease'

  return (
    <div
      className="app-shell"
      data-collapsed={collapsed || undefined}
      data-chat-open={chatOpen || undefined}
    >
      <a href="#app-main" className="skip-link">
        Skip to content
      </a>
      <aside className="app-sidebar" data-more={moreOpen || undefined}>
        <div className="app-brand-row">
          <Logo />
          <h1 className="app-brand">Remotease</h1>
        </div>
        <nav className="app-nav" aria-label="Primary">
          {NAV.map((n) => (
            <button
              key={n.key}
              className={[
                view === n.key ? 'active' : '',
                n.primary ? 'is-primary' : 'is-secondary',
              ]
                .filter(Boolean)
                .join(' ')}
              aria-current={view === n.key ? 'page' : undefined}
              onClick={() => {
                if (n.key !== 'jobs') setJobId(null)
                // A manual hop to Terminal drops any Fleet remote target
                // so it doesn't re-open a remote shell unprompted.
                if (n.key === 'terminal') setShellTarget(null)
                go(n.key)
              }}
            >
              <Icon name={n.icon} />
              <span className="nav-label">{n.label}</span>
            </button>
          ))}
          <button
            className="nav-more"
            aria-expanded={moreOpen}
            aria-controls="app-more"
            onClick={() => setMoreOpen((o) => !o)}
          >
            <Icon name="more" />
            <span className="nav-label">More</span>
          </button>
        </nav>
        <div className="app-sidebar-footer" id="app-more">
          <Button
            variant="ghost"
            size="sm"
            className="more-close"
            title="Close settings"
            aria-label="Close settings"
            onClick={() => setMoreOpen(false)}
          >
            <Icon name="close" />
          </Button>
          <div className="appearance" role="group" aria-label="Appearance">
            <div className="segmented">
              {MODES.map((m) => (
                <button
                  key={m.key}
                  type="button"
                  aria-pressed={theme.mode === m.key}
                  title={`${m.label} theme`}
                  onClick={() => theme.setMode(m.key)}
                >
                  <Icon name={m.icon} />
                  <span>{m.label}</span>
                </button>
              ))}
            </div>
            <div className="swatches">
              {ACCENTS.map((a) => (
                <button
                  key={a.key}
                  type="button"
                  className="swatch"
                  style={{ background: a.swatch }}
                  aria-pressed={theme.accent === a.key}
                  aria-label={`${a.label} accent`}
                  title={a.label}
                  onClick={() => theme.setAccent(a.key)}
                />
              ))}
            </div>
          </div>
          {version && (
            <p className="app-version notice">
              v{version.version} ({version.git_sha})
            </p>
          )}
          <Button
            variant="ghost"
            size="sm"
            title="Check the signed release manifest for a newer version"
            onClick={checkForUpdates}
            disabled={checkingUpdate}
          >
            {checkingUpdate ? 'Checking…' : 'Check for updates'}
          </Button>
          <InstallApp />
          <Button variant="ghost" size="sm" title="End this session and require the token again" onClick={signOut}>
            Sign out
          </Button>
        </div>
      </aside>
      {moreOpen && (
        <div
          className="more-scrim"
          aria-hidden="true"
          onClick={() => setMoreOpen(false)}
        />
      )}
      <div className="app-column">
        <header className="app-titlebar">
          <button
            type="button"
            className="titlebar-btn collapse-btn"
            aria-label={collapsed ? 'Expand sidebar' : 'Collapse sidebar'}
            onClick={toggleCollapsed}
          >
            <Icon name="sidebar" />
          </button>
          <button
            type="button"
            className="palette-trigger"
            onClick={() => setPaletteOpen(true)}
          >
            <Icon name="search" />
            <span className="palette-trigger-text">Jump to…</span>
            <kbd>⌘K</kbd>
          </button>
          <Button
            type="button"
            className="magic-ai-trigger"
            variant={chatOpen ? 'primary' : 'secondary'}
            size="sm"
            title={chatOpen ? 'Close Ask AI chat' : `Open Ask AI chat for ${pageLabel}`}
            aria-expanded={chatOpen}
            aria-controls="page-chat-panel"
            data-magic-ai-trigger
            onClick={toggleChat}
          >
            <Icon name="sparkles" />
            Ask AI
          </Button>
        </header>
        {!online && (
          <div className="offline-bar" role="status">
            You’re offline — Remotease will pick up again when you’re back.
          </div>
        )}
        <main className="app-main" id="app-main" tabIndex={-1}>
        {update?.update_available && (
          <div className="approval-banner" role="status">
            remotease v{update.latest_version} is available
            {update.artifact_for_os
              ? ` — ${update.artifact_for_os.name}`
              : ''}
          </div>
        )}
        {view === 'inventory' && <Inventory onOpenJob={openJob} onNavigate={go} />}
        {view === 'import' && <Import onImported={() => go('inventory')} />}
        {view === 'marketplace' && <Marketplace onOpenJob={openJob} />}
        {view === 'dev' && <Dev onOpenJob={openJob} />}
        {view === 'fleet' && (
          <Fleet
            onOpenJob={openJob}
            onOpenShell={openRemoteShell}
            initialVpsId={fleetInitialBoxId ?? undefined}
          />
        )}
        {view === 'plugins' && <Plugins onOpenJob={openJob} />}
        {view === 'vms' && <Vms onOpenJob={openJob} onManageInFleet={manageBoxInFleet} />}
        {view === 'jobs' &&
          (jobId !== null ? (
            <div className="stack">
              <div>
                <Button
                  variant="ghost"
                  size="sm"
                  title="Back to the full jobs list"
                  onClick={() => setJobId(null)}
                >
                  ← all jobs
                </Button>
              </div>
              <JobView jobId={jobId} />
            </div>
          ) : (
            <div className="stack">
              <PageHeader title="Jobs" subtitle="Everything Remotease has done on your behalf." />
              <ApprovalSecurity />
              <SessionToken />
              <Jobs onOpen={setJobId} />
            </div>
          ))}
        {view === 'terminal' && <Terminal remote={shellTarget} ask={askNonce} />}
        {view === 'activity' && <Activity onOpenJob={openJob} onAsk={askRemotease} />}
        {view === 'backlog' && <Backlog onAsk={askRemotease} />}
      </main>
      </div>
      {chatOpen && (
        <ChatPanel
          key={view}
          page={view}
          pageLabel={pageLabel}
          onClose={closeChat}
          onOpenJobs={() => {
            setJobId(null)
            go('jobs')
          }}
        />
      )}
      {paletteOpen && (
        <CommandPalette
          commands={commands}
          onClose={() => setPaletteOpen(false)}
        />
      )}
    </div>
  )
}
