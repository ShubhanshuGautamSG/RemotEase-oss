import { beforeEach, describe, expect, it, vi } from 'vitest'
import { ApiError, api, errorText } from './api'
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
