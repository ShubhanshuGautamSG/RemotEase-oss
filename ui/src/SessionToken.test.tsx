import { cleanup, fireEvent, render, screen, waitFor } from '@testing-library/react'
import { afterEach, describe, expect, it, vi } from 'vitest'
import { SessionToken } from './SessionToken'
import { seedToken } from './test/mocks'

describe('SessionToken', () => {
  afterEach(() => {
    cleanup()
    vi.unstubAllGlobals()
    localStorage.clear()
  })

  it('rotates and keeps this browser signed in with the new token', async () => {
    seedToken('old')
    const fn = vi.fn(async (url: RequestInfo | URL) => {
      const u = String(url)
      const body = u.endsWith('/api/passkeys')
        ? { required: false, passkeys: [], rp_id: 'localhost', origins: [] }
        : { token: 'new-token' }
      return new Response(JSON.stringify(body), {
        status: 200,
        headers: { 'content-type': 'application/json' },
      })
    })
    vi.stubGlobal('fetch', fn)
    render(<SessionToken />)
    ;(document.querySelector('details') as HTMLDetailsElement).open = true
    fireEvent.click(screen.getByRole('button', { name: 'Rotate session token' }))
    await waitFor(() => expect(screen.getByRole('status')).toHaveTextContent('rotated'))
    expect(localStorage.getItem('remotease.session_token')).toBe('new-token')
    expect(fn.mock.calls.some(([u]) => String(u).endsWith('/api/token/rotate'))).toBe(true)
  })

  it('shows the server error and keeps the old token', async () => {
    seedToken('old')
    vi.stubGlobal(
      'fetch',
      vi.fn(async (url: RequestInfo | URL) =>
        String(url).endsWith('/api/passkeys')
          ? new Response(JSON.stringify({ required: false, passkeys: [], rp_id: 'x', origins: [] }), {
              status: 200,
              headers: { 'content-type': 'application/json' },
            })
          : new Response(JSON.stringify({ code: 'internal', message: 'disk full' }), {
              status: 500,
              headers: { 'content-type': 'application/json' },
            }),
      ),
    )
    render(<SessionToken />)
    ;(document.querySelector('details') as HTMLDetailsElement).open = true
    fireEvent.click(screen.getByRole('button', { name: 'Rotate session token' }))
    expect(await screen.findByRole('alert')).toBeInTheDocument()
    expect(localStorage.getItem('remotease.session_token')).toBe('old')
  })
})

describe('Backup download', () => {
  it('downloads the archive and says the master key is not in it', async () => {
    seedToken('t')
    const created: Blob[] = []
    URL.createObjectURL = ((b: Blob) => (created.push(b), 'blob:x')) as typeof URL.createObjectURL
    URL.revokeObjectURL = () => {}
    vi.stubGlobal(
      'fetch',
      vi.fn(async (url: RequestInfo | URL) =>
        String(url).endsWith('/api/passkeys')
          ? new Response(JSON.stringify({ required: false, passkeys: [], rp_id: 'x', origins: [] }), {
              status: 200,
              headers: { 'content-type': 'application/json' },
            })
          : new Response('ARCHIVE', { status: 200, headers: { 'content-type': 'application/gzip' } }),
      ),
    )
    vi.spyOn(HTMLAnchorElement.prototype, 'click').mockImplementation(() => {})
    render(<SessionToken />)
    ;(document.querySelector('details') as HTMLDetailsElement).open = true
    fireEvent.click(screen.getByRole('button', { name: 'Download backup' }))
    await waitFor(() => expect(screen.getByRole('status')).toHaveTextContent('master key'))
    expect(created).toHaveLength(1)
    expect(await created[0].text()).toBe('ARCHIVE')
    cleanup()
  })
})
