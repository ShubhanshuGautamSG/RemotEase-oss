import { cleanup, fireEvent, render, screen } from '@testing-library/react'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { App } from './App'
import { needsOnboarding } from './Onboarding'
import { mockFetch, seedToken } from './test/mocks'

const VPS = {
  id: 1,
  name: 'web-1',
  ip: '10.0.0.1',
  status: 'hardened',
  ssh_port: 22,
  ssh_user: 'deploy',
}

const LINKED_PROVIDER = {
  id: 'digitalocean',
  name: 'DigitalOcean',
  linked: true,
  regions: [],
}

const UNLINKED_PROVIDER = {
  id: 'hetzner',
  name: 'Hetzner',
  linked: false,
  regions: [],
}

describe('needsOnboarding', () => {
  it('is true only when inventory is empty and no provider is linked', () => {
    expect(needsOnboarding(0, 0)).toBe(true)
    expect(needsOnboarding(1, 0)).toBe(false)
    expect(needsOnboarding(0, 1)).toBe(false)
    expect(needsOnboarding(2, 3)).toBe(false)
  })
})

describe('Onboarding gate', () => {
  beforeEach(() => {
    localStorage.clear()
  })
  afterEach(() => {
    cleanup()
    vi.unstubAllGlobals()
  })

  it('shows onboarding when inventory is empty and no provider is linked', async () => {
    seedToken()
    mockFetch({
      'POST /api/cap/vps.list': { vps: [] },
      'POST /api/cap/provider.list': [UNLINKED_PROVIDER],
    })
    render(<App />)

    expect(
      await screen.findByText(/welcome to remotease/i),
    ).toBeInTheDocument()
    // the nav stays gated behind the wizard
    expect(screen.queryByRole('button', { name: 'Inventory' })).toBeNull()
  })

  it('skips onboarding when a box already exists', async () => {
    seedToken()
    mockFetch({
      'POST /api/cap/vps.list': { vps: [VPS] },
      'POST /api/cap/provider.list': [],
    })
    render(<App />)

    expect(
      await screen.findByRole('button', { name: 'Inventory' }),
    ).toBeInTheDocument()
    expect(screen.queryByText(/welcome to remotease/i)).toBeNull()
  })

  it('skips onboarding when a provider is linked', async () => {
    seedToken()
    mockFetch({
      'POST /api/cap/vps.list': { vps: [] },
      'POST /api/cap/provider.list': [LINKED_PROVIDER],
    })
    render(<App />)

    expect(
      await screen.findByRole('button', { name: 'Inventory' }),
    ).toBeInTheDocument()
    expect(screen.queryByText(/welcome to remotease/i)).toBeNull()
  })

  it('skip on the welcome step lands on Inventory with the flag set', async () => {
    seedToken()
    mockFetch({
      'POST /api/cap/vps.list': { vps: [] },
      'POST /api/cap/provider.list': [],
      'GET /api/jobs': [],
    })
    render(<App />)

    fireEvent.click(await screen.findByRole('button', { name: /skip/i }))

    expect(
      await screen.findByRole('button', { name: 'Inventory' }),
    ).toHaveAttribute('aria-current', 'page')
    expect(localStorage.getItem('remotease.onboarded')).toBe('1')
  })

  it('lands on the chosen task itself — no extra confirmation step', async () => {
    seedToken()
    mockFetch({
      'POST /api/cap/vps.list': { vps: [] },
      'POST /api/cap/provider.list': [UNLINKED_PROVIDER],
      'POST /api/cap/market.search': { plans: [] },
    })
    render(<App />)

    fireEvent.click(await screen.findByRole('button', { name: 'Get started' }))
    expect(await screen.findByRole('button', { name: /import a vps/i })).toBeInTheDocument()
    fireEvent.click(await screen.findByRole('button', { name: /link a provider/i }))

    expect(
      await screen.findByRole('button', { name: 'Marketplace' }),
    ).toHaveAttribute('aria-current', 'page')
    expect(await screen.findByText(/paste an API token to link it/i)).toBeInTheDocument()
    expect(screen.queryByText(/you're all set/i)).toBeNull()
    expect(localStorage.getItem('remotease.onboarded')).toBe('1')
  })

  it('renders nav directly when the onboarded flag is set', async () => {
    seedToken()
    localStorage.setItem('remotease.onboarded', '1')
    mockFetch({ 'POST /api/cap/vps.list': { vps: [VPS] } })
    render(<App />)

    expect(
      await screen.findByRole('button', { name: 'Inventory' }),
    ).toBeInTheDocument()
    expect(screen.queryByText(/welcome to remotease/i)).toBeNull()
  })

  it('offers a free server first and sends that path to the Oracle card, not the provider list', async () => {
    seedToken()
    mockFetch({
      'POST /api/cap/vps.list': { vps: [] },
      'POST /api/cap/provider.list': [UNLINKED_PROVIDER],
      'POST /api/cap/market.search': { plans: [] },
      'GET /api/jobs': [],
    })
    render(<App />)

    fireEvent.click(await screen.findByRole('button', { name: 'Get started' }))
    const free = await screen.findByRole('button', { name: 'Get a free server' })
    expect(free).toHaveFocus() // the primary, focused path
    fireEvent.click(free)
    expect(await screen.findByRole('heading', { name: 'Marketplace' })).toBeInTheDocument()
    expect(screen.queryByText(/paste an API token to link it/i)).toBeNull()
  })
})
