import { render, screen, waitFor, within } from '@testing-library/react'
import userEvent from '@testing-library/user-event'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { MockWebSocket, mockFetch, seedToken } from '../test/mocks'
import { RecipeRunModal } from './RecipeRunModal'

const NO_PASSKEY = { required: false, rp_id: 'localhost', origins: [], passkeys: [] }

function jobRow(overrides: Record<string, unknown>) {
  return {
    id: 7,
    capability: 'util.gh_runner.setup',
    state: { state: 'running' },
    checkpoint: null,
    log_ref: null,
    actor: 'human',
    requires_approval: false,
    created_at: 0,
    updated_at: 0,
    steps: [],
    ...overrides,
  }
}

const PREVIEW_RESULT = {
  dry_run: true,
  recipe: 'gh_runner_setup',
  version: '1',
  checksum: 'deadbeef',
  steps: [
    { name: 'install', check: null, run: 'apt-get install -y curl', verify: null, destructive: false },
    { name: 'register', check: null, run: 'gh-runner config --url ***', verify: null, destructive: true },
  ],
}

describe('RecipeRunModal', () => {
  beforeEach(() => {
    localStorage.clear()
    seedToken()
    MockWebSocket.install()
  })

  afterEach(() => {
    vi.unstubAllGlobals()
  })

  it('previews steps, submits only on Run, showing live status as the job progresses', async () => {
    const preview = vi.fn(async () => 100)
    const submit = vi.fn(async () => 7)
    mockFetch({
      'GET /api/jobs/100': jobRow({ id: 100, state: { state: 'done' } }),
      'GET /api/jobs/100/result': { result: PREVIEW_RESULT },
      'GET /api/jobs/7': jobRow({ steps: [] }),
      'GET /api/jobs/7/result': { result: null },
      'GET /api/jobs/7/log': { lines: [] },
      'POST /api/ws-ticket': { ticket: 'ticket-1' },
    })

    render(
      <RecipeRunModal
        open
        onClose={() => {}}
        title="Set up GH runner on web-1"
        storageKey="gh_runner_setup:1:default"
        submit={submit}
        preview={preview}
      />,
    )

    // Preview's redacted run text seeds the rows before the real job exists.
    expect(await screen.findByText('apt-get install -y curl')).toBeInTheDocument()
    expect(screen.getByText('gh-runner config --url ***')).toBeInTheDocument()

    // Opening the dialog changed nothing: the user has to press Run.
    expect(submit).not.toHaveBeenCalled()
    expect(localStorage.getItem('gh_runner_setup:1:default')).toBeNull()
    await userEvent.setup().click(screen.getByRole('button', { name: 'Run' }))
    await waitFor(() => expect(submit).toHaveBeenCalledTimes(1))
    expect(localStorage.getItem('gh_runner_setup:1:default')).toBe('7')

    const installRow = screen.getByText('install').closest('li')!
    expect(within(installRow).getByText('pending')).toBeInTheDocument()

    await waitFor(() => expect(MockWebSocket.instances.length).toBeGreaterThan(0))
    MockWebSocket.instances[MockWebSocket.instances.length - 1].emitMessage({
      kind: 'step',
      name: 'install',
      status: 'running',
    })

    await waitFor(() => expect(within(installRow).getByText('running')).toBeInTheDocument())
  })

  it('reattaches to a previously tracked job id from localStorage instead of submitting again', async () => {
    localStorage.setItem('gh_runner_setup:1:default', '7')
    const preview = vi.fn(async () => 100)
    const submit = vi.fn(async () => 7)
    mockFetch({
      'GET /api/jobs/7': jobRow({ steps: [{ name: 'install', status: 'done' }] }),
      'GET /api/jobs/7/result': { result: null },
      'GET /api/jobs/7/log': { lines: [] },
      'POST /api/ws-ticket': { ticket: 'ticket-1' },
    })

    render(
      <RecipeRunModal
        open
        onClose={() => {}}
        title="Set up GH runner on web-1"
        storageKey="gh_runner_setup:1:default"
        submit={submit}
        preview={preview}
      />,
    )

    const row = await screen.findByText('install')
    expect(within(row.closest('li')!).getByText('done')).toBeInTheDocument()
    expect(preview).not.toHaveBeenCalled()
    expect(submit).not.toHaveBeenCalled()
  })

  it('shows an approval banner and approves through the existing passkey-aware flow', async () => {
    localStorage.setItem('gh_runner_setup:1:default', '7')
    const preview = vi.fn(async () => 100)
    const submit = vi.fn(async () => 7)
    const fetchMock = mockFetch({
      'GET /api/jobs/7': jobRow({ state: { state: 'awaiting', step: 'register' } }),
      'GET /api/jobs/7/result': { result: null },
      'GET /api/jobs/7/log': { lines: [] },
      'GET /api/passkeys': NO_PASSKEY,
      'POST /api/jobs/7/approve': { ok: true },
      'POST /api/ws-ticket': { ticket: 'ticket-1' },
    })
    const user = userEvent.setup()

    render(
      <RecipeRunModal
        open
        onClose={() => {}}
        title="Set up GH runner on web-1"
        storageKey="gh_runner_setup:1:default"
        submit={submit}
        preview={preview}
      />,
    )

    expect(await screen.findByText('Awaiting approval')).toBeInTheDocument()
    expect(screen.getByRole('alert')).toHaveTextContent('register')

    await user.click(screen.getByRole('button', { name: /approve/i }))
    await waitFor(() =>
      expect(
        fetchMock.mock.calls.some(
          ([url, init]) => url === '/api/jobs/7/approve' && (init as RequestInit).method === 'POST',
        ),
      ).toBe(true),
    )
  })

  it('Run again after a failure goes back to the preview and only resubmits on Run', async () => {
    localStorage.setItem('gh_runner_setup:1:default', '7')
    const preview = vi.fn(async () => 200)
    const submit = vi.fn(async () => 8)
    mockFetch({
      'GET /api/jobs/7': jobRow({ state: { state: 'failed', error: 'boom' } }),
      'GET /api/jobs/7/result': { result: null },
      'GET /api/jobs/7/log': { lines: [] },
      'GET /api/jobs/200': jobRow({ id: 200, state: { state: 'done' } }),
      'GET /api/jobs/200/result': { result: PREVIEW_RESULT },
      'GET /api/jobs/8': jobRow({ id: 8, steps: [] }),
      'GET /api/jobs/8/result': { result: null },
      'GET /api/jobs/8/log': { lines: [] },
      'POST /api/ws-ticket': { ticket: 'ticket-1' },
    })
    const user = userEvent.setup()

    render(
      <RecipeRunModal
        open
        onClose={() => {}}
        title="Set up GH runner on web-1"
        storageKey="gh_runner_setup:1:default"
        submit={submit}
        preview={preview}
      />,
    )

    await user.click(await screen.findByRole('button', { name: /run again/i }))
    expect(localStorage.getItem('gh_runner_setup:1:default')).toBeNull()
    await screen.findByText('apt-get install -y curl')
    expect(submit).not.toHaveBeenCalled()
    await user.click(screen.getByRole('button', { name: 'Run' }))

    await waitFor(() => expect(submit).toHaveBeenCalledTimes(1))
    expect(preview).toHaveBeenCalledTimes(1)
    expect(localStorage.getItem('gh_runner_setup:1:default')).toBe('8')
  })

  it.each([
    ['cancelled', /was stopped/],
    ['interrupted', /was interrupted/],
    ['done', /finished/],
  ])('offers Run again for a %s job instead of a dead dialog', async (state, note) => {
    localStorage.setItem('harden:1', '7')
    mockFetch({
      'GET /api/jobs/7': jobRow({ state: { state } }),
      'GET /api/jobs/7/result': { result: null },
      'GET /api/jobs/7/log': { lines: [] },
      'POST /api/ws-ticket': { ticket: 'ticket-1' },
    })
    render(
      <RecipeRunModal
        open
        onClose={() => {}}
        title="Harden web-1"
        storageKey="harden:1"
        submit={vi.fn(async () => 9)}
        preview={vi.fn(async () => 100)}
      />,
    )
    expect(await screen.findByText(note)).toBeInTheDocument()
    expect(screen.getByRole('button', { name: /run again/i })).toBeEnabled()
  })

  it('forgets a stored job that no longer exists and shows the preview', async () => {
    localStorage.setItem('harden:1', '7')
    const submit = vi.fn(async () => 9)
    mockFetch({
      'GET /api/jobs/100': jobRow({ id: 100, state: { state: 'done' } }),
      'GET /api/jobs/100/result': { result: PREVIEW_RESULT },
    })
    render(
      <RecipeRunModal
        open
        onClose={() => {}}
        title="Harden web-1"
        storageKey="harden:1"
        submit={submit}
        preview={vi.fn(async () => 100)}
      />,
    )
    expect(await screen.findByText('apt-get install -y curl')).toBeInTheDocument()
    expect(localStorage.getItem('harden:1')).toBeNull()
    expect(submit).not.toHaveBeenCalled()
  })

  it('says in plain words what runs now and what waits, and shows the warning', async () => {
    mockFetch({
      'GET /api/jobs/100': jobRow({ id: 100, state: { state: 'done' } }),
      'GET /api/jobs/100/result': { result: PREVIEW_RESULT },
    })
    render(
      <RecipeRunModal
        open
        onClose={() => {}}
        title="Harden web-1"
        storageKey="harden:1"
        submit={vi.fn(async () => 9)}
        preview={vi.fn(async () => 100)}
        intro={<p>Makes the box safer.</p>}
        warning="The firewall blocks everything except SSH."
        runLabel="Harden web-1"
      />,
    )
    expect(await screen.findByText(/These steps start right away, before any approval: install/)).toBeInTheDocument()
    expect(screen.getByText(/“register” waits for your approval/)).toBeInTheDocument()
    expect(screen.getByText('Makes the box safer.')).toBeInTheDocument()
    expect(screen.getByRole('alert')).toHaveTextContent('firewall blocks everything except SSH')
    expect(screen.getByRole('button', { name: 'Harden web-1' })).toBeEnabled()
    expect(screen.getByRole('button', { name: 'Cancel' })).toBeEnabled()
  })

  it('does not start a run if the preview cannot be built', async () => {
    const submit = vi.fn(async () => 9)
    mockFetch({
      'GET /api/jobs/100': jobRow({ id: 100, state: { state: 'failed', error: 'x' } }),
      'GET /api/jobs/100/result': { result: null },
    })
    render(
      <RecipeRunModal
        open
        onClose={() => {}}
        title="Harden web-1"
        storageKey="harden:1"
        submit={submit}
        preview={vi.fn(async () => 100)}
      />,
    )
    expect(await screen.findByText(/the preview failed: x/)).toBeInTheDocument()
    expect(screen.queryByRole('button', { name: 'Run' })).toBeNull()
    expect(submit).not.toHaveBeenCalled()
  })
})
