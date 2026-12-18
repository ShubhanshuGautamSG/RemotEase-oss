import { useCallback, useEffect, useRef, useState } from 'react'
import { api, type JobView } from './api'

/** How often the shell re-reads the job list. Short enough that a job
 * parking for approval shows up in the nav badge within a few seconds. */
export const JOBS_POLL_MS = 3000

export interface JobsFeed {
  /** `null` until the first answer arrives. */
  jobs: JobView[] | null
  /** Set while the last read failed; the previous list stays visible. */
  error: string | null
  refresh: () => Promise<void>
}

/** The job list, kept live: read on mount, then every few seconds while the
 * tab is visible (and immediately when it becomes visible again). */
export function useJobs(enabled = true): JobsFeed {
  const [jobs, setJobs] = useState<JobView[] | null>(null)
  const [error, setError] = useState<string | null>(null)
  const alive = useRef(true)

  const refresh = useCallback(async () => {
    try {
      const next = await api.listJobs()
      if (!alive.current) return
      setJobs(next)
      setError(null)
    } catch (e) {
      if (!alive.current) return
      setError(e instanceof Error ? e.message : 'could not load jobs')
    }
  }, [])

  useEffect(() => {
    alive.current = true
    if (!enabled) return
    void refresh()
    const tick = () => {
      if (document.visibilityState !== 'hidden') void refresh()
    }
    const timer = window.setInterval(tick, JOBS_POLL_MS)
    document.addEventListener('visibilitychange', tick)
    return () => {
      alive.current = false
      window.clearInterval(timer)
      document.removeEventListener('visibilitychange', tick)
    }
  }, [enabled, refresh])

  return { jobs, error, refresh }
}

/** Jobs paused at an approval gate, newest first. */
export function waitingJobs(jobs: JobView[] | null): JobView[] {
  return (jobs ?? [])
    .filter((j) => j.state.state === 'awaiting')
    .sort((a, b) => b.id - a.id)
}

/** Waiting-for-approval jobs first, then everything else, newest first. */
export function sortJobs(jobs: JobView[]): JobView[] {
  const rank = (j: JobView) => (j.state.state === 'awaiting' ? 0 : 1)
  return [...jobs].sort((a, b) => rank(a) - rank(b) || b.id - a.id)
}

/** What a job does, in plain words: the stored summary, else the capability. */
export function jobTitle(j: Pick<JobView, 'summary' | 'capability'>): string {
  return j.summary?.trim() || j.capability
}
