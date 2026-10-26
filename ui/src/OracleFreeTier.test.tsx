import { cleanup, fireEvent, render, screen, waitFor } from '@testing-library/react'
import axe from 'axe-core'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { Marketplace } from './pages/Marketplace'
import { OracleFreeTier } from './OracleFreeTier'
import { seedToken } from './test/mocks'

const CONFIG =
  '[DEFAULT]\nuser=ocid1.user.oc1..u\nfingerprint=aa:bb\ntenancy=ocid1.tenancy.oc1..t\nregion=us-ashburn-1'
const KEY = '-----BEGIN PRIVATE KEY-----\nAAAA\n-----END PRIVATE KEY-----'

function jsonRes(v: unknown, status = 200) {
  return new Response(JSON.stringify(v), { status, headers: { 'content-type': 'application/json' } })
}

describe('OracleFreeTier', () => {
  beforeEach(() => {
    localStorage.clear()
    seedToken()
  })
  afterEach(() => {
    cleanup()
    vi.unstubAllGlobals()
  })

  it('guides the signup and only connects once a key is included', async () => {
    const calls: { url: string; body: string }[] = []
    vi.stubGlobal(
      'fetch',
      vi.fn(async (url: RequestInfo | URL, init?: RequestInit) => {
        calls.push({ url: String(url), body: String(init?.body ?? '') })
        return jsonRes({ provider: 'oracle', linked: true, token_check: 'ok' })
      }),
    )
    const onLinked = vi.fn()
    render(<OracleFreeTier linked={false} busy={false} onLinked={onLinked} onOrder={vi.fn()} />)

    expect(screen.getByRole('link', { name: /Create your free Oracle account/ })).toHaveAttribute(
      'href',
      'https://signup.cloud.oracle.com/',
    )
    const connect = screen.getByRole('button', { name: 'Connect Oracle' })
    const box = screen.getByLabelText('Oracle configuration')

    fireEvent.change(box, { target: { value: CONFIG } })
    expect(connect).toBeDisabled() // config alone is not enough: the key is missing

    fireEvent.change(box, { target: { value: `${CONFIG}\n\n${KEY}` } })
    expect(connect).toBeEnabled()
    fireEvent.click(connect)

    await waitFor(() => expect(onLinked).toHaveBeenCalled())
    const link = calls.find((c) => c.url.includes('/api/cap/provider.link'))!
    expect(JSON.parse(link.body).input.provider).toBe('oracle')
    expect(JSON.parse(link.body).input.token).toContain('PRIVATE KEY')
    // The secret is cleared from the page once sent.
    expect((box as HTMLTextAreaElement).value).toBe('')
  })

  it('reads the key from a chosen file', async () => {
    render(<OracleFreeTier linked={false} busy={false} onLinked={vi.fn()} onOrder={vi.fn()} />)
    fireEvent.change(screen.getByLabelText('Oracle configuration'), { target: { value: CONFIG } })
    const input = document.querySelector('input[type=file]') as HTMLInputElement
    const file = new File([KEY], 'key.pem', { type: 'text/plain' })
    Object.defineProperty(file, 'text', { value: () => Promise.resolve(KEY) })
    fireEvent.change(input, { target: { files: [file] } })
    await waitFor(() =>
      expect((screen.getByLabelText('Oracle configuration') as HTMLTextAreaElement).value).toContain('BEGIN PRIVATE KEY'),
    )
    expect(screen.getByRole('button', { name: 'Connect Oracle' })).toBeEnabled()
  })

  it('shows the provider’s refusal in plain words', async () => {
    vi.stubGlobal('fetch', vi.fn(async () => jsonRes({ code: 'invalid_input', message: 'token rejected by oracle: bad signature' }, 400)))
    render(<OracleFreeTier linked={false} busy={false} onLinked={vi.fn()} onOrder={vi.fn()} />)
    fireEvent.change(screen.getByLabelText('Oracle configuration'), { target: { value: `${CONFIG}\n${KEY}` } })
    fireEvent.click(screen.getByRole('button', { name: 'Connect Oracle' }))
    expect(await screen.findByRole('alert')).toHaveTextContent('bad signature')
  })

  it('once connected, checks the account read-only and shows each finding', async () => {
    vi.stubGlobal(
      'fetch',
      vi.fn(async () =>
        jsonRes({
          ok: false,
          items: [
            { label: 'Signed in to Oracle', ok: true, detail: 'as ada, home region us-ashburn-1' },
            { label: 'Free-tier room', ok: false, detail: 'using 2 of 2 ARM cores' },
          ],
        }),
      ),
    )
    render(<OracleFreeTier linked busy={false} onLinked={vi.fn()} onOrder={vi.fn()} />)
    expect(await screen.findByText('Signed in to Oracle')).toBeInTheDocument()
    expect(screen.getByText(/using 2 of 2 ARM cores/)).toBeInTheDocument()
    expect(screen.getByText('Problem:')).toBeInTheDocument()
    // A failing check never blocks ordering.
    expect(screen.getByRole('button', { name: 'Create free server' })).toBeEnabled()
  })

  it('once connected, one click orders the recommended free size', async () => {
    vi.stubGlobal('fetch', vi.fn(async () => jsonRes({ ok: true, items: [] })))
    const onOrder = vi.fn(async () => {})
    render(<OracleFreeTier linked busy={false} onLinked={vi.fn()} onOrder={onOrder} />)
    expect(screen.getByRole('radio', { name: /2 vCPU · 12 GB/ })).toBeChecked()
    fireEvent.click(screen.getByRole('radio', { name: /1\/8 vCPU/ }))
    fireEvent.change(screen.getByLabelText('Name'), { target: { value: 'my-free' } })
    fireEvent.click(screen.getByRole('button', { name: 'Create free server' }))
    await waitFor(() => expect(onOrder).toHaveBeenCalledWith({ plan_id: 'e2-micro', name: 'my-free' }))
  })

  it('once a job is submitted, shows an impossible-to-miss callout right in the card, not just a page banner', async () => {
    const onOpenJob = vi.fn()
    vi.stubGlobal('fetch', vi.fn(async () => jsonRes({ ok: true, items: [] })))
    render(
      <OracleFreeTier
        linked
        busy={false}
        onLinked={vi.fn()}
        onOrder={vi.fn(async () => {})}
        jobId={42}
        onOpenJob={onOpenJob}
      />,
    )
    const banner = await screen.findByRole('alert')
    expect(banner).toHaveTextContent(/job #42/i)
    expect(banner).toHaveTextContent(/approve/i)
    fireEvent.click(screen.getByRole('button', { name: /open job #42/i }))
    expect(onOpenJob).toHaveBeenCalledWith(42)
  })
})

describe('Marketplace with Oracle', () => {
  beforeEach(() => {
    localStorage.clear()
    seedToken()
  })
  afterEach(() => {
    cleanup()
    vi.unstubAllGlobals()
  })

  it('shows the guided card instead of a generic token box and orders in the home region', async () => {
    const calls: { url: string; body: string }[] = []
    vi.stubGlobal(
      'fetch',
      vi.fn(async (url: RequestInfo | URL, init?: RequestInit) => {
        const u = String(url)
        calls.push({ url: u, body: String(init?.body ?? '') })
        if (u.endsWith('provider.list'))
          return jsonRes([
            { id: 'oracle', name: 'Oracle Cloud (Always Free)', linked: true, token_check: 'ok', regions: [{ id: 'home', name: 'Home' }] },
            { id: 'hetzner', name: 'Hetzner', linked: false, regions: [] },
          ])
        if (u.endsWith('market.search')) return jsonRes({ plans: [] })
        if (u.endsWith('market.provision')) return jsonRes({ job_id: 42 })
        if (u.endsWith('provider.preflight')) return jsonRes({ ok: true, items: [] })
        return jsonRes({ code: 'not_found' }, 404)
      }),
    )
    render(<Marketplace />)
    expect(await screen.findByText(/Free server on Oracle Cloud/)).toBeInTheDocument()
    // Only the other provider keeps the generic token form.
    expect(screen.getAllByLabelText('API token')).toHaveLength(1)

    fireEvent.click(screen.getByRole('button', { name: 'Create free server' }))
    await waitFor(() => expect(calls.some((c) => c.url.endsWith('market.provision'))).toBe(true))
    const order = JSON.parse(calls.find((c) => c.url.endsWith('market.provision'))!.body).input
    expect(order).toMatchObject({ provider: 'oracle', plan_id: 'a1-2-12', region: 'home', name: 'free-1' })

    // The job is easy to miss if it only shows up in a banner at the top of
    // the page — it must also surface right where the user just clicked.
    const banner = await screen.findByRole('alert')
    expect(banner).toHaveTextContent(/job #42/i)
  })
})

describe('OracleFreeTier accessibility', () => {
  afterEach(cleanup)
  it.each([false, true])('has no axe violations (linked=%s)', async (linked) => {
    const { container } = render(
      <OracleFreeTier linked={linked} busy={false} onLinked={vi.fn()} onOrder={vi.fn()} />,
    )
    const res = await axe.run(container, { rules: { 'color-contrast': { enabled: false } } })
    expect(res.violations.map((v) => `${v.id}: ${v.help}`)).toEqual([])
  })
})
