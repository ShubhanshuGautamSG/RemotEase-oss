import { fireEvent, render, screen, waitFor } from '@testing-library/react'
import userEvent from '@testing-library/user-event'
import { beforeEach, describe, expect, it, vi } from 'vitest'
import { seedToken } from '../test/mocks'
import { Import, parsePort } from './Import'

const KEY = '-----BEGIN OPENSSH PRIVATE KEY-----\nAAAA\n-----END OPENSSH PRIVATE KEY-----'

interface Call {
  cap: string
  input: any
}

/** A fake server: secrets.put / inventory / probe behave per `world`. */
function fakeServer(world: { rows?: any[]; probe?: 'ok' | 'refused' | 'auth' } = {}) {
  const calls: Call[] = []
  const rows = world.rows ?? []
  vi.stubGlobal(
    'fetch',
    vi.fn(async (url: RequestInfo | URL, init?: RequestInit) => {
      const cap = String(url).replace('/api/cap/', '')
      const input = init?.body ? JSON.parse(String(init.body)).input : null
      calls.push({ cap, input })
      const ok = (o: unknown) =>
        new Response(JSON.stringify(o), { status: 200, headers: { 'content-type': 'application/json' } })
      switch (cap) {
        case 'secrets.put':
          return ok({ ref: `ref:${calls.length}` })
        case 'vps.list':
          return ok({ vps: rows })
        case 'inventory.vps.add': {
          const row = { id: 5, status: 'new', ssh_user: 'root', ...input }
          rows.push(row)
          return ok(row)
        }
        case 'inventory.vps.set_credentials':
          return ok({})
        case 'vps.cleanup':
          return ok({ cleaned_up: true })
        case 'vps.probe':
          if (world.probe === 'refused')
            return new Response(
              JSON.stringify({
                code: 'internal',
                message:
                  'internal error: vps 5 unreachable: internal error: ssh transport error: Connection refused (os error 111)',
              }),
              { status: 500, headers: { 'content-type': 'application/json' } },
            )
          return ok({ vps_id: 5, uname: 'Linux x86_64', distro_id: 'ubuntu', host_key_fp: 'SHA256:abc' })
        default:
          return ok({})
      }
    }),
  )
  return calls
}

async function fillPassword(user: ReturnType<typeof userEvent.setup>, ip = '1.2.3.4') {
  await user.clear(screen.getByLabelText(/ip address/i))
  await user.type(screen.getByLabelText(/ip address/i), ip)
  await user.type(screen.getByLabelText(/root password/i), 's3cret-pw')
}

describe('Import', () => {
  beforeEach(() => {
    localStorage.clear()
    seedToken()
  })

  it('validates the port instead of silently using 22', () => {
    expect(parsePort('22')).toBe(22)
    expect(parsePort(' 2222 ')).toBe(2222)
    for (const bad of ['', 'abc', '0', '70000', '22.5', '-1']) {
      expect(typeof parsePort(bad)).toBe('string')
    }
  })

  it('refuses an invalid port before sending anything', async () => {
    const calls = fakeServer()
    const user = userEvent.setup()
    render(<Import />)
    await fillPassword(user)
    await user.clear(screen.getByLabelText(/ssh port/i))
    await user.type(screen.getByLabelText(/ssh port/i), 'abc')
    await user.click(screen.getByRole('button', { name: /import/i }))
    expect(await screen.findByRole('alert')).toHaveTextContent(/SSH port must be a whole number/)
    expect(calls).toHaveLength(0)
  })

  it('imports with a password: seals it, adds the row, probes, then shows next steps', async () => {
    const calls = fakeServer()
    const onOpenShell = vi.fn()
    const user = userEvent.setup()
    render(<Import onOpenShell={onOpenShell} />)
    await fillPassword(user)
    await user.click(screen.getByRole('button', { name: /import/i }))

    expect(await screen.findByText(/connected to 1\.2\.3\.4/i)).toBeInTheDocument()
    expect(calls.map((c) => c.cap)).toEqual(['secrets.put', 'vps.list', 'inventory.vps.add', 'vps.probe'])
    expect(calls[0].input).toEqual({ kind: 'password', value: 's3cret-pw' })
    expect(calls[2].input).toMatchObject({ ip: '1.2.3.4', ssh_port: 22, ssh_user: 'root' })
    expect(JSON.stringify(calls[2])).not.toContain('s3cret-pw')
    // No raw JSON; a success card with the next steps instead.
    expect(document.querySelector('pre')).toBeNull()
    for (const label of ['Open shell', 'Harden', 'Set up GitHub', 'Install agents']) {
      expect(screen.getByRole('button', { name: label })).toBeInTheDocument()
    }
    await user.click(screen.getByRole('button', { name: 'Open shell' }))
    expect(onOpenShell).toHaveBeenCalledWith(5, '1.2.3.4')
  })

  it('imports with an SSH key without leaking it into the inventory row', async () => {
    const calls = fakeServer()
    const user = userEvent.setup()
    render(<Import />)
    await user.type(screen.getByLabelText(/ip address/i), '1.2.3.4')
    await user.type(screen.getByLabelText(/^name/i), 'free-1')
    await user.click(screen.getByRole('radio', { name: /ssh key/i }))
    const submit = screen.getByRole('button', { name: /import/i })
    expect(submit).toBeDisabled()
    await user.clear(screen.getByLabelText(/ssh user/i))
    await user.type(screen.getByLabelText(/ssh user/i), 'ubuntu')
    fireEvent.change(screen.getByLabelText(/private key/i), { target: { value: KEY } })
    await user.type(screen.getByLabelText(/key passphrase/i), 'hunter2')
    await user.click(submit)

    await screen.findByText(/connected to free-1/i)
    expect(calls[0].input).toMatchObject({ kind: 'key', passphrase: 'hunter2' })
    const add = calls.find((c) => c.cap === 'inventory.vps.add')!
    expect(add.input).toMatchObject({ name: 'free-1', ssh_user: 'ubuntu', ssh_port: 22 })
    expect(add.input.key_ref).toMatch(/^ref:/)
    expect(JSON.stringify(add)).not.toContain('PRIVATE KEY')
    expect(JSON.stringify(add)).not.toContain('hunter2')
  })

  it('explains a failed connection in plain words and keeps one row for the retry', async () => {
    const world: Parameters<typeof fakeServer>[0] = { probe: 'refused' }
    const calls = fakeServer(world)
    const user = userEvent.setup()
    render(<Import />)
    await fillPassword(user)
    await user.click(screen.getByRole('button', { name: /import/i }))

    const alert = await screen.findByRole('alert')
    expect(alert).toHaveTextContent('Saved, but couldn’t connect as root@1.2.3.4:22')
    expect(alert).toHaveTextContent(/Likely cause: Nothing is listening/)
    expect(alert).not.toHaveTextContent('internal error')
    expect(screen.getByText(/not reachable yet/i)).toBeInTheDocument()
    expect(screen.getByRole('button', { name: 'Remove' })).toBeInTheDocument()

    // Retrying updates that row; it never adds a second one.
    world.probe = 'ok'
    await user.clear(screen.getByLabelText(/root password/i))
    await user.type(screen.getByLabelText(/root password/i), 'fixed-pw')
    await user.click(screen.getByRole('button', { name: /retry connection/i }))
    await screen.findByText(/connected to 1\.2\.3\.4/i)
    expect(calls.filter((c) => c.cap === 'inventory.vps.add')).toHaveLength(1)
    const upd = calls.find((c) => c.cap === 'inventory.vps.set_credentials')!
    expect(upd.input).toMatchObject({ id: 5, ssh_user: 'root', key_ref: null })
  })

  it('replaces the kept row when the address itself was wrong', async () => {
    const world: Parameters<typeof fakeServer>[0] = { probe: 'refused' }
    const calls = fakeServer(world)
    const user = userEvent.setup()
    render(<Import />)
    await fillPassword(user)
    await user.click(screen.getByRole('button', { name: /import/i }))
    await screen.findByText(/not reachable yet/i)

    world.probe = 'ok'
    await user.clear(screen.getByLabelText(/ssh port/i))
    await user.type(screen.getByLabelText(/ssh port/i), '2222')
    await user.click(screen.getByRole('button', { name: /retry connection/i }))
    await screen.findByText(/connected to 1\.2\.3\.4/i)
    const cleanups = calls.filter((c) => c.cap === 'vps.cleanup')
    expect(cleanups).toHaveLength(1)
    expect(cleanups[0].input).toEqual({ vps_id: 5, force: true })
    expect(calls.filter((c) => c.cap === 'inventory.vps.add')).toHaveLength(2)
  })

  it('reuses an unreachable row for the same address instead of duplicating it', async () => {
    const calls = fakeServer({
      rows: [{ id: 9, name: 'old', ip: '1.2.3.4', ssh_port: 22, ssh_user: 'root', status: 'unreachable' }],
    })
    const user = userEvent.setup()
    render(<Import />)
    await fillPassword(user)
    await user.click(screen.getByRole('button', { name: /import/i }))
    await waitFor(() => expect(calls.some((c) => c.cap === 'vps.probe')).toBe(true))
    expect(calls.some((c) => c.cap === 'inventory.vps.add')).toBe(false)
    expect(calls.find((c) => c.cap === 'inventory.vps.set_credentials')!.input.id).toBe(9)
  })

  it('refuses to import an address that is already a working box', async () => {
    const calls = fakeServer({
      rows: [{ id: 9, name: 'web-1', ip: '1.2.3.4', ssh_port: 22, ssh_user: 'root', status: 'reachable' }],
    })
    const user = userEvent.setup()
    render(<Import />)
    await fillPassword(user)
    await user.click(screen.getByRole('button', { name: /import/i }))
    expect(await screen.findByRole('alert')).toHaveTextContent(/already in your inventory as “web-1”/)
    expect(calls.some((c) => c.cap === 'inventory.vps.add')).toBe(false)
  })

  it('Remove deletes the kept row', async () => {
    const calls = fakeServer({ probe: 'refused' })
    const user = userEvent.setup()
    render(<Import />)
    await fillPassword(user)
    await user.click(screen.getByRole('button', { name: /import/i }))
    await user.click(await screen.findByRole('button', { name: 'Remove' }))
    await waitFor(() => expect(calls.some((c) => c.cap === 'vps.cleanup')).toBe(true))
    expect(calls.find((c) => c.cap === 'vps.cleanup')!.input).toEqual({ vps_id: 5, force: true })
    await waitFor(() => expect(screen.queryByText(/not reachable yet/i)).toBeNull())
  })

  it('warns that the secret is stored encrypted', () => {
    render(<Import />)
    expect(screen.getByText(/encrypted/i)).toBeInTheDocument()
  })
})
