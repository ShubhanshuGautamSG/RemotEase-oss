import { beforeEach, describe, expect, it, vi } from 'vitest'
import { ApiError, api, errorText, type ChatEvent } from './api'
import { MockWebSocket, TOKEN, mockFetch, seedToken } from './test/mocks'

describe('api websocket auth', () => {
  beforeEach(() => {
    localStorage.clear()
    seedToken()
    MockWebSocket.install()
  })

  it('mints a single-use ticket per socket — the session token never crosses the WS handshake', async () => {
    // The browser cannot set headers on `new WebSocket`. Instead of
    // offering the token as a Sec-WebSocket-Protocol value, each socket
    // first mints a bearer-authed ticket (single-use, 30s TTL) and
    // trades it via `?ticket=` — a leaked handshake grants nothing; the
    // token never leaves the HTTP surface.
    const fetchMock = mockFetch({
      'POST /api/ws-ticket': { ticket: 'ticket-abc' },
    })
    await api.shellSocket('shell-1')
    await api.jobSocket(7)

    expect(MockWebSocket.instances.length).toBe(2)
    for (const ws of MockWebSocket.instances) {
      expect(ws.url).toContain('ticket=ticket-abc')
      expect(ws.url).not.toContain('token=')
      expect(ws.url).not.toContain(TOKEN)
      // The marker subprotocol still negotiates — the token no longer
      // rides alongside it.
      expect(ws.protocols).toEqual(['remotease.bearer'])
      expect(ws.protocols).not.toContain(TOKEN)
    }
    expect(MockWebSocket.instances[0].url).toContain('/ws/shells/shell-1')
    expect(MockWebSocket.instances[1].url).toContain('/ws/jobs/7')

    // One mint per socket, bearer-authed — the token lives here only.
    const mints = fetchMock.mock.calls.filter(
      ([url, init]) =>
        url === '/api/ws-ticket' && (init as RequestInit).method === 'POST',
    )
    expect(mints.length).toBe(2)
    const init = mints[0]?.[1] as RequestInit
    const headers = init.headers as Record<string, string>
    expect(headers.authorization).toBe(`Bearer ${TOKEN}`)
  })

  it('does not open a socket when the ticket mint fails', async () => {
    // e.g. an expired session: the mint 401s and no socket is attempted —
    // better a rejected promise than an upgrade the server kills anyway.
    vi.stubGlobal(
      'fetch',
      vi.fn(
        async () =>
          new Response(JSON.stringify({ code: 'unauthorized' }), {
            status: 401,
            headers: { 'content-type': 'application/json' },
          }),
      ),
    )
    await expect(api.jobSocket(7)).rejects.toThrow()
    expect(MockWebSocket.instances.length).toBe(0)
  })
})

describe('api.cancelJob', () => {
  beforeEach(() => {
    localStorage.clear()
    seedToken()
  })

  it('POSTs to /api/jobs/{id}/cancel', async () => {
    const fetchMock = mockFetch({
      'POST /api/jobs/9/cancel': { ok: true },
    })
    const result = await api.cancelJob(9)
    expect(result.ok).toBe(true)
    expect(fetchMock).toHaveBeenCalledWith(
      '/api/jobs/9/cancel',
      expect.objectContaining({ method: 'POST' }),
    )
  })
})

describe('errorText', () => {
  const err = (code: string, message: string) =>
    new ApiError({ status: 500, code, details: { message } })

  it('drops machine prefixes from server errors', () => {
    expect(errorText(err('internal', 'internal error: vps 1 unreachable: internal error: no usable credentials'))).toBe(
      'vps 1 unreachable: no usable credentials',
    )
    expect(errorText(err('invalid_input', 'invalid input: name is required'))).toBe('name is required')
    expect(errorText(err('permission_denied', 'hetzner rejected the token'))).toBe(
      'permission_denied: hetzner rejected the token',
    )
    expect(errorText(new Error('boom'))).toBe('boom')
    expect(errorText('plain')).toBe('plain')
  })
})

describe('network failures', () => {
  beforeEach(() => {
    localStorage.clear()
    seedToken()
  })

  it('a rejected fetch says Remotease is unreachable, not "Failed to fetch"', async () => {
    vi.stubGlobal('fetch', vi.fn().mockRejectedValue(new TypeError('Failed to fetch')))
    const err = await api.listVps().catch((e: unknown) => e)
    expect(err).toBeInstanceOf(ApiError)
    expect((err as ApiError).status).toBe(0)
    expect((err as ApiError).code).toBe('unreachable')
    expect(errorText(err)).toMatch(/can.t reach remotease/i)
    expect(errorText(err)).toContain('remotease serve')
    expect(errorText(err)).not.toMatch(/unreachable:|failed to fetch/i)
    vi.unstubAllGlobals()
  })

  it('other failures (an aborted request) pass through untouched', async () => {
    const abort = new DOMException('aborted', 'AbortError')
    vi.stubGlobal('fetch', vi.fn().mockRejectedValue(abort))
    await expect(api.listVps()).rejects.toBe(abort)
    vi.unstubAllGlobals()
  })
})

describe('page chat API', () => {
  beforeEach(() => {
    localStorage.clear()
    seedToken()
  })

  it('loads a page conversation with the bearer token', async () => {
    const fetchMock = mockFetch({
      'GET /api/ai-chat/inventory': {
        page: 'inventory',
        messages: [],
        generation_active: false,
      },
    })

    await expect(api.pageChat('inventory')).resolves.toEqual({
      page: 'inventory',
      messages: [],
      generation_active: false,
    })

    expect(fetchMock).toHaveBeenCalledWith(
      '/api/ai-chat/inventory',
      expect.objectContaining({
        headers: expect.objectContaining({ authorization: `Bearer ${TOKEN}` }),
      }),
    )
  })

  it('sends, retries, and stops with bearer auth and abort propagation', async () => {
    const calls: { url: string; init: RequestInit }[] = []
    vi.stubGlobal(
      'fetch',
      vi.fn(async (input: RequestInfo | URL, init: RequestInit = {}) => {
        calls.push({ url: input.toString(), init })
        if (init.method === 'DELETE') {
          return new Response(JSON.stringify({ stopped: true }), {
            status: 200,
            headers: { 'content-type': 'application/json' },
          })
        }
        return new Response(
          'data: {"type":"delta","text":"answer"}\n\ndata: {"type":"done"}\n\n',
          {
            status: 200,
            headers: { 'content-type': 'text/event-stream' },
          },
        )
      }),
    )
    const controller = new AbortController()
    const sent: ChatEvent[] = []
    const retried: ChatEvent[] = []

    await api.sendPageChat('fleet', 'turn-123', 'Show fleet', controller.signal, (event) =>
      sent.push(event),
    )
    await api.retryPageChat('fleet', 'turn-123', controller.signal, (event) =>
      retried.push(event),
    )
    await expect(api.stopPageChat('fleet')).resolves.toEqual({ stopped: true })

    expect(sent).toEqual([
      { type: 'delta', text: 'answer' },
      { type: 'done' },
    ])
    expect(retried).toEqual(sent)
    expect(calls.map(({ url }) => url)).toEqual([
      '/api/ai-chat/fleet/messages',
      '/api/ai-chat/fleet/messages/turn-123/retry',
      '/api/ai-chat/fleet/generation',
    ])
    expect(calls[0].init.method).toBe('POST')
    expect(JSON.parse(String(calls[0].init.body))).toEqual({
      turn_id: 'turn-123',
      content: 'Show fleet',
    })
    expect(calls[1].init.body).toBeUndefined()
    expect(calls[0].init.signal).toBe(controller.signal)
    expect(calls[1].init.signal).toBe(controller.signal)
    for (const { init } of calls) {
      expect(init.headers).toEqual(
        expect.objectContaining({ authorization: `Bearer ${TOKEN}` }),
      )
    }
  })

  it('preserves structured HTTP errors from a streamed send', async () => {
    vi.stubGlobal(
      'fetch',
      vi.fn(async () =>
        new Response(JSON.stringify({ code: 'conflict', message: 'turn is active' }), {
          status: 409,
          headers: { 'content-type': 'application/json' },
        }),
      ),
    )

    await expect(
      api.sendPageChat('fleet', 'turn-123', 'Show fleet', new AbortController().signal, () => {}),
    ).rejects.toMatchObject({ status: 409, code: 'conflict' })
  })
})
