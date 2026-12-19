import { JobTrackerProvider } from '../jobTracker'
import { render, screen, waitFor, within } from '@testing-library/react'
import userEvent from '@testing-library/user-event'
import { beforeEach, describe, expect, it, vi } from 'vitest'
import { seedToken } from '../test/mocks'
import { Marketplace } from './Marketplace'

const PROVIDERS = [
  {
    id: 'digitalocean',
    name: 'DigitalOcean',
    token_check: null,
    regions: [
      { id: 'nyc3', name: 'New York 3' },
      { id: 'fra1', name: 'Frankfurt 1' },
    ],
  },
  {
    id: 'hetzner',
    name: 'Hetzner',
    token_check: null,
    regions: [
      { id: 'fsn1', name: 'Falkenstein' },
      { id: 'nbg1', name: 'Nuremberg' },
    ],
  },
]

const PLANS = [
  {
    provider: 'digitalocean',
    id: 's-1vcpu-1gb',
    name: 'Basic 1x1',
    vcpus: 1,
    ram_gb: 1,
    disk_gb: 25,
    price_monthly_usd: 6,
    regions: ['nyc3', 'fra1'],
    source: 'curated',
  },
  {
    provider: 'hetzner',
    id: 'cx42',
    name: 'CX42',
    vcpus: 8,
    ram_gb: 16,
    disk_gb: 160,
    price_monthly_usd: 18.5,
    regions: ['fsn1', 'nbg1'],
    source: 'curated',
  },
  {
    provider: 'linode',
    id: 'g6-nanode-1',
    name: 'Nanode 1GB',
    vcpus: 1,
    ram_gb: 1,
    disk_gb: 25,
    price_monthly_usd: 5,
    regions: ['us-east', 'eu-west'],
    source: 'curated',
    catalog_verified_at: 1600000000,
    stale: true,
  },
]

function json(value: unknown, status = 200) {
  return new Response(JSON.stringify(value), {
    status,
    headers: { 'content-type': 'application/json' },
  })
}

/** Stateful cap surface: links persist for later provider.list calls,
 * market.search honours max_price_usd. */
function mockMarketplace() {
  const linked = new Set<string>()
  const fn = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = typeof input === 'string' ? input : input.toString()
    const cap = url.replace('/api/cap/', '')
    const body = init?.body ? (JSON.parse(init.body as string) as { input: Record<string, unknown> }) : { input: {} }
    switch (cap) {
      case 'provider.list':
        return json(
          PROVIDERS.map((p) => ({
            ...p,
            linked: linked.has(p.id),
            token_check: linked.has(p.id) ? 'ok' : null,
          })),
        )
      case 'provider.link':
        linked.add(body.input.provider as string)
        return json({ provider: body.input.provider, linked: true, token_check: 'ok' })
      case 'provider.sync':
        return json({ synced: [...linked], errors: [] })
      case 'market.search': {
        const max = body.input.max_price_usd as number | undefined
        return json({
          plans: PLANS.filter((p) => max === undefined || p.price_monthly_usd <= max),
        })
      }
      case 'market.provision':
        return json({ job_id: 7 })
      default:
        return json({ code: 'not_found' }, 404)
    }
  })
  vi.stubGlobal('fetch', fn)
  return fn
}

function capCalls(fetchMock: ReturnType<typeof mockMarketplace>, cap: string) {
  return fetchMock.mock.calls.filter(
    ([url]) => String(url) === `/api/cap/${cap}`,
  )
}

function callBody(call: unknown[]) {
  const init = call[1] as RequestInit
  return JSON.parse(init.body as string) as { input: Record<string, unknown> }
}

describe('Marketplace', () => {
  beforeEach(() => {
    localStorage.clear()
    seedToken()
  })

  it('lists providers with link status and plans from market.search', async () => {
    mockMarketplace()
    render(<Marketplace />)

    expect(
      await screen.findByRole('heading', { name: 'DigitalOcean' }),
    ).toBeInTheDocument()
    expect(screen.getByRole('heading', { name: 'Hetzner' })).toBeInTheDocument()
    expect(screen.getAllByText(/not linked/i)).toHaveLength(2)
    expect(await screen.findByText('s-1vcpu-1gb')).toBeInTheDocument()
    expect(screen.getByText('cx42')).toBeInTheDocument()
  })

  it('can minimize the plans table', async () => {
    mockMarketplace()
    render(<Marketplace />)

    await screen.findByText('s-1vcpu-1gb')
    const minimizeButtons = await screen.findAllByRole('button', { name: /minimize/i })
    expect(minimizeButtons.length).toBeGreaterThan(0)
  })

  it('flags stale curated pricing with a badge', async () => {
    mockMarketplace()
    render(<Marketplace />)

    expect(await screen.findByText('g6-nanode-1')).toBeInTheDocument()
    expect(screen.getByText('stale')).toBeInTheDocument()
  })

  it('sends filters to market.search and reduces the plan rows', async () => {
    const fetchMock = mockMarketplace()
    const user = userEvent.setup()
    render(<Marketplace />)

    expect(await screen.findByText('cx42')).toBeInTheDocument()
    await user.type(screen.getByLabelText(/max \$\/mo/i), '10')
    await user.click(screen.getByRole('button', { name: /^search$/i }))

    await waitFor(() => expect(capCalls(fetchMock, 'market.search').length).toBe(2))
    const last = callBody(capCalls(fetchMock, 'market.search')[1])
    expect(last.input.max_price_usd).toBe(10)
    await waitFor(() => expect(screen.queryByText('cx42')).not.toBeInTheDocument())
    expect(screen.getByText('s-1vcpu-1gb')).toBeInTheDocument()
  })

  it('links a provider token once (masked) and shows linked state, never the token', async () => {
    const fetchMock = mockMarketplace()
    const user = userEvent.setup()
    render(<Marketplace />)

    const card = (
      await screen.findByRole('heading', { name: 'DigitalOcean' })
    ).closest('.provider-card') as HTMLElement
    const token = within(card).getByLabelText(/api token/i)
    expect(token).toHaveAttribute('type', 'password')
    await user.type(token, 'dop_secret_123')
    await user.click(within(card).getByRole('button', { name: /link/i }))

    await waitFor(() => expect(capCalls(fetchMock, 'provider.link').length).toBe(1))
    const body = callBody(capCalls(fetchMock, 'provider.link')[0])
    expect(body.input).toEqual({ provider: 'digitalocean', token: 'dop_secret_123' })

    await within(card).findByText(/^linked$/i)
    expect(within(card).queryByLabelText(/api token/i)).not.toBeInTheDocument()
    expect(screen.queryByDisplayValue('dop_secret_123')).not.toBeInTheDocument()
    expect(screen.queryByText('dop_secret_123')).not.toBeInTheDocument()
    // A verified link shows no unverified/rejected badge.
    expect(within(card).queryByText(/token unverified/i)).not.toBeInTheDocument()
  })

  it('badges a link whose token check was inconclusive at save', async () => {
    const fn = vi.fn(async (input: RequestInfo | URL) => {
      const url = typeof input === 'string' ? input : input.toString()
      if (url.endsWith('/api/cap/provider.list')) {
        return json([
          { ...PROVIDERS[0], linked: true, token_check: 'pending' },
        ])
      }
      if (url.endsWith('/api/cap/market.search')) {
        return json({ plans: [] })
      }
      return json({ code: 'not_found' }, 404)
    })
    vi.stubGlobal('fetch', fn)
    render(<Marketplace />)

    const card = (
      await screen.findByRole('heading', { name: 'DigitalOcean' })
    ).closest('.provider-card') as HTMLElement
    await within(card).findByText(/^linked$/i)
    await within(card).findByText(/token unverified/i)
  })

  it('opens a provision confirm naming provider, plan and price', async () => {
    mockMarketplace()
    const user = userEvent.setup()
    render(<Marketplace />)

    const row = (await screen.findByText('cx42')).closest('tr') as HTMLElement
    await user.click(within(row).getByRole('button', { name: /provision/i }))

    const dialog = screen.getByRole('dialog')
    expect(within(dialog).getByText(/hetzner/i)).toBeInTheDocument()
    expect(within(dialog).getByText(/cx42/)).toBeInTheDocument()
    expect(within(dialog).getByText(/\$18\.50/)).toBeInTheDocument()
  })

  it('submits market.provision on confirm and links to the job', async () => {
    const fetchMock = mockMarketplace()
    const onOpenJob = vi.fn()
    const user = userEvent.setup()
    render(
      <JobTrackerProvider onOpenJob={onOpenJob}>
        <Marketplace onOpenJob={onOpenJob} />
      </JobTrackerProvider>,
    )

    const row = (await screen.findByText('cx42')).closest('tr') as HTMLElement
    await user.click(within(row).getByRole('button', { name: /provision/i }))
    const dialog = screen.getByRole('dialog')
    await user.clear(within(dialog).getByLabelText(/name/i))
    await user.type(within(dialog).getByLabelText(/name/i), 'web-9')
    await user.click(within(dialog).getByRole('button', { name: /confirm/i }))

    await waitFor(() => expect(capCalls(fetchMock, 'market.provision').length).toBe(1))
    const body = callBody(capCalls(fetchMock, 'market.provision')[0])
    expect(body.input).toEqual({
      provider: 'hetzner',
      plan_id: 'cx42',
      region: 'fsn1',
      name: 'web-9',
    })

    const jobLink = await screen.findByRole('button', { name: /job #7/i })
    await user.click(jobLink)
    expect(onOpenJob).toHaveBeenCalledWith(7)
  })

  it('syncs live plans for linked providers', async () => {
    const fetchMock = mockMarketplace()
    const user = userEvent.setup()
    render(<Marketplace />)

    await screen.findByRole('heading', { name: 'DigitalOcean' })
    await user.click(screen.getByRole('button', { name: /sync plans/i }))

    await waitFor(() => expect(capCalls(fetchMock, 'provider.sync').length).toBe(1))
    expect(await screen.findByText(/synced/i)).toBeInTheDocument()
  })
})
