import { fireEvent, render, screen, waitFor, within } from '@testing-library/react'
import { beforeEach, describe, expect, it, vi } from 'vitest'
import { MockWebSocket, mockFetch, seedToken } from '../test/mocks'
import { Inventory, canHarden, statusTone } from './Inventory'

function json(value: unknown, status = 200) {
  return new Response(JSON.stringify(value), {
    status,
    headers: { 'content-type': 'application/json' },
  })
}

const HARDEN_STEPS = [
  { name: 'lock_ssh', check: null, run: 'sed -i ... sshd_config', verify: null, destructive: true },
]

function jobRow(id: number, overrides: Record<string, unknown> = {}) {
  return {
    id,
    capability: 'vps.harden',
    state: { state: 'done' },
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

/** Stateful cap surface for the harden flow: vps.list serves the fixed
 * rows, vps.harden distinguishes preview (dry_run:true) vs. real-run job
 * ids, and the `/api/jobs/*` + `/api/ws-ticket` routes answer
 * `RecipeRunModal`'s preview-then-submit + `useJobStream` reattachment,
 * mirroring `Fleet.test.tsx`'s `mockFleet()`. */
function mockHardenFlow() {
  const jobs: Record<number, unknown> = {
    91: jobRow(91, { state: { state: 'done' } }),
    92: jobRow(92, { state: { state: 'done' }, steps: [{ name: 'lock_ssh', status: 'done' }] }),
  }
  const jobResults: Record<number, unknown> = {
    91: { dry_run: true, recipe: 'harden', version: '1', checksum: 'abc123', steps: HARDEN_STEPS },
  }
  const fn = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = typeof input === 'string' ? input : input.toString()
    const method = init?.method ?? 'GET'

    if (method === 'POST' && url === '/api/ws-ticket') {
      return json({ ticket: 'ticket-1' })
    }
    const jobMatch = /^\/api\/jobs\/(\d+)(\/result|\/log)?$/.exec(url)
    if (jobMatch) {
      const id = Number(jobMatch[1])
      if (jobMatch[2] === '/result') return json({ result: jobResults[id] ?? null })
      if (jobMatch[2] === '/log') return json({ lines: [] })
      return json(jobs[id] ?? { code: 'not_found' }, jobs[id] ? 200 : 404)
    }

    const cap = url.replace('/api/cap/', '')
    const body = init?.body
      ? (JSON.parse(init.body as string) as { input: Record<string, unknown> })
      : { input: {} }
    switch (cap) {
      case 'vps.list':
        return json({
          vps: [
            { id: 1, name: 'web-1', ip: '10.0.0.1', status: 'reachable', ssh_port: 22, ssh_user: 'root' },
          ],
        })
      case 'vps.harden':
        if (body.input.dry_run === true) return json({ job_id: 91 })
        return json({ job_id: 92 })
      default:
        return json({ code: 'not_found' }, 404)
    }
  })
  vi.stubGlobal('fetch', fn)
  return fn
}

describe('Inventory', () => {
  beforeEach(() => {
    localStorage.clear()
    seedToken()
    MockWebSocket.install()
  })

  it('lists each VPS with name, ip, and status from vps.list', async () => {
    mockFetch({
      'POST /api/cap/vps.list': {
        vps: [
          { id: 1, name: 'web-1', ip: '10.0.0.1', status: 'hardened', ssh_port: 22, ssh_user: 'deploy' },
          { id: 2, name: 'db-1', ip: '10.0.0.2', status: 'unreachable', ssh_port: 22, ssh_user: 'root' },
        ],
      },
    })
    render(<Inventory />)

    expect(await screen.findByText('web-1')).toBeInTheDocument()
    expect(screen.getByText('10.0.0.1')).toBeInTheDocument()
    expect(screen.getByText('hardened')).toBeInTheDocument()
    expect(screen.getByText('db-1')).toBeInTheDocument()
    expect(screen.getByText('unreachable')).toBeInTheDocument()
  })

  it('can be minimized to save visual space', async () => {
    mockFetch({
      'POST /api/cap/vps.list': {
        vps: [{ id: 1, name: 'web-1', ip: '10.0.0.1', status: 'hardened', ssh_port: 22, ssh_user: 'deploy' }],
      },
    })
    render(<Inventory />)

    const minimize = await screen.findByRole('button', { name: /minimize/i })
    expect(screen.getByText('web-1')).toBeInTheDocument()
    fireEvent.click(minimize)
    expect(screen.queryByText('web-1')).not.toBeInTheDocument()
  })

  it('offers import and marketplace shortcuts when empty', async () => {
    mockFetch({ 'POST /api/cap/vps.list': { vps: [] } })
    const go = vi.fn()
    render(<Inventory onNavigate={go} />)

    fireEvent.click(await screen.findByRole('button', { name: 'Import a server' }))
    expect(go).toHaveBeenCalledWith('import')
    fireEvent.click(screen.getByRole('button', { name: 'Browse the Marketplace' }))
    expect(go).toHaveBeenCalledWith('marketplace')
  })

  it('shows a recoverable error with a retry instead of a bare message', async () => {
    mockFetch({}, 500)
    render(<Inventory />)

    expect(await screen.findByText('Couldn’t load your boxes')).toBeInTheDocument()
    expect(screen.getByRole('heading', { name: 'Inventory' })).toBeInTheDocument()
    expect(screen.getByRole('alert')).toBeInTheDocument()

    mockFetch({ 'POST /api/cap/vps.list': { vps: [] } })
    fireEvent.click(screen.getByRole('button', { name: 'Try again' }))
    expect(await screen.findByText('No boxes yet')).toBeInTheDocument()
  })

  it('maps every server status to a meaningful badge tone', () => {
    expect(statusTone('hardened')).toBe('ok')
    expect(statusTone('reachable')).toBe('ok')
    expect(statusTone('hardening')).toBe('info')
    expect(statusTone('unreachable')).toBe('err')
    expect(statusTone('imported')).toBe('muted')
    expect(statusTone('destroyed')).toBe('muted')
  })

  it('enables Clean up on every row, forcing it for healthy ones', async () => {
    mockFetch({
      'POST /api/cap/vps.list': {
        vps: [
          { id: 1, name: 'ok', ip: '10.0.0.1', status: 'reachable', ssh_port: 22, ssh_user: 'root' },
          { id: 2, name: 'gone', ip: '10.0.0.2', status: 'unreachable', ssh_port: 22, ssh_user: 'root' },
          { id: 3, name: 'done', ip: '10.0.0.3', status: 'destroyed', ssh_port: 22, ssh_user: 'root' },
        ],
      },
    })
    render(<Inventory />)
    await screen.findByText('ok')
    const buttons = screen.getAllByRole('button', { name: 'Clean up' })
    expect(buttons[0]).toBeEnabled()
    expect(buttons[1]).toBeEnabled()
    expect(buttons[2]).toBeEnabled()
  })

  it('cleans up a row after confirming, and refreshes the list', async () => {
    mockFetch({
      'POST /api/cap/vps.list': {
        vps: [
          { id: 2, name: 'gone', ip: '10.0.0.2', status: 'unreachable', ssh_port: 22, ssh_user: 'root' },
        ],
      },
    })
    render(<Inventory />)
    await screen.findByText('gone')
    fireEvent.click(screen.getByRole('button', { name: 'Clean up' }))
    expect(await screen.findByText(/clean up gone/i)).toBeInTheDocument()

    mockFetch({
      'POST /api/cap/vps.cleanup': { vps_id: 2, cleaned_up: true },
      'POST /api/cap/vps.list': { vps: [] },
    })
    fireEvent.click(screen.getByRole('button', { name: 'Confirm clean up' }))
    expect(await screen.findByText('No boxes yet')).toBeInTheDocument()
  })

  it('warns that cleaning up a cloud box does not delete the server or stop billing', async () => {
    mockFetch({
      'POST /api/cap/vps.list': {
        vps: [
          { id: 1, name: 'mine', provider: null, ip: '10.0.0.1', status: 'reachable', ssh_port: 22, ssh_user: 'root' },
          { id: 2, name: 'cloudy', provider: 'hetzner', ip: '10.0.0.2', status: 'reachable', ssh_port: 22, ssh_user: 'root' },
        ],
      },
    })
    render(<Inventory />)
    await screen.findByText('cloudy')
    const buttons = screen.getAllByRole('button', { name: 'Clean up' })
    fireEvent.click(buttons[0])
    await screen.findByText(/clean up mine/i)
    expect(screen.queryByText(/does not delete the server/i)).toBeNull()
    fireEvent.click(screen.getByRole('button', { name: 'Cancel' }))
    fireEvent.click(buttons[1])
    const warn = await screen.findByRole('alert')
    expect(warn).toHaveTextContent(/does not delete the server/i)
    expect(warn).toHaveTextContent(/hetzner/)
    expect(warn).toHaveTextContent(/billing/)
  })

  it('has a Shell button per box that opens a plain shell on it', async () => {
    mockFetch({
      'POST /api/cap/vps.list': {
        vps: [
          { id: 1, name: 'mine', provider: null, ip: '10.0.0.1', status: 'reachable', ssh_port: 22, ssh_user: 'root' },
          { id: 2, name: 'old', provider: null, ip: '10.0.0.2', status: 'destroyed', ssh_port: 22, ssh_user: 'root' },
        ],
      },
      'POST /api/cap/provider.list': [],
    })
    const onOpenShell = vi.fn()
    render(<Inventory onOpenShell={onOpenShell} />)
    const shell = await screen.findByRole('button', { name: 'Shell' })
    expect(screen.getAllByRole('button', { name: 'Shell' })).toHaveLength(1) // not for the destroyed box
    fireEvent.click(shell)
    expect(onOpenShell).toHaveBeenCalledWith(1, 'sh', 'mine')
  })

  it('destroys a provider server only after typing its name, as an approval-gated job', async () => {
    const calls: { url: string; body: unknown }[] = []
    vi.stubGlobal(
      'fetch',
      vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
        const url = String(input)
        calls.push({ url, body: init?.body ? JSON.parse(String(init.body)) : undefined })
        const ok = (b: unknown) =>
          new Response(JSON.stringify(b), { status: 200, headers: { 'content-type': 'application/json' } })
        if (url.endsWith('/api/cap/vps.list'))
          return ok({
            vps: [
              { id: 1, name: 'mine', provider: null, external_id: null, ip: '10.0.0.1', status: 'reachable', ssh_port: 22, ssh_user: 'root' },
              { id: 2, name: 'cloudy', provider: 'hetzner', external_id: '4242', ip: '10.0.0.2', status: 'reachable', ssh_port: 22, ssh_user: 'root' },
            ],
          })
        if (url.endsWith('/api/cap/provider.list')) return ok([{ id: 'hetzner', name: 'Hetzner', linked: true, token_check: 'ok', regions: [] }])
        if (url.endsWith('/api/cap/market.destroy')) return ok({ job_id: 77 })
        return ok({})
      }),
    )
    const onOpenJob = vi.fn()
    render(<Inventory onOpenJob={onOpenJob} />)
    await screen.findByText('cloudy')
    // Only the provider box can be destroyed, and Clean up becomes Forget there.
    expect(screen.getAllByRole('button', { name: 'Destroy server' })).toHaveLength(1)
    expect(screen.getByRole('button', { name: 'Forget' })).toBeInTheDocument()
    expect(screen.getAllByRole('button', { name: 'Clean up' })).toHaveLength(1)

    fireEvent.click(screen.getByRole('button', { name: 'Destroy server' }))
    const dialog = await screen.findByRole('dialog')
    const confirm = within(dialog).getByRole('button', { name: 'Destroy server' })
    expect(confirm).toBeDisabled()
    fireEvent.change(within(dialog).getByLabelText(/type .cloudy. to confirm/i), { target: { value: 'cloudy' } })
    expect(confirm).toBeEnabled()
    fireEvent.click(confirm)
    await waitFor(() => expect(onOpenJob).toHaveBeenCalledWith(77))
    expect(calls.find((c) => c.url.endsWith('/api/cap/market.destroy'))?.body).toEqual({
      input: { provider: 'hetzner', server_id: '4242' },
    })
    vi.unstubAllGlobals()
  })

  it('cleans up every stale row with one click, leaving healthy boxes', async () => {
    mockFetch({
      'POST /api/cap/vps.list': {
        vps: [
          { id: 1, name: 'ok', ip: '10.0.0.1', status: 'reachable', ssh_port: 22, ssh_user: 'root' },
          { id: 2, name: 'gone', ip: '10.0.0.2', status: 'unreachable', ssh_port: 22, ssh_user: 'root' },
          { id: 3, name: 'done', ip: '10.0.0.3', status: 'destroyed', ssh_port: 22, ssh_user: 'root' },
        ],
      },
    })
    render(<Inventory />)
    await screen.findByText('ok')
    const fetchMock = mockFetch({
      'POST /api/cap/vps.cleanup': { cleaned_up: true },
      'POST /api/cap/vps.list': {
        vps: [{ id: 1, name: 'ok', ip: '10.0.0.1', status: 'reachable', ssh_port: 22, ssh_user: 'root' }],
      },
    })
    fireEvent.click(screen.getByRole('button', { name: 'Clean up all stale (2)' }))
    expect(await screen.findByText(/cleaned up 2 stale boxes/i)).toBeInTheDocument()
    const cleaned = fetchMock.mock.calls
      .filter(([u]) => String(u).endsWith('/api/cap/vps.cleanup'))
      .map(([, init]) => JSON.parse((init as RequestInit).body as string).input.vps_id)
    expect(cleaned).toEqual([2, 3])
    expect(screen.queryByRole('button', { name: /Clean up all stale/ })).toBeNull()
  })

  it('hides the bulk clean up button when nothing is stale', async () => {
    mockFetch({
      'POST /api/cap/vps.list': {
        vps: [{ id: 1, name: 'ok', ip: '10.0.0.1', status: 'reachable', ssh_port: 22, ssh_user: 'root' }],
      },
    })
    render(<Inventory />)
    await screen.findByText('ok')
    expect(screen.queryByRole('button', { name: /Clean up all stale/ })).toBeNull()
  })

  it('offers Harden on root and sudo-user boxes, but not on one already hardened', async () => {
    mockFetch({
      'POST /api/cap/vps.list': {
        vps: [
          { id: 1, name: 'fresh', ip: '10.0.0.1', status: 'imported', ssh_port: 22, ssh_user: 'root' },
          { id: 2, name: 'cloud', ip: '10.0.0.2', status: 'reachable', ssh_port: 22, ssh_user: 'ubuntu' },
          { id: 3, name: 'done', ip: '10.0.0.3', status: 'hardened', ssh_port: 22, ssh_user: 'deploy' },
        ],
      },
    })
    render(<Inventory />)
    await screen.findByText('fresh')
    const harden = screen.getAllByRole('button', { name: 'Harden' })
    expect(harden[0]).toBeEnabled()
    expect(harden[1]).toBeEnabled()
    expect(harden[2]).toBeDisabled()
    expect(harden[2]).toHaveAttribute('title', 'This box is already hardened.')
    expect(canHarden({ status: 'hardened' } as never)).toBe(false)
  })

  it('opens the RecipeRunModal when Harden (real run) is clicked', async () => {
    mockHardenFlow()
    render(<Inventory />)
    await screen.findByText('web-1')

    fireEvent.click(screen.getByRole('button', { name: 'Harden' }))

    const dialog = await screen.findByRole('dialog')
    expect(within(dialog).getByRole('heading', { name: /harden web-1/i })).toBeInTheDocument()
    expect(await within(dialog).findByText('lock_ssh')).toBeInTheDocument()
  })

  it('leaves Dry-run harden unchanged: it navigates via onOpenJob and does not open the modal', async () => {
    mockHardenFlow()
    const onOpenJob = vi.fn()
    render(<Inventory onOpenJob={onOpenJob} />)
    await screen.findByText('web-1')

    fireEvent.click(screen.getByRole('button', { name: 'Dry-run harden' }))

    await waitFor(() => expect(onOpenJob).toHaveBeenCalledWith(91))
    expect(screen.queryByRole('dialog')).not.toBeInTheDocument()
  })
})
