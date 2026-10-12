import { render, screen } from '@testing-library/react'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { ApprovalSecurity } from './ApprovalSecurity'
import { mockFetch, seedToken } from './test/mocks'

const status = (required: boolean) => ({
  required,
  rp_id: 'localhost',
  origins: ['http://localhost:3000'],
  passkeys: required
    ? [{ id: 1, algorithm: -7, label: 'MacBook Touch ID', created_at: 1_760_000_000, last_used_at: null }]
    : [],
})

describe('ApprovalSecurity', () => {
  beforeEach(() => {
    seedToken()
    vi.stubGlobal('PublicKeyCredential', function PublicKeyCredential() {})
    vi.stubGlobal('navigator', { ...navigator, credentials: { get: vi.fn(), create: vi.fn() } })
  })
  afterEach(() => vi.unstubAllGlobals())

  it('warns that approvals are unprotected until a passkey is added', async () => {
    mockFetch({ 'GET /api/passkeys': status(false) })
    render(<ApprovalSecurity />)
    expect(await screen.findByText('Not protected')).toBeInTheDocument()
    expect(screen.getByText(/agent CLI that has its own shell/i)).toBeInTheDocument()
    expect(screen.getByRole('button', { name: 'Add passkey' })).toBeEnabled()
  })

  it('lists passkeys once protected and requires a passkey to change them', async () => {
    mockFetch({ 'GET /api/passkeys': status(true) })
    render(<ApprovalSecurity />)
    expect(await screen.findByText('Protected')).toBeInTheDocument()
    expect(screen.getByText('MacBook Touch ID')).toBeInTheDocument()
    expect(screen.getByRole('button', { name: 'Add another passkey' })).toBeInTheDocument()
    expect(screen.getByText(/needs one of your existing passkeys/i)).toBeInTheDocument()
  })

  it('points to localhost when opened on an IP address', async () => {
    mockFetch({ 'GET /api/passkeys': status(false) })
    const real = window.location
    vi.stubGlobal('location', { ...real, hostname: '127.0.0.1', href: 'http://127.0.0.1:3000/?view=jobs' })
    render(<ApprovalSecurity />)
    const link = await screen.findByRole('link', { name: /open it on localhost/i })
    expect(link).toHaveAttribute('href', 'http://localhost:3000/?view=jobs')
    expect(screen.getByRole('button', { name: 'Add passkey' })).toBeDisabled()
  })
})
