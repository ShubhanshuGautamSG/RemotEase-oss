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
