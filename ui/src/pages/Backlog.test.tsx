import { render, screen, waitFor } from '@testing-library/react'
import userEvent from '@testing-library/user-event'
import { beforeEach, describe, expect, it, vi } from 'vitest'
import { seedToken } from '../test/mocks'
import { Backlog } from './Backlog'

const ENTRY = {
  id: 7,
  ts: 1_760_000_000,
  session: '01SESSION',
  title: 'Order pizza',
  goal: 'feed the team',
  why_missing: 'no food capability',
  tried: ['vps.list'],
  priority: 'low',
  status: 'open',
  note: null,
  seen: 3,
}

function json(value: unknown, status = 200) {
  return new Response(JSON.stringify(value), {
    status,
    headers: { 'content-type': 'application/json' },
  })
}

function mockBacklog(entries: unknown[] = [ENTRY]) {
  const fn = vi.fn(async (input: RequestInfo | URL, _init?: RequestInit) => {
    const cap = String(input).replace('/api/cap/', '')
    switch (cap) {
      case 'backlog.list':
        return json({ entries })
      case 'backlog.update':
        return json({ entry: { ...ENTRY, status: 'done' } })
      case 'backlog.export':
        return json({ format: 'md', count: 1, document: '# Remotease feature backlog' })
      default:
        return json({ code: 'not_found' }, 404)
    }
  })
  vi.stubGlobal('fetch', fn)
  return fn
}

function bodyOf(fetchMock: ReturnType<typeof mockBacklog>, cap: string) {
  const call = fetchMock.mock.calls.find(([url]) => String(url) === `/api/cap/${cap}`)
  return call ? JSON.parse(String(call[1]?.body)).input : undefined
}

describe('Backlog', () => {
  beforeEach(() => {
    seedToken()
  })

  it('explains how suggestions arrive when empty', async () => {
    mockBacklog([])
    render(<Backlog />)
    expect(await screen.findByText('No suggestions yet')).toBeInTheDocument()
    expect(screen.getByRole('button', { name: 'Export for the team' })).toBeDisabled()
  })

  it('shows a suggestion with its context and marks it done', async () => {
    const fetchMock = mockBacklog()
    const user = userEvent.setup()
    render(<Backlog />)
    expect(await screen.findByText('Order pizza')).toBeInTheDocument()
    expect(screen.getByText('feed the team')).toBeInTheDocument()
    expect(screen.getByText('asked 3×')).toBeInTheDocument()
    expect(screen.getByText('vps.list')).toBeInTheDocument()

    await user.click(screen.getByRole('button', { name: 'Mark done' }))
    await waitFor(() =>
      expect(bodyOf(fetchMock, 'backlog.update')).toEqual({ id: 7, status: 'done' }),
    )
  })

  it('exports a markdown file for the team', async () => {
    const fetchMock = mockBacklog()
    const createObjectURL = vi.fn(() => 'blob:x')
    vi.stubGlobal('URL', Object.assign(URL, { createObjectURL, revokeObjectURL: vi.fn() }))
    const click = vi.spyOn(HTMLAnchorElement.prototype, 'click').mockImplementation(() => {})
    const user = userEvent.setup()
    render(<Backlog />)
    await user.click(await screen.findByRole('button', { name: 'Export for the team' }))

    await waitFor(() => expect(bodyOf(fetchMock, 'backlog.export')).toEqual({ format: 'md' }))
    expect(click).toHaveBeenCalled()
    expect(await screen.findByRole('status')).toHaveTextContent('Exported 1 suggestion')
  })
})
