import { render, screen, waitFor, within } from '@testing-library/react'
import userEvent from '@testing-library/user-event'
import { beforeEach, describe, expect, it, vi } from 'vitest'
import { MockWebSocket, seedToken } from '../test/mocks'
import { GitHubAccessCard } from './GitHubAccessCard'

function json(value: unknown, status = 200) {
  return new Response(JSON.stringify(value), { status })
}

function mockApi(status: unknown) {
  const calls: { cap: string; input: Record<string, unknown> }[] = []
  vi.stubGlobal(
    'fetch',
    vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
      const url = String(input)
      if (url === '/api/ws-ticket') return json({ ticket: 't' })
      if (url.endsWith('/result'))
        return json({
          result: {
            dry_run: true,
            steps: [{ name: 'login', check: null, run: 'gh auth login', verify: null, destructive: true }],
          },
        })
      if (url.endsWith('/log')) return json({ lines: [] })
      if (url.startsWith('/api/jobs/'))
        return json({ id: Number(url.split('/').pop()), state: { state: 'done' }, steps: [] })
      const cap = url.replace('/api/cap/', '')
      const body = JSON.parse(String(init?.body)) as { input: Record<string, unknown> }
      calls.push({ cap, input: body.input })
      if (cap === 'util.github.status') return json(status)
      return json({ job_id: body.input.dry_run ? 1 : 2 })
    }),
  )
  return calls
}

const card = () => render(<GitHubAccessCard vpsId={7} boxName="web-1" />)

describe('GitHubAccessCard', () => {
  beforeEach(() => {
    localStorage.clear()
    seedToken()
    MockWebSocket.install()
  })

  it('checks status only on request and shows the signed-in account', async () => {
    const calls = mockApi({
      gh_installed: true,
      authenticated: true,
      account: 'octocat',
      git_configured: true,
    })
    const user = userEvent.setup()
    card()
    expect(calls).toEqual([])

    await user.click(screen.getByRole('button', { name: /check status/i }))

    expect(await screen.findByText(/signed in as octocat/i)).toBeInTheDocument()
    expect(screen.getByText(/git uses gh credentials/i)).toBeInTheDocument()
    expect(calls).toEqual([{ cap: 'util.github.status', input: { vps_id: 7 } }])
  })

  it('reports a box that is not set up', async () => {
    mockApi({ gh_installed: false, authenticated: false, account: null, git_configured: false })
    const user = userEvent.setup()
    card()

    await user.click(screen.getByRole('button', { name: /check status/i }))

    expect(await screen.findByText(/not signed in/i)).toBeInTheDocument()
  })

  it('previews then submits setup, and forgets the finished job on close', async () => {
    const calls = mockApi({})
    const user = userEvent.setup()
    card()
    const setUp = screen.getByRole('button', { name: /set up github/i })
    expect(setUp).toBeDisabled()

    await user.type(screen.getByLabelText(/access token/i), 'github_pat_x')
    await user.click(setUp)

    // Opening only previews; the run starts on the dialog's own button.
    const dialog = await screen.findByRole('dialog')
    await waitFor(() =>
      expect(calls.filter((c) => c.cap === 'util.github.setup')).toHaveLength(1),
    )
    await user.click(await within(dialog).findByRole('button', { name: 'Set up GitHub' }))

    await waitFor(() => expect(localStorage.getItem('github_setup:7')).toBe('2'))
    const setups = calls.filter((c) => c.cap === 'util.github.setup')
    expect(setups.map((c) => c.input)).toEqual([
      { vps_id: 7, token: 'github_pat_x', dry_run: true },
      { vps_id: 7, token: 'github_pat_x' },
    ])

    // A finished run must not be shown again in place of a new one.
    await user.click(screen.getByRole('button', { name: /^close$/i }))
    await waitFor(() => expect(localStorage.getItem('github_setup:7')).toBeNull())
  })

  it('needs both commit name and email, or neither', async () => {
    mockApi({})
    const user = userEvent.setup()
    card()
    await user.type(screen.getByLabelText(/access token/i), 'github_pat_x')
    await user.type(screen.getByLabelText(/commit name/i), 'Dev')

    expect(screen.getByRole('button', { name: /set up github/i })).toBeDisabled()

    await user.type(screen.getByLabelText(/commit email/i), 'dev@example.com')
    expect(screen.getByRole('button', { name: /set up github/i })).toBeEnabled()
  })
})
