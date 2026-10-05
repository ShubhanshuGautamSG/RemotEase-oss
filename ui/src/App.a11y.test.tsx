import { cleanup, fireEvent, render, screen, within } from '@testing-library/react'
import stylesCss from './styles.css?raw'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { App } from './App'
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
