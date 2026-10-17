import { cleanup, fireEvent, render, screen, within } from '@testing-library/react'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { App } from './App'
import { seedToken } from './test/mocks'

/** Every page must survive a backend that answers 500 to everything:
 * render, keep the nav usable, and never throw to the crash boundary. */
const PAGES = [
  'Inventory', 'Import', 'Marketplace', 'Dev', 'Fleet', 'Plugins',
  'Local VMs', 'Jobs', 'Terminal', 'Activity', 'Backlog',
]

describe('backend failure', () => {
  beforeEach(() => {
    localStorage.clear()
    seedToken()
    localStorage.setItem('remotease.onboarded', '1')
    vi.stubGlobal(
      'fetch',
      vi.fn(async () =>
        new Response(JSON.stringify({ code: 'internal', message: 'boom' }), {
          status: 500,
          headers: { 'content-type': 'application/json' },
        }),
      ),
    )
  })
  afterEach(() => {
    cleanup()
    vi.unstubAllGlobals()
  })

  it.each(PAGES)('%s renders and the nav still works', async (label) => {
    render(<App />)
    const nav = await screen.findByRole('navigation', { name: 'Primary' })
    const btn = within(nav).queryByRole('button', { name: label })
    expect(btn, `nav entry ${label}`).not.toBeNull()
    fireEvent.click(btn!)
    expect(await screen.findByRole('navigation', { name: 'Primary' })).toBeInTheDocument()
    expect(document.querySelector('main, [role="main"]')).not.toBeNull()
  })
})

describe('loading states', () => {
  it('announce themselves to assistive tech', async () => {
    localStorage.clear()
    seedToken()
    localStorage.setItem('remotease.onboarded', '1')
    // Never resolves: the page stays in its loading state.
    vi.stubGlobal('fetch', vi.fn(() => new Promise(() => {})))
    render(<App />)
    const loading = await screen.findByText(/Loading inventory/)
    expect(loading).toHaveAttribute('role', 'status')
    cleanup()
    vi.unstubAllGlobals()
  })
})

describe('jobs list', () => {
  it('shows when each job ran', async () => {
    localStorage.clear()
    seedToken()
    localStorage.setItem('remotease.onboarded', '1')
    const nowSecs = Math.floor(Date.now() / 1000)
    vi.stubGlobal(
      'fetch',
      vi.fn(async (url: RequestInfo | URL) =>
        String(url).endsWith('/api/jobs')
          ? new Response(
              JSON.stringify([
                { id: 3, capability: 'vps.probe', state: { state: 'done' }, actor: 'human', created_at: nowSecs - 600, updated_at: nowSecs },
              ]),
              { status: 200, headers: { 'content-type': 'application/json' } },
            )
          : new Response('{}', { status: 404 }),
      ),
    )
    render(<App />)
    const nav = await screen.findByRole('navigation', { name: 'Primary' })
    fireEvent.click(within(nav).getByRole('button', { name: 'Jobs' }))
    expect(await screen.findByText('10 min ago')).toBeInTheDocument()
    expect(screen.getByRole('columnheader', { name: 'When' })).toBeInTheDocument()
    cleanup()
    vi.unstubAllGlobals()
  })
})
