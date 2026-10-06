import { useEffect, useState, type FormEvent } from 'react'
import {
  api,
  ApiError,
  clearToken,
  getToken,
  setToken,
  type CliKind,
  type JobView as JobRow,
  type UpdateCheck,
  type VersionInfo,
} from './api'
import { InstallApp } from './InstallApp'
import { needsOnboarding, Onboarding, type OnboardingDest } from './Onboarding'
import { Dev } from './pages/Dev'
import { Fleet } from './pages/Fleet'
import { Import } from './pages/Import'
import { Inventory } from './pages/Inventory'
import { JobView } from './pages/JobView'
import { Marketplace } from './pages/Marketplace'
import { Plugins } from './pages/Plugins'
import { Terminal, type RemoteTarget } from './pages/Terminal'
import { Vms } from './pages/Vms'
import { Button, Card, EmptyState, Input, PageHeader } from './ui'

type View =
  | 'inventory'
  | 'import'
  | 'marketplace'
  | 'dev'
  | 'fleet'
  | 'plugins'
  | 'vms'
  | 'jobs'
  | 'terminal'

/** Set once the first-run wizard finishes — or when inventory already
 * has content, which makes the wizard moot. */
const ONBOARDED_KEY = 'remotease.onboarded'

const NAV: { key: View; label: string }[] = [
  { key: 'inventory', label: 'Inventory' },
  { key: 'import', label: 'Import' },
  { key: 'marketplace', label: 'Marketplace' },
  { key: 'dev', label: 'Dev' },
  { key: 'fleet', label: 'Fleet' },
  { key: 'plugins', label: 'Plugins' },
  { key: 'vms', label: 'Local VMs' },
  { key: 'jobs', label: 'Jobs' },
  { key: 'terminal', label: 'Terminal' },
]

/** Token gate: the serve prints `remotease serve --print-token`; the user
 * pastes it once and it lives in localStorage afterwards. */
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
          ? 'That token was rejected — check the token printed by `remotease serve`.'
          : 'Could not reach the remotease API.',
      )
    } finally {
      setChecking(false)
    }
  }
  return (
    <main className="token-gate">
      <Card title="Remotease">
        <div className="stack">
          <p className="notice">
            Enter the session token printed by{' '}
            <code>remotease serve --print-token</code>.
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
              <Button variant="primary" type="submit" loading={checking}>
                {checking ? 'Checking…' : 'Connect'}
              </Button>
            </div>
          </form>
        </div>
      </Card>
    </main>
  )
}

function Jobs({ onOpen }: { onOpen: (id: number) => void }) {
  const [jobs, setJobs] = useState<JobRow[] | null>(null)
  useEffect(() => {
    void api.listJobs().then(setJobs).catch(() => setJobs([]))
  }, [])
  if (jobs === null) return <p className="notice">Loading jobs…</p>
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
              <td>{j.state.state}</td>
              <td>{j.actor}</td>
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
  const [view, setView] = useState<View>('inventory')
  const [jobId, setJobId] = useState<number | null>(null)
  const [shellTarget, setShellTarget] = useState<RemoteTarget | null>(null)
  const [onboarded, setOnboarded] = useState<Onboarded>('checking')
  const [version, setVersion] = useState<VersionInfo | null>(null)
  const [update, setUpdate] = useState<UpdateCheck | null>(null)
  const [updateMsg, setUpdateMsg] = useState<string | null>(null)
  const [checkingUpdate, setCheckingUpdate] = useState(false)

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
        <p className="notice">Loading…</p>
      </main>
    )
  }
  if (onboarded === 'needed') {
    return (
      <Onboarding
        onDone={(dest: OnboardingDest) => {
          localStorage.setItem(ONBOARDED_KEY, '1')
          setView(dest)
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
    setView('jobs')
  }

  // Fleet "Open shell": bind the terminal view to a remote shell on the
  // box — the POST carries vps_id so the CLI runs on the box.
  const openRemoteShell = (vpsId: number, cli: CliKind, boxName: string) => {
    setShellTarget({ vpsId, cli, boxName })
    setView('terminal')
  }

  // `update.check` verifies the signed release manifest server-side
  // before reporting — the UI only renders what came back verified.
  const checkForUpdates = async () => {
    setCheckingUpdate(true)
    setUpdateMsg(null)
    try {
      const result = await api.checkUpdate()
      setUpdate(result)
      if (!result.update_available) setUpdateMsg('up to date')
    } catch (e) {
      setUpdate(null)
      setUpdateMsg(
        e instanceof ApiError ? `update check failed: ${e.message}` : 'update check failed',
      )
    } finally {
      setCheckingUpdate(false)
    }
  }

  return (
    <div className="app-shell">
      <a href="#app-main" className="skip-link">
        Skip to content
      </a>
      <aside className="app-sidebar">
        <h1 className="app-brand">Remotease</h1>
        <nav className="app-nav" aria-label="Primary">
          {NAV.map((n) => (
            <button
              key={n.key}
              className={view === n.key ? 'active' : ''}
              aria-current={view === n.key ? 'page' : undefined}
              onClick={() => {
                if (n.key !== 'jobs') setJobId(null)
                // A manual hop to Terminal drops any Fleet remote target
                // so it doesn't re-open a remote shell unprompted.
                if (n.key === 'terminal') setShellTarget(null)
                setView(n.key)
              }}
            >
              {n.label}
            </button>
          ))}
        </nav>
        <div className="app-sidebar-footer">
          {version && (
            <p className="app-version notice">
              v{version.version} ({version.git_sha})
            </p>
          )}
          <Button
            variant="ghost"
            size="sm"
            onClick={checkForUpdates}
            disabled={checkingUpdate}
          >
            {checkingUpdate ? 'Checking…' : 'Check for updates'}
          </Button>
          {updateMsg && (
            <p className="notice" role="status">
              {updateMsg}
            </p>
          )}
          <InstallApp />
          <Button variant="ghost" size="sm" onClick={signOut}>
            Sign out
          </Button>
        </div>
      </aside>
      <main className="app-main" id="app-main" tabIndex={-1}>
        {update?.update_available && (
          <div className="approval-banner" role="status">
            remotease v{update.latest_version} is available
            {update.artifact_for_os
              ? ` — ${update.artifact_for_os.name}`
              : ''}
          </div>
        )}
        {view === 'inventory' && <Inventory onOpenJob={openJob} />}
        {view === 'import' && <Import onImported={() => setView('inventory')} />}
        {view === 'marketplace' && <Marketplace onOpenJob={openJob} />}
        {view === 'dev' && <Dev onOpenJob={openJob} />}
        {view === 'fleet' && (
          <Fleet onOpenJob={openJob} onOpenShell={openRemoteShell} />
        )}
        {view === 'plugins' && <Plugins onOpenJob={openJob} />}
        {view === 'vms' && <Vms onOpenJob={openJob} />}
        {view === 'jobs' &&
          (jobId !== null ? (
            <div className="stack">
              <div>
                <Button
                  variant="ghost"
                  size="sm"
                  onClick={() => setJobId(null)}
                >
                  ← all jobs
                </Button>
              </div>
              <JobView jobId={jobId} />
            </div>
          ) : (
            <div className="stack">
              <PageHeader title="Jobs" />
              <Jobs onOpen={setJobId} />
            </div>
          ))}
        {view === 'terminal' && <Terminal remote={shellTarget} />}
      </main>
    </div>
  )
}
