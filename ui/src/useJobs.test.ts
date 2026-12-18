import { describe, expect, it } from 'vitest'
import type { JobView } from './api'
import { jobTitle, sortJobs, waitingJobs } from './useJobs'

const job = (id: number, state: JobView['state'], summary?: string): JobView => ({
  id,
  capability: 'vps.harden',
  state,
  checkpoint: null,
  log_ref: null,
  actor: 'user',
  requires_approval: true,
  created_at: id,
  updated_at: id,
  steps: [],
  summary,
})

describe('job list helpers', () => {
  const list = [
    job(1, { state: 'awaiting', step: 'lockout' }),
    job(2, { state: 'done' }),
    job(3, { state: 'running' }),
    job(4, { state: 'awaiting', step: 'destroy' }),
  ]
  it('puts waiting jobs first, then newest first', () => {
    expect(sortJobs(list).map((j) => j.id)).toEqual([4, 1, 3, 2])
  })
  it('counts only jobs awaiting approval', () => {
    expect(waitingJobs(list).map((j) => j.id)).toEqual([4, 1])
    expect(waitingJobs(null)).toEqual([])
  })
  it('prefers the stored summary over the capability name', () => {
    expect(jobTitle(job(5, { state: 'done' }, 'Harden box web-1'))).toBe('Harden box web-1')
    expect(jobTitle(job(6, { state: 'done' }))).toBe('vps.harden')
  })
})
