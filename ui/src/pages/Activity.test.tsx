import { render, screen } from '@testing-library/react'
import userEvent from '@testing-library/user-event'
import { beforeEach, describe, expect, it, vi } from 'vitest'
import { seedToken } from '../test/mocks'
import { Activity, who } from './Activity'

const NOTE = {
  id: 1,
  ts: 1_760_000_000,
  actor: 'agent:01J8Z3Y2K9X4M5N6P7Q8R9S0TV',
  summary: 'Installed codex on staging',
  job_ids: [12],
  outcome: 'done',
}

const CALL = {
  id: 5,
  ts: 1_760_000_000,
  actor: 'human',
  capability: 'clis.install',
  outcome: 'error:permission_denied',
}

function mockActivity(notes: unknown[] = [NOTE], calls: unknown[] = [CALL]) {
  const fn = vi.fn(async (input: RequestInfo | URL) => {
    const cap = String(input).replace('/api/cap/', '')
    const body =
      cap === 'audit.list' ? { notes, calls } : { code: 'not_found' }
    return new Response(JSON.stringify(body), {
      status: cap === 'audit.list' ? 200 : 404,
      headers: { 'content-type': 'application/json' },
    })
  })
  vi.stubGlobal('fetch', fn)
  return fn
}

describe('Activity', () => {
  beforeEach(() => {
    seedToken()
  })

  it('names actors in plain words', () => {
    expect(who('human')).toBe('You')
    expect(who('agent:01J8Z3Y2K9X4M5N6P7Q8R9S0TV')).toBe('Operator · r9s0tv')
  })

  it('shows operator notes with a link to their job', async () => {
    mockActivity()
    const onOpenJob = vi.fn()
    const user = userEvent.setup()
    render(<Activity onOpenJob={onOpenJob} />)
    expect(await screen.findByText('Installed codex on staging')).toBeInTheDocument()
    expect(screen.getByText('Done')).toBeInTheDocument()
    await user.click(screen.getByRole('button', { name: 'View job #12' }))
    expect(onOpenJob).toHaveBeenCalledWith(12)
  })

  it('lists every call with its result', async () => {
    mockActivity()
    const user = userEvent.setup()
    render(<Activity />)
    await screen.findByText('Installed codex on staging')
    await user.click(screen.getByRole('button', { name: 'Every call' }))
    expect(screen.getByText('clis.install')).toBeInTheDocument()
    expect(screen.getByText('permission_denied')).toBeInTheDocument()
    expect(screen.getByText('You')).toBeInTheDocument()
  })

  it('explains how notes arrive when empty', async () => {
    mockActivity([], [])
    render(<Activity />)
    expect(await screen.findByText('Nothing recorded yet')).toBeInTheDocument()
  })
})
