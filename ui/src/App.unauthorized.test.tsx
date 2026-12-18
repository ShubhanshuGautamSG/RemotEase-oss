import { cleanup, render, screen, waitFor } from '@testing-library/react'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { App } from './App'
import { api, getToken } from './api'
import { seedToken } from './test/mocks'

const json = (status: number, body: unknown) =>
  new Response(JSON.stringify(body), {
    status,
    headers: { 'content-type': 'application/json' },
  })

describe('a token the server no longer accepts', () => {
  beforeEach(() => {
    localStorage.clear()
    seedToken('old-token')
    localStorage.setItem('remotease.onboarded', '1')
  })
  afterEach(() => {
    cleanup()
    vi.unstubAllGlobals()
    localStorage.clear()
  })

  it('returns to sign-in, says why, and forgets the token', async () => {
    vi.stubGlobal('fetch', vi.fn(async () => new Response(null, { status: 401 })))
    render(<App />)
    expect(await screen.findByText('Sign in')).toBeInTheDocument()
    expect(screen.getByRole('alert')).toHaveTextContent(/no longer valid/)
    expect(screen.getByRole('alert')).toHaveTextContent('remotease token show')
    expect(getToken()).toBeNull()
  })

  it('does not sign out when the 401 raced a token rotation', async () => {
    let resolve!: (r: Response) => void
    vi.stubGlobal(
      'fetch',
      vi.fn(() => new Promise<Response>((r) => (resolve = r))),
    )
    const pending = api.listVps().catch(() => 'rejected')
    localStorage.setItem('remotease.session_token', 'new-token')
    resolve(json(401, {}))
    expect(await pending).toBe('rejected')
    expect(getToken()).toBe('new-token')
  })

  it('a wrong token typed at sign-in keeps the existing message, not the expiry notice', async () => {
    localStorage.clear()
    vi.stubGlobal('fetch', vi.fn(async () => new Response(null, { status: 401 })))
    render(<App />)
    const input = await screen.findByLabelText('Session token')
    const { fireEvent } = await import('@testing-library/react')
    fireEvent.change(input, { target: { value: 'nope' } })
    fireEvent.submit(input.closest('form')!)
    await waitFor(() => expect(screen.getByText(/was rejected/)).toBeInTheDocument())
    expect(screen.queryByText(/no longer valid/)).toBeNull()
  })
})
