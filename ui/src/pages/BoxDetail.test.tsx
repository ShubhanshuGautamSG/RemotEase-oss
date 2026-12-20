import { fireEvent, render, screen, waitFor, within } from '@testing-library/react'
import { beforeEach, describe, expect, it, vi } from 'vitest'
import { seedToken } from '../test/mocks'
import { Inventory } from './Inventory'

const ROWS = [
  { id: 1, name: 'web-1', provider: null, external_id: null, ip: '10.0.0.1', status: 'reachable', ssh_port: 22, ssh_user: 'ubuntu', host_key_fp: 'SHA256:abcdef', key_ref: 'k', password_ref: null },
  { id: 2, name: 'cloudy', provider: 'hetzner', external_id: '4242', ip: '10.0.0.2', status: 'reachable', ssh_port: 22, ssh_user: 'root', host_key_fp: null, key_ref: 'k', password_ref: null },
]

function stub() {
  const calls: { cap: string; input: any }[] = []
  vi.stubGlobal(
    'fetch',
    vi.fn(async (url: RequestInfo | URL, init?: RequestInit) => {
      const cap = String(url).replace('/api/cap/', '')
      const input = init?.body ? JSON.parse(String(init.body)).input : null
      calls.push({ cap, input })
      const ok = (b: unknown) =>
        new Response(JSON.stringify(b), { status: 200, headers: { 'content-type': 'application/json' } })
      switch (cap) {
        case 'vps.list':
          return ok({ vps: ROWS })
        case 'provider.list':
          return ok([{ id: 'hetzner', name: 'Hetzner', linked: true, token_check: 'ok', regions: [] }])
        case 'inventory.clis.get':
          return ok({ record: { vps_id: 1, probed_at: 'x', tools: [{ name: 'claude-code', version: '2.1.0' }, { name: 'codex', version: null }] } })
        case 'inventory.dev.list':
          return ok({ installs: [{ vps_id: 1, flavor: 'code-server', version: '4.9', remote_port: 1, workspace: null, status: 'installed', installed_at: 'x' }] })
        case 'util.gh_runner.status':
          return ok({ installed: false, service_state: null, log_tail: null, record: null })
        case 'util.github.status':
          return ok({ gh_installed: true, authenticated: true, account: 'octo', git_configured: true })
        default:
          return ok({})
      }
    }),
  )
  return calls
}

describe('box page', () => {
  beforeEach(() => {
    localStorage.clear()
    seedToken()
  })

  it('opens from a row, shows what runs on the box, and goes back', async () => {
    stub()
    render(<Inventory onOpenShell={vi.fn()} onManageInFleet={vi.fn()} />)
    fireEvent.click(await screen.findByRole('button', { name: 'web-1' }))

    expect(await screen.findByRole('heading', { name: /web-1/ })).toBeInTheDocument()
    expect(screen.getByText(/ubuntu@10\.0\.0\.1:22/)).toBeInTheDocument()
    expect(await screen.findByText(/claude-code 2\.1\.0/)).toBeInTheDocument()
    expect(screen.queryByText(/codex null/)).toBeNull()
    expect(await screen.findByText(/code-server 4\.9/)).toBeInTheDocument()
    expect(screen.getByText(/Runner:\s*none/)).toBeInTheDocument()
    for (const name of ['Shell', 'Open IDE', 'Test connection', 'Dry-run harden', 'Harden', 'Manage agents', 'Check GitHub access']) {
      expect(screen.getByRole('button', { name })).toBeInTheDocument()
    }
    fireEvent.click(screen.getByRole('button', { name: /all boxes/ }))
    expect(await screen.findByRole('button', { name: 'cloudy' })).toBeInTheDocument()
  })

  it('wires Shell, Manage agents and the GitHub check to the box', async () => {
    const calls = stub()
    const onOpenShell = vi.fn()
    const onManageInFleet = vi.fn()
    render(<Inventory onOpenShell={onOpenShell} onManageInFleet={onManageInFleet} />)
    fireEvent.click(await screen.findByRole('button', { name: 'web-1' }))
    fireEvent.click(await screen.findByRole('button', { name: 'Shell' }))
    expect(onOpenShell).toHaveBeenCalledWith(1, 'sh', 'web-1')
    fireEvent.click(screen.getByRole('button', { name: 'Manage agents' }))
    expect(onManageInFleet).toHaveBeenCalledWith(1)
    fireEvent.click(screen.getByRole('button', { name: 'Check GitHub access' }))
    expect(await screen.findByText(/signed in as octo/)).toBeInTheDocument()
    expect(calls.find((c) => c.cap === 'util.github.status')!.input).toEqual({ vps_id: 1 })
  })

  it('offers Destroy server only for a provider box, and Forget replaces Clean up', async () => {
    stub()
    render(<Inventory />)
    fireEvent.click(await screen.findByRole('button', { name: 'cloudy' }))
    const page = (await screen.findByRole('heading', { name: /cloudy/ })).closest('.box-detail') as HTMLElement
    expect(within(page).getByRole('button', { name: 'Destroy server' })).toBeInTheDocument()
    expect(within(page).getByRole('button', { name: 'Forget' })).toBeInTheDocument()
    fireEvent.click(within(page).getByRole('button', { name: 'Destroy server' }))
    expect(await screen.findByRole('dialog')).toHaveTextContent(/permanently/i)
  })

  it('opens straight onto a box when asked to', async () => {
    stub()
    render(<Inventory initialBoxId={1} />)
    expect(await screen.findByRole('heading', { name: /web-1/ })).toBeInTheDocument()
    await waitFor(() => expect(screen.queryByRole('button', { name: 'cloudy' })).toBeNull())
  })
})
