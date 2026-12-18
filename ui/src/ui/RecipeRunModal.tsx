import { useEffect, useRef, useState, type ReactNode } from 'react'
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
  /** Plain words, shown above the steps before anything runs: what
   * pressing Run will do, and what still waits for approval. */
  intro?: ReactNode
  /** A consequence worth stopping for (e.g. a firewall change), shown in
   * a highlighted notice above the Run button. */
  warning?: ReactNode
  /** Label of the button that actually starts the job. */
  runLabel?: string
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
    if (job.state.state === 'failed') throw new Error(`the preview failed: ${job.state.error}`)
    if (job.state.state === 'cancelled' || job.state.state === 'interrupted') {
      throw new Error('the preview did not finish')
    }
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

/** Job states that will never change again. */
const TERMINAL = new Set(['done', 'failed', 'cancelled', 'interrupted'])

/** The sentence that tells the user which steps start immediately and
 * which wait for them — the part the old dialog left out. Job-level
 * steps with no command (`run: ''`) don't count as work. */
export function approvalSummary(steps: RenderedStep[]): string {
  const work = steps.filter((s) => s.run !== '' || s.destructive)
  const gated = work.filter((s) => s.destructive).map((s) => s.name)
  if (work.length === 0) return ''
  if (gated.length === 0) return 'Every step starts as soon as you start the run.'
  const firstGate = work.findIndex((s) => s.destructive)
  const now = work.slice(0, firstGate).map((s) => s.name)
  const wait = gated.map((n) => `“${n}”`).join(', ')
  return now.length > 0
    ? `These steps start right away, before any approval: ${now.join(', ')}. ${wait} waits for your approval and does nothing until you give it.`
    : `${wait} waits for your approval and does nothing until you give it.`
}

const ENDED: Record<string, string> = {
  done: 'This run finished.',
  cancelled: 'This run was stopped.',
  interrupted: 'This run was interrupted (the server restarted) — nothing is running now.',
}

/** The step list + approval banner + Run again / view-log controls for a
 * job that's actually been submitted. Split out so `useJobStream` is only
 * ever called with a real job id. */
function TrackedJob({
  jobId,
  preview,
  onRunAgain,
  onViewFullLog,
  onClose,
}: {
  jobId: number
  preview: RenderedStep[]
  onRunAgain: () => void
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
  const state = job?.state.state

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
      {state === 'awaiting' && job?.state.state === 'awaiting' && (
        <div role="alert" className="approval-banner">
          <strong>Awaiting approval</strong> — the job is paused at the destructive
          step <code>{job.state.step}</code>.
          <Button variant="primary" title="Approve this destructive step so the job continues" onClick={() => void approve()} loading={approving}>
            {approving ? 'Approving…' : 'Approve'}
          </Button>
        </div>
      )}
      {job?.state.state === 'failed' && (
        <p role="alert" className="error">
          Job failed: {job.state.error}
        </p>
      )}
      {state !== undefined && TERMINAL.has(state) && (
        <>
          {ENDED[state] && <p className="notice" role="status">{ENDED[state]}</p>}
          <Button
            variant="secondary"
            title="Go back to the preview; nothing runs until you press Run again"
            onClick={onRunAgain}
          >
            Run again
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

type Phase = 'loading' | 'preview' | 'tracked'

/**
 * Generic "preview, confirm, run and watch" dialog. Opening it never
 * changes anything: it shows the step list (from a dry run) with what
 * starts immediately and what waits for approval, and only the explicit
 * Run button submits the job. The submitted job's id is kept under
 * `storageKey` so closing and reopening reattaches to it; a stored id
 * whose job has ended — or no longer exists — is dropped, and "Run
 * again" goes back to the preview rather than straight into a new run.
 */
export function RecipeRunModal({
  open,
  onClose,
  title,
  storageKey,
  submit,
  preview,
  onViewFullLog,
  intro,
  warning,
  runLabel = 'Run',
}: RecipeRunModalProps) {
  const [phase, setPhase] = useState<Phase>('loading')
  const [trackedJobId, setTrackedJobId] = useState<number | null>(null)
  const [steps, setSteps] = useState<RenderedStep[]>([])
  const [startError, setStartError] = useState<string | null>(null)
  const [submitting, setSubmitting] = useState(false)
  // Generation of the latest open/rerun — a slower earlier load must not
  // overwrite a newer one, or land after the dialog closed.
  const genRef = useRef(0)

  async function loadPreview(gen: number) {
    setPhase('loading')
    setStartError(null)
    try {
      const previewId = await preview()
      const rendered = await previewSteps(previewId)
      if (gen !== genRef.current) return
      setSteps(rendered)
      if (rendered.length === 0) setStartError('Could not build a preview of this run, so nothing was started.')
      setPhase('preview')
    } catch (e) {
      if (gen !== genRef.current) return
      setStartError(errorText(e))
      setPhase('preview')
      setSteps([])
    }
  }

  useEffect(() => {
    if (!open) return
    const gen = ++genRef.current
    setTrackedJobId(null)
    const stored = localStorage.getItem(storageKey)
    const storedId = stored !== null ? Number(stored) : NaN
    if (Number.isNaN(storedId)) {
      void loadPreview(gen)
    } else {
      setPhase('loading')
      api
        .getJob(storedId)
        .then(() => {
          if (gen !== genRef.current) return
          setTrackedJobId(storedId)
          setPhase('tracked')
        })
        .catch((e) => {
          if (gen !== genRef.current) return
          if (e instanceof ApiError && e.status === 404) {
            // The job is gone (data dir replaced or restored): forget it.
            localStorage.removeItem(storageKey)
            void loadPreview(gen)
          } else {
            // Can't tell — show the job view, which reports the error itself.
            setTrackedJobId(storedId)
            setPhase('tracked')
          }
        })
    }
    return () => {
      genRef.current += 1
    }
    // eslint-disable-next-line react-hooks/exhaustive-deps -- preview/submit
    // are caller-provided callbacks, not reactive deps; re-running on open.
  }, [open, storageKey])

  async function run() {
    if (submitting) return
    setSubmitting(true)
    setStartError(null)
    const gen = genRef.current
    try {
      const jobId = await submit()
      if (gen !== genRef.current) return
      localStorage.setItem(storageKey, String(jobId))
      setTrackedJobId(jobId)
      setPhase('tracked')
    } catch (e) {
      if (gen === genRef.current) setStartError(errorText(e))
    } finally {
      setSubmitting(false)
    }
  }

  function runAgain() {
    localStorage.removeItem(storageKey)
    setTrackedJobId(null)
    setSteps([])
    void loadPreview(++genRef.current)
  }

  if (!open) return null

  const summary = approvalSummary(steps)

  return (
    <Dialog label={title} onClose={onClose}>
      <h3>{title}</h3>
      {startError && <ErrorNote message={startError} onDismiss={() => setStartError(null)} />}
      {phase === 'loading' && <p className="notice loading" role="status">Preparing the preview…</p>}
      {phase === 'preview' && (
        <>
          {intro && <div className="recipe-run-intro">{intro}</div>}
          {summary && <p className="notice">{summary}</p>}
          {warning && (
            <div className="approval-banner" role="alert">
              <span>{warning}</span>
            </div>
          )}
          <div className="actions">
            {steps.length > 0 ? (
              <Button
                variant="primary"
                loading={submitting}
                title="Start this run — nothing has changed on the box yet"
                onClick={() => void run()}
              >
                {submitting ? 'Starting…' : runLabel}
              </Button>
            ) : (
              <Button
                variant="primary"
                title="Load the preview again"
                onClick={() => void loadPreview(++genRef.current)}
              >
                Try again
              </Button>
            )}
          </div>
          {steps.length > 0 && (
            <details className="recipe-run-details">
              <summary>
                Show the {steps.filter((s) => s.run).length} commands that would run
              </summary>
              <ul className="recipe-run-steps">
                {steps.map((s) => (
                  <li key={s.name} className="recipe-run-step">
                    <div className="recipe-run-step-head">
                      <span>{s.name}</span>
                      {s.destructive ? (
                        <Badge tone="warn">waits for your approval</Badge>
                      ) : s.run ? (
                        <Badge tone="muted">runs right away</Badge>
                      ) : null}
                    </div>
                    {s.run && <code>{s.run}</code>}
                  </li>
                ))}
              </ul>
            </details>
          )}
        </>
      )}
      {phase === 'tracked' && trackedJobId !== null && (
        <TrackedJob
          jobId={trackedJobId}
          preview={steps}
          onRunAgain={runAgain}
          onViewFullLog={onViewFullLog}
          onClose={onClose}
        />
      )}
      <div className="actions">
        <Button
          title={
            phase === 'tracked'
              ? 'Close this dialog; the job keeps running'
              : 'Close this dialog without running anything'
          }
          onClick={onClose}
        >
          {phase === 'tracked' ? 'Close' : 'Cancel'}
        </Button>
      </div>
    </Dialog>
  )
}
