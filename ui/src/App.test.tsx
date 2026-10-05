import { cleanup, fireEvent, render, screen } from '@testing-library/react'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { App } from './App'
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

  it('sign out clears the token and returns to the gate', async () => {
    seedToken()
    mockFetch({ 'POST /api/cap/vps.list': { vps: [] } })
    render(<App />)

    fireEvent.click(await screen.findByRole('button', { name: 'Sign out' }))

    expect(screen.getByLabelText('Session token')).toBeTruthy()
    expect(localStorage.getItem('remotease.session_token')).toBeNull()
  })
})
