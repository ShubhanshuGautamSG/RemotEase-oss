import { StrictMode } from 'react'
import { act, render, screen, waitFor, within } from '@testing-library/react'
import userEvent from '@testing-library/user-event'
import { beforeEach, describe, expect, it, vi } from 'vitest'
import { Terminal as XTerm } from '@xterm/xterm'
import { SearchAddon } from '@xterm/addon-search'
import { MockWebSocket, seedToken } from '../test/mocks'
import { Terminal } from './Terminal'

vi.mock('@xterm/xterm', () => {
  class MockXTerm {
    static instances: MockXTerm[] = []
    cols = 80
    rows = 24
    addons: unknown[] = []
    keyHandler: ((ev: KeyboardEvent) => boolean) | null = null
    constructor() {
      MockXTerm.instances.push(this)
    }
    loadAddon(addon: unknown) {
      this.addons.push(addon)
    }
    attachCustomKeyEventHandler(fn: (ev: KeyboardEvent) => boolean) {
      this.keyHandler = fn
    }
    open() {}
    writes: (string | Uint8Array)[] = []
    write(data: string | Uint8Array) {
      this.writes.push(data)
    }
    disposed = false
    dispose() {
      this.disposed = true
    }
    onData() {}
    focus() {}
  }
  return { Terminal: MockXTerm }
})
vi.mock('@xterm/addon-fit', () => ({
  FitAddon: class {
    fit() {}
  },
}))
vi.mock('@xterm/addon-search', () => {
  class MockSearchAddon {
    static instances: MockSearchAddon[] = []
    finds: string[] = []
    constructor() {
      MockSearchAddon.instances.push(this)
    }
    findNext(query: string) {
      this.finds.push(query)
      return true
    }
    findPrevious() {
      return true
    }
    dispose() {}
  }
  return { SearchAddon: MockSearchAddon }
})

interface MockTermShape {
  addons: unknown[]
  keyHandler: ((ev: KeyboardEvent) => boolean) | null
  writes: (string | Uint8Array)[]
  disposed: boolean
}

function mockTerms(): MockTermShape[] {
  return (XTerm as unknown as { instances: MockTermShape[] }).instances
}

function searchAddons(): { finds: string[] }[] {
  return (SearchAddon as unknown as { instances: { finds: string[] }[] })
    .instances
}

function json(value: unknown, status = 200) {
  return new Response(JSON.stringify(value), {
    status,
    headers: { 'content-type': 'application/json' },
  })
}

interface LiveShell {
  id: string
  cli?: string
  vps_id?: number | null
  operator?: boolean
  exited?: boolean
}

function mockShells(
  opts: {
    users?: { name: string; home: string }[]
    shells?: LiveShell[]
    boxes?: { id: number; name: string; ssh_user: string; ip: string; status: string }[]
  } = {},
) {
  const fn = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = typeof input === 'string' ? input : input.toString()
    if (url === '/api/shells' && init?.method === 'POST') {
      return json({ id: 'shell-1' })
    }
    // The WS attach mints a single-use ticket first (M8 ws tickets).
    if (url === '/api/ws-ticket' && init?.method === 'POST') {
      return json({ ticket: 'ticket-1' })
    }
    if (url === '/api/shells' && (init?.method ?? 'GET') === 'GET') {
      return json({
        shells: (opts.shells ?? []).map((s) => ({
          cli: 'claude',
          vps_id: null,
          operator: false,
          exited: false,
          cwd: null,
          seq: 0,
          history_id: null,
          ...s,
        })),
      })
    }
    if (url.startsWith('/api/shells/') && init?.method === 'DELETE') {
      return json({ ok: true })
    }
    if (url === '/api/cap/vps.list' && init?.method === 'POST') {
      return json({ vps: opts.boxes ?? [] })
    }
    if (url === '/api/cap/vps.list_users' && init?.method === 'POST') {
      return json({ users: opts.users ?? [] })
    }
    return json({ code: 'not_found' }, 404)
  })
  vi.stubGlobal('fetch', fn)
  return fn
}

function shellPosts(fetchMock: ReturnType<typeof mockShells>) {
  return fetchMock.mock.calls
    .filter(([url, init]) => {
      const i = init as RequestInit | undefined
      return String(url) === '/api/shells' && i?.method === 'POST'
    })
    .map(([, init]) =>
      JSON.parse((init as RequestInit).body as string) as Record<
        string,
        unknown
      >,
    )
}

describe('Terminal', () => {
  beforeEach(() => {
    localStorage.clear()
    seedToken()
    MockWebSocket.install()
    mockTerms().length = 0
    searchAddons().length = 0
  })

  it('posts only the cli for a local shell', async () => {
    const fetchMock = mockShells()
    const user = userEvent.setup()
    render(<Terminal />)

    await user.click(screen.getByLabelText(/codex/i))
    await user.click(screen.getByRole('button', { name: /open shell/i }))

    await waitFor(() => expect(shellPosts(fetchMock).length).toBe(1))
    expect(shellPosts(fetchMock)[0]).toEqual({ cli: 'codex' })
  })

  it('keeps an ordinary local shell alive when Terminal unmounts', async () => {
    const fetchMock = mockShells()
    const user = userEvent.setup()
    const { unmount } = render(<Terminal />)

    await user.click(screen.getByLabelText(/^sh/i))
    await user.click(screen.getByRole('button', { name: /open shell/i }))
    await waitFor(() => expect(shellPosts(fetchMock)).toHaveLength(1))
    unmount()

    const deletes = fetchMock.mock.calls.filter(
      ([url, init]) =>
        String(url) === '/api/shells/shell-1' &&
        (init as RequestInit | undefined)?.method === 'DELETE',
    )
    expect(deletes).toHaveLength(0)
  })

  it('offers a host picker and opens a plain shell on the chosen box', async () => {
    const fetchMock = mockShells({
      boxes: [
        { id: 7, name: 'web-1', ssh_user: 'ubuntu', ip: '10.0.0.7', status: 'reachable' },
        { id: 8, name: 'gone', ssh_user: 'root', ip: '10.0.0.8', status: 'destroyed' },
      ],
    })
    const user = userEvent.setup()
    render(<Terminal />)
    const host = await screen.findByLabelText('Host')
    await waitFor(() => expect(within(host).getByRole('option', { name: /web-1/ })).toBeInTheDocument())
    expect(within(host).queryByRole('option', { name: /gone/ })).toBeNull()
    await user.selectOptions(host, '7')
    await user.click(screen.getByLabelText(/^sh/i))
    await user.click(screen.getByRole('button', { name: /open shell/i }))
    await waitFor(() => expect(shellPosts(fetchMock)).toHaveLength(1))
    expect(shellPosts(fetchMock)[0]).toEqual({ cli: 'sh', vps_id: 7 })
    // Back to this computer: a local shell again.
    await user.selectOptions(host, '')
    expect(screen.queryByText(/^on web-1/)).toBeNull()
  })

  it('keeps operator and remote sessions alive when Terminal unmounts', async () => {
    const fetchMock = mockShells()
    const user = userEvent.setup()
    const { unmount } = render(<Terminal remote={{ vpsId: 2, cli: 'claude', boxName: 'db-1' }} />)
    await waitFor(() => expect(shellPosts(fetchMock)).toHaveLength(1))
    await waitFor(() => expect(MockWebSocket.instances.length).toBe(1))
    unmount()
    expect(
      fetchMock.mock.calls.filter(([, init]) => (init as RequestInit | undefined)?.method === 'DELETE'),
    ).toHaveLength(0)
    expect(MockWebSocket.instances[0].readyState).toBe(3)
    void user
  })

  it('reattaches to a live operator session instead of starting another', async () => {
    const fetchMock = mockShells({ shells: [{ id: 'op-1', operator: true }] })
    render(<Terminal ask={1} />)
    await waitFor(() => expect(MockWebSocket.instances.length).toBe(1))
    expect(shellPosts(fetchMock)).toHaveLength(0)
    expect(screen.getByLabelText(/ask remotease/i)).toBeChecked()
  })

  it('reattaches to the box shell a Fleet target points at', async () => {
    const fetchMock = mockShells({ shells: [{ id: 'box-1', vps_id: 2 }, { id: 'other', vps_id: 3 }] })
    render(<Terminal remote={{ vpsId: 2, cli: 'claude', boxName: 'db-1' }} />)
    await waitFor(() => expect(MockWebSocket.instances.length).toBe(1))
    expect(shellPosts(fetchMock)).toHaveLength(0)
    expect(MockWebSocket.instances[0].url).toContain('/ws/shells/box-1')
  })

  it('ends a session only after confirmation, then offers Open shell again', async () => {
    const fetchMock = mockShells({ shells: [{ id: 'shell-1' }] })
    const user = userEvent.setup()
    render(<Terminal />)
    await waitFor(() => expect(MockWebSocket.instances.length).toBe(1))
    await user.click(screen.getByRole('button', { name: /^end session$/i }))
    const dialog = screen.getByRole('dialog')
    const deletes = () =>
      fetchMock.mock.calls.filter(([, init]) => (init as RequestInit | undefined)?.method === 'DELETE')
    expect(deletes()).toHaveLength(0)
    await user.click(within(dialog).getByRole('button', { name: /^end session$/i }))
    await waitFor(() => expect(deletes()).toHaveLength(1))
    expect(String(deletes()[0][0])).toBe('/api/shells/shell-1')
    expect(await screen.findByRole('button', { name: /open shell/i })).toBeInTheDocument()
  })

  it('asks the server to launch as an operator and shows the lock badge', async () => {
    const fn = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
      const url = typeof input === 'string' ? input : input.toString()
      if (url === '/api/shells' && init?.method === 'POST') {
        return json({ id: 'shell-1', operator: { mcp: true, restricted: true } })
      }
      if (url === '/api/ws-ticket' && init?.method === 'POST') {
        return json({ ticket: 'ticket-1' })
      }
      return json({ code: 'not_found' }, 404)
    })
    vi.stubGlobal('fetch', fn)
    const user = userEvent.setup()
    render(<Terminal />)

    await user.click(screen.getByLabelText(/ask remotease/i))
    await user.click(screen.getByRole('button', { name: /open shell/i }))

    await waitFor(() => expect(shellPosts(fn).length).toBe(1))
    expect(shellPosts(fn)[0]).toEqual({ cli: 'claude', operator: true })
    expect(await screen.findByText(/locked to remotease tools/i)).toBeInTheDocument()
    expect(screen.getByText('Not sandboxed')).toBeInTheDocument()
  })

  it('starts an operator session straight away when asked from elsewhere', async () => {
    const fn = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
      const url = typeof input === 'string' ? input : input.toString()
      if (url === '/api/shells' && init?.method === 'POST') {
        return json({ id: 'shell-1', operator: { mcp: true, restricted: true } })
      }
      if (url === '/api/ws-ticket' && init?.method === 'POST') {
        return json({ ticket: 'ticket-1' })
      }
      return json({ code: 'not_found' }, 404)
    })
    vi.stubGlobal('fetch', fn)
    render(<Terminal ask={1} />)

    await waitFor(() => expect(shellPosts(fn).length).toBe(1))
    expect(shellPosts(fn)[0]).toEqual({ cli: 'claude', operator: true })
    expect(screen.getByLabelText(/ask remotease/i)).toBeChecked()
  })

  it('shows when the operator CLI runs in the filesystem sandbox', async () => {
    const fn = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
      const url = typeof input === 'string' ? input : input.toString()
      if (url === '/api/shells' && init?.method === 'POST') {
        return json({ id: 'shell-1', operator: { mcp: true, restricted: false, sandboxed: true } })
      }
      if (url === '/api/ws-ticket' && init?.method === 'POST') {
        return json({ ticket: 'ticket-1' })
      }
      return json({ code: 'not_found' }, 404)
    })
    vi.stubGlobal('fetch', fn)
    render(<Terminal ask={1} />)
    expect(await screen.findByText('Sandboxed')).toBeInTheDocument()
  })

  it('warns when the operator CLI keeps its own tools', async () => {
    const fn = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
      const url = typeof input === 'string' ? input : input.toString()
      if (url === '/api/shells' && init?.method === 'POST') {
        return json({ id: 'shell-1', operator: { mcp: true, restricted: false } })
      }
      if (url === '/api/ws-ticket' && init?.method === 'POST') {
        return json({ ticket: 'ticket-1' })
      }
      return json({ code: 'not_found' }, 404)
    })
    vi.stubGlobal('fetch', fn)
    const user = userEvent.setup()
    render(<Terminal />)

    await user.click(screen.getByLabelText(/devin/i))
    await user.click(screen.getByLabelText(/ask remotease/i))
    await user.click(screen.getByRole('button', { name: /open shell/i }))

    expect(await screen.findByText(/CLI keeps its own tools/i)).toBeInTheDocument()
  })

  it('disables operator mode for the plain sh shell', async () => {
    mockShells()
    const user = userEvent.setup()
    render(<Terminal />)

    await user.click(screen.getByLabelText(/^sh/i))
    expect(screen.getByLabelText(/ask remotease/i)).toBeDisabled()
  })

  it('auto-opens a remote shell with vps_id when a target is handed in', async () => {
    const fetchMock = mockShells()
    render(
      <Terminal remote={{ vpsId: 2, cli: 'claude', boxName: 'db-1' }} />,
    )

    await waitFor(() => expect(shellPosts(fetchMock).length).toBe(1))
    expect(shellPosts(fetchMock)[0]).toEqual({ cli: 'claude', vps_id: 2 })
    expect(screen.getByText(/^on db-1/)).toBeInTheDocument()
  })

  it('offers an as-user picker and sends user when a non-default one is picked', async () => {
    const fetchMock = mockShells({
      users: [
        { name: 'deploy', home: '/home/deploy' },
        { name: 'alice', home: '/home/alice' },
      ],
    })
    const user = userEvent.setup()
    render(
      <Terminal remote={{ vpsId: 2, cli: 'claude', boxName: 'db-1' }} />,
    )

    await waitFor(() => expect(shellPosts(fetchMock).length).toBe(1))
    expect(shellPosts(fetchMock)[0]).toEqual({ cli: 'claude', vps_id: 2 })

    const picker = await screen.findByLabelText('As user')
    await user.selectOptions(picker, 'alice')
    await user.click(screen.getByRole('button', { name: /new session/i }))
    await user.click(screen.getByRole('button', { name: /end it and start new/i }))

    await waitFor(() => expect(shellPosts(fetchMock).length).toBe(2))
    expect(shellPosts(fetchMock)[1]).toEqual({
      cli: 'claude',
      vps_id: 2,
      user: 'alice',
    })
  })

  it('closes the superseded shell when the auto-open effect double-fires', async () => {
    // StrictMode (main.tsx) double-invokes mount effects in dev: both
    // POSTs fire, but the first shell must be closed and only one WS
    // may attach — otherwise a remote ssh session + xterm are orphaned.
    let n = 0
    const fn = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
      const url = typeof input === 'string' ? input : input.toString()
      if (url === '/api/shells' && init?.method === 'POST') {
        n += 1
        return json({ id: `shell-${n}` })
      }
      if (url === '/api/ws-ticket' && init?.method === 'POST') {
        return json({ ticket: `ticket-${n}` })
      }
      if (init?.method === 'DELETE') return json({ ok: true })
      return json({ code: 'not_found' }, 404)
    })
    vi.stubGlobal('fetch', fn)

    render(
      <StrictMode>
        <Terminal remote={{ vpsId: 2, cli: 'claude', boxName: 'db-1' }} />
      </StrictMode>,
    )

    await waitFor(() => expect(shellPosts(fn).length).toBe(2))
    await waitFor(() => {
      const deletes = fn.mock.calls.filter(
        ([url, init]) =>
          String(url).startsWith('/api/shells/') &&
          (init as RequestInit | undefined)?.method === 'DELETE',
      )
      expect(deletes.length).toBe(1)
      expect(String(deletes[0][0])).toBe('/api/shells/shell-1')
    })
    expect(MockWebSocket.instances.length).toBe(1)
  })

  it('closes the spawned shell when the ws ticket mint fails', async () => {
    // openShell already created a server-side shell/PTY — if the
    // ticket mint then throws (expiring session → 401, network drop),
    // the shell must still be deleted or it orphans on the box.
    const fn = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
      const url = typeof input === 'string' ? input : input.toString()
      if (url === '/api/shells' && init?.method === 'POST') {
        return json({ id: 'shell-1' })
      }
      if (url === '/api/ws-ticket' && init?.method === 'POST') {
        return json({ code: 'unauthorized', message: 'unauthorized' }, 401)
      }
      if (init?.method === 'DELETE') return json({ ok: true })
      return json({ code: 'not_found' }, 404)
    })
    vi.stubGlobal('fetch', fn)
    const user = userEvent.setup()
    render(<Terminal />)

    await user.click(screen.getByRole('button', { name: /open shell/i }))

    await waitFor(() => {
      const deletes = fn.mock.calls.filter(
        ([url, init]) =>
          String(url) === '/api/shells/shell-1' &&
          (init as RequestInit | undefined)?.method === 'DELETE',
      )
      expect(deletes.length).toBe(1)
    })
    expect(await screen.findByRole('alert')).toHaveTextContent(
      /unauthorized/i,
    )
    expect(MockWebSocket.instances.length).toBe(0)
  })

  it('offers bootstrap install when an npm-managed cli is missing, then opens', async () => {
    // Missing CLI → cli_not_installed → "Install" affordance →
    // cli.bootstrap job → poll → done → the shell opens itself.
    let shellPosts = 0
    const fn = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
      const url = typeof input === 'string' ? input : input.toString()
      if (url === '/api/shells' && init?.method === 'POST') {
        shellPosts += 1
        if (shellPosts === 1) {
          return json(
            {
              code: 'cli_not_installed',
              message: 'cli not installed: claude',
              install_hint: 'install claude',
            },
            400,
          )
        }
        return json({ id: 'shell-2' })
      }
      if (url === '/api/ws-ticket' && init?.method === 'POST') {
        return json({ ticket: 'ticket-1' })
      }
      if (url === '/api/cap/cli.bootstrap' && init?.method === 'POST') {
        return json({ job_id: 41 })
      }
      if (url === '/api/jobs/41') {
        return json({ id: 41, capability: 'cli.bootstrap', state: { state: 'done' } })
      }
      return json({ code: 'not_found' }, 404)
    })
    vi.stubGlobal('fetch', fn)
    const user = userEvent.setup()
    render(<Terminal />)

    await user.click(screen.getByRole('button', { name: /open shell/i }))
    const install = await screen.findByRole('button', { name: /install claude/i })
    await user.click(install)

    // bootstrap job submitted, then the open retried on its own.
    await waitFor(() => expect(shellPosts).toBe(2))
    const capCalls = fn.mock.calls.filter(
      ([url]) => String(url) === '/api/cap/cli.bootstrap',
    )
    expect(capCalls.length).toBe(1)
    expect(
      JSON.parse((capCalls[0][1] as RequestInit).body as string),
    ).toEqual({ input: { cli: 'claude' } })
  })

  it('surfaces an approval wait instead of retrying while the job is gated', async () => {
    const fn = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
      const url = typeof input === 'string' ? input : input.toString()
      if (url === '/api/shells' && init?.method === 'POST') {
        return json(
          { code: 'cli_not_installed', message: 'missing', install_hint: 'x' },
          400,
        )
      }
      if (url === '/api/cap/cli.bootstrap' && init?.method === 'POST') {
        return json({ job_id: 7 })
      }
      if (url === '/api/jobs/7') {
        return json({
          id: 7,
          capability: 'cli.bootstrap',
          state: { state: 'awaiting', step: 'install' },
        })
      }
      return json({ code: 'not_found' }, 404)
    })
    vi.stubGlobal('fetch', fn)
    const user = userEvent.setup()
    render(<Terminal />)

    await user.click(screen.getByRole('button', { name: /open shell/i }))
    await user.click(await screen.findByRole('button', { name: /install claude/i }))

    await screen.findByText(/approval/i)
  })

  it('sends menu keys from the on-screen key bar', async () => {
    // Trust prompts and pickers are keyboard-only menus; a phone or a mouse
    // click can't reach them without these buttons.
    mockShells()
    const user = userEvent.setup()
    render(<Terminal />)

    await user.click(screen.getByRole('button', { name: /open shell/i }))
    await waitFor(() => expect(MockWebSocket.instances.length).toBe(1))
    const ws = MockWebSocket.instances[0]
    act(() => ws.onopen?.(new Event('open')))

    await user.click(await screen.findByRole('button', { name: 'Down' }))
    await user.click(screen.getByRole('button', { name: 'Enter' }))
    expect(ws.sent).toEqual(['\x1b[B', '\r'])
  })

  it('shows a closed banner whose Reconnect only reattaches to the running session', async () => {
    // The WS is the shell's lifeline, but the session outlives it: Reconnect
    // opens a new socket on the same shell and never spawns another one.
    const fetchMock = mockShells({ shells: [{ id: 'shell-1' }] })
    const user = userEvent.setup()
    render(<Terminal />)

    // The mount rediscovers the live session on its own.
    await waitFor(() => expect(MockWebSocket.instances.length).toBe(1))
    act(() => {
      MockWebSocket.instances[0].close()
    })

    const banner = await screen.findByRole('status')
    expect(banner).toHaveTextContent(/connection closed/i)
    await user.click(
      within(banner).getByRole('button', { name: /reconnect/i }),
    )

    await waitFor(() => expect(MockWebSocket.instances.length).toBe(2))
    expect(shellPosts(fetchMock)).toHaveLength(0)
  })

  it('does not respawn when the session behind a closed socket has ended', async () => {
    const shells: LiveShell[] = [{ id: 'shell-1' }]
    const fetchMock = mockShells({ shells })
    const user = userEvent.setup()
    render(<Terminal />)
    await waitFor(() => expect(MockWebSocket.instances.length).toBe(1))
    shells[0].exited = true
    act(() => {
      MockWebSocket.instances[0].close()
    })
    const banner = await screen.findByRole('status')
    await user.click(within(banner).getByRole('button', { name: /reconnect/i }))

    expect(await screen.findByRole('alert')).toHaveTextContent(/session has ended/i)
    expect(shellPosts(fetchMock)).toHaveLength(0)
    expect(screen.getByRole('button', { name: /open shell/i })).toBeInTheDocument()
  })

  it('ignores a late close event from a superseded socket', async () => {
    // Browsers dispatch 'close' asynchronously: when open() swaps in a
    // fresh socket, the old socket's queued close event can land after
    // the new one is connected. It must not flip the UI back to closed
    // or write into the already-disposed xterm. MockWebSocket.close()
    // fires onclose synchronously, so the test defers the event the way
    // a real browser does.
    const fetchMock = mockShells()
    const user = userEvent.setup()
    render(<Terminal />)

    await user.click(screen.getByRole('button', { name: /open shell/i }))
    await waitFor(() => expect(MockWebSocket.instances.length).toBe(1))
    const stale = MockWebSocket.instances[0]
    act(() => stale.onopen?.(new Event('open')))

    // open() calls socketRef.current?.close() — defer the dispatch.
    let fireLateClose = () => {}
    stale.close = () => {
      stale.readyState = 3
      fireLateClose = () => {
        const ev = new CloseEvent('close')
        stale.onclose?.(ev)
        for (const fn of stale.listeners['close'] ?? []) fn(ev)
      }
    }

    await user.click(screen.getByRole('button', { name: /new session/i }))
    await user.click(screen.getByRole('button', { name: /end it and start new/i }))
    await waitFor(() => expect(MockWebSocket.instances.length).toBe(2))
    act(() => MockWebSocket.instances[1].onopen?.(new Event('open')))
    expect(screen.getByText('connected')).toBeInTheDocument()

    // The superseded socket's queued close event lands now.
    act(() => fireLateClose())

    expect(screen.queryByRole('status')).not.toBeInTheDocument()
    expect(screen.getByText('connected')).toBeInTheDocument()
    expect(
      screen.getByRole('button', { name: /end session/i }),
    ).toBeInTheDocument()
    const oldTerm = mockTerms()[0]
    expect(oldTerm.disposed).toBe(true)
    expect(
      oldTerm.writes
        .filter((w): w is string => typeof w === 'string')
        .join(''),
    ).not.toContain('connection closed')
    expect(shellPosts(fetchMock).length).toBe(2)
  })

  it('badges each picker row with the cli.status install state', async () => {
    const fn = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
      const url = typeof input === 'string' ? input : input.toString()
      if (url === '/api/cap/cli.status' && init?.method === 'POST') {
        return json({
          node: true,
          clis: {
            claude: true,
            devin: false,
            codex: true,
            gemini: false,
          },
        })
      }
      return json({ code: 'not_found' }, 404)
    })
    vi.stubGlobal('fetch', fn)
    render(<Terminal />)

    const row = (kind: string) =>
      document
        .querySelector(`input[value="${kind}"]`)!
        .closest('label') as HTMLElement

    await within(row('claude')).findByText('installed')
    expect(
      within(row('devin')).getByText('not installed'),
    ).toBeInTheDocument()
    expect(
      within(row('codex')).getByText('installed'),
    ).toBeInTheDocument()
    expect(
      within(row('gemini')).getByText('not installed'),
    ).toBeInTheDocument()
    // sh is the host's own shell — always available.
    expect(within(row('sh')).getByText('installed')).toBeInTheDocument()
  })

  it('registers SearchAddon and opens a search box on Ctrl+F', async () => {
    mockShells()
    const user = userEvent.setup()
    render(<Terminal />)

    await user.click(screen.getByRole('button', { name: /open shell/i }))
    await waitFor(() => expect(mockTerms().length).toBe(1))

    const term = mockTerms()[0]
    expect(searchAddons().length).toBe(1)
    expect(term.addons).toContain(searchAddons()[0])

    // Ctrl+F opens the search box and must not reach the pty as ^F.
    let swallowed: boolean | undefined
    act(() => {
      swallowed =
        term.keyHandler?.(
          new KeyboardEvent('keydown', { key: 'f', ctrlKey: true }),
        ) ?? true
    })
    expect(swallowed).toBe(false)

    const box = await screen.findByLabelText(/search/i)
    await user.type(box, 'needle{Enter}')
    expect(searchAddons()[0].finds).toContain('needle')
  })

  it('lets keyboard users leave the terminal with F6', async () => {
    mockShells()
    const user = userEvent.setup()
    render(<Terminal />)
    await user.click(screen.getByRole('button', { name: /open shell/i }))
    await waitFor(() => expect(mockTerms().length).toBe(1))

    expect(screen.getByLabelText('Terminal')).toHaveAccessibleDescription(/F6/)
    let handled: boolean | undefined
    act(() => {
      handled = mockTerms()[0].keyHandler?.(new KeyboardEvent('keydown', { key: 'F6' })) ?? true
    })
    expect(handled).toBe(false) // not forwarded to the pty
    expect(document.activeElement?.closest('.terminal-picker')).not.toBeNull()
  })

  it('drops the box binding when the remote prop clears', async () => {
    // A manual Terminal nav hop passes remote=null; a mounted view must
    // shed the Fleet target rather than keep showing "on <box>".
    const fetchMock = mockShells()
    const { rerender } = render(
      <Terminal remote={{ vpsId: 2, cli: 'claude', boxName: 'db-1' }} />,
    )
    await waitFor(() => expect(shellPosts(fetchMock).length).toBe(1))
    expect(screen.getByText(/^on db-1/)).toBeInTheDocument()

    rerender(<Terminal remote={null} />)

    await waitFor(() =>
      expect(screen.queryByText(/^on db-1/)).not.toBeInTheDocument(),
    )
    expect(shellPosts(fetchMock).length).toBe(1)
  })
})
