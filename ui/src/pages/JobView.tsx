import { approveJob, passkeyErrorMessage } from '../passkeys'
import { useEffect, useRef, useState } from 'react'
import { ApiError, api, type DryRunResult, type JobEventFrame, type JobView as JobRow, errorText } from '../api'
import { Button, Card, ErrorNote, PageHeader } from '../ui'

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
    // The WS only carries lines emitted after subscribe, so anything the
    // job logged before this page opened — like the order details a
    // provision job writes before its `create` approval checkpoint — is
    // backfilled from the durable log. WS lines that arrive before the
    // fetch resolves are buffered and appended after it.
    let backlogReady = false
    let backlog: string[] | null = null
    const buffered: string[] = []
    let socket: WebSocket | null = null
    // The socket needs a single-use ticket minted first — an async hop,
    // so a socket that lands after teardown is closed instead of bound.
    // Subscribe BEFORE reading history: the stream only carries lines
    // emitted after subscribe, so fetching history first would leave a
    // gap (mint round trip included) where lines reach neither source.
    void (async () => {
      try {
        const s = await api.jobSocket(jobId)
        if (closed) {
          s.close()
          return
        }
        socket = s
        s.onmessage = async (ev) => {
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
              if (backlogReady) {
                setLogs((prev) => [...prev, frame.line].slice(-MAX_LOG_LINES))
              } else {
                buffered.push(frame.line)
              }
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
      } catch (e) {
        // A failed ticket mint (e.g. expired session) surfaces as an
        // error, not a silently dead stream.
        if (!closed) {
          setError(errorText(e))
        }
      }
      // History reads AFTER the socket is bound, so lines emitted during
      // the mint reach the buffered stream and lines before the fetch are
      // in the backlog — the overlap merge drops whatever sits in both.
      // On mint failure history still loads: the static log is better
      // than nothing.
      api
        .jobLog(jobId)
        .then((r) => {
          if (closed) return
          const hist = r.lines
          let overlap = 0
          for (let k = Math.min(hist.length, buffered.length); k > 0; k--) {
            if (hist.slice(-k).join('\n') === buffered.slice(0, k).join('\n')) {
              overlap = k
              break
            }
          }
          backlog = [...hist, ...buffered.slice(overlap)].slice(-MAX_LOG_LINES)
          backlogReady = true
          setLogs(backlog)
        })
        .catch(() => {
          // The backlog is best-effort: the live stream still shows new lines.
          backlogReady = true
          backlog = buffered.slice(-MAX_LOG_LINES)
          if (!closed && backlog.length > 0) setLogs(backlog)
        })
    })()
    api.getJob(jobId).then(setJob).catch((e) => {
      setError(errorText(e))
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
      socket?.close()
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
      // Uses a passkey tap when one is enrolled (see ApprovalSecurity).
      // Name the gate on screen, so a job that moved on can't be approved by this click.
      await approveJob(job.id, job.state.state === 'awaiting' ? job.state.step : undefined)
    } catch (e) {
      setError(e instanceof ApiError ? `${e.code}: ${e.message}` : passkeyErrorMessage(e))
    } finally {
      setApproving(false)
    }
  }

  const dryRun = isDryRunResult(result) ? result : null

  return (
    <div className="stack">
      <PageHeader
        title={
          <>
            Job #{jobId}
            {job && (
              <span className="job-meta" role="status">
                {' '}
                {job.capability} — {stateLabel(job)}
              </span>
            )}
          </>
        }
      />
      {error && (
        <ErrorNote message={error} onDismiss={() => setError(null)} />
      )}
      {job?.state.state === 'awaiting' && (
        <div role="alert" className="approval-banner">
          <strong>Awaiting approval</strong> — the job is paused at the destructive
          step <code>{job.state.step}</code>.
          <Button variant="primary" title="Approve this destructive step so the job continues" onClick={approve} loading={approving}>
            {approving ? 'Approving…' : 'Approve'}
          </Button>
        </div>
      )}
      {job?.state.state === 'failed' && (
        <p role="alert" className="error">
          Job failed: {job.state.error}
        </p>
      )}
      {dryRun && (
        <Card
          title={
            <>
              Recipe preview — {dryRun.recipe}@{dryRun.version}{' '}
              <span className="mono">({dryRun.checksum.slice(0, 12)})</span>
            </>
          }
        >
          <div className="recipe-preview">
            <table>
              <thead>
                <tr>
                  <th scope="col">Step</th>
                  <th scope="col">Command</th>
                  <th scope="col">Destructive</th>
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
        </Card>
      )}
      <pre
        ref={logRef}
        className="job-log"
        role="region"
        tabIndex={0}
        aria-label="job log"
        aria-live="off"
      >
        {logs.join('\n')}
      </pre>
    </div>
  )
}
