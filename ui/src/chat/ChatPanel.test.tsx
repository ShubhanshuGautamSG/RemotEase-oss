import { cleanup, fireEvent, render, screen, waitFor } from '@testing-library/react'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import type { ChatEvent, ChatMessage, PageChatConversation } from '../api'
import { api } from '../api'
import { ChatPanel } from './ChatPanel'

vi.mock('../api', () => ({
  api: {
    pageChat: vi.fn(),
    sendPageChat: vi.fn(),
    retryPageChat: vi.fn(),
    stopPageChat: vi.fn(),
    setupHost: vi.fn(),
  },
  errorText: (error: unknown) =>
    error instanceof Error ? error.message : String(error),
}))

const mockedApi = vi.mocked(api)

function userMessage(turnId = 'turn-existing', content = 'List the fleet'): ChatMessage {
  return {
    id: 1,
    page_key: 'fleet',
    turn_id: turnId,
    role: 'user',
    attempt: 0,
    content,
    state: 'complete',
    created_at: 1,
    updated_at: 1,
  }
}

function assistantMessage(
  state: ChatMessage['state'] = 'complete',
  content = 'There are two servers.',
  turnId = 'turn-existing',
  attempt = 1,
): ChatMessage {
  return {
    id: 2,
    page_key: 'fleet',
    turn_id: turnId,
    role: 'assistant',
    attempt,
    content,
    state,
    created_at: 2,
    updated_at: 2,
  }
}

function conversation(
  messages: ChatMessage[] = [],
  generation_active = false,
): PageChatConversation {
  return { page: 'fleet', messages, generation_active }
}

function mount(props: Partial<React.ComponentProps<typeof ChatPanel>> = {}) {
  const onClose = vi.fn()
  const onOpenJobs = vi.fn()
  const result = render(
    <ChatPanel
      page="fleet"
      pageLabel="Fleet"
      onClose={onClose}
      onOpenJobs={onOpenJobs}
      {...props}
    />,
  )
  return { ...result, onClose, onOpenJobs }
}

describe('ChatPanel', () => {
  beforeEach(() => {
    vi.clearAllMocks()
    mockedApi.pageChat.mockResolvedValue(conversation())
    mockedApi.sendPageChat.mockResolvedValue()
    mockedApi.retryPageChat.mockResolvedValue()
    mockedApi.stopPageChat.mockResolvedValue({ stopped: true })
    mockedApi.setupHost.mockResolvedValue({
      ssh_client: true,
      claude: { installed: true, logged_in: true },
    })
  })

  afterEach(() => {
    cleanup()
    vi.unstubAllGlobals()
  })

  it('shows a loading state while restoring the page conversation', () => {
    mockedApi.pageChat.mockReturnValue(new Promise(() => {}))

    mount()

    expect(screen.getByText('Loading your conversation...')).toBeInTheDocument()
  })

  it('shows an empty state without sending a model request', async () => {
    mount()

    expect(await screen.findByText('Ask Claude about Fleet.')).toBeInTheDocument()
    expect(mockedApi.pageChat).toHaveBeenCalledWith('fleet')
    expect(mockedApi.sendPageChat).not.toHaveBeenCalled()
  })

  it('renders restored messages as safe text', async () => {
    const unsafe = '<img src=x onerror=alert(1)>'
    mockedApi.pageChat.mockResolvedValue(
      conversation([userMessage(), assistantMessage('complete', unsafe)]),
    )

    mount()

    expect(await screen.findByText('List the fleet')).toBeInTheDocument()
    expect(screen.getByText(unsafe)).toBeInTheDocument()
    expect(screen.queryByRole('img')).not.toBeInTheDocument()
  })

  it('shows a readable load error', async () => {
    mockedApi.pageChat.mockRejectedValue(new Error('offline'))

    mount()

    expect(await screen.findByRole('alert')).toHaveTextContent('offline')
  })

  it('submits with the send button and renders streamed assistant output', async () => {
    mockedApi.sendPageChat.mockImplementation(
      async (_page, _turnId, _content, _signal, onEvent) => {
        onEvent({ type: 'delta', text: 'Hello from Claude.' })
        onEvent({ type: 'done' })
      },
    )
    mount()

    const composer = await screen.findByRole('textbox', { name: 'Message to Claude' })
    fireEvent.change(composer, { target: { value: 'Summarize the fleet' } })
    fireEvent.click(screen.getByRole('button', { name: 'Send message' }))

    expect(await screen.findByText('Hello from Claude.')).toBeInTheDocument()
    expect(screen.getByText('Summarize the fleet')).toBeInTheDocument()
    expect(mockedApi.sendPageChat).toHaveBeenCalledWith(
      'fleet',
      expect.any(String),
      'Summarize the fleet',
      expect.any(AbortSignal),
      expect.any(Function),
    )
  })

  it('submits on Enter and keeps Shift+Enter available for a newline', async () => {
    mockedApi.sendPageChat.mockImplementation(
      async (_page, _turnId, _content, _signal, onEvent) => {
        onEvent({ type: 'done' })
      },
    )
    mount()
    const composer = await screen.findByRole('textbox', { name: 'Message to Claude' })
    fireEvent.change(composer, { target: { value: 'What is new?' } })

    fireEvent.keyDown(composer, { key: 'Enter', shiftKey: true })
    expect(mockedApi.sendPageChat).not.toHaveBeenCalled()
    fireEvent.keyDown(composer, { key: 'Enter', shiftKey: false })

    await waitFor(() => expect(mockedApi.sendPageChat).toHaveBeenCalledTimes(1))
  })

  it('disables duplicate submissions while a turn is streaming', async () => {
    let emit!: (event: ChatEvent) => void
    let finish!: () => void
    mockedApi.sendPageChat.mockImplementation(
      (_page, _turnId, _content, _signal, onEvent) =>
        new Promise<void>((resolve) => {
          emit = onEvent
          finish = resolve
        }),
    )
    mount()
    const composer = await screen.findByRole('textbox', { name: 'Message to Claude' })
    fireEvent.change(composer, { target: { value: 'Keep one turn' } })
    fireEvent.click(screen.getByRole('button', { name: 'Send message' }))

    await waitFor(() => expect(mockedApi.sendPageChat).toHaveBeenCalledTimes(1))
    expect(screen.getByRole('button', { name: 'Stop generating' })).toBeEnabled()
    expect(screen.queryByRole('button', { name: 'Send message' })).not.toBeInTheDocument()
    fireEvent.change(composer, { target: { value: 'A second turn' } })
    fireEvent.keyDown(composer, { key: 'Enter', shiftKey: false })
    expect(mockedApi.sendPageChat).toHaveBeenCalledTimes(1)

    emit({ type: 'done' })
    finish()
  })

  it('retries a failed assistant attempt without duplicating its user message', async () => {
    mockedApi.pageChat.mockResolvedValue(
      conversation([
        userMessage('turn-existing', 'List the fleet'),
        assistantMessage('failed', 'Partial answer', 'turn-existing', 1),
      ]),
    )
    mockedApi.retryPageChat.mockImplementation(
      async (_page, _turnId, _signal, onEvent) => {
        onEvent({ type: 'delta', text: 'Recovered answer' })
        onEvent({ type: 'done' })
      },
    )
    mount()

    fireEvent.click(await screen.findByRole('button', { name: 'Retry response' }))

    expect(await screen.findByText('Recovered answer')).toBeInTheDocument()
    expect(screen.getAllByText('List the fleet')).toHaveLength(1)
    expect(mockedApi.retryPageChat).toHaveBeenCalledWith(
      'fleet',
      'turn-existing',
      expect.any(AbortSignal),
      expect.any(Function),
    )
    expect(mockedApi.sendPageChat).not.toHaveBeenCalled()
  })

  it('reloads persisted messages after a send is rejected', async () => {
    mockedApi.pageChat
      .mockResolvedValueOnce(conversation())
      .mockResolvedValueOnce(
        conversation([userMessage('saved-turn', 'Saved before this send')]),
      )
    mockedApi.sendPageChat.mockRejectedValue(new Error('Claude login required'))
    mount()

    const composer = await screen.findByRole('textbox', { name: 'Message to Claude' })
    fireEvent.change(composer, { target: { value: 'Turn never accepted' } })
    fireEvent.click(screen.getByRole('button', { name: 'Send message' }))

    expect(await screen.findByText('Claude login required')).toBeInTheDocument()
    expect(await screen.findByText('Saved before this send')).toBeInTheDocument()
    await waitFor(() => expect(mockedApi.pageChat).toHaveBeenCalledTimes(2))
    expect(screen.queryByText('Turn never accepted')).not.toBeInTheDocument()
    expect(
      screen.queryByRole('button', { name: 'Retry response' }),
    ).not.toBeInTheDocument()
  })

  it('only offers retry on the latest failed assistant attempt', async () => {
    mockedApi.pageChat.mockResolvedValue(
      conversation([
        userMessage(),
        assistantMessage('failed', 'First attempt failed', 'turn-existing', 1),
      ]),
    )
    mockedApi.retryPageChat.mockImplementation(
      async (_page, _turnId, _signal, onEvent) => {
        onEvent({ type: 'delta', text: 'Recovered answer' })
        onEvent({ type: 'done' })
      },
    )
    mount()

    fireEvent.click(await screen.findByRole('button', { name: 'Retry response' }))

    expect(await screen.findByText('Recovered answer')).toBeInTheDocument()
    await waitFor(() =>
      expect(screen.queryByRole('button', { name: 'Retry response' })).toBeNull(),
    )
  })

  it('stops an active turn on close and keeps the close control accessible', async () => {
    mockedApi.sendPageChat.mockImplementation(() => new Promise<void>(() => {}))
    const { onClose } = mount()
    const close = await screen.findByRole('button', { name: 'Close chat' })
    expect(close).toBeVisible()

    const composer = screen.getByRole('textbox', { name: 'Message to Claude' })
    fireEvent.change(composer, { target: { value: 'Stop this turn' } })
    fireEvent.click(screen.getByRole('button', { name: 'Send message' }))
    await waitFor(() => expect(mockedApi.sendPageChat).toHaveBeenCalled())
    fireEvent.click(close)

    expect(onClose).toHaveBeenCalledTimes(1)
    expect(mockedApi.stopPageChat).toHaveBeenCalledWith('fleet')
    const signal = mockedApi.sendPageChat.mock.calls[0][3]
    expect(signal?.aborted).toBe(true)
  })

  it('lets the answer keep running when the page is left', async () => {
    mockedApi.sendPageChat.mockImplementation(() => new Promise<void>(() => {}))
    const { unmount } = mount()
    const composer = await screen.findByRole('textbox', { name: 'Message to Claude' })
    fireEvent.change(composer, { target: { value: 'Long task' } })
    fireEvent.click(screen.getByRole('button', { name: 'Send message' }))
    await waitFor(() => expect(mockedApi.sendPageChat).toHaveBeenCalled())

    unmount()

    expect(mockedApi.stopPageChat).not.toHaveBeenCalled()
    // Only this browser's stream is dropped; the server finishes the answer.
    expect(mockedApi.sendPageChat.mock.calls[0][3]?.aborted).toBe(true)
  })

  it('resumes an answer that is still being written when the page is opened again', async () => {
    vi.useFakeTimers({ shouldAdvanceTime: true })
    try {
      mockedApi.pageChat
        .mockResolvedValueOnce(
          conversation([userMessage(), assistantMessage('streaming', 'Working on')], true),
        )
        .mockResolvedValue(
          conversation([userMessage(), assistantMessage('complete', 'Working on it — done')], false),
        )
      mount()

      expect(await screen.findByText('Working on')).toBeInTheDocument()
      expect(screen.getByRole('button', { name: 'Stop generating' })).toBeInTheDocument()
      await vi.advanceTimersByTimeAsync(2000)
      expect(await screen.findByText('Working on it — done')).toBeInTheDocument()
      await waitFor(() =>
        expect(screen.queryByRole('button', { name: 'Stop generating' })).toBeNull(),
      )
    } finally {
      vi.useRealTimers()
    }
  })

  it('stops a resumed answer from the Stop button', async () => {
    mockedApi.pageChat.mockResolvedValue(
      conversation([userMessage(), assistantMessage('streaming', 'Working')], true),
    )
    mount()
    fireEvent.click(await screen.findByRole('button', { name: 'Stop generating' }))
    await waitFor(() => expect(mockedApi.stopPageChat).toHaveBeenCalledWith('fleet'))
  })

  it('marks a streamed partial response interrupted and offers an Open Jobs action', async () => {
    mockedApi.sendPageChat.mockImplementation(
      async (_page, _turnId, _content, _signal, onEvent) => {
        onEvent({ type: 'delta', text: 'partial response' })
        onEvent({ type: 'error', message: 'Generation stopped.' })
      },
    )
    const { onOpenJobs } = mount()

    const composer = await screen.findByRole('textbox', { name: 'Message to Claude' })
    fireEvent.change(composer, { target: { value: 'Start a task' } })
    fireEvent.click(screen.getByRole('button', { name: 'Send message' }))

    expect(await screen.findByText('partial response')).toBeInTheDocument()
    expect(await screen.findByText('Interrupted')).toBeInTheDocument()
    expect(screen.getByRole('status')).toHaveAttribute('aria-live', 'polite')
    fireEvent.click(screen.getByRole('button', { name: 'Open Jobs' }))
    expect(onOpenJobs).toHaveBeenCalledTimes(1)
  })

  it('shows a setup path when Claude is not signed in', async () => {
    mockedApi.setupHost.mockResolvedValue({
      ssh_client: true,
      claude: { installed: true, logged_in: false },
    })
    mount()
    expect(await screen.findByText('Set up Ask AI')).toBeInTheDocument()
    expect(await screen.findByText(/not signed in/i)).toBeInTheDocument()
  })
})
