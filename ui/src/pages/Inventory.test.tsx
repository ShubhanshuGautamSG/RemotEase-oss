import { fireEvent, render, screen } from '@testing-library/react'
import { beforeEach, describe, expect, it, vi } from 'vitest'
import { mockFetch, seedToken } from '../test/mocks'
import { Inventory, canHarden, statusTone } from './Inventory'

describe('Inventory', () => {
  beforeEach(() => {
    localStorage.clear()
    seedToken()
  })

  it('lists each VPS with name, ip, and status from vps.list', async () => {
    mockFetch({
      'POST /api/cap/vps.list': {
        vps: [
          { id: 1, name: 'web-1', ip: '10.0.0.1', status: 'hardened', ssh_port: 22, ssh_user: 'deploy' },
          { id: 2, name: 'db-1', ip: '10.0.0.2', status: 'unreachable', ssh_port: 22, ssh_user: 'root' },
        ],
      },
    })
    render(<Inventory />)

    expect(await screen.findByText('web-1')).toBeInTheDocument()
    expect(screen.getByText('10.0.0.1')).toBeInTheDocument()
    expect(screen.getByText('hardened')).toBeInTheDocument()
    expect(screen.getByText('db-1')).toBeInTheDocument()
    expect(screen.getByText('unreachable')).toBeInTheDocument()
  })

  it('offers import and marketplace shortcuts when empty', async () => {
    mockFetch({ 'POST /api/cap/vps.list': { vps: [] } })
    const go = vi.fn()
    render(<Inventory onNavigate={go} />)

    fireEvent.click(await screen.findByRole('button', { name: 'Import a server' }))
    expect(go).toHaveBeenCalledWith('import')
    fireEvent.click(screen.getByRole('button', { name: 'Browse the Marketplace' }))
    expect(go).toHaveBeenCalledWith('marketplace')
  })

  it('shows a recoverable error with a retry instead of a bare message', async () => {
    mockFetch({}, 500)
    render(<Inventory />)

    expect(await screen.findByText('Couldn’t load your boxes')).toBeInTheDocument()
    expect(screen.getByRole('heading', { name: 'Inventory' })).toBeInTheDocument()
    expect(screen.getByRole('alert')).toBeInTheDocument()

    mockFetch({ 'POST /api/cap/vps.list': { vps: [] } })
    fireEvent.click(screen.getByRole('button', { name: 'Try again' }))
    expect(await screen.findByText('No boxes yet')).toBeInTheDocument()
  })

  it('maps every server status to a meaningful badge tone', () => {
    expect(statusTone('hardened')).toBe('ok')
    expect(statusTone('reachable')).toBe('ok')
    expect(statusTone('hardening')).toBe('info')
    expect(statusTone('unreachable')).toBe('err')
    expect(statusTone('imported')).toBe('muted')
    expect(statusTone('destroyed')).toBe('muted')
  })

  it('offers Harden on root and sudo-user boxes, but not on one already hardened', async () => {
    mockFetch({
      'POST /api/cap/vps.list': {
        vps: [
          { id: 1, name: 'fresh', ip: '10.0.0.1', status: 'imported', ssh_port: 22, ssh_user: 'root' },
          { id: 2, name: 'cloud', ip: '10.0.0.2', status: 'reachable', ssh_port: 22, ssh_user: 'ubuntu' },
          { id: 3, name: 'done', ip: '10.0.0.3', status: 'hardened', ssh_port: 22, ssh_user: 'deploy' },
        ],
      },
    })
    render(<Inventory />)
    await screen.findByText('fresh')
    const harden = screen.getAllByRole('button', { name: 'Harden' })
    expect(harden[0]).toBeEnabled()
    expect(harden[1]).toBeEnabled()
    expect(harden[2]).toBeDisabled()
    expect(harden[2]).toHaveAttribute('title', 'This box is already hardened.')
    expect(canHarden({ status: 'hardened' } as never)).toBe(false)
  })
})
