import { vi } from 'vitest'

export const TOKEN = 'test-session-token'

export function seedToken(token = TOKEN) {
  localStorage.setItem('remotease.session_token', token)
}

/** Build a fetch mock that maps method+path to a JSON (or error) response. */
export function mockFetch(
  routes: Record<string, unknown>,
  fallbackStatus = 404,
) {
  const fn = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = typeof input === 'string' ? input : input.toString()
    const method = init?.method ?? 'GET'
    const key = `${method} ${url}`
    const value = key in routes ? routes[key] : undefined
    if (value === undefined) {
      return new Response(JSON.stringify({ code: 'not_found' }), {
        status: fallbackStatus,
        headers: { 'content-type': 'application/json' },
      })
    }
    return new Response(JSON.stringify(value), {
      status: 200,
      headers: { 'content-type': 'application/json' },
    })
  })
  vi.stubGlobal('fetch', fn)
  return fn
}

/** Minimal WebSocket stand-in: records the URL, keeps a sink for handlers. */
export class MockWebSocket {
  static instances: MockWebSocket[] = []
  readonly url: string
  readonly protocols: string[]
  binaryType = 'blob'
  readyState = 1
  onopen: ((ev: Event) => void) | null = null
  onmessage: ((ev: MessageEvent) => void) | null = null
  onclose: ((ev: CloseEvent) => void) | null = null
  onerror: ((ev: Event) => void) | null = null
  sent: (string | ArrayBuffer)[] = []

  listeners: Record<string, ((ev: Event) => void)[]> = {}

  constructor(url: string, protocols?: string | string[]) {
    this.url = url
    this.protocols =
      typeof protocols === 'string' ? [protocols] : (protocols ?? [])
    MockWebSocket.instances.push(this)
  }

  send(data: string | ArrayBuffer) {
    this.sent.push(data)
  }

  addEventListener(type: string, fn: (ev: Event) => void) {
    ;(this.listeners[type] ??= []).push(fn)
  }

  removeEventListener(type: string, fn: (ev: Event) => void) {
    this.listeners[type] = (this.listeners[type] ?? []).filter(
      (f) => f !== fn,
    )
  }

  close() {
    this.readyState = 3
    const ev = new CloseEvent('close')
    this.onclose?.(ev)
    for (const fn of this.listeners['close'] ?? []) fn(ev)
  }

  emitMessage(data: unknown) {
    const payload =
      typeof data === 'string' || data instanceof ArrayBuffer
        ? data
        : JSON.stringify(data)
    this.onmessage?.(new MessageEvent('message', { data: payload }))
  }

  static install() {
    MockWebSocket.instances = []
    vi.stubGlobal('WebSocket', MockWebSocket)
  }
}
