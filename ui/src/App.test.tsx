import { cleanup, fireEvent, render, screen } from '@testing-library/react'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { App } from './App'
import { Toaster } from './ui'
import { mockFetch, seedToken, TOKEN } from './test/mocks'

describe('TokenGate', () => {
  beforeEach(() => {
    localStorage.clear()
  })
  afterEach(() => {
    cleanup()
    vi.unstubAllGlobals()
  })

  it('rejects a bad token and stays on the gate', async () => {
    mockFetch({}, 401)
    render(<App />)

    fireEvent.change(screen.getByLabelText('Session token'), {
      target: { value: 'deadbeef' },
    })
    fireEvent.click(screen.getByRole('button', { name: 'Connect' }))

    expect(await screen.findByRole('alert')).toBeTruthy()
    expect(localStorage.getItem('remotease.session_token')).toBeNull()
    // still on the gate — no nav rendered
    expect(screen.queryByRole('button', { name: 'Inventory' })).toBeNull()
  })

  it('accepts a valid token and renders the app', async () => {
    mockFetch({
      'GET /api/capabilities': [],
      'POST /api/cap/vps.list': { vps: [] },
    })
    render(<App />)

    fireEvent.change(screen.getByLabelText('Session token'), {
      target: { value: TOKEN },
    })
    fireEvent.click(screen.getByRole('button', { name: 'Connect' }))

    expect(await screen.findByRole('button', { name: 'Inventory' })).toBeTruthy()
    expect(localStorage.getItem('remotease.session_token')).toBe(TOKEN)
  })

  it('marks the active nav item with aria-current', async () => {
    seedToken()
    mockFetch({ 'POST /api/cap/vps.list': { vps: [] } })
    render(<App />)

    const inventory = await screen.findByRole('button', { name: 'Inventory' })
    expect(inventory).toHaveAttribute('aria-current', 'page')
    expect(
      screen.getByRole('button', { name: 'Fleet' }),
    ).not.toHaveAttribute('aria-current')
  })

  it('shows the build version in the Settings modal', async () => {
    seedToken()
    mockFetch({
      'GET /api/version': {
        version: '0.1.0',
        git_sha: 'abc1234',
        build_date: '2026-10-05',
      },
      'POST /api/cap/vps.list': { vps: [] },
    })
    render(<App />)

    fireEvent.click(await screen.findByRole('button', { name: 'Settings' }))
    expect(await screen.findByText('v0.1.0 (abc1234)')).toBeTruthy()
  })

  it('sign out clears the token and returns to the gate', async () => {
    seedToken()
    mockFetch({ 'POST /api/cap/vps.list': { vps: [] } })
    render(<App />)

    fireEvent.click(await screen.findByRole('button', { name: 'Sign out' }))

    expect(screen.getByLabelText('Session token')).toBeTruthy()
    expect(localStorage.getItem('remotease.session_token')).toBeNull()
  })

  it('banners when update.check reports a newer release', async () => {
    seedToken()
    mockFetch({
      'POST /api/cap/vps.list': { vps: [] },
      'POST /api/cap/update.check': {
        current_version: '0.1.0',
        latest_version: '0.2.0',
        update_available: true,
        artifact_for_os: {
          name: 'remotease-0.2.0-x86_64-unknown-linux-gnu.tar.gz',
          sha256: 'ab'.repeat(32),
        },
      },
    })
    render(<App />)

    fireEvent.click(await screen.findByRole('button', { name: 'Settings' }))
    fireEvent.click(
      await screen.findByRole('button', { name: 'Check for updates' }),
    )

    expect(
      await screen.findByText(
        'remotease v0.2.0 is available — remotease-0.2.0-x86_64-unknown-linux-gnu.tar.gz',
      ),
    ).toBeTruthy()
  })

  it('reports up to date when update.check finds nothing newer', async () => {
    seedToken()
    mockFetch({
      'POST /api/cap/vps.list': { vps: [] },
      'POST /api/cap/update.check': {
        current_version: '0.1.0',
        latest_version: '0.1.0',
        update_available: false,
        artifact_for_os: null,
      },
    })
    render(
      <>
        <App />
        <Toaster />
      </>,
    )

    fireEvent.click(await screen.findByRole('button', { name: 'Settings' }))
    fireEvent.click(
      await screen.findByRole('button', { name: 'Check for updates' }),
    )

    expect(await screen.findByText('Remotease is up to date')).toBeTruthy()
    expect(screen.queryByText(/is available/)).toBeNull()
  })

  it('surfaces a failed update check', async () => {
    seedToken()
    // update.check unmocked → 404 → the failure line, not a banner.
    mockFetch({ 'POST /api/cap/vps.list': { vps: [] } })
    render(
      <>
        <App />
        <Toaster />
      </>,
    )

    fireEvent.click(await screen.findByRole('button', { name: 'Settings' }))
    fireEvent.click(
      await screen.findByRole('button', { name: 'Check for updates' }),
    )

    expect(
      await screen.findByText('Update check failed: HTTP 404'),
    ).toBeTruthy()
    fireEvent.click(screen.getByRole('button', { name: 'Dismiss' }))
    expect(screen.queryByText(/Update check failed/)).toBeNull()
    expect(screen.queryByText(/is available/)).toBeNull()
  })

  it('badges a cancelled job muted, not the unstyled default', async () => {
    seedToken()
    mockFetch({
      'POST /api/cap/vps.list': { vps: [] },
      'GET /api/jobs': [
        {
          id: 3,
          capability: 'market.provision',
          state: { state: 'cancelled' },
          checkpoint: null,
          log_ref: null,
          actor: 'human',
          requires_approval: true,
          created_at: 0,
          updated_at: 0,
        },
      ],
    })
    render(<App />)

    fireEvent.click(await screen.findByRole('button', { name: 'Jobs' }))
    const badge = await screen.findByText('cancelled')
    expect(badge).toHaveClass('ui-badge-muted')
  })
})
