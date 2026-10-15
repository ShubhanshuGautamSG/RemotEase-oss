import { cleanup, fireEvent, render, screen, within } from '@testing-library/react'
import axe from 'axe-core'
import { afterEach, beforeEach, describe, expect, it } from 'vitest'
import { App } from './App'
import { mockFetch, seedToken } from './test/mocks'

/** axe-core over every page in its empty/loaded-nothing state. jsdom has
 * no layout, so colour-contrast is excluded (covered by design tokens). */
const PAGES = [
  'Inventory', 'Import', 'Marketplace', 'Dev', 'Fleet', 'Plugins',
  'Local VMs', 'Jobs', 'Terminal', 'Activity', 'Backlog',
]

describe('axe', () => {
  beforeEach(() => {
    localStorage.clear()
    seedToken()
    localStorage.setItem('remotease.onboarded', '1')
    mockFetch({
      'GET /api/jobs': [],
      'GET /api/passkeys': { required: false, passkeys: [], rp_id: 'localhost', origins: [] },
    })
  })
  afterEach(cleanup)

  it.each(PAGES)('%s has no detectable violations', async (label) => {
    const { container } = render(<App />)
    const nav = await screen.findByRole('navigation', { name: 'Primary' })
    fireEvent.click(within(nav).getByRole('button', { name: label }))
    await new Promise((r) => setTimeout(r, 50))
    const res = await axe.run(container, {
      rules: { 'color-contrast': { enabled: false } },
    })
    const summary = res.violations.map(
      (v) => `${v.id}: ${v.help} (${v.nodes.map((n) => n.target.join(' ')).slice(0, 3).join(' | ')})`,
    )
    expect(summary).toEqual([])
  })

  it('actually detects violations (guards against a silently no-op run)', async () => {
    const { container } = render(<img src="x.png" />)
    const res = await axe.run(container)
    expect(res.violations.map((v) => v.id)).toContain('image-alt')
  })
})
