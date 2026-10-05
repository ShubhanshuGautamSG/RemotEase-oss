import { render, screen, waitFor, within } from '@testing-library/react'
import userEvent from '@testing-library/user-event'
import { beforeEach, describe, expect, it, vi } from 'vitest'
import { seedToken } from '../test/mocks'
import { Plugins } from './Plugins'

const PLUGINS = [
  {
    id: 'backup-bot',
    name: 'Backup Bot',
    version: '0.3.0',
    wasm_sha256: 'deadbeef',
    capabilities: ['backup.run', 'backup.status'],
    required_caps: ['vps.list', 'ssh.exec'],
    consented: false,
    awaiting_consent: true,
  },
  {
    id: 'hello',
    name: 'Hello Greeter',
    version: '1.0.0',
    wasm_sha256: 'cafe',
    capabilities: ['hello.greet'],
    required_caps: [],
    consented: false,
    awaiting_consent: false,
  },
  {
    id: 'metrics',
    name: 'Metrics Panel',
    version: '2.1.0',
    wasm_sha256: 'beef',
    capabilities: ['metrics.read'],
    required_caps: ['inventory.list'],
    consented: true,
    awaiting_consent: false,
  },
]

function json(value: unknown, status = 200) {
  return new Response(JSON.stringify(value), {
    status,
    headers: { 'content-type': 'application/json' },
  })
}

/** Stateful cap surface: consent/revoke mutate the row that the next
 * `plugin.list` returns — the same consent-state machine the backend
 * drives. */
function mockPlugins() {
  const plugins = PLUGINS.map((p) => ({ ...p }))
  const fn = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = typeof input === 'string' ? input : input.toString()
    const cap = url.replace('/api/cap/', '')
    const body = init?.body
      ? (JSON.parse(init.body as string) as { input: Record<string, unknown> })
      : { input: {} }
    const target = plugins.find((p) => p.id === body.input.plugin_id)
    switch (cap) {
      case 'plugin.list':
        return json({ plugins })
      case 'plugin.consent':
        if (!target) return json({ code: 'not_found' }, 404)
        target.consented = true
        target.awaiting_consent = false
        return json({ granted: true })
      case 'plugin.revoke':
        if (!target) return json({ code: 'not_found' }, 404)
        target.consented = false
        target.awaiting_consent = target.required_caps.length > 0
        return json({ revoked: true })
      default:
        return json({ code: 'not_found' }, 404)
    }
  })
  vi.stubGlobal('fetch', fn)
  return fn
}

function capCalls(fetchMock: ReturnType<typeof mockPlugins>, cap: string) {
  return fetchMock.mock.calls.filter(
    ([url]) => String(url) === `/api/cap/${cap}`,
  )
}

function callBody(call: unknown[]) {
  const init = call[1] as RequestInit
  return JSON.parse(init.body as string) as { input: Record<string, unknown> }
}

function rowFor(name: string) {
  return screen.getByText(name).closest('tr') as HTMLElement
}

describe('Plugins', () => {
  beforeEach(() => {
    localStorage.clear()
    seedToken()
  })

  it('renders an awaiting-consent plugin with its required caps listed', async () => {
    mockPlugins()
    render(<Plugins />)

    await screen.findByText('Backup Bot')
    const row = rowFor('Backup Bot')
    expect(within(row).getByText('0.3.0')).toBeInTheDocument()
    expect(within(row).getByText('backup.run')).toBeInTheDocument()
    expect(within(row).getByText('backup.status')).toBeInTheDocument()
    // The user must see exactly what approving grants.
    expect(within(row).getByText('vps.list')).toBeInTheDocument()
    expect(within(row).getByText('ssh.exec')).toBeInTheDocument()
    expect(within(row).getByText(/awaiting consent/i)).toBeInTheDocument()
    expect(
      within(row).getByRole('button', { name: /approve capabilities/i }),
    ).toBeInTheDocument()
  })

  it('posts plugin.consent on Approve capabilities and refreshes to active', async () => {
    const fetchMock = mockPlugins()
    const user = userEvent.setup()
    render(<Plugins />)

    await screen.findByText('Backup Bot')
    const row = rowFor('Backup Bot')
    await user.click(
      within(row).getByRole('button', { name: /approve capabilities/i }),
    )

    await waitFor(() =>
      expect(capCalls(fetchMock, 'plugin.consent').length).toBe(1),
    )
    expect(callBody(capCalls(fetchMock, 'plugin.consent')[0]).input).toEqual({
      plugin_id: 'backup-bot',
      wasm_sha256: 'deadbeef',
    })

    // Consent is keyed on the current wasm bytes — the refresh reflects
    // the now-active plugin without a restart.
    await waitFor(() =>
      expect(capCalls(fetchMock, 'plugin.list').length).toBeGreaterThan(1),
    )
    await waitFor(() => {
      const updated = rowFor('Backup Bot')
      expect(within(updated).getByText(/^active$/i)).toBeInTheDocument()
      expect(
        within(updated).getByRole('button', { name: /revoke/i }),
      ).toBeInTheDocument()
      expect(
        within(updated).queryByRole('button', {
          name: /approve capabilities/i,
        }),
      ).not.toBeInTheDocument()
    })
  })

  it('posts plugin.revoke on Revoke and refreshes back to awaiting consent', async () => {
    const fetchMock = mockPlugins()
    const user = userEvent.setup()
    render(<Plugins />)

    await screen.findByText('Metrics Panel')
    const row = rowFor('Metrics Panel')
    await user.click(within(row).getByRole('button', { name: /revoke/i }))

    await waitFor(() =>
      expect(capCalls(fetchMock, 'plugin.revoke').length).toBe(1),
    )
    expect(callBody(capCalls(fetchMock, 'plugin.revoke')[0]).input).toEqual({
      plugin_id: 'metrics',
    })

    await waitFor(() => {
      const updated = rowFor('Metrics Panel')
      expect(
        within(updated).getByText(/awaiting consent/i),
      ).toBeInTheDocument()
      expect(
        within(updated).getByRole('button', {
          name: /approve capabilities/i,
        }),
      ).toBeInTheDocument()
    })
  })

  it('shows a plugin with no required_caps as active — Revoke offered, no approve', async () => {
    mockPlugins()
    render(<Plugins />)

    await screen.findByText('Hello Greeter')
    const row = rowFor('Hello Greeter')
    expect(within(row).getByText(/^active$/i)).toBeInTheDocument()
    expect(
      within(row).queryByRole('button', { name: /approve capabilities/i }),
    ).not.toBeInTheDocument()
    // Revoke tombstone-denies ANY plugin class — including ones that
    // never needed consent — so every active plugin offers it.
    expect(
      within(row).getByRole('button', { name: /revoke/i }),
    ).toBeInTheDocument()
    expect(
      screen.getByText(/no required capabilities|activate on install/i),
    ).toBeInTheDocument()
  })

  it('shows the api error when plugin.list fails', async () => {
    vi.stubGlobal(
      'fetch',
      vi.fn(async () => json({ code: 'boom', message: 'kaput' }, 500)),
    )
    render(<Plugins />)

    expect(await screen.findByRole('alert')).toHaveTextContent(/kaput/i)
  })
})
