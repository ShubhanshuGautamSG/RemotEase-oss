import { useEffect, useState, type FormEvent } from 'react'
import {
  api,
  ApiError,
  clearToken,
  getToken,
  setToken,
  type JobView as JobRow,
} from './api'
import { Dev } from './pages/Dev'
import { Import } from './pages/Import'
import { Inventory } from './pages/Inventory'
import { JobView } from './pages/JobView'
import { Marketplace } from './pages/Marketplace'
import { Terminal } from './pages/Terminal'

type View = 'inventory' | 'import' | 'marketplace' | 'dev' | 'jobs' | 'terminal'

const NAV: { key: View; label: string }[] = [
  { key: 'inventory', label: 'Inventory' },
  { key: 'import', label: 'Import' },
  { key: 'marketplace', label: 'Marketplace' },
  { key: 'dev', label: 'Dev' },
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
      <h1>Remotease</h1>
      <p>Enter the session token printed by <code>remotease serve --print-token</code>.</p>
      <form onSubmit={submit}>
        <label htmlFor="session-token">Session token</label>
        <input
          id="session-token"
          type="password"
          value={value}
          onChange={(e) => setValue(e.target.value)}
          autoFocus
        />
        <button type="submit" disabled={checking}>
          {checking ? 'Checking…' : 'Connect'}
        </button>
      </form>
      {error && <p role="alert" className="error">{error}</p>}
    </main>
  )
}

function Jobs({ onOpen }: { onOpen: (id: number) => void }) {
  const [jobs, setJobs] = useState<JobRow[] | null>(null)
  useEffect(() => {
    void api.listJobs().then(setJobs).catch(() => setJobs([]))
  }, [])
  if (jobs === null) return <p>Loading jobs…</p>
  if (jobs.length === 0) return <p>No jobs yet.</p>
  return (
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
          <tr key={j.id} onClick={() => onOpen(j.id)} className="job-row">
            <td>#{j.id}</td>
            <td>{j.capability}</td>
            <td>{j.state.state}</td>
            <td>{j.actor}</td>
          </tr>
        ))}
      </tbody>
    </table>
  )
}

export function App() {
  const [ready, setReady] = useState(() => getToken() !== null)
  const [view, setView] = useState<View>('inventory')
  const [jobId, setJobId] = useState<number | null>(null)

  if (!ready) {
    return <TokenGate onReady={() => setReady(true)} />
  }

  const signOut = () => {
    clearToken()
    setReady(false)
  }

  const openJob = (id: number) => {
    setJobId(id)
    setView('jobs')
  }

  return (
    <main className="app">
      <header>
        <h1>Remotease</h1>
        <nav>
          {NAV.map((n) => (
            <button
              key={n.key}
              className={view === n.key ? 'active' : ''}
              onClick={() => {
                if (n.key !== 'jobs') setJobId(null)
                setView(n.key)
              }}
            >
              {n.label}
            </button>
          ))}
          <button className="link" onClick={signOut}>
            Sign out
          </button>
        </nav>
      </header>
      {view === 'inventory' && <Inventory onOpenJob={openJob} />}
      {view === 'import' && <Import onImported={() => setView('inventory')} />}
      {view === 'marketplace' && <Marketplace onOpenJob={openJob} />}
      {view === 'dev' && <Dev onOpenJob={openJob} />}
      {view === 'jobs' &&
        (jobId !== null ? (
          <>
            <button className="link" onClick={() => setJobId(null)}>
              ← all jobs
            </button>
            <JobView jobId={jobId} />
          </>
        ) : (
          <Jobs onOpen={setJobId} />
        ))}
      {view === 'terminal' && <Terminal />}
    </main>
  )
}
