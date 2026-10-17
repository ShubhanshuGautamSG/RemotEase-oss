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
    verified_publisher: null,
    signature_invalid: false,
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
    verified_publisher: null,
    signature_invalid: false,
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
    verified_publisher: 'acme',
    signature_invalid: false,
    awaiting_consent: false,
  },
  {
    id: 'forged',
    name: 'Forged Claims',
    version: '9.9.9',
    wasm_sha256: 'baad',
    capabilities: ['evil.run'],
    required_caps: [],
    consented: false,
    verified_publisher: null,
    signature_invalid: true,
    awaiting_consent: false,
  },
]

/** The signed catalog `plugin.index` serves (already verified
 * server-side — the UI only renders what came back verified). Covers
 * every state the Registry section renders: a fresh plugin, an
 * outdated install, a drifted install, an untrusted publisher, and an
 * unsigned entry. */
const INDEX = {
  generated_at: 1_700_000_000,
  source: 'https://example.test/plugins-index.json',
  entries: [
    {
      id: 'new-tool',
      name: 'New Tool',
      version: '1.2.0',
      publisher: 'acme',
      wasm_url: 'https://example.test/new-tool-1.2.0.wasm',
      wasm_sha256: 'f00d',
      sig: 'acme:c2ln',
      abi: 1,
      required_caps: ['vps.list'],
      description: 'A fresh catalog plugin',
      homepage: null,
    },
    {
      id: 'metrics',
      name: 'Metrics Panel',
      version: '3.0.0',
      publisher: 'acme',
      wasm_url: 'https://example.test/metrics-3.0.0.wasm',
      wasm_sha256: 'ba5e',
      sig: 'acme:c2ln',
      abi: 1,
      required_caps: ['inventory.list'],
      description: 'Metrics dashboard',
      homepage: null,
    },
    {
      // Same version as the installed 'hello' but a different sha —
      // the catalog drifted from the local bytes.
      id: 'hello',
      name: 'Hello Greeter',
      version: '1.0.0',
      publisher: 'acme',
      wasm_url: 'https://example.test/hello-1.0.0.wasm',
      wasm_sha256: 'd1ff',
      sig: 'acme:c2ln',
      abi: 1,
      required_caps: [],
      description: 'Greeter',
      homepage: null,
    },
    {
      id: 'shady',
      name: 'Shady Tool',
      version: '0.0.1',
      publisher: 'mallory',
      wasm_url: 'https://example.test/shady.wasm',
      wasm_sha256: 'badd',
      sig: 'mallory:c2ln',
      abi: 1,
      required_caps: [],
      description: 'Signed by an untrusted publisher',
      homepage: null,
    },
    {
      id: 'plain',
      name: 'Plain Plugin',
      version: '0.1.0',
      publisher: 'remotease',
      wasm_url: 'https://example.test/plain.wasm',
      wasm_sha256: 'c0ffee',
      sig: '',
      abi: 1,
      required_caps: [],
      description: 'No signature at all',
      homepage: null,
    },
  ],
}

function json(value: unknown, status = 200) {
  return new Response(JSON.stringify(value), {
    status,
    headers: { 'content-type': 'application/json' },
  })
}

function jobView(
  id: number,
  capability: string,
  state: string,
  error?: string,
) {
  return {
    id,
    capability,
    state: { state, ...(error ? { error } : {}) },
    checkpoint: null,
    log_ref: null,
    actor: 'human',
    requires_approval: false,
    created_at: 0,
    updated_at: 0,
  }
}

/** Stateful cap surface: consent/revoke mutate the row that the next
 * `plugin.list` returns — the same consent-state machine the backend
 * drives. Registry caps serve the signed `INDEX`, and install/update
 * submit done-on-first-poll jobs whose results carry the signature
 * verdict. */
function mockPlugins() {
  const plugins = PLUGINS.map((p) => ({ ...p }))
  const jobs: Record<number, ReturnType<typeof jobView>> = {}
  const results: Record<number, unknown> = {}
  let nextJob = 42
  const fn = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = typeof input === 'string' ? input : input.toString()
    if (url.startsWith('/api/jobs/')) {
      const parts = url.split('/')
      const id = Number(parts[3])
      if (parts[4] === 'result') return json({ result: results[id] ?? null })
      const job = jobs[id]
      if (!job) return json({ code: 'not_found' }, 404)
      return json(job)
    }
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
      case 'plugin.index':
        return json(INDEX)
      case 'plugin.outdated':
        return json({
          updates: [
            {
              plugin_id: 'metrics',
              installed_version: '2.1.0',
              latest_version: '3.0.0',
              kind: 'outdated',
            },
            {
              plugin_id: 'hello',
              installed_version: '1.0.0',
              latest_version: '1.0.0',
              kind: 'drifted',
            },
          ],
        })
      case 'plugin.publishers':
        return json({
          publishers: [
            { name: 'acme', pubkey: 'AAAA', added_by: 'human', added_at: 1 },
          ],
        })
      case 'plugin.install': {
        const entry = INDEX.entries.find((e) => e.id === body.input.plugin_id)
        if (!entry) return json({ code: 'not_found' }, 404)
        const id = nextJob++
        jobs[id] = jobView(id, 'plugin.install', 'done')
        results[id] = {
          plugin_id: entry.id,
          version: entry.version,
          wasm_sha256: entry.wasm_sha256,
          signature: 'verified',
          publisher: 'acme',
          consented: false,
          awaiting_consent: entry.required_caps.length > 0,
          listed: true,
        }
        // The post-install rescan lands the plugin in `plugin.list` —
        // awaiting consent when it declares required caps.
        plugins.push({
          id: entry.id,
          name: entry.name,
          version: entry.version,
          wasm_sha256: entry.wasm_sha256,
          capabilities: [],
          required_caps: entry.required_caps,
          consented: false,
          verified_publisher: 'acme',
          signature_invalid: false,
          awaiting_consent: entry.required_caps.length > 0,
        })
        return json({ job_id: id })
      }
      case 'plugin.update': {
        const entry = INDEX.entries.find((e) => e.id === body.input.plugin_id)
        if (!entry) return json({ code: 'not_found' }, 404)
        const id = nextJob++
        jobs[id] = jobView(id, 'plugin.update', 'done')
        results[id] = {
          plugin_id: entry.id,
          version: entry.version,
          wasm_sha256: entry.wasm_sha256,
          signature: 'verified',
          publisher: 'acme',
          consented: false,
          awaiting_consent: entry.required_caps.length > 0,
          listed: true,
        }
        return json({ job_id: id })
      }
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
  // Catalog rows repeat an installed plugin's name — scope to the
  // installed table's region.
  const installed = screen.getByRole('region', { name: /installed plugins/i })
  return within(installed).getByText(name).closest('tr') as HTMLElement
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

    await screen.findAllByText('Metrics Panel')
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
      expect(within(updated).getByText(/awaiting consent/i)).toBeInTheDocument()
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

    await screen.findAllByText('Hello Greeter')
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

  it('renders signature badges — verified publisher, unsigned, invalid', async () => {
    mockPlugins()
    render(<Plugins />)

    // A verified signature attests author identity (info tone), shown
    // alongside the consent state.
    await screen.findAllByText('Metrics Panel')
    const signed = rowFor('Metrics Panel')
    expect(within(signed).getByText(/^active$/i)).toBeInTheDocument()
    expect(within(signed).getByText('verified: acme')).toBeInTheDocument()

    // Unsigned plugins are marked muted — normal consent rules.
    const unsigned = rowFor('Hello Greeter')
    expect(within(unsigned).getByText('unsigned')).toBeInTheDocument()

    // A signature-invalid plugin is denied like a tombstone: danger
    // badge, and no Approve button — it can't activate anyway.
    const invalid = rowFor('Forged Claims')
    expect(within(invalid).getByText(/signature invalid/i)).toBeInTheDocument()
    expect(
      within(invalid).queryByRole('button', {
        name: /approve capabilities/i,
      }),
    ).not.toBeInTheDocument()
    expect(within(invalid).queryByText(/^active$/i)).not.toBeInTheDocument()
  })

  it('shows the api error when plugin.list fails', async () => {
    vi.stubGlobal(
      'fetch',
      vi.fn(async () => json({ code: 'boom', message: 'kaput' }, 500)),
    )
    render(<Plugins />)

    // Both the page error and the Registry section's catalog error
    // render alerts — the page one carries the plugin.list failure.
    const alerts = await screen.findAllByRole('alert')
    expect(alerts.some((a) => /kaput/i.test(a.textContent ?? ''))).toBe(true)
  })

  it('renders the signed catalog with publisher trust hints', async () => {
    mockPlugins()
    render(<Plugins />)

    // The Registry section lists every verified index entry under the
    // installed list — rows name the catalog source.
    const registry = await screen.findByRole('region', {
      name: /registry/i,
    })
    expect(within(registry).getByText('New Tool')).toBeInTheDocument()
    expect(
      within(registry).getByText(/example\.test\/plugins-index\.json/),
    ).toBeInTheDocument()

    // Trust hint derives from the local publishers store: acme is
    // trusted, mallory is not, and a missing sig is unsigned.
    const trusted = within(registry).getByText('New Tool').closest('tr')!
    expect(within(trusted).getByText('trusted: acme')).toBeInTheDocument()
    const untrusted = within(registry).getByText('Shady Tool').closest('tr')!
    expect(
      within(untrusted).getByText('untrusted: mallory'),
    ).toBeInTheDocument()
    const plain = within(registry).getByText('Plain Plugin').closest('tr')!
    expect(within(plain).getByText('unsigned')).toBeInTheDocument()
  })

  it('installs a catalog plugin via plugin.install and lands it awaiting consent', async () => {
    const fetchMock = mockPlugins()
    const user = userEvent.setup()
    render(<Plugins />)

    const registry = await screen.findByRole('region', {
      name: /registry/i,
    })
    const row = within(registry).getByText('New Tool').closest('tr')!
    // The row shows what consent will ask for before installing.
    expect(within(row).getByText('vps.list')).toBeInTheDocument()
    await user.click(within(row).getByRole('button', { name: /install/i }))

    await waitFor(() =>
      expect(capCalls(fetchMock, 'plugin.install').length).toBe(1),
    )
    expect(callBody(capCalls(fetchMock, 'plugin.install')[0]).input).toEqual({
      plugin_id: 'new-tool',
    })

    // Job finishes → the plugin lands in the installed list on the
    // existing awaiting-consent row, and the signature verdict is
    // reported — never auto-consented. ('New Tool' now renders twice:
    // catalog row + installed row.)
    await waitFor(() => {
      const installed = screen
        .getAllByText('New Tool')
        .map((el) => el.closest('tr')!)
        .find((r) => within(r).queryByText(/awaiting consent/i))
      expect(installed).toBeDefined()
      expect(
        within(installed!).getByRole('button', {
          name: /approve capabilities/i,
        }),
      ).toBeInTheDocument()
    })
    await waitFor(() =>
      expect(screen.getByText(/signature: verified/i)).toBeInTheDocument(),
    )
  })

  it('marks an outdated install and posts plugin.update from the catalog row', async () => {
    const fetchMock = mockPlugins()
    const user = userEvent.setup()
    render(<Plugins />)

    const registry = await screen.findByRole('region', {
      name: /registry/i,
    })
    const row = within(registry).getByText('Metrics Panel').closest('tr')!
    // Installed 2.1.0 vs catalog 3.0.0 — the update badge shows both.
    expect(within(row).getByText('update available')).toBeInTheDocument()
    expect(within(row).getByText(/2\.1\.0/)).toBeInTheDocument()
    expect(within(row).getByText(/3\.0\.0/)).toBeInTheDocument()

    await user.click(within(row).getByRole('button', { name: /update/i }))
    await waitFor(() =>
      expect(capCalls(fetchMock, 'plugin.update').length).toBe(1),
    )
    expect(callBody(capCalls(fetchMock, 'plugin.update')[0]).input).toEqual({
      plugin_id: 'metrics',
    })
  })

  it('flags a drifted install without offering Update', async () => {
    mockPlugins()
    render(<Plugins />)

    const registry = await screen.findByRole('region', {
      name: /registry/i,
    })
    const row = within(registry).getByText('Hello Greeter').closest('tr')!
    expect(within(row).getByText(/drifted/i)).toBeInTheDocument()
    // Drift means local tampering or a re-signed release — a human
    // re-installs deliberately, so no update button is offered.
    expect(
      within(row).queryByRole('button', { name: /update/i }),
    ).not.toBeInTheDocument()
    expect(
      within(row).queryByRole('button', { name: /install/i }),
    ).not.toBeInTheDocument()
  })

  it('keeps the installed list when the catalog is unreachable', async () => {
    vi.stubGlobal(
      'fetch',
      vi.fn(async (input: RequestInfo | URL) => {
        const url = String(input)
        if (url === '/api/cap/plugin.list') return json({ plugins: PLUGINS })
        return json({ code: 'unavailable', message: 'index fetch failed' }, 503)
      }),
    )
    render(<Plugins />)

    // The installed list renders; only the Registry section errors —
    // a signed-catalog failure never hides local plugins.
    await screen.findByText('Backup Bot')
    expect(await screen.findByText(/index fetch failed/i)).toBeInTheDocument()
  })

  it('explains an unpublished or unreachable catalog calmly, keeping the detail', async () => {
    const detail =
      'plugin index fetch failed: HTTP status client error (404 Not Found) for url (https://example.test/plugins-index.json)'
    vi.stubGlobal(
      'fetch',
      vi.fn(async (input: RequestInfo | URL) => {
        const url = String(input)
        if (url === '/api/cap/plugin.list') return json({ plugins: PLUGINS })
        return json({ code: 'unavailable', message: detail }, 503)
      }),
    )
    render(<Plugins />)
    await screen.findByText('Backup Bot')
    expect(await screen.findByText(/online plugin catalog can’t be reached/i)).toBeInTheDocument()
    // Calm, not an alarm — and the raw detail is still one click away.
    expect(screen.queryByRole('alert')).toBeNull()
    expect(screen.getByText(/404 Not Found/)).toBeInTheDocument()
  })
})
