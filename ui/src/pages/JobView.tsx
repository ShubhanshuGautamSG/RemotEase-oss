import { approveJob, passkeyErrorMessage } from '../passkeys'
import { useEffect, useRef, useState } from 'react'
import { ApiError, type DryRunResult, type JobView as JobRow } from '../api'
import { useJobStream } from '../hooks/useJobStream'
import { Button, Card, ErrorNote, PageHeader } from '../ui'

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
  const { job, logs, result, error, setError } = useJobStream(jobId)
  const [approving, setApproving] = useState(false)
  const logRef = useRef<HTMLPreElement>(null)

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
