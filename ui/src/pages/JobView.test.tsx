import { render, screen, waitFor } from '@testing-library/react'
import userEvent from '@testing-library/user-event'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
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

const runningJob = { ...awaitingJob, state: { state: 'running' } }
const doneJob = { ...awaitingJob, state: { state: 'done' } }

const NO_PASSKEY = { required: false, rp_id: 'localhost', origins: [], passkeys: [] }
const WITH_PASSKEY = {
  required: true,
  rp_id: 'localhost',
  origins: ['http://localhost:3000'],
  passkeys: [{ id: 1, algorithm: -7, label: 'Touch ID', created_at: 0, last_used_at: null }],
}
const APPROVE_OPTIONS = {
  challenge_id: 'ch-1',
  publicKey: {
    challenge: 'AAEC',
    rpId: 'localhost',
    allowCredentials: [{ type: 'public-key', id: 'BwcH' }],
    userVerification: 'required',
    timeout: 120000,
  },
}

/** Stand-in for a passkey prompt: resolves like a real assertion. */
function stubPasskeyPrompt(result: 'tap' | 'cancel') {
  const buf = (...b: number[]) => new Uint8Array(b).buffer
  const get = vi.fn(async () => {
    if (result === 'cancel') throw new DOMException('cancelled', 'NotAllowedError')
    return {
      rawId: buf(7, 7, 7),
      response: { clientDataJSON: buf(1), authenticatorData: buf(2), signature: buf(3) },
    }
  })
  vi.stubGlobal('navigator', { ...navigator, credentials: { get } })
  return get
}

describe('JobView', () => {
  beforeEach(() => {
    localStorage.clear()
    seedToken()
    MockWebSocket.install()
  })

  afterEach(() => {
    vi.unstubAllGlobals()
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
      'GET /api/passkeys': NO_PASSKEY,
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

  it('asks for a passkey tap and sends the assertion when one is required', async () => {
    const fetchMock = mockFetch({
      'GET /api/jobs/7': awaitingJob,
      'GET /api/passkeys': WITH_PASSKEY,
      'POST /api/passkeys/assert/options': APPROVE_OPTIONS,
      'POST /api/jobs/7/approve': { ok: true },
      'POST /api/ws-ticket': { ticket: 'ticket-1' },
    })
    const prompt = stubPasskeyPrompt('tap')
    const user = userEvent.setup()
    render(<JobView jobId={7} />)

    await user.click(await screen.findByRole('button', { name: /approve/i }))
    await waitFor(() => expect(prompt).toHaveBeenCalledTimes(1))
    const optionsCall = fetchMock.mock.calls.find(([url]) => url === '/api/passkeys/assert/options')
    expect(JSON.parse(String((optionsCall![1] as RequestInit).body))).toEqual({ purpose: 'approve', job_id: 7 })
    await waitFor(() => {
      const approve = fetchMock.mock.calls.find(([url]) => url === '/api/jobs/7/approve')
      expect(approve).toBeTruthy()
      const body = JSON.parse(String((approve![1] as RequestInit).body))
      expect(body.assertion).toEqual({
        challenge_id: 'ch-1',
        credential_id: 'BwcH',
        client_data_json: 'AQ',
        authenticator_data: 'Ag',
        signature: 'Aw',
      })
    })
  })

  it('explains a cancelled passkey prompt and does not approve', async () => {
    const fetchMock = mockFetch({
      'GET /api/jobs/7': awaitingJob,
      'GET /api/passkeys': WITH_PASSKEY,
      'POST /api/passkeys/assert/options': APPROVE_OPTIONS,
      'POST /api/ws-ticket': { ticket: 'ticket-1' },
    })
    stubPasskeyPrompt('cancel')
    const user = userEvent.setup()
    render(<JobView jobId={7} />)

    await user.click(await screen.findByRole('button', { name: /approve/i }))
    expect(await screen.findByText(/passkey prompt was cancelled/i)).toBeInTheDocument()
    expect(fetchMock.mock.calls.some(([url]) => url === '/api/jobs/7/approve')).toBe(false)
  })

  it('shows a Stop job button for a running job and cancels it on confirm', async () => {
    const fetchMock = mockFetch({
      'GET /api/jobs/7': runningJob,
      'POST /api/ws-ticket': { ticket: 'ticket-1' },
      'POST /api/jobs/7/cancel': { ok: true },
    })
    const user = userEvent.setup()
    render(<JobView jobId={7} />)

    const stopButton = await screen.findByRole('button', { name: /stop job/i })
    await user.click(stopButton)
    const confirmButton = await screen.findByRole('button', { name: /confirm/i })
    await user.click(confirmButton)

    await waitFor(() =>
      expect(
        fetchMock.mock.calls.some(
          ([url, init]) => url === '/api/jobs/7/cancel' && (init as RequestInit).method === 'POST',
        ),
      ).toBe(true),
    )
  })

  it('has no Stop job button once the job is done', async () => {
    mockFetch({
      'GET /api/jobs/7': doneJob,
      'POST /api/ws-ticket': { ticket: 'ticket-1' },
    })
    render(<JobView jobId={7} />)

    await screen.findByText(/job #7/i)
    expect(screen.queryByRole('button', { name: /stop job/i })).not.toBeInTheDocument()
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
