import { JobTrackerProvider } from '../jobTracker'
import { render, screen, waitFor, within } from '@testing-library/react'
import userEvent from '@testing-library/user-event'
import { beforeEach, describe, expect, it, vi } from 'vitest'
import { seedToken } from '../test/mocks'
import { Dev } from './Dev'

const BOXES = [
  {
    id: 1,
    name: 'web-1',
    provider: 'digitalocean',
    ip: '1.2.3.4',
    ssh_port: 22,
    ssh_user: 'root',
    key_ref: 'ssh_key:web-1',
    password_ref: null,
    host_key_fp: 'fp1',
    status: 'active',
  },
  {
    id: 2,
    name: 'db-1',
    provider: 'hetzner',
    ip: '5.6.7.8',
    ssh_port: 22,
    ssh_user: 'deploy',
    key_ref: 'ssh_key:db-1',
    password_ref: null,
    host_key_fp: 'fp2',
    status: 'active',
  },
  {
    id: 3,
    name: 'old-1',
    provider: 'hetzner',
    ip: '9.10.11.12',
    ssh_port: 22,
    ssh_user: 'root',
    key_ref: 'ssh_key:old-1',
    password_ref: null,
    host_key_fp: 'fp3',
    status: 'active',
  },
]

const INSTALLS = [
  {
    vps_id: 2,
    flavor: 'code-server',
    version: '4.104.2',
    remote_port: 8080,
    workspace: '/home/deploy/app',
    status: 'installed',
    installed_at: '2026-10-04T00:00:00Z',
  },
  {
    vps_id: 3,
    flavor: 'code-server',
    version: '4.104.2',
    remote_port: 8080,
    workspace: null,
    status: 'failed',
    installed_at: '2026-10-04T00:00:00Z',
  },
]

function json(value: unknown, status = 200) {
  return new Response(JSON.stringify(value), {
    status,
    headers: { 'content-type': 'application/json' },
  })
}

/** Stateful cap surface: installs persist for later inventory.dev.list
 * calls; job submissions return a fixed job_id. */
function mockDev() {
  const installs = INSTALLS.map((i) => ({ ...i }))
  const fn = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = typeof input === 'string' ? input : input.toString()
    const cap = url.replace('/api/cap/', '')
    const body = init?.body
      ? (JSON.parse(init.body as string) as { input: Record<string, unknown> })
      : { input: {} }
    switch (cap) {
      case 'vps.list':
        return json({ vps: BOXES })
      case 'inventory.dev.list':
        return json({ installs })
      case 'dev.setup':
        return json({ job_id: 11 })
      case 'dev.uninstall':
        return json({ job_id: 12 })
      case 'dev.open':
        return json({
          url: `http://127.0.0.1:49211/?folder=${encodeURIComponent(
            (body.input.workspace as string | undefined) ?? '',
          )}`,
          local_port: 49211,
        })
      case 'dev.close':
        return json({ stopped: 1 })
      case 'dev.remote_ssh':
        return json({
          alias: 'remotease-db-1',
          url: 'vscode://vscode-remote/ssh-remote+remotease-db-1',
        })
      case 'dev.status':
        return json({
          install: installs.find((i) => i.vps_id === body.input.vps_id) ?? null,
          running: true,
          listening: true,
          forward: { local_port: 49211, url: 'http://127.0.0.1:49211/' },
        })
      case 'vps.list_users':
        return json({
          users:
            body.input.vps_id === 1
              ? [
                  { name: 'root', home: '/root' },
                  { name: 'alice', home: '/home/alice' },
                ]
              : [{ name: BOXES.find((b) => b.id === body.input.vps_id)?.ssh_user, home: '' }],
        })
      default:
        return json({ code: 'not_found' }, 404)
    }
  })
  vi.stubGlobal('fetch', fn)
  return fn
}

function capCalls(fetchMock: ReturnType<typeof mockDev>, cap: string) {
  return fetchMock.mock.calls.filter(
    ([url]) => String(url) === `/api/cap/${cap}`,
  )
}

function callBody(call: unknown[]) {
  const init = call[1] as RequestInit
  return JSON.parse(init.body as string) as { input: Record<string, unknown> }
}

function rowFor(name: string) {
  return screen.getByText(name).closest('tr') as HTMLElement
}

describe('Dev', () => {
  beforeEach(() => {
    localStorage.clear()
    seedToken()
  })

  it('lists every box joined with its install status chip', async () => {
    mockDev()
    render(<Dev />)

    await screen.findByText('web-1')
    const fresh = rowFor('web-1')
    expect(within(fresh).getByText(/not set up/i)).toBeInTheDocument()
    expect(
      within(fresh).getByRole('button', { name: /set up dev env/i }),
    ).toBeInTheDocument()
    expect(
      within(fresh).queryByRole('button', { name: /open ide/i }),
    ).not.toBeInTheDocument()

    const installed = rowFor('db-1')
    expect(within(installed).getByText(/^installed$/i)).toBeInTheDocument()
    expect(within(installed).getByText(/code-server 4\.104\.2/)).toBeInTheDocument()
    expect(
      within(installed).getByRole('button', { name: /open ide/i }),
    ).toBeInTheDocument()

    const failed = rowFor('old-1')
    expect(within(failed).getByText(/^failed$/i)).toBeInTheDocument()
  })

  it('posts dev.setup on Set up dev env and links to the job', async () => {
    const fetchMock = mockDev()
    const onOpenJob = vi.fn()
    const user = userEvent.setup()
    render(
      <JobTrackerProvider onOpenJob={onOpenJob}>
        <Dev onOpenJob={onOpenJob} />
      </JobTrackerProvider>,
    )

    await screen.findByText('web-1')
    const row = rowFor('web-1')
    await user.click(
      within(row).getByRole('button', { name: /set up dev env/i }),
    )

    await waitFor(() => expect(capCalls(fetchMock, 'dev.setup').length).toBe(1))
    expect(callBody(capCalls(fetchMock, 'dev.setup')[0]).input).toEqual({
      vps_id: 1,
    })

    const jobLink = await screen.findByRole('button', { name: /job #11/i })
    await user.click(jobLink)
    expect(onOpenJob).toHaveBeenCalledWith(11)
  })

  it('posts dev.open on Open IDE and opens the returned loopback url', async () => {
    const fetchMock = mockDev()
    // The window is opened inside the click (before the await) and then
    // pointed at the loopback URL, so popup blockers allow it.
    const win = { location: { href: '' }, opener: {}, close: vi.fn() }
    const open = vi.fn(() => win)
    vi.stubGlobal('open', open)
    const user = userEvent.setup()
    render(<Dev />)

    await screen.findByText('db-1')
    const row = rowFor('db-1')
    await user.click(within(row).getByRole('button', { name: /open ide/i }))
    expect(open).toHaveBeenCalledWith('', '_blank')

    await waitFor(() => expect(capCalls(fetchMock, 'dev.open').length).toBe(1))
    expect(callBody(capCalls(fetchMock, 'dev.open')[0]).input).toEqual({
      vps_id: 2,
    })
    await waitFor(() => expect(win.location.href).toMatch(/^http:\/\/127\.0\.0\.1:49211\//))
    expect(win.opener).toBeNull()
  })

  it('falls back to a visible link when the browser blocks the IDE window', async () => {
    mockDev()
    vi.stubGlobal('open', vi.fn(() => null))
    const user = userEvent.setup()
    render(<Dev />)
    await screen.findByText('db-1')
    await user.click(within(rowFor('db-1')).getByRole('button', { name: /open ide/i }))
    const link = await screen.findByRole('link', { name: /open the ide/i })
    expect(link).toHaveAttribute('href', expect.stringMatching(/^http:\/\/127\.0\.0\.1:49211\//))
  })

  it('posts dev.remote_ssh and shows the copyable vscode url', async () => {
    const fetchMock = mockDev()
    const user = userEvent.setup()
    render(<Dev />)

    await screen.findByText('db-1')
    const row = rowFor('db-1')
    await user.click(
      within(row).getByRole('button', { name: /vs code link/i }),
    )

    await waitFor(() =>
      expect(capCalls(fetchMock, 'dev.remote_ssh').length).toBe(1),
    )
    expect(callBody(capCalls(fetchMock, 'dev.remote_ssh')[0]).input).toEqual({
      vps_id: 2,
    })
    expect(
      await within(row).findByText(
        'vscode://vscode-remote/ssh-remote+remotease-db-1',
      ),
    ).toBeInTheDocument()
  })

  it('posts dev.close on Close tunnel', async () => {
    const fetchMock = mockDev()
    const user = userEvent.setup()
    render(<Dev />)

    await screen.findByText('db-1')
    const row = rowFor('db-1')
    await user.click(
      within(row).getByRole('button', { name: /close tunnel/i }),
    )

    await waitFor(() => expect(capCalls(fetchMock, 'dev.close').length).toBe(1))
    expect(callBody(capCalls(fetchMock, 'dev.close')[0]).input).toEqual({
      vps_id: 2,
    })
  })

  it('posts dev.uninstall only after confirm and links the gated job', async () => {
    const fetchMock = mockDev()
    const onOpenJob = vi.fn()
    const user = userEvent.setup()
    render(
      <JobTrackerProvider onOpenJob={onOpenJob}>
        <Dev onOpenJob={onOpenJob} />
      </JobTrackerProvider>,
    )

    await screen.findByText('db-1')
    const row = rowFor('db-1')
    await user.click(within(row).getByRole('button', { name: /uninstall/i }))

    const dialog = screen.getByRole('dialog')
    expect(within(dialog).getByText(/db-1/)).toBeInTheDocument()
    expect(capCalls(fetchMock, 'dev.uninstall').length).toBe(0)

    await user.click(
      within(dialog).getByRole('button', { name: /confirm uninstall/i }),
    )
    await waitFor(() =>
      expect(capCalls(fetchMock, 'dev.uninstall').length).toBe(1),
    )
    expect(callBody(capCalls(fetchMock, 'dev.uninstall')[0]).input).toEqual({
      vps_id: 2,
    })

    const jobLink = await screen.findByRole('button', { name: /job #12/i })
    await user.click(jobLink)
    expect(onOpenJob).toHaveBeenCalledWith(12)
  })

  it('offers an as-user picker and sends user when it differs from ssh_user', async () => {
    const fetchMock = mockDev()
    const user = userEvent.setup()
    render(<Dev />)

    await screen.findByText('web-1')
    const row = rowFor('web-1')
    await user.selectOptions(within(row).getByLabelText(/as user for web-1/i), 'alice')
    await user.click(
      within(row).getByRole('button', { name: /set up dev env/i }),
    )

    await waitFor(() => expect(capCalls(fetchMock, 'dev.setup').length).toBe(1))
    expect(callBody(capCalls(fetchMock, 'dev.setup')[0]).input).toEqual({
      vps_id: 1,
      user: 'alice',
    })
  })

  it('omits user from dev.setup when the picker still shows ssh_user', async () => {
    const fetchMock = mockDev()
    const user = userEvent.setup()
    render(<Dev />)

    await screen.findByText('web-1')
    const row = rowFor('web-1')
    await user.click(
      within(row).getByRole('button', { name: /set up dev env/i }),
    )

    await waitFor(() => expect(capCalls(fetchMock, 'dev.setup').length).toBe(1))
    expect(callBody(capCalls(fetchMock, 'dev.setup')[0]).input).toEqual({
      vps_id: 1,
    })
  })

  it('shows the api error when boxes fail to load', async () => {
    vi.stubGlobal(
      'fetch',
      vi.fn(async () => json({ code: 'boom', message: 'kaput' }, 500)),
    )
    render(<Dev />)

    expect(await screen.findByRole('alert')).toHaveTextContent(/kaput/i)
  })
})
