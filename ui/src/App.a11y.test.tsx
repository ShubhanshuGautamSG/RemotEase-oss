import { cleanup, fireEvent, render, screen, within } from '@testing-library/react'
import stylesCss from './styles.css?raw'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { App } from './App'
import { Marketplace } from './pages/Marketplace'
import { Toaster, toast } from './ui/Toaster'
import { mockFetch, seedToken } from './test/mocks'

/** a11y sweep — accessible names, landmark roles, live regions, and the
 * reduced-motion guard. Anything here that regresses breaks keyboard and
 * screen-reader use without breaking a visual check. */
describe('accessibility', () => {
  beforeEach(() => {
    localStorage.clear()
  })
  afterEach(() => {
    cleanup()
    vi.unstubAllGlobals()
  })

  it('labels the token-gate input and its error is announced', async () => {
    mockFetch({}, 401)
    render(<App />)

    const input = screen.getByLabelText('Session token')
    expect(input).toHaveAttribute('type', 'password')

    fireEvent.change(input, { target: { value: 'bad' } })
    fireEvent.click(screen.getByRole('button', { name: 'Connect' }))
    const alert = await screen.findByRole('alert')
    expect(input).toHaveAttribute('aria-invalid', 'true')
    // aria-describedby ties the input to the visible error text.
    expect(input.getAttribute('aria-describedby')).toBe(alert.id)
  })

  it('gives every nav button an accessible name and marks the active page', async () => {
    seedToken()
    localStorage.setItem('remotease.onboarded', '1')
    mockFetch({ 'GET /api/jobs': [] })
    render(<App />)

    const nav = await screen.findByRole('navigation', { name: 'Primary' })
    const buttons = within(nav).getAllByRole('button')
    expect(buttons.length).toBeGreaterThan(0)
    for (const b of buttons) {
      // A rendered button with no accessible name is announced as
      // "button" — every nav entry must carry its label.
      expect(b.textContent?.trim()).not.toBe('')
      expect(b).toHaveAccessibleName()
    }
    expect(
      within(nav).getByRole('button', { name: 'Inventory' }),
    ).toHaveAttribute('aria-current', 'page')
  })

  it('announces toasts as status (ok/info) or alert (err)', async () => {
    render(<Toaster />)

    toast('info', 'probe complete')
    const infoToast = await screen.findByRole('status')
    expect(infoToast).toHaveTextContent('probe complete')

    toast('err', 'install failed')
    const errToast = await screen.findByRole('alert')
    expect(errToast).toHaveTextContent('install failed')

    // Icon-only dismiss button still has an accessible name.
    within(errToast).getByRole('button', { name: 'Dismiss' })
  })

  it('operates the jobs list from the keyboard', async () => {
    seedToken()
    localStorage.setItem('remotease.onboarded', '1')
    mockFetch({
      'GET /api/jobs': [
        {
          id: 7,
          capability: 'vps.probe',
          state: { state: 'done' },
          actor: 'human',
          submitted_at: 0,
        },
      ],
      'GET /api/jobs/7': {
        id: 7,
        capability: 'vps.probe',
        state: { state: 'done' },
        actor: 'human',
        submitted_at: 0,
      },
      'GET /api/jobs/7/result': { result: null },
      'GET /api/jobs/7/log': { lines: [] },
      // JobView's live stream mints a ws ticket before attaching.
      'POST /api/ws-ticket': { ticket: 'ticket-1' },
    })
    render(<App />)

    fireEvent.click(await screen.findByRole('button', { name: 'Jobs' }))
    const row = await screen.findByRole('row', { name: /#7/ })
    // Clickable rows must be keyboard-focusable and Enter-operable.
    expect(row).toHaveAttribute('tabindex', '0')
    fireEvent.keyDown(row, { key: 'Enter' })
    expect(await screen.findByText(/Job #7/)).toBeTruthy()
  })

  it('groups the terminal CLI picker as a labelled radiogroup', async () => {
    seedToken()
    localStorage.setItem('remotease.onboarded', '1')
    mockFetch({ 'POST /api/cap/cli.status': { node: false, clis: {} } })
    render(<App />)

    fireEvent.click(await screen.findByRole('button', { name: 'Terminal' }))
    const group = await screen.findByRole('radiogroup')
    for (const label of [
      'Claude Code',
      'Devin',
      'Codex',
      'Gemini CLI',
      'Aider',
      /^sh\b/, // its accessible name includes the "installed" badge
    ]) {
      within(group).getByRole('radio', { name: label })
    }
  })

  it('ships a skip link into the labelled main landmark', async () => {
    seedToken()
    localStorage.setItem('remotease.onboarded', '1')
    mockFetch({ 'GET /api/jobs': [] })
    render(<App />)

    const skip = await screen.findByRole('link', { name: /skip to content/i })
    expect(skip).toHaveAttribute('href', '#app-main')
    const main = await screen.findByRole('main')
    expect(main).toHaveAttribute('id', 'app-main')
    // A tabindex=-1 main lets the skip link move focus, not just scroll.
    expect(main).toHaveAttribute('tabindex', '-1')
  })

  it('scopes every column header', async () => {
    seedToken()
    localStorage.setItem('remotease.onboarded', '1')
    mockFetch({
      'GET /api/jobs': [
        {
          id: 7,
          capability: 'vps.probe',
          state: { state: 'done' },
          actor: 'human',
          submitted_at: 0,
        },
      ],
    })
    render(<App />)

    fireEvent.click(await screen.findByRole('button', { name: 'Jobs' }))
    await screen.findByRole('row', { name: /#7/ })
    const headers = document.querySelectorAll('th')
    expect(headers.length).toBeGreaterThan(0)
    headers.forEach((th) => expect(th).toHaveAttribute('scope', 'col'))
  })

  it('traps focus in the provision dialog, Escape closes, focus returns', async () => {
    seedToken()
    mockFetch({
      'POST /api/cap/provider.list': [
        {
          id: 'digitalocean',
          name: 'DigitalOcean',
          linked: true,
          token_check: 'ok',
          regions: [{ id: 'nyc3', name: 'New York 3' }],
        },
      ],
      'POST /api/cap/market.search': {
        plans: [
          {
            provider: 'digitalocean',
            id: 's-1vcpu-1gb',
            name: 'Basic 1x1',
            vcpus: 1,
            ram_gb: 1,
            disk_gb: 25,
            price_monthly_usd: 6,
            regions: ['nyc3', 'fra1'],
          },
        ],
      },
    })
    render(<Marketplace />)

    const row = (await screen.findByText('s-1vcpu-1gb')).closest('tr')!
    const provision = within(row).getByRole('button', { name: /provision/i })
    provision.focus()
    fireEvent.click(provision)

    const dialog = await screen.findByRole('dialog')
    expect(dialog).toHaveAttribute('aria-modal', 'true')
    // Focus moved inside the dialog on open.
    expect(dialog.contains(document.activeElement)).toBe(true)

    // Tab wraps within the dialog — cycling past the last control lands
    // on the first instead of escaping to the page behind.
    const focusables = Array.from(
      dialog.querySelectorAll<HTMLElement>('button, input, select'),
    ).filter((el) => !el.hasAttribute('disabled'))
    const first = focusables[0]
    const last = focusables[focusables.length - 1]
    last.focus()
    fireEvent.keyDown(dialog, { key: 'Tab' })
    expect(document.activeElement).toBe(first)
    first.focus()
    fireEvent.keyDown(dialog, { key: 'Tab', shiftKey: true })
    expect(document.activeElement).toBe(last)

    // Escape closes and focus returns to the button that opened it.
    fireEvent.keyDown(dialog, { key: 'Escape' })
    expect(screen.queryByRole('dialog')).not.toBeInTheDocument()
    expect(document.activeElement).toBe(provision)
  })

  it('announces action outcomes in a polite status region', async () => {
    seedToken()
    mockFetch({
      'POST /api/cap/provider.list': [
        {
          id: 'digitalocean',
          name: 'DigitalOcean',
          linked: false,
          token_check: null,
          regions: [{ id: 'nyc3', name: 'New York 3' }],
        },
      ],
      'POST /api/cap/provider.link': {
        provider: 'digitalocean',
        linked: true,
        token_check: 'ok',
      },
      'POST /api/cap/market.search': { plans: [] },
    })
    render(<Marketplace />)

    const card = (
      await screen.findByRole('heading', { name: 'DigitalOcean' })
    ).closest('.provider-card') as HTMLElement
    const token = within(card).getByLabelText(/api token/i)
    fireEvent.change(token, { target: { value: 'dop_x' } })
    fireEvent.click(within(card).getByRole('button', { name: /link/i }))

    const status = await screen.findByRole('status')
    expect(status).toHaveTextContent(/linked/i)
  })

  it('keeps a global prefers-reduced-motion guard in styles.css', () => {
    const css = stylesCss
    const m = css.indexOf('prefers-reduced-motion: reduce')
    expect(m, 'styles.css needs a prefers-reduced-motion block').toBeGreaterThan(
      -1,
    )
    // The guard must cover both mechanisms any page/component might use.
    const block = css.slice(m)
    expect(block).toMatch(/animation/)
    expect(block).toMatch(/transition/)
  })
})
