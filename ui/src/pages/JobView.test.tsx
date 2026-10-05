import { render, screen, waitFor } from '@testing-library/react'
import userEvent from '@testing-library/user-event'
import { beforeEach, describe, expect, it } from 'vitest'
import { MockWebSocket, mockFetch, seedToken } from '../test/mocks'
import { JobView } from './JobView'

const awaitingJob = {
  id: 7,
  capability: 'vps.harden',
  state: { state: 'awaiting', step: 'lockout' },
  checkpoint: 'lockout',
  log_ref: 'job-7.log',
  actor: 'human',
  requires_approval: true,
  created_at: 0,
  updated_at: 0,
}

describe('JobView', () => {
  beforeEach(() => {
    localStorage.clear()
    seedToken()
    MockWebSocket.install()
  })

  it('renders an awaiting-approval banner with an Approve button when the job awaits', async () => {
    mockFetch({
      'GET /api/jobs/7': awaitingJob,
      'POST /api/ws-ticket': { ticket: 'ticket-1' },
    })
    render(<JobView jobId={7} />)

    expect(await screen.findByText('Awaiting approval')).toBeInTheDocument()
    expect(screen.getByRole('alert')).toHaveTextContent('lockout')
    expect(screen.getByRole('button', { name: /approve/i })).toBeInTheDocument()
  })

  it('posts to /api/jobs/{id}/approve when Approve is clicked', async () => {
    const fetchMock = mockFetch({
      'GET /api/jobs/7': awaitingJob,
      'POST /api/jobs/7/approve': { ok: true },
      'POST /api/ws-ticket': { ticket: 'ticket-1' },
    })
    const user = userEvent.setup()
    render(<JobView jobId={7} />)

    await user.click(await screen.findByRole('button', { name: /approve/i }))
    await waitFor(() =>
      expect(
        fetchMock.mock.calls.some(
          ([url, init]) =>
            url === '/api/jobs/7/approve' && (init as RequestInit).method === 'POST',
        ),
      ).toBe(true),
    )
  })

  it('renders the rendered-recipe preview when a dry-run result is present', async () => {
    const doneJob = { ...awaitingJob, state: { state: 'done' } }
    mockFetch({
      'GET /api/jobs/7': doneJob,
      'POST /api/ws-ticket': { ticket: 'ticket-1' },
      'GET /api/jobs/7/result': {
        result: {
          dry_run: true,
          recipe: 'ubuntu-harden',
          version: '1',
          checksum: 'deadbeef',
          steps: [
            { name: 'create_user', check: null, run: 'useradd -m deploy', verify: null, destructive: false },
            { name: 'lockout', check: null, run: 'passwd -l root', verify: null, destructive: true },
          ],
        },
      },
    })
    render(<JobView jobId={7} />)

    expect(await screen.findByText(/recipe preview/i)).toBeInTheDocument()
    expect(screen.getByText('useradd -m deploy')).toBeInTheDocument()
  })
})
