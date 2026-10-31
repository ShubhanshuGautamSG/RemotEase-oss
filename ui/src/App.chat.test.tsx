import { cleanup, fireEvent, render, screen, waitFor } from '@testing-library/react'
import { afterEach, beforeEach, describe, expect, it } from 'vitest'
import type { ChatPageKey } from './api'
import { App } from './App'
import styles from './styles.css?raw'
import { mockFetch, seedToken } from './test/mocks'

function thread(page: ChatPageKey, content: string) {
  return {
    page,
    messages: [
      {
        id: 1,
        page_key: page,
        turn_id: `${page}-turn`,
        role: 'user',
        attempt: 0,
        content,
        state: 'complete',
        created_at: 1,
        updated_at: 1,
      },
    ],
    generation_active: false,
  }
}

function baseRoutes() {
  return {
    'POST /api/cap/vps.list': { vps: [] },
    'GET /api/ai-chat/inventory': thread('inventory', 'Inventory thread restored'),
    'GET /api/ai-chat/fleet': thread('fleet', 'Fleet thread restored'),
  }
}

describe('page-scoped Ask AI', () => {
  beforeEach(() => {
    localStorage.clear()
    seedToken()
    localStorage.setItem('remotease.onboarded', '1')
  })

  afterEach(() => {
    cleanup()
  })

  it('starts closed and opens only the current page when Ask AI is clicked', async () => {
    const fetchMock = mockFetch(baseRoutes())
    render(<App />)

    const askAi = await screen.findByRole('button', { name: 'Ask AI' })
    expect(screen.queryByRole('complementary', { name: /Ask AI chat/ })).toBeNull()
    expect(
      fetchMock.mock.calls.some(([url]) => String(url).startsWith('/api/ai-chat/')),
    ).toBe(false)

    fireEvent.click(askAi)

    expect(
      await screen.findByRole('complementary', { name: 'Inventory Ask AI chat' }),
    ).toBeInTheDocument()
    expect(await screen.findByText('Inventory thread restored')).toBeInTheDocument()
    expect(
      fetchMock.mock.calls.some(([url]) => url === '/api/ai-chat/inventory'),
    ).toBe(true)
    expect(
      fetchMock.mock.calls.some(([url]) => String(url).includes('/messages')),
    ).toBe(false)
  })

  it('closes and reopens the same page conversation without starting a turn', async () => {
    const fetchMock = mockFetch(baseRoutes())
    render(<App />)
    fireEvent.click(await screen.findByRole('button', { name: 'Ask AI' }))

    expect(await screen.findByText('Inventory thread restored')).toBeInTheDocument()
    fireEvent.click(screen.getByRole('button', { name: 'Close chat' }))
    expect(screen.queryByRole('complementary', { name: /Ask AI chat/ })).toBeNull()

    fireEvent.click(screen.getByRole('button', { name: 'Ask AI' }))
    expect(await screen.findByText('Inventory thread restored')).toBeInTheDocument()
    await waitFor(() => {
      expect(
        fetchMock.mock.calls.filter(([url]) => url === '/api/ai-chat/inventory'),
      ).toHaveLength(2)
    })
    expect(
      fetchMock.mock.calls.some(([url]) => String(url).includes('/messages')),
    ).toBe(false)
  })

  it('closes on page navigation and loads a separate page conversation', async () => {
    const fetchMock = mockFetch(baseRoutes())
    render(<App />)
    fireEvent.click(await screen.findByRole('button', { name: 'Ask AI' }))
    expect(await screen.findByText('Inventory thread restored')).toBeInTheDocument()

    fireEvent.click(screen.getByRole('button', { name: 'Fleet' }))
    expect(screen.queryByRole('complementary', { name: /Ask AI chat/ })).toBeNull()
    fireEvent.click(screen.getByRole('button', { name: 'Ask AI' }))

    expect(
      await screen.findByRole('complementary', { name: 'Fleet Ask AI chat' }),
    ).toBeInTheDocument()
    expect(await screen.findByText('Fleet thread restored')).toBeInTheDocument()
    expect(
      fetchMock.mock.calls.some(([url]) => url === '/api/ai-chat/fleet'),
    ).toBe(true)
    expect(
      fetchMock.mock.calls.some(([url]) => String(url).includes('/messages')),
    ).toBe(false)
    expect(screen.getByRole('main')).toHaveFocus()
  })

  it('closes the More sheet before opening chat', async () => {
    const { container } = render(<App />)
    fireEvent.click(await screen.findByRole('button', { name: 'More' }))
    expect(container.querySelector('.more-scrim')).toBeInTheDocument()

    fireEvent.click(screen.getByRole('button', { name: 'Ask AI' }))

    expect(
      await screen.findByRole('complementary', { name: 'Inventory Ask AI chat' }),
    ).toBeInTheDocument()
    expect(container.querySelector('.more-scrim')).toBeNull()
  })

  it('returns focus to Ask AI when the panel closes', async () => {
    render(<App />)
    fireEvent.click(await screen.findByRole('button', { name: 'Ask AI' }))
    fireEvent.click(await screen.findByRole('button', { name: 'Close chat' }))

    await waitFor(() =>
      expect(screen.getByRole('button', { name: 'Ask AI' })).toHaveFocus(),
    )
  })

  it('does not show Ask AI on the token gate or onboarding screen', async () => {
    localStorage.clear()
    mockFetch({})
    const { unmount } = render(<App />)
    expect(await screen.findByLabelText('Session token')).toBeInTheDocument()
    expect(screen.queryByRole('button', { name: 'Ask AI' })).toBeNull()

    unmount()
    seedToken()
    mockFetch({
      'POST /api/cap/vps.list': { vps: [] },
      'POST /api/cap/provider.list': [],
    })
    render(<App />)

    expect(await screen.findByText(/welcome to remotease/i)).toBeInTheDocument()
    expect(screen.queryByRole('button', { name: 'Ask AI' })).toBeNull()
  })

  it('keeps the panel in-flow as a sibling and never opens a modal', async () => {
    mockFetch(baseRoutes())
    const { container } = render(<App />)

    fireEvent.click(await screen.findByRole('button', { name: 'Ask AI' }))
    const shell = container.querySelector('.app-shell')
    const main = screen.getByRole('main')
    const panel = await screen.findByRole('complementary', {
      name: 'Inventory Ask AI chat',
    })

    expect(shell).toHaveAttribute('data-chat-open', 'true')
    expect(panel.parentElement).toBe(shell)
    expect(main.closest('.app-column')?.parentElement).toBe(shell)
    expect(screen.queryByRole('dialog')).toBeNull()
    expect(container.querySelector('.more-scrim')).toBeNull()

    fireEvent.click(screen.getByRole('button', { name: 'Close chat' }))
    expect(shell).not.toHaveAttribute('data-chat-open')
  })

  it('defines desktop split and narrow in-flow chat layout rules', () => {
    expect(styles).toContain('@media (min-width: 1180px)')
    expect(styles).toMatch(
      /grid-template-columns:\s*var\(--sidebar-w\)\s+minmax\(0,\s*1fr\)\s+23rem/,
    )
    expect(styles).toContain('@media (max-width: 1179px)')
    expect(styles).toMatch(
      /\.app-shell\[data-chat-open\]\s+\.app-column\s*\{\s*display:\s*none/,
    )
    expect(styles).not.toMatch(/\.chat-panel\s*\{[^}]*position:\s*(fixed|absolute)/s)
  })
})
