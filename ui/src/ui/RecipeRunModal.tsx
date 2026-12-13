import { useEffect, useRef, useState } from 'react'
import { approveJob, passkeyErrorMessage } from '../passkeys'
import {
  ApiError,
  api,
  errorText,
  type DryRunResult,
  type RenderedStep,
  type StepState,
} from '../api'
import { useJobStream } from '../hooks/useJobStream'
import { Badge } from './Badge'
import { Button } from './Button'
import { Dialog } from './Dialog'
import { ErrorNote } from './ErrorNote'

export interface RecipeRunModalProps {
  open: boolean
  onClose: () => void
  /** Human label for the modal title, e.g. "Set up GH runner on web-1". */
  title: string
  /** localStorage key uniquely identifying the target, e.g.
   * `gh_runner_setup:${vpsId}:default`. */
  storageKey: string
  /** POST the real capability call (dry_run omitted/false) → job id. */
  submit: () => Promise<number>
  /** POST the same call with dry_run: true → job id (a near-instant,
   * non-gated job whose result is the step preview). */
  preview: () => Promise<number>
  /** Optional: open the full Jobs page for this job instead of staying in
   * the modal. */
  onViewFullLog?: (jobId: number) => void
}

function isDryRunResult(v: unknown): v is DryRunResult {
  return (
    typeof v === 'object' &&
    v !== null &&
    (v as Record<string, unknown>).dry_run === true &&
    Array.isArray((v as Record<string, unknown>).steps)
  )
}

function sleep(ms: number): Promise<void> {
  return new Promise((resolve) => setTimeout(resolve, ms))
}

/** Poll a (near-instant, non-gated) preview job until it's `done`, then
 * read its rendered step list from the stored result. Capped so a preview
 * job that somehow never finishes doesn't poll forever. */
async function previewSteps(previewId: number): Promise<RenderedStep[]> {
  for (let attempt = 0; attempt < 20; attempt++) {
    const job = await api.getJob(previewId)
    if (job.state.state === 'done') break
    if (attempt < 19) await sleep(300)
  }
  const { result } = await api.jobResult(previewId)
  return isDryRunResult(result) ? result.steps : []
}

type DisplayStatus = 'pending' | StepState['status']

interface DisplayStep {
  name: string
  run: string
  status: DisplayStatus
}

/** Start from the preview's static step list (names + redacted `run`
 * text) and overlay the live job's steps on top — a step present in
 * `liveSteps` wins its status; a preview-only entry shows as `pending`.
 * Any live step with no preview counterpart (e.g. reattaching to a job
 * tracked from a previous session, where this session never ran its own
 * preview) is appended with no `run` text rather than dropped. */
function mergeSteps(preview: RenderedStep[], liveSteps: StepState[] | undefined): DisplayStep[] {
  const live = liveSteps ?? []
  const rows = preview.map((p): DisplayStep => {
    const match = live.find((s) => s.name === p.name)
    return { name: p.name, run: p.run, status: match?.status ?? 'pending' }
  })
  for (const s of live) {
    if (!preview.some((p) => p.name === s.name)) {
      rows.push({ name: s.name, run: '', status: s.status })
    }
  }
  return rows
}

function statusBadge(status: DisplayStatus) {
  switch (status) {
    case 'pending':
      return <Badge tone="muted">pending</Badge>
    case 'running':
      return <Badge tone="ok">running</Badge>
    case 'skipped':
      return <Badge tone="muted">already applied</Badge>
    case 'done':
      return <Badge tone="ok">done</Badge>
    case 'failed':
      return <Badge tone="err">failed</Badge>
  }
}

/** The step list + approval banner + Retry/view-log controls for a job
 * that's actually been submitted. Split out so `useJobStream` is only
 * ever called with a real job id — the parent renders this conditionally
 * instead of calling the hook with a sentinel id. */
function TrackedJob({
  jobId,
  preview,
  onRetry,
  onViewFullLog,
  onClose,
}: {
  jobId: number
  preview: RenderedStep[]
  onRetry: () => void
  onViewFullLog?: (jobId: number) => void
  onClose: () => void
}) {
  const { job, error, setError } = useJobStream(jobId)
  const [approving, setApproving] = useState(false)

  async function approve() {
    if (!job) return
    setApproving(true)
    setError(null)
    try {
      await approveJob(job.id, job.state.state === 'awaiting' ? job.state.step : undefined)
    } catch (e) {
      setError(e instanceof ApiError ? `${e.code}: ${e.message}` : passkeyErrorMessage(e))
    } finally {
      setApproving(false)
    }
  }

  const rows = mergeSteps(preview, job?.steps)

  return (
    <>
      {error && <ErrorNote message={error} onDismiss={() => setError(null)} />}
      <ul className="recipe-run-steps">
        {rows.map((s) => (
          <li key={s.name} className="recipe-run-step">
            <div className="recipe-run-step-head">
              <span>{s.name}</span>
              {statusBadge(s.status)}
            </div>
            {s.run && <code>{s.run}</code>}
          </li>
        ))}
      </ul>
      {job?.state.state === 'awaiting' && (
        <div role="alert" className="approval-banner">
          <strong>Awaiting approval</strong> — the job is paused at the destructive
          step <code>{job.state.step}</code>.
          <Button variant="primary" title="Approve this destructive step so the job continues" onClick={() => void approve()} loading={approving}>
            {approving ? 'Approving…' : 'Approve'}
          </Button>
        </div>
      )}
      {job?.state.state === 'failed' && (
        <>
          <p role="alert" className="error">
            Job failed: {job.state.error}
          </p>
          <Button
            variant="secondary"
            title="Resubmit this run — already-completed steps report as already applied, not re-run"
            onClick={onRetry}
          >
            Retry
          </Button>
        </>
      )}
      {onViewFullLog && (
        <div className="actions">
          <Button
            variant="ghost"
            title="Open the full job log on the Jobs page"
            onClick={() => {
              onClose()
              onViewFullLog(jobId)
            }}
          >
            View full log →
          </Button>
        </div>
      )}
    </>
  )
}

/**
 * Generic "run a recipe and watch its steps" modal. On open, either
 * reattaches to a job already tracked under `storageKey` (closing never
 * forgets it) or previews the step list and submits a fresh job, storing
 * its id so a later reopen reattaches instead of resubmitting. See spec
 * §4.2 for the full behavior contract.
 */
export function RecipeRunModal({
  open,
  onClose,
  title,
  storageKey,
  submit,
  preview,
  onViewFullLog,
}: RecipeRunModalProps) {
  const [trackedJobId, setTrackedJobId] = useState<number | null>(null)
  const [steps, setSteps] = useState<RenderedStep[]>([])
  const [startError, setStartError] = useState<string | null>(null)
  // Guards against a double-fire of the effect below (React may re-run
  // effects, e.g. under StrictMode) submitting the same job twice — the
  // same generation-ref idea `Fleet.tsx`'s `recordReqRef` uses, applied
  // to "has a submit for this storageKey already started" instead of "is
  // this response still the latest one".
  const startedRef = useRef<string | null>(null)

  async function previewThenSubmit(cancelledRef: { current: boolean }) {
    try {
      const previewId = await preview()
      const renderedSteps = await previewSteps(previewId)
      if (cancelledRef.current) return
      setSteps(renderedSteps)
      const jobId = await submit()
      if (cancelledRef.current) return
      localStorage.setItem(storageKey, String(jobId))
      setTrackedJobId(jobId)
    } catch (e) {
      if (!cancelledRef.current) setStartError(errorText(e))
    } finally {
      if (startedRef.current === storageKey) startedRef.current = null
    }
  }

  useEffect(() => {
    if (!open) return
    const stored = localStorage.getItem(storageKey)
    const storedId = stored !== null ? Number(stored) : NaN
    if (!Number.isNaN(storedId)) {
      setTrackedJobId(storedId)
      return
    }
    if (startedRef.current === storageKey) return
    startedRef.current = storageKey
    const cancelledRef = { current: false }
    void previewThenSubmit(cancelledRef)
    return () => {
      cancelledRef.current = true
    }
    // eslint-disable-next-line react-hooks/exhaustive-deps -- preview/submit
    // are caller-provided callbacks, not reactive deps; re-running on open.
  }, [open, storageKey])

  function retry() {
    localStorage.removeItem(storageKey)
    setTrackedJobId(null)
    setSteps([])
    setStartError(null)
    startedRef.current = storageKey
    void previewThenSubmit({ current: false })
  }

  if (!open) return null

  return (
    <Dialog label={title} onClose={onClose}>
      <h3>{title}</h3>
      {startError && <ErrorNote message={startError} onDismiss={() => setStartError(null)} />}
      {trackedJobId === null ? (
        <p>Preparing…</p>
      ) : (
        <TrackedJob
          jobId={trackedJobId}
          preview={steps}
          onRetry={retry}
          onViewFullLog={onViewFullLog}
          onClose={onClose}
        />
      )}
      <div className="actions">
        <Button title="Close this dialog; the job keeps running" onClick={onClose}>
          Close
        </Button>
      </div>
    </Dialog>
  )
}
