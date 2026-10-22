import { fireEvent, render, screen, waitFor } from '@testing-library/react'
import userEvent from '@testing-library/user-event'
import { beforeEach, describe, expect, it, vi } from 'vitest'
import { mockFetch, seedToken } from '../test/mocks'
import { Import } from './Import'

describe('Import', () => {
  beforeEach(() => {
    localStorage.clear()
    seedToken()
  })

  it('submits POST /api/cap/vps.import with the form as capability input', async () => {
    const fetchMock = mockFetch({
      'POST /api/cap/vps.import': {
        vps: { id: 3, name: 'vps-1.2.3.4', ip: '1.2.3.4', status: 'reachable' },
        probe: { uname: 'Linux x86_64' },
      },
    })
    const user = userEvent.setup()
    render(<Import />)

    await user.type(screen.getByLabelText(/ip address/i), '1.2.3.4')
    await user.type(screen.getByLabelText(/root password/i), 's3cret-pw')
    await user.click(screen.getByRole('button', { name: /import/i }))

    await waitFor(() => expect(fetchMock).toHaveBeenCalledTimes(1))
    const [url, init] = fetchMock.mock.calls[0] as unknown as [string, RequestInit]
    expect(url).toBe('/api/cap/vps.import')
    expect(init.method).toBe('POST')
    const body = JSON.parse(init.body as string)
    expect(body).toEqual({
      input: { ip: '1.2.3.4', ssh_port: 22, root_password: 's3cret-pw' },
    })
    expect(init.headers).toMatchObject({ authorization: 'Bearer test-session-token' })
  })

  it('warns that the root password is stored encrypted', () => {
    render(<Import />)
    expect(screen.getByText(/encrypted/i)).toBeInTheDocument()
  })

  it('imports with an SSH key: seals it, adds the row with the user, then probes', async () => {
    const calls: { url: string; body: any }[] = []
    vi.stubGlobal(
      'fetch',
      vi.fn(async (url: RequestInfo | URL, init?: RequestInit) => {
        const u = String(url)
        calls.push({ url: u, body: init?.body ? JSON.parse(String(init.body)) : null })
        const out = u.endsWith('secrets.put')
          ? { ref: 'key:01ABC' }
          : u.endsWith('inventory.vps.add')
            ? { id: 5, name: 'free-1', ip: '1.2.3.4' }
            : { reachable: true }
        return new Response(JSON.stringify(out), { status: 200, headers: { 'content-type': 'application/json' } })
      }),
    )
    const onImported = vi.fn()
    const user = userEvent.setup()
    render(<Import onImported={onImported} />)

    await user.type(screen.getByLabelText(/ip address/i), '1.2.3.4')
    await user.type(screen.getByLabelText(/^name/i), 'free-1')
    await user.click(screen.getByRole('radio', { name: /ssh key/i }))
    const submit = screen.getByRole('button', { name: /import/i })
    expect(submit).toBeDisabled() // no key yet
    await user.clear(screen.getByLabelText(/ssh user/i))
    await user.type(screen.getByLabelText(/ssh user/i), 'ubuntu')
    fireEvent.change(screen.getByLabelText(/private key/i), {
      target: { value: '-----BEGIN OPENSSH PRIVATE KEY-----\nAAAA\n-----END OPENSSH PRIVATE KEY-----' },
    })
    expect(submit).toBeEnabled()
    await user.click(submit)

    await waitFor(() => expect(onImported).toHaveBeenCalledWith(5))
    expect(calls.map((c) => c.url.split('/').pop())).toEqual(['secrets.put', 'inventory.vps.add', 'vps.probe'])
    expect(calls[0].body.input.kind).toBe('key')
    expect(calls[1].body.input).toMatchObject({ name: 'free-1', ssh_user: 'ubuntu', key_ref: 'key:01ABC', ssh_port: 22 })
    // The key text goes only to secrets.put — never into the inventory row.
    expect(JSON.stringify(calls[1].body)).not.toContain('PRIVATE KEY')
    expect(calls.some((c) => c.url.endsWith('vps.import'))).toBe(false)
  })

  it('sends the key passphrase to secrets.put only when one is entered', async () => {
    const calls: { url: string; body: any }[] = []
    vi.stubGlobal(
      'fetch',
      vi.fn(async (url: RequestInfo | URL, init?: RequestInit) => {
        const u = String(url)
        calls.push({ url: u, body: init?.body ? JSON.parse(String(init.body)) : null })
        const out = u.endsWith('secrets.put') ? { ref: 'key:1' } : { id: 5, name: 'x' }
        return new Response(JSON.stringify(out), { status: 200, headers: { 'content-type': 'application/json' } })
      }),
    )
    const user = userEvent.setup()
    render(<Import />)
    await user.type(screen.getByLabelText(/ip address/i), '1.2.3.4')
    await user.click(screen.getByRole('radio', { name: /ssh key/i }))
    fireEvent.change(screen.getByLabelText(/private key/i), {
      target: { value: '-----BEGIN OPENSSH PRIVATE KEY-----\nAAAA\n-----END OPENSSH PRIVATE KEY-----' },
    })
    await user.type(screen.getByLabelText(/key passphrase/i), 'hunter2')
    await user.click(screen.getByRole('button', { name: /import/i }))

    await waitFor(() => expect(calls.length).toBeGreaterThan(1))
    expect(calls[0].body.input).toMatchObject({ kind: 'key', passphrase: 'hunter2' })
    // The passphrase never reaches the inventory row.
    expect(JSON.stringify(calls[1].body)).not.toContain('hunter2')
  })

  it('keeps the row and explains when the key cannot sign in', async () => {
    vi.stubGlobal(
      'fetch',
      vi.fn(async (url: RequestInfo | URL) => {
        const u = String(url)
        if (u.endsWith('vps.probe'))
          return new Response(
            JSON.stringify({ code: 'internal', message: 'internal error: vps 5 unreachable: internal error: ssh authentication failed for user root' }),
            { status: 500, headers: { 'content-type': 'application/json' } },
          )
        const out = u.endsWith('secrets.put') ? { ref: 'key:1' } : { id: 5, name: 'x' }
        return new Response(JSON.stringify(out), { status: 200, headers: { 'content-type': 'application/json' } })
      }),
    )
    const user = userEvent.setup()
    const onImported = vi.fn()
    render(<Import onImported={onImported} />)
    await user.type(screen.getByLabelText(/ip address/i), '1.2.3.4')
    await user.click(screen.getByRole('radio', { name: /ssh key/i }))
    fireEvent.change(screen.getByLabelText(/private key/i), {
      target: { value: '-----BEGIN PRIVATE KEY-----\nAAAA\n-----END PRIVATE KEY-----' },
    })
    await user.click(screen.getByRole('button', { name: /import/i }))
    const alert = await screen.findByRole('alert')
    expect(alert).toHaveTextContent('Saved, but couldn’t connect as root@1.2.3.4')
    expect(alert).toHaveTextContent('ssh authentication failed')
    expect(alert).not.toHaveTextContent('internal error')
    // Moving on to the inventory would bury the reason the key failed.
    expect(onImported).not.toHaveBeenCalled()
  })
})
