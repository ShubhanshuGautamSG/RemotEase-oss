import { describe, expect, it } from 'vitest'
import { explainConnectionError, stripInternals } from './connectionError'

describe('explainConnectionError', () => {
  it('names the likely cause of a refused connection and drops the scaffolding', () => {
    const p = explainConnectionError(
      'internal error: vps 1 recorded but unreachable: ssh transport error: Connection refused (os error 111)',
    )
    expect(p.summary).toBe('ssh transport error: Connection refused (os error 111)')
    expect(p.cause).toMatch(/nothing is listening/i)
  })
  it.each([
    ['ssh authentication failed for user root', /rejected the login/i],
    ['connect timed out', /did not answer/i],
    ['No route to host (os error 113)', /no network path/i],
    ['ssh key is encrypted', /passphrase/i],
  ])('%s', (raw, cause) => {
    expect(explainConnectionError(raw).cause).toMatch(cause)
  })
  it('has no cause for something it does not recognise', () => {
    expect(explainConnectionError('weird').cause).toBeNull()
  })
  it('collapses doubled internal prefixes', () => {
    expect(stripInternals('internal: internal error: boom')).toBe('boom')
  })
})
