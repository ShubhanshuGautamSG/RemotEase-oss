import { fireEvent, render, screen } from '@testing-library/react'
import { beforeEach, describe, expect, it, vi } from 'vitest'
import { mockFetch, seedToken } from '../test/mocks'
import { Inventory } from './Inventory'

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
})
