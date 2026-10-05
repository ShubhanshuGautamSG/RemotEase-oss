import { useEffect, useRef, useState } from 'react'
import { ApiError, api, type DryRunResult, type JobEventFrame, type JobView as JobRow } from '../api'

const MAX_LOG_LINES = 2000

function isDryRunResult(v: unknown): v is DryRunResult {
  return (
    typeof v === 'object' &&
    v !== null &&
    (v as Record<string, unknown>).dry_run === true &&
    Array.isArray((v as Record<string, unknown>).steps)
  )
}

function stateLabel(job: JobRow): string {
  switch (job.state.state) {
    case 'awaiting':
      return `awaiting approval (${job.state.step})`
    case 'failed':
      return 'failed'
    default:
      return job.state.state
  }
}

/** Live job view: log stream over `WS /ws/jobs/{id}`, an approval banner at
 * destructive checkpoints, and the rendered-recipe preview a dry-run job
 * leaves in its stored result. */
export function JobView({ jobId }: { jobId: number }) {
  const [job, setJob] = useState<JobRow | null>(null)
  const [logs, setLogs] = useState<string[]>([])
  const [result, setResult] = useState<unknown>(null)
  const [error, setError] = useState<string | null>(null)
  const [approving, setApproving] = useState(false)
  const logRef = useRef<HTMLPreElement>(null)

  useEffect(() => {
    let closed = false
    const socket = api.jobSocket(jobId)
    socket.onmessage = async (ev) => {
      if (closed) return
      let frame: JobEventFrame
      try {
        frame = JSON.parse(String(ev.data)) as JobEventFrame
      } catch {
        return
      }
      switch (frame.kind) {
        case 'snapshot':
          setJob(frame.job)
          break
        case 'log':
          setLogs((prev) => [...prev, frame.line].slice(-MAX_LOG_LINES))
          break
        case 'state': {
          setJob((prev) => (prev ? { ...prev, state: frame.state } : prev))
          if (frame.state.state === 'done') {
            try {
              const r = await api.jobResult(jobId)
              if (!closed && r.result !== null) setResult(r.result)
            } catch {
              // a finished job may have no result — fine
            }
          }
          break
        }
        case 'error':
          setError(frame.message ?? frame.code)
          break
      }
    }
    api.getJob(jobId).then(setJob).catch((e) => {
      setError(e instanceof ApiError ? `${e.code}: ${e.message}` : String(e))
    })
    // A job that finished before this page opened keeps its result in
    // `result:<id>` — fetch it once so the preview renders without a stream.
    api.jobResult(jobId)
      .then((r) => {
        if (!closed && r.result !== null) setResult(r.result)
      })
      .catch(() => {})
    return () => {
      closed = true
      socket.close()
    }
  }, [jobId])

  useEffect(() => {
    const el = logRef.current
    if (el) el.scrollTop = el.scrollHeight
  }, [logs])

  async function approve() {
    if (!job) return
    setApproving(true)
    setError(null)
    try {
      await api.approveJob(job.id)
    } catch (e) {
      setError(e instanceof ApiError ? `${e.code}: ${e.message}` : String(e))
    } finally {
      setApproving(false)
    }
  }

  const dryRun = isDryRunResult(result) ? result : null

  return (
    <section>
      <h2>
        Job #{jobId}
        {job && <span className="job-meta"> {job.capability} — {stateLabel(job)}</span>}
      </h2>
      {error && (
        <p role="alert" className="error">
          {error}
        </p>
      )}
      {job?.state.state === 'awaiting' && (
        <div role="alert" className="approval-banner">
          <strong>Awaiting approval</strong> — the job is paused at the destructive
          step <code>{job.state.step}</code>.
          <button onClick={approve} disabled={approving}>
            {approving ? 'Approving…' : 'Approve'}
          </button>
        </div>
      )}
      {job?.state.state === 'failed' && (
        <p role="alert" className="error">
          Job failed: {job.state.error}
        </p>
      )}
      {dryRun && (
        <div className="recipe-preview">
          <h3>
            Recipe preview — {dryRun.recipe}@{dryRun.version}{' '}
            <span className="mono">({dryRun.checksum.slice(0, 12)})</span>
          </h3>
          <table>
            <thead>
              <tr>
                <th>Step</th>
                <th>Command</th>
                <th>Destructive</th>
              </tr>
            </thead>
            <tbody>
              {dryRun.steps.map((s) => (
                <tr key={s.name}>
                  <td>{s.name}</td>
                  <td>
                    <code>{s.run || '—'}</code>
                  </td>
                  <td>{s.destructive ? 'yes' : ''}</td>
                </tr>
              ))}
            </tbody>
          </table>
        </div>
      )}
      <pre ref={logRef} className="job-log" aria-label="job log">
        {logs.join('\n')}
      </pre>
    </section>
  )
}
