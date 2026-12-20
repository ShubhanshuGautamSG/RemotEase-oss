import {
  useCallback,
  useEffect,
  useId,
  useRef,
  useState,
  type FormEvent,
  type KeyboardEvent,
} from 'react'
import { SetupCheck } from '../SetupCheck'
import { api, errorText, type ChatEvent, type ChatMessage, type ChatPageKey } from '../api'
import { Icon } from '../Icons'
import { Button, Card, ErrorNote, Spinner } from '../ui'

/** How often a resumed (still-running) answer is re-read from the server. */
const WATCH_INTERVAL_MS = 1500

interface ChatPanelProps {
  page: ChatPageKey
  pageLabel: string
  onClose: () => void
  onOpenJobs: () => void
}

export function ChatPanel({ page, pageLabel, onClose, onOpenJobs }: ChatPanelProps) {
  const composerId = useId()
  const [messages, setMessages] = useState<ChatMessage[]>([])
  const [draft, setDraft] = useState('')
  const [loading, setLoading] = useState(true)
  const [busy, setBusy] = useState(false)
  const [loadError, setLoadError] = useState<string | null>(null)
  const [status, setStatus] = useState('Ready')
  // Ask AI runs on the Claude CLI: when it is missing or signed out, say
  // how to fix that instead of leaving a bare error.
  const [claudeReady, setClaudeReady] = useState(true)
  useEffect(() => {
    let live = true
    api
      .setupHost()
      .then((h) => {
        if (live) setClaudeReady(h.claude.installed && h.claude.logged_in)
      })
      .catch(() => {})
    return () => {
      live = false
    }
  }, [])
  const activeRequest = useRef<{
    controller: AbortController
    turnId: string
    attempt: number
  } | null>(null)

  // True while this panel is only *watching* an answer the server is still
  // writing (we left the page and came back, or reloaded). There is no stream
  // to read then, so the saved conversation is re-read until it finishes.
  const watching = useRef(false)

  useEffect(() => {
    let mounted = true
    let timer: number | undefined
    setLoading(true)
    setLoadError(null)

    const watch = () => {
      timer = window.setTimeout(() => {
        api
          .pageChat(page)
          .then((conversation) => {
            if (!mounted || !watching.current) return
            setMessages(conversation.messages)
            if (conversation.generation_active) {
              watch()
            } else {
              watching.current = false
              setBusy(false)
              setStatus('Response complete.')
            }
          })
          .catch(() => {
            if (mounted && watching.current) watch()
          })
      }, WATCH_INTERVAL_MS)
    }

    api
      .pageChat(page)
      .then((conversation) => {
        if (!mounted) return
        setMessages(conversation.messages)
        if (conversation.generation_active) {
          watching.current = true
          setBusy(true)
          setStatus('Claude is still responding…')
          watch()
        }
      })
      .catch((error: unknown) => {
        if (mounted) setLoadError(errorText(error))
      })
      .finally(() => {
        if (mounted) setLoading(false)
      })

    return () => {
      mounted = false
      window.clearTimeout(timer)
      watching.current = false
      // Leaving the page (or closing the panel) only drops this browser's
      // stream. The answer keeps being written on the server and is there
      // when the page is opened again; "Stop generating" is the only thing
      // that stops it.
      const active = activeRequest.current
      if (active) {
        activeRequest.current = null
        active.controller.abort()
      }
    }
  }, [page])

  const stopActive = useCallback(() => {
    const active = activeRequest.current
    if (!active) {
      // Watching an answer started before we left the page: stop it there.
      if (watching.current) {
        watching.current = false
        setBusy(false)
        setStatus('Generation interrupted.')
        void api
          .stopPageChat(page)
          .then(() => api.pageChat(page))
          .then((conversation) => setMessages(conversation.messages))
          .catch(() => {})
      }
      return
    }
    activeRequest.current = null
    active.controller.abort()
    setBusy(false)
    setStatus('Generation interrupted.')
    setMessages((current) =>
      current.map((message) =>
        message.turn_id === active.turnId &&
        message.role === 'assistant' &&
        message.attempt === active.attempt
          ? { ...message, state: 'interrupted' }
          : message,
      ),
    )
    void api.stopPageChat(page).catch(() => {})
  }, [page])

  const startTurn = useCallback(
    async (turnId: string, content: string, attempt: number, retry: boolean) => {
      const controller = new AbortController()
      activeRequest.current = { controller, turnId, attempt }
      setBusy(true)
      setStatus('Claude is responding...')
      setLoadError(null)
      if (!retry) {
        setMessages((current) => [
          ...current,
          {
            id: -Date.now(),
            page_key: page,
            turn_id: turnId,
            role: 'user',
            attempt: 0,
            content,
            state: 'complete',
            created_at: Date.now(),
            updated_at: Date.now(),
          },
        ])
      }
      setMessages((current) => [
        ...current,
        {
          id: -Date.now() - 1,
          page_key: page,
          turn_id: turnId,
          role: 'assistant',
          attempt,
          content: '',
          state: 'streaming',
          created_at: Date.now(),
          updated_at: Date.now(),
        },
      ])

      let terminalEvent = false
      const onEvent = (event: ChatEvent) => {
        if (event.type === 'delta') {
          setMessages((current) =>
            current.map((message) =>
              message.turn_id === turnId &&
              message.role === 'assistant' &&
              message.attempt === attempt
                ? { ...message, content: message.content + event.text }
                : message,
            ),
          )
          return
        }

        terminalEvent = true
        const state = event.type === 'done'
          ? 'complete'
          : event.message === 'Generation stopped.'
            ? 'interrupted'
            : 'failed'
        setMessages((current) =>
          current.map((message) =>
            message.turn_id === turnId &&
            message.role === 'assistant' &&
            message.attempt === attempt
              ? { ...message, state }
              : message,
          ),
        )
        setStatus(state === 'complete' ? 'Response complete.' : event.type === 'error' ? event.message : 'Ready')
        if (state === 'failed' || state === 'interrupted') {
          setLoadError(event.type === 'error' ? event.message : null)
        }
      }

      try {
        if (retry) {
          await api.retryPageChat(page, turnId, controller.signal, onEvent)
        } else {
          await api.sendPageChat(page, turnId, content, controller.signal, onEvent)
        }
        if (!terminalEvent && !controller.signal.aborted) {
          setMessages((current) =>
            current.map((message) =>
              message.turn_id === turnId &&
              message.role === 'assistant' &&
              message.attempt === attempt
                ? { ...message, state: 'failed' }
                : message,
            ),
          )
          setStatus('The response ended unexpectedly.')
        }
      } catch (error) {
        if (!controller.signal.aborted) {
          const message = errorText(error)
          setLoadError(message)
          setStatus('Response failed.')
          if (retry) {
            setMessages((current) =>
              current.map((entry) =>
                entry.turn_id === turnId &&
                entry.role === 'assistant' &&
                entry.attempt === attempt
                  ? { ...entry, state: 'failed' }
                  : entry,
              ),
            )
          } else {
            try {
              const conversation = await api.pageChat(page)
              setMessages(conversation.messages)
            } catch {
              setMessages((current) => current.filter((entry) => entry.turn_id !== turnId))
            }
          }
        }
      } finally {
        if (activeRequest.current?.controller === controller) {
          activeRequest.current = null
          setBusy(false)
        }
      }
    },
    [page],
  )

  const submit = (event: FormEvent<HTMLFormElement>) => {
    event.preventDefault()
    const content = draft.trim()
    if (busy || loading || content.length === 0) return
    setDraft('')
    void startTurn(crypto.randomUUID(), content, 1, false)
  }

  const keyDown = (event: KeyboardEvent<HTMLTextAreaElement>) => {
    if (event.key === 'Enter' && !event.shiftKey) {
      event.preventDefault()
      event.currentTarget.form?.requestSubmit()
    }
  }

  const retryTurn = (message: ChatMessage) => {
    if (busy) return
    const latestAttempt = messages
      .filter(
        (candidate) =>
          candidate.turn_id === message.turn_id && candidate.role === 'assistant',
      )
      .reduce((latest, candidate) => Math.max(latest, candidate.attempt), 0)
    void startTurn(message.turn_id, '', latestAttempt + 1, true)
  }

  const latestAssistantAttempt = new Map<string, number>()
  for (const message of messages) {
    if (message.role !== 'assistant') continue
    const latest = latestAssistantAttempt.get(message.turn_id) ?? 0
    if (message.attempt > latest) latestAssistantAttempt.set(message.turn_id, message.attempt)
  }

  return (
    <aside
      id="page-chat-panel"
      className="chat-panel"
      aria-label={`${pageLabel} Ask AI chat`}
    >
      <Card>
        <div className="chat-panel-layout">
          <header className="chat-panel-header">
            <div className="chat-panel-heading">
              <span className="chat-panel-mark">
                <Icon name="sparkles" />
              </span>
              <div>
                <p className="chat-panel-eyebrow">REMOTEASE / ASK AI</p>
                <h2>{pageLabel}</h2>
              </div>
            </div>
            <Button
              type="button"
              variant="ghost"
              size="sm"
              aria-label="Close chat"
              title="Close chat"
              onClick={() => {
                stopActive()
                onClose()
              }}
            >
              <span aria-hidden="true">×</span>
            </Button>
          </header>

          <div className="chat-approval-note">
            <p>Actions that need approval wait for you in Jobs.</p>
            <Button
              type="button"
              variant="secondary"
              size="sm"
              title="Open Jobs page"
              onClick={onOpenJobs}
            >
              <Icon name="jobs" />
              Open Jobs
            </Button>
          </div>

          <div
            className="chat-thread"
            role="log"
            aria-label={`${pageLabel} conversation with Claude`}
            aria-live="polite"
            aria-relevant="additions text"
          >
            {loading && (
              <div className="chat-loading">
                <Spinner />
                <span>Loading your conversation...</span>
              </div>
            )}
            {!claudeReady && (
              <Card title="Set up Ask AI">
                <SetupCheck only="claude" />
              </Card>
            )}
            {loadError && (
              <ErrorNote
                message={loadError}
                onDismiss={() => setLoadError(null)}
              />
            )}
            {!loading && messages.length === 0 && !loadError && (
              <p className="chat-empty">
                <span className="chat-empty-mark" aria-hidden="true">
                  <Icon name="sparkles" />
                </span>
                Ask Claude about {pageLabel}.
                <span>Your conversation stays with this page.</span>
              </p>
            )}
            {messages.map((message) => (
              <article
                className={`chat-message chat-message-${message.role}`}
                key={`${message.id}-${message.turn_id}-${message.attempt}`}
                data-role={message.role}
              >
                <div className="chat-message-meta">
                  <strong>{message.role === 'user' ? 'You' : 'Claude'}</strong>
                  {message.state === 'interrupted' && <span>Interrupted</span>}
                  {message.state === 'failed' && <span>Failed</span>}
                  {message.state === 'streaming' && <Spinner size={14} />}
                </div>
                <p className="chat-message-content">{message.content}</p>
                {message.role === 'assistant' &&
                  message.attempt === latestAssistantAttempt.get(message.turn_id) &&
                  (message.state === 'failed' || message.state === 'interrupted') && (
                    <Button
                      type="button"
                      variant="ghost"
                      size="sm"
                      disabled={busy}
                      title="Retry this response"
                      onClick={() => retryTurn(message)}
                    >
                      Retry response
                    </Button>
                  )}
              </article>
            ))}
          </div>

          <form className="chat-composer" onSubmit={submit}>
            <label htmlFor={composerId}>Message Claude</label>
            <textarea
              id={composerId}
              aria-label="Message to Claude"
              value={draft}
              onChange={(event) => setDraft(event.target.value)}
              onKeyDown={keyDown}
              placeholder={`Ask about ${pageLabel.toLowerCase()}...`}
              rows={3}
              disabled={loading}
            />
            <div className="chat-composer-actions">
              <span>Enter to send · Shift+Enter for a new line</span>
              {busy ? (
                <Button
                  type="button"
                  variant="danger"
                  title="Stop the current response"
                  onClick={stopActive}
                >
                  Stop generating
                </Button>
              ) : (
                <Button
                  type="submit"
                  variant="primary"
                  disabled={loading || draft.trim().length === 0}
                  title="Send message"
                >
                  Send message
                </Button>
              )}
            </div>
          </form>
          <p className="chat-live-status" role="status" aria-live="polite">
            {status}
          </p>
        </div>
      </Card>
    </aside>
  )
}
