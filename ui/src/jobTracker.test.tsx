import { act, render, screen } from '@testing-library/react'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { seedToken } from './test/mocks'
import { JobRowStatus, JobTrackerProvider, TRACK_POLL_MS, useJobTracker } from './jobTracker'
import { Toaster } from './ui'

function Starter({ onSettled }: { onSettled: () => void }) {
  const { track } = useJobTracker()
  return (
    <button onClick={() => track(9, { key: 'row:1', label: 'Installing codex', onSettled })}>start</button>
  )
}

function jobBody(state: unknown) {
  return {
    id: 9, capability: 'clis.install', state, checkpoint: null, log_ref: null, actor: 'human',
    requires_approval: false, created_at: 0, updated_at: 0, steps: [],
  }
}

describe('job tracker', () => {
  beforeEach(() => {
    seedToken()
    vi.useFakeTimers({ shouldAdvanceTime: true })
  })
  afterEach(() => vi.useRealTimers())

  it('shows progress on the row, then a toast with a link and a refresh when it finishes', async () => {
    let state: unknown = { state: 'running' }
    vi.stubGlobal(
      'fetch',
      vi.fn(async () => new Response(JSON.stringify(jobBody(state)), { status: 200, headers: { 'content-type': 'application/json' } })),
    )
    const onSettled = vi.fn()
    const onOpenJob = vi.fn()
    render(
      <JobTrackerProvider onOpenJob={onOpenJob}>
        <Starter onSettled={onSettled} />
        <JobRowStatus rowKey="row:1" />
        <JobRowStatus rowKey="row:2" />
        <Toaster />
      </JobTrackerProvider>,
    )
    await act(async () => screen.getByText('start').click())
    expect(await screen.findByText(/Installing codex/)).toBeInTheDocument()
    expect(screen.getAllByText(/Installing codex/)).toHaveLength(1) // only the clicked row

    state = { state: 'done' }
    await act(async () => {
      await vi.advanceTimersByTimeAsync(TRACK_POLL_MS + 100)
    })
    expect(onSettled).toHaveBeenCalledTimes(1)
    expect(screen.queryByText(/Installing codex$/)).toBeNull()
    const link = await screen.findByRole('button', { name: 'Open job #9' })
    link.click()
    expect(onOpenJob).toHaveBeenCalledWith(9)
  })

  it('says so when a job waits for approval and when it fails', async () => {
    let state: unknown = { state: 'awaiting', step: 'remove' }
    vi.stubGlobal(
      'fetch',
      vi.fn(async () => new Response(JSON.stringify(jobBody(state)), { status: 200, headers: { 'content-type': 'application/json' } })),
    )
    render(
      <JobTrackerProvider onOpenJob={vi.fn()}>
        <Starter onSettled={vi.fn()} />
        <JobRowStatus rowKey="row:1" />
        <Toaster />
      </JobTrackerProvider>,
    )
    await act(async () => screen.getByText('start').click())
    expect(await screen.findByText(/waiting for your approval/)).toBeInTheDocument()
    state = { state: 'failed', error: 'npm exploded' }
    await act(async () => {
      await vi.advanceTimersByTimeAsync(TRACK_POLL_MS + 100)
    })
    expect(await screen.findByText(/failed: npm exploded/)).toBeInTheDocument()
  })
})
