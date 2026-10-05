import { useEffect, useState, type FormEvent } from 'react'
import {
  api,
  ApiError,
  clearToken,
  getToken,
  setToken,
  type CliKind,
  type JobView as JobRow,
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
import { Button, Card, EmptyState, Input, PageHeader } from './ui'

type View =
  | 'inventory'
  | 'import'
  | 'marketplace'
  | 'dev'
  | 'fleet'
  | 'plugins'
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
            <th>ID</th>
            <th>Capability</th>
            <th>State</th>
            <th>Actor</th>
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

  return (
    <div className="app-shell">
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
          <InstallApp />
          <Button variant="ghost" size="sm" onClick={signOut}>
            Sign out
          </Button>
        </div>
      </aside>
      <main className="app-main">
        {view === 'inventory' && <Inventory onOpenJob={openJob} />}
        {view === 'import' && <Import onImported={() => setView('inventory')} />}
        {view === 'marketplace' && <Marketplace onOpenJob={openJob} />}
        {view === 'dev' && <Dev onOpenJob={openJob} />}
        {view === 'fleet' && (
          <Fleet onOpenJob={openJob} onOpenShell={openRemoteShell} />
        )}
        {view === 'plugins' && <Plugins />}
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
