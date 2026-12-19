import { JobTrackerProvider } from '../jobTracker'
import { fireEvent, render, screen, waitFor, within } from '@testing-library/react'
import userEvent from '@testing-library/user-event'
import { beforeEach, describe, expect, it, vi } from 'vitest'
import { MockWebSocket, seedToken } from '../test/mocks'
import { Fleet } from './Fleet'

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
]

// inventory.clis.get rows keyed by vps_id — db-1 has never been probed.
const RECORDS: Record<number, unknown> = {
  1: {
    vps_id: 1,
    tools: [
      { name: 'claude-code', version: '1.2.3' },
      { name: 'gemini-cli', version: '0.80.0' },
    ],
    probed_at: '2026-10-04T00:00:00Z',
  },
}

// clis.list probe output — one row per catalog tool.
const PROBE = {
  tools: [
    { name: 'claude-code', installed: true, version: '2.0.0' },
    { name: 'codex', installed: true, version: '0.44.0' },
    { name: 'gemini-cli', installed: false, version: null },
  ],
}

function json(value: unknown, status = 200) {
  return new Response(JSON.stringify(value), {
    status,
    headers: { 'content-type': 'application/json' },
  })
}

// Preview (dry_run) step list the modal seeds its rows from — shape
// matches `RenderedStep`/`DryRunResult` in api.ts.
const GH_SETUP_STEPS = [
  { name: 'install', check: null, run: 'apt-get install -y curl', verify: null, destructive: false },
  { name: 'register_and_start', check: null, run: 'gh-runner config --url ***', verify: null, destructive: true },
]
const GH_REMOVE_STEPS = [
  { name: 'deregister', check: null, run: 'gh-runner remove --token ***', verify: null, destructive: true },
]

function jobRow(id: number, overrides: Record<string, unknown> = {}) {
  return {
    id,
    capability: 'util.gh_runner.setup',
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

/** Stateful cap surface: inventory.clis.get reads the persisted row,
 * clis.list probes live and persists the record like the real app
 * (installed tools only), and the fleet jobs return fixed job_ids.
 * Also answers the `GET /api/jobs/*` + `POST /api/ws-ticket` routes
 * `RecipeRunModal`'s preview/submit flow depends on (via `useJobStream`
 * and the direct preview-poll in `previewSteps`), mirroring how
 * `RecipeRunModal.test.tsx` mocks a job reaching `done` with a result. */
function mockFleet() {
  const records: Record<number, unknown> = { ...RECORDS }
  const ghRunners: Record<number, unknown> = {}
  const jobs: Record<number, unknown> = {
    41: jobRow(41, { state: { state: 'done' } }),
    31: jobRow(31, {
      state: { state: 'done' },
      steps: [
        { name: 'install', status: 'done' },
        { name: 'register_and_start', status: 'done' },
      ],
    }),
    42: jobRow(42, { state: { state: 'done' } }),
    32: jobRow(32, {
      state: { state: 'done' },
      steps: [{ name: 'deregister', status: 'done' }],
    }),
  }
  const jobResults: Record<number, unknown> = {
    41: { dry_run: true, recipe: 'gh_runner_setup', version: '1', checksum: 'deadbeef', steps: GH_SETUP_STEPS },
    42: { dry_run: true, recipe: 'gh_runner_remove', version: '1', checksum: 'beadfeed', steps: GH_REMOVE_STEPS },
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
        return json({ vps: BOXES })
      case 'inventory.clis.get':
        return json({
          record: records[body.input.vps_id as number] ?? null,
        })
      case 'clis.list':
        records[body.input.vps_id as number] = {
          vps_id: body.input.vps_id,
          tools: PROBE.tools
            .filter((t) => t.installed)
            .map((t) => ({ name: t.name, version: t.version })),
          probed_at: '1791096000',
        }
        return json(PROBE)
      case 'clis.install':
        return json({ job_id: 21 })
      case 'clis.upgrade':
        return json({ job_id: 22 })
      case 'clis.remove':
        return json({ job_id: 23 })
      case 'util.gh_runner.status':
        return json(
          ghRunners[body.input.vps_id as number] ?? {
            installed: false,
            service_state: null,
            log_tail: null,
            record: null,
          },
        )
      case 'util.gh_runner.setup':
        if (body.input.dry_run === true) return json({ job_id: 41 })
        ghRunners[body.input.vps_id as number] = {
          installed: true,
          service_state: 'active',
          log_tail: null,
          record: {
            vps_id: body.input.vps_id,
            name: 'default',
            repo_url: body.input.repo_url,
            labels: 'self-hosted',
            runner_version: '2.338.1',
            work_dir: '/opt/gh-runner/default',
            service_name: 'actions.runner.default',
            installed_at: 0,
            status: 'installed',
          },
        }
        return json({ job_id: 31 })
      case 'util.gh_runner.remove':
        if (body.input.dry_run === true) return json({ job_id: 42 })
        delete ghRunners[body.input.vps_id as number]
        return json({ job_id: 32 })
      case 'vps.list_users':
        return json({
          users:
            body.input.vps_id === 1
              ? [
                  { name: 'root', home: '/root' },
                  { name: 'alice', home: '/home/alice' },
                ]
              : [{ name: 'deploy', home: '/home/deploy' }],
        })
      case 'vps.user_credentials.list':
        return json({
          credentials:
            body.input.vps_id === 1
              ? [{ os_user: 'alice', kind: 'key' }]
              : [],
        })
      default:
        return json({ code: 'not_found' }, 404)
    }
  })
  vi.stubGlobal('fetch', fn)
  return fn
}

function capCalls(fetchMock: ReturnType<typeof mockFleet>, cap: string) {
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

describe('Fleet', () => {
  beforeEach(() => {
    localStorage.clear()
    seedToken()
    MockWebSocket.install()
  })

  it('offers a box picker and renders the persisted tool grid', async () => {
    mockFleet()
    render(<Fleet />)

    const picker = await screen.findByLabelText(/box/i)
    expect(within(picker).getByText(/web-1/)).toBeInTheDocument()

    // claude-code: installed per the persisted row — full action set.
    const claude = rowFor('claude-code')
    expect(within(claude).getByText(/^installed$/i)).toBeInTheDocument()
    expect(within(claude).getByText(/1\.2\.3/)).toBeInTheDocument()
    expect(
      within(claude).getByRole('button', { name: /upgrade/i }),
    ).toBeInTheDocument()
    expect(
      within(claude).getByRole('button', { name: /remove/i }),
    ).toBeInTheDocument()
    expect(
      within(claude).getByRole('button', { name: /open shell/i }),
    ).toBeInTheDocument()

    // codex: absent from the probed row — install only.
    const codex = rowFor('codex')
    expect(within(codex).getByText(/not installed/i)).toBeInTheDocument()
    expect(
      within(codex).getByRole('button', { name: /install/i }),
    ).toBeInTheDocument()
    expect(
      within(codex).queryByRole('button', { name: /open shell/i }),
    ).not.toBeInTheDocument()
  })

  it('switches boxes and shows an unprobed grid for a box with no record', async () => {
    mockFleet()
    const user = userEvent.setup()
    render(<Fleet />)

    const picker = await screen.findByLabelText(/box/i)
    await user.selectOptions(picker, '2')

    const codex = await screen.findByText('codex')
    const row = codex.closest('tr') as HTMLElement
    expect(within(row).getByText(/not probed/i)).toBeInTheDocument()
    expect(
      within(row).getByRole('button', { name: /install/i }),
    ).toBeInTheDocument()
  })

  it('posts clis.list on Probe and refreshes the grid from live state', async () => {
    const fetchMock = mockFleet()
    const user = userEvent.setup()
    render(<Fleet />)

    await screen.findByText('claude-code')
    await user.click(screen.getByRole('button', { name: /^probe$/i }))

    await waitFor(() => expect(capCalls(fetchMock, 'clis.list').length).toBe(1))
    expect(callBody(capCalls(fetchMock, 'clis.list')[0]).input).toEqual({
      vps_id: 1,
    })

    // the persisted row now shows codex 0.44.0 installed, gemini-cli gone.
    const codex = rowFor('codex')
    expect(within(codex).getByText(/^installed$/i)).toBeInTheDocument()
    expect(within(codex).getByText(/0\.44\.0/)).toBeInTheDocument()
    const gemini = rowFor('gemini-cli')
    expect(within(gemini).getByText(/not installed/i)).toBeInTheDocument()
  })

  it('re-reads the persisted record after a probe instead of synthesizing it', async () => {
    // clis.list persists the row server-side; the grid must show the
    // stored record, which can differ from raw probe output (catalog
    // order, dropped tools, server-side probed_at).
    let probed = false
    const fn = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
      const url = typeof input === 'string' ? input : input.toString()
      const cap = url.replace('/api/cap/', '')
      const body = init?.body
        ? (JSON.parse(init.body as string) as {
            input: Record<string, unknown>
          })
        : { input: {} }
      switch (cap) {
        case 'vps.list':
          return json({ vps: BOXES })
        case 'inventory.clis.get':
          return json({
            record: probed
              ? (RECORDS[body.input.vps_id as number] ?? null)
              : null,
          })
        case 'clis.list':
          probed = true
          return json(PROBE)
        default:
          return json({ code: 'not_found' }, 404)
      }
    })
    vi.stubGlobal('fetch', fn)
    const user = userEvent.setup()
    render(<Fleet />)

    // Box 1 starts with no persisted row for this test's mock.
    await screen.findByText('codex')
    await user.click(screen.getByRole('button', { name: /^probe$/i }))

    // The stored row reports gemini-cli 0.80.0 installed even though the raw
    // probe output said it was absent — the grid follows the record.
    await waitFor(() => {
      const gemini = rowFor('gemini-cli')
      expect(within(gemini).getByText(/^installed$/i)).toBeInTheDocument()
      expect(within(gemini).getByText(/0\.80\.0/)).toBeInTheDocument()
    })
    expect(capCalls(fn, 'inventory.clis.get').length).toBe(2)
  })

  it('renders the grid, not a loading stub, when a box record fetch fails', async () => {
    const fn = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
      const url = typeof input === 'string' ? input : input.toString()
      const cap = url.replace('/api/cap/', '')
      const body = init?.body
        ? (JSON.parse(init.body as string) as {
            input: Record<string, unknown>
          })
        : { input: {} }
      switch (cap) {
        case 'vps.list':
          return json({ vps: BOXES })
        case 'inventory.clis.get':
          if (body.input.vps_id === 2) {
            return json(
              { code: 'db_error', message: 'inventory read failed' },
              500,
            )
          }
          return json({
            record: RECORDS[body.input.vps_id as number] ?? null,
          })
        default:
          return json({ code: 'not_found' }, 404)
      }
    })
    vi.stubGlobal('fetch', fn)
    const user = userEvent.setup()
    render(<Fleet />)

    const picker = await screen.findByLabelText(/box/i)
    await user.selectOptions(picker, '2')

    expect(await screen.findByRole('alert')).toHaveTextContent(
      /inventory read failed/i,
    )
    expect(
      screen.queryByText(/loading fleet state/i),
    ).not.toBeInTheDocument()
    const codex = rowFor('codex')
    expect(within(codex).getByText(/not probed/i)).toBeInTheDocument()
  })

  it('posts clis.install and links the job', async () => {
    const fetchMock = mockFleet()
    const onOpenJob = vi.fn()
    const user = userEvent.setup()
    render(
      <JobTrackerProvider onOpenJob={onOpenJob}>
        <Fleet onOpenJob={onOpenJob} />
      </JobTrackerProvider>,
    )

    await screen.findByText('codex')
    const row = rowFor('codex')
    await user.click(within(row).getByRole('button', { name: /install/i }))

    await waitFor(() =>
      expect(capCalls(fetchMock, 'clis.install').length).toBe(1),
    )
    expect(callBody(capCalls(fetchMock, 'clis.install')[0]).input).toEqual({
      vps_id: 1,
      tool: 'codex',
    })

    const jobLink = await screen.findByRole('button', { name: /job #21/i })
    await user.click(jobLink)
    expect(onOpenJob).toHaveBeenCalledWith(21)
  })

  it('posts clis.upgrade and links the job', async () => {
    const fetchMock = mockFleet()
    const onOpenJob = vi.fn()
    const user = userEvent.setup()
    render(
      <JobTrackerProvider onOpenJob={onOpenJob}>
        <Fleet onOpenJob={onOpenJob} />
      </JobTrackerProvider>,
    )

    await screen.findByText('claude-code')
    const row = rowFor('claude-code')
    await user.click(within(row).getByRole('button', { name: /upgrade/i }))

    await waitFor(() =>
      expect(capCalls(fetchMock, 'clis.upgrade').length).toBe(1),
    )
    expect(callBody(capCalls(fetchMock, 'clis.upgrade')[0]).input).toEqual({
      vps_id: 1,
      tool: 'claude-code',
    })
    await screen.findByRole('button', { name: /job #22/i })
  })

  it('posts clis.remove only after confirm and links the gated job', async () => {
    const fetchMock = mockFleet()
    const onOpenJob = vi.fn()
    const user = userEvent.setup()
    render(
      <JobTrackerProvider onOpenJob={onOpenJob}>
        <Fleet onOpenJob={onOpenJob} />
      </JobTrackerProvider>,
    )

    await screen.findByText('claude-code')
    const row = rowFor('claude-code')
    await user.click(within(row).getByRole('button', { name: /remove/i }))

    const dialog = screen.getByRole('dialog')
    expect(within(dialog).getByText(/claude-code/)).toBeInTheDocument()
    expect(within(dialog).getByText(/web-1/)).toBeInTheDocument()
    expect(capCalls(fetchMock, 'clis.remove').length).toBe(0)

    await user.click(
      within(dialog).getByRole('button', { name: /confirm remove/i }),
    )
    await waitFor(() =>
      expect(capCalls(fetchMock, 'clis.remove').length).toBe(1),
    )
    expect(callBody(capCalls(fetchMock, 'clis.remove')[0]).input).toEqual({
      vps_id: 1,
      tool: 'claude-code',
    })

    const jobLink = await screen.findByRole('button', { name: /job #23/i })
    await user.click(jobLink)
    expect(onOpenJob).toHaveBeenCalledWith(23)
  })

  it('hands the box and CLI kind to onOpenShell on Open shell', async () => {
    mockFleet()
    const onOpenShell = vi.fn()
    const user = userEvent.setup()
    render(<Fleet onOpenShell={onOpenShell} />)

    await screen.findByText('claude-code')
    const row = rowFor('claude-code')
    await user.click(within(row).getByRole('button', { name: /open shell/i }))

    expect(onOpenShell).toHaveBeenCalledWith(1, 'claude', 'web-1')
  })

  it('shows the Users panel and sends the selected user on install', async () => {
    const fetchMock = mockFleet()
    const user = userEvent.setup()
    render(<Fleet />)

    await screen.findByText('claude-code')
    // Users panel lists both discovered users with a resolution badge.
    const usersPanel = (await screen.findByText('Users')).closest(
      '.ui-card',
    ) as HTMLElement
    expect(within(usersPanel).getByText('root')).toBeInTheDocument()
    expect(within(usersPanel).getByText(/orchestration/)).toBeInTheDocument()
    expect(within(usersPanel).getByText('alice')).toBeInTheDocument()
    expect(within(usersPanel).getByText(/direct \(key\)/)).toBeInTheDocument()

    await user.selectOptions(screen.getByLabelText(/as user/i), 'alice')
    await user.click(
      within(rowFor('codex')).getByRole('button', { name: /install/i }),
    )

    await waitFor(() =>
      expect(capCalls(fetchMock, 'clis.install').length).toBe(1),
    )
    expect(callBody(capCalls(fetchMock, 'clis.install')[0]).input).toEqual({
      vps_id: 1,
      tool: 'codex',
      user: 'alice',
    })
  })

  it('omits user when the picker still shows the box ssh_user', async () => {
    const fetchMock = mockFleet()
    const user = userEvent.setup()
    render(<Fleet />)

    await screen.findByText('claude-code')
    await user.click(
      within(rowFor('codex')).getByRole('button', { name: /install/i }),
    )

    await waitFor(() =>
      expect(capCalls(fetchMock, 'clis.install').length).toBe(1),
    )
    expect(callBody(capCalls(fetchMock, 'clis.install')[0]).input).toEqual({
      vps_id: 1,
      tool: 'codex',
    })
  })

  it('install for all users fans out one call per discovered user', async () => {
    const fetchMock = mockFleet()
    const user = userEvent.setup()
    render(<Fleet />)

    await screen.findByText('claude-code')
    await user.click(screen.getByLabelText(/install for all users/i))
    await user.click(
      within(rowFor('codex')).getByRole('button', { name: /install/i }),
    )

    await waitFor(() =>
      expect(capCalls(fetchMock, 'clis.install').length).toBe(2),
    )
    const users = capCalls(fetchMock, 'clis.install').map(
      (c) => callBody(c).input.user,
    )
    expect(users.sort()).toEqual(['alice', 'root'])
  })

  it('shows the api error when the page fails to load', async () => {
    vi.stubGlobal(
      'fetch',
      vi.fn(async () => json({ code: 'boom', message: 'kaput' }, 500)),
    )
    render(<Fleet />)

    expect(await screen.findByRole('alert')).toHaveTextContent(/kaput/i)
  })

  it('shows the gh runner setup form when none is installed, and opens the run modal with step rows', async () => {
    const fetchMock = mockFleet()
    render(<Fleet />)
    await screen.findByLabelText(/box/i)

    expect(await screen.findByText(/no runner installed/i)).toBeInTheDocument()
    await userEvent.type(
      screen.getByLabelText(/repo url/i),
      'https://github.com/acme/widgets',
    )
    await userEvent.type(
      screen.getByLabelText(/runner token/i),
      'ghs_test_token',
    )
    await userEvent.click(
      screen.getByRole('button', { name: /set up gh runner/i }),
    )

    const dialog = await screen.findByRole('dialog')
    expect(
      within(dialog).getByText(/set up gh runner on web-1/i),
    ).toBeInTheDocument()
    const installRow = (await within(dialog).findByText('install')).closest(
      'li',
    ) as HTMLElement
    expect(within(installRow).getByText(/runs right away/i)).toBeInTheDocument()
    const registerRow = within(dialog)
      .getByText('register_and_start')
      .closest('li') as HTMLElement
    expect(within(registerRow).getByText(/waits for your approval/i)).toBeInTheDocument()

    // Opening the dialog only previews; the run starts on the explicit button.
    await waitFor(() =>
      expect(capCalls(fetchMock, 'util.gh_runner.setup').length).toBe(1),
    )
    await userEvent.click(
      within(dialog).getByRole('button', { name: 'Set up runner' }),
    )
    await waitFor(() =>
      expect(capCalls(fetchMock, 'util.gh_runner.setup').length).toBe(2),
    )
    const [previewCall, submitCall] = capCalls(fetchMock, 'util.gh_runner.setup')
    expect(callBody(previewCall).input).toEqual({
      vps_id: 1,
      repo_url: 'https://github.com/acme/widgets',
      token: 'ghs_test_token',
      dry_run: true,
    })
    expect(callBody(submitCall).input).toEqual({
      vps_id: 1,
      repo_url: 'https://github.com/acme/widgets',
      token: 'ghs_test_token',
    })

    // Closing the modal (Escape, the dialog's only close affordance — it
    // has no close button) refreshes the gh-runner panel from the box's
    // new state instead of leaving the stale "no runner installed" form.
    // No focusable control sits inside the dialog once the job is done
    // (no `onViewFullLog` is wired in this render), so dispatch the key
    // event at the dialog node directly rather than relying on autofocus.
    fireEvent.keyDown(dialog, { key: 'Escape' })
    const ghSection = screen
      .getByText('GitHub Actions runner')
      .closest('section') as HTMLElement
    expect(
      await within(ghSection).findByText(/^installed$/i),
    ).toBeInTheDocument()
  })

  it('shows installed state and removes the runner through the confirm dialog and run modal', async () => {
    const fetchMock = mockFleet()
    render(<Fleet />)
    await screen.findByLabelText(/box/i)
    await userEvent.type(
      await screen.findByLabelText(/repo url/i),
      'https://github.com/acme/widgets',
    )
    await userEvent.type(
      screen.getByLabelText(/runner token/i),
      'ghs_test_token',
    )
    await userEvent.click(
      screen.getByRole('button', { name: /set up gh runner/i }),
    )
    const setupDialog = await screen.findByRole('dialog')
    await screen.findByText('install')
    await userEvent.click(
      within(setupDialog).getByRole('button', { name: 'Set up runner' }),
    )
    fireEvent.keyDown(setupDialog, { key: 'Escape' })
    await screen.findByRole('button', { name: /remove runner/i })

    await userEvent.click(screen.getByRole('button', { name: /remove runner/i }))
    await userEvent.type(
      screen.getByLabelText(/removal token/i),
      'ghs_removal_token',
    )
    await userEvent.click(
      screen.getByRole('button', { name: /confirm remove/i }),
    )

    const removeDialog = await screen.findByRole('dialog')
    expect(
      within(removeDialog).getByText(/remove gh runner from web-1/i),
    ).toBeInTheDocument()
    await within(removeDialog).findByText('deregister')
    await waitFor(() =>
      expect(capCalls(fetchMock, 'util.gh_runner.remove').length).toBe(1),
    )
    await userEvent.click(
      within(removeDialog).getByRole('button', { name: 'Remove runner' }),
    )
    await waitFor(() =>
      expect(capCalls(fetchMock, 'util.gh_runner.remove').length).toBe(2),
    )
    const [previewCall, submitCall] = capCalls(fetchMock, 'util.gh_runner.remove')
    expect(callBody(previewCall).input).toEqual({
      vps_id: 1,
      name: 'default',
      token: 'ghs_removal_token',
      dry_run: true,
    })
    expect(callBody(submitCall).input).toEqual({
      vps_id: 1,
      name: 'default',
      token: 'ghs_removal_token',
    })

    fireEvent.keyDown(removeDialog, { key: 'Escape' })
    expect(await screen.findByText(/no runner installed/i)).toBeInTheDocument()
  })

  it('pre-selects the box named by initialVpsId instead of the first one', async () => {
    mockFleet()
    render(<Fleet initialVpsId={2} />)
    const picker = (await screen.findByLabelText(/box/i)) as HTMLSelectElement
    expect(picker.value).toBe('2')
  })
})
