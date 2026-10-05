import { beforeEach, describe, expect, it } from 'vitest'
import { api } from './api'
import { MockWebSocket, TOKEN, seedToken } from './test/mocks'

describe('api websocket auth', () => {
  beforeEach(() => {
    localStorage.clear()
    seedToken()
    MockWebSocket.install()
  })

  it('keeps the session token out of the ws URL — it rides the subprotocol header', () => {
    // "Token never in URLs" constraint: URLs leak into logs; the browser
    // cannot set headers on `new WebSocket`, so the token is offered as a
    // Sec-WebSocket-Protocol value the server checks during the upgrade.
    api.shellSocket('shell-1')
    api.jobSocket(7)

    expect(MockWebSocket.instances.length).toBe(2)
    for (const ws of MockWebSocket.instances) {
      expect(ws.url).not.toContain('token=')
      expect(ws.url).not.toContain(TOKEN)
      expect(ws.protocols).toContain(TOKEN)
      // Marker protocol the server selects and echoes — not the token.
      expect(ws.protocols[0]).toBe('remotease.bearer')
    }
    expect(MockWebSocket.instances[0].url).toContain('/ws/shells/shell-1')
    expect(MockWebSocket.instances[1].url).toContain('/ws/jobs/7')
  })
})
