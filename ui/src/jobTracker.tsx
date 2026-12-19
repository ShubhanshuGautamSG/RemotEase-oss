import {
  createContext,
  useCallback,
  useContext,
  useEffect,
  useMemo,
  useRef,
  useState,
  type ReactNode,
} from 'react'
import { api, type JobView } from './api'
import { Button, Spinner, toast } from './ui'

/** How often a tracked job is re-read. */
export const TRACK_POLL_MS = 1500

const SETTLED = new Set(['done', 'failed', 'cancelled', 'interrupted'])

export interface TrackOptions {
  /** Where this job's progress shows (a row key such as `fleet:3:codex`). */
  key: string
  /** Present participle, e.g. "Installing codex". */
  label: string
  /** Called once the job reaches a final state — refresh the page here. */
  onSettled?: (job: JobView) => void
}

export interface TrackedJob {
  id: number
  key: string
  label: string
  job: JobView | null
}

interface Tracker {
  track: (jobId: number, opts: TrackOptions) => void
  /** Jobs still in flight for a row key. */
  active: (key: string) => TrackedJob[]
  openJob: (jobId: number) => void
}

const NOOP: Tracker = { track: () => {}, active: () => [], openJob: () => {} }
const Ctx = createContext<Tracker>(NOOP)

function settledMessage(label: string, job: JobView): { kind: 'ok' | 'err' | 'info'; text: string } {
  const verb = label.replace(/^(\w+)ing\b/, (_, w: string) => `${w}ing`)
  switch (job.state.state) {
    case 'done':
      return { kind: 'ok', text: `${verb} — finished` }
    case 'failed':
      return { kind: 'err', text: `${verb} — failed: ${job.state.error}` }
    case 'cancelled':
      return { kind: 'info', text: `${verb} — stopped` }
    default:
      return { kind: 'err', text: `${verb} — interrupted (the server restarted); try again` }
  }
}

/** One shared "job in progress" pattern: pages submit a job and `track` it;
 * the row that asked shows live progress, a toast with a link reports the
 * outcome, and `onSettled` refreshes whatever the job changed. */
export function JobTrackerProvider({
  onOpenJob,
  children,
}: {
  onOpenJob: (jobId: number) => void
  children: ReactNode
}) {
  const [tracked, setTracked] = useState<TrackedJob[]>([])
  const callbacks = useRef(new Map<number, TrackOptions>())
  const openRef = useRef(onOpenJob)
  openRef.current = onOpenJob

  const track = useCallback((jobId: number, opts: TrackOptions) => {
    callbacks.current.set(jobId, opts)
    setTracked((cur) =>
      cur.some((t) => t.id === jobId)
        ? cur
        : [...cur, { id: jobId, key: opts.key, label: opts.label, job: null }],
    )
  }, [])

  const pending = tracked.length > 0
  useEffect(() => {
    if (!pending) return
    let alive = true
    const tick = async () => {
      const ids = [...callbacks.current.keys()]
      for (const id of ids) {
        let job: JobView
        try {
          job = await api.getJob(id)
        } catch {
          continue // transient; try again next tick
        }
        if (!alive) return
        const opts = callbacks.current.get(id)
        if (!opts) continue
        if (SETTLED.has(job.state.state)) {
          callbacks.current.delete(id)
          setTracked((cur) => cur.filter((t) => t.id !== id))
          const m = settledMessage(opts.label, job)
          toast(m.kind, m.text, { label: `Open job #${id}`, onClick: () => openRef.current(id) })
          opts.onSettled?.(job)
        } else {
          setTracked((cur) => cur.map((t) => (t.id === id ? { ...t, job } : t)))
        }
      }
    }
    const timer = window.setInterval(() => void tick(), TRACK_POLL_MS)
    void tick()
    return () => {
      alive = false
      window.clearInterval(timer)
    }
  }, [pending])

  const value = useMemo<Tracker>(
    () => ({
      track,
      active: (key) => tracked.filter((t) => t.key === key),
      openJob: (id) => openRef.current(id),
    }),
    [track, tracked],
  )
  return <Ctx.Provider value={value}>{children}</Ctx.Provider>
}

export function useJobTracker(): Tracker {
  return useContext(Ctx)
}

/** Inline progress for the row that started a job: a spinner, what is
 * happening, and a link to the full job. Renders nothing when idle. */
export function JobRowStatus({ rowKey }: { rowKey: string }) {
  const { active, openJob } = useContext(Ctx)
  const jobs = active(rowKey)
  if (jobs.length === 0) return null
  return (
    <div className="job-row-status" role="status">
      {jobs.map((t) => {
        const state = t.job?.state.state
        const waiting = state === 'awaiting'
        return (
          <span key={t.id} className="job-row-status-item">
            {waiting ? null : <Spinner size={12} />}{' '}
            {t.label}
            {waiting ? ' — waiting for your approval' : state === 'running' ? '…' : ' — starting…'}{' '}
            <Button
              variant="ghost"
              size="sm"
              title={`Open job #${t.id} to see its log${waiting ? ' and approve it' : ''}`}
              onClick={() => openJob(t.id)}
            >
              {waiting ? 'Review' : `job #${t.id}`}
            </Button>
          </span>
        )
      })}
    </div>
  )
}
