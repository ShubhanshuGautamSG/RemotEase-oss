import { useCallback, useEffect, useState } from 'react'
import { ApiError, api, type BacklogEntry, type BacklogStatus, errorText } from '../api'
import { Badge, Button, Card, EmptyState, ErrorNote, PageHeader } from '../ui'

type Filter = 'active' | BacklogStatus | 'all'

const FILTERS: { key: Filter; label: string }[] = [
  { key: 'active', label: 'To send' },
  { key: 'done', label: 'Done' },
  { key: 'wontfix', label: "Won't do" },
  { key: 'all', label: 'All' },
]

const STATUS_LABEL: Record<BacklogStatus, string> = {
  open: 'New',
  exported: 'Sent',
  done: 'Done',
  wontfix: "Won't do",
}

const STATUS_TONE: Record<BacklogStatus, 'info' | 'muted' | 'ok' | 'warn'> = {
  open: 'info',
  exported: 'muted',
  done: 'ok',
  wontfix: 'warn',
}

function matches(e: BacklogEntry, f: Filter) {
  if (f === 'all') return true
  if (f === 'active') return e.status === 'open' || e.status === 'exported'
  return e.status === f
}

function download(name: string, body: string, type: string) {
  const url = URL.createObjectURL(new Blob([body], { type }))
  const a = document.createElement('a')
  a.href = url
  a.download = name
  a.click()
  setTimeout(() => URL.revokeObjectURL(url), 0)
}

/** Backlog — things you asked the operator for that Remotease can't do
 * yet. The agent files them with `backlog.suggest`; here a person triages
 * them and exports a document for the Remotease team. Nothing is sent
 * anywhere automatically. */
interface BacklogProps {
  /** Start an "Ask Remotease" operator session in Terminal. */
  onAsk?: () => void
}

export function Backlog({ onAsk }: BacklogProps) {
  const [entries, setEntries] = useState<BacklogEntry[] | null>(null)
  const [filter, setFilter] = useState<Filter>('active')
  const [error, setError] = useState<string | null>(null)
  const [notice, setNotice] = useState<string | null>(null)
  const [busy, setBusy] = useState(false)

  const refresh = useCallback(async () => {
    setEntries(await api.backlogList())
  }, [])

  useEffect(() => {
    refresh().catch((e) =>
      setError(e instanceof ApiError ? e.message : 'could not load the backlog'),
    )
  }, [refresh])

  async function guard(fn: () => Promise<void>) {
    if (busy) return
    setBusy(true)
    setError(null)
    setNotice(null)
    try {
      await fn()
      await refresh()
    } catch (e) {
      setError(errorText(e))
    } finally {
      setBusy(false)
    }
  }

  const exportAs = (format: 'md' | 'json') =>
    guard(async () => {
      const out = await api.backlogExport(format)
      if (out.count === 0) {
        setNotice('Nothing to export — every suggestion is done or dismissed.')
        return
      }
      const day = new Date().toISOString().slice(0, 10)
      download(
        `remotease-backlog-${day}.${format}`,
        out.document,
        format === 'json' ? 'application/json' : 'text/markdown',
      )
      setNotice(
        `Exported ${out.count} suggestion${out.count === 1 ? '' : 's'}. Send the file to the Remotease team.`,
      )
    })

  const setStatus = (e: BacklogEntry, status: BacklogStatus) =>
    guard(async () => {
      await api.backlogUpdate(e.id, status)
    })

  const shown = entries?.filter((e) => matches(e, filter)) ?? []
  const pending = entries?.filter((e) => matches(e, 'active')).length ?? 0

  return (
    <div className="stack">
      <PageHeader
        title="Backlog"
        subtitle="Things you asked for that Remotease can't do yet."
        actions={
          <>
            <Button
              variant="primary"
              disabled={busy || pending === 0}
              title="Download a Markdown file of every open suggestion to send to the Remotease team"
              onClick={() => void exportAs('md')}
            >
              Export for the team
            </Button>
            <Button
              variant="ghost"
              disabled={busy || pending === 0}
              title="Download the same export as JSON instead of Markdown"
              onClick={() => void exportAs('json')}
            >
              JSON
            </Button>
          </>
        }
      />
      <p className="notice lede">
        When the operator in Terminal can't do something with Remotease's
        tools, it files a suggestion here instead of improvising. Export
        them and send the file to the Remotease team; nothing leaves this
        machine on its own.
      </p>
      {notice && (
        <p className="notice" role="status">
          {notice}
        </p>
      )}
      {error && (
        <ErrorNote message={error} onDismiss={() => setError(null)} />
      )}

      <div className="segmented filter-tabs" role="group" aria-label="Filter suggestions">
        {FILTERS.map((f) => (
          <button
            key={f.key}
            type="button"
            aria-pressed={filter === f.key}
            onClick={() => setFilter(f.key)}
          >
            {f.label}
          </button>
        ))}
      </div>

      {entries === null ? (
        <p className="notice loading" role="status">Loading the backlog…</p>
      ) : shown.length === 0 ? (
        <EmptyState
          title={entries.length === 0 ? 'No suggestions yet' : 'Nothing here'}
          hint={
            entries.length === 0
              ? 'Ask Remotease for what you need in plain words. Anything it can’t do yet lands here.'
              : 'Try another filter.'
          }
          action={
            entries.length === 0 && onAsk ? (
              <Button variant="primary" title="Open a chat session to ask Remotease to do something" onClick={onAsk}>
                Ask Remotease
              </Button>
            ) : undefined
          }
        />
      ) : (
        <ul className="backlog-list">
          {shown.map((e) => (
            <li key={e.id}>
              <Card collapsible storageKey={`backlog-${e.id}`}>
                <div className="backlog-head">
                  <h3 className="backlog-title">{e.title}</h3>
                  <div className="backlog-badges">
                    <Badge tone={STATUS_TONE[e.status]}>{STATUS_LABEL[e.status]}</Badge>
                    {e.priority && (
                      <Badge tone={e.priority === 'high' ? 'warn' : 'muted'}>
                        {e.priority}
                      </Badge>
                    )}
                    {e.seen > 1 && (
                      <Badge tone="muted" title="How many times this was asked for">
                        asked {e.seen}×
                      </Badge>
                    )}
                  </div>
                </div>
                <dl className="backlog-body">
                  <dt>Goal</dt>
                  <dd>{e.goal}</dd>
                  <dt>Why it's missing</dt>
                  <dd>{e.why_missing}</dd>
                  {e.tried.length > 0 && (
                    <>
                      <dt>Checked</dt>
                      <dd className="backlog-tried">
                        {e.tried.map((t) => (
                          <code key={t}>{t}</code>
                        ))}
                      </dd>
                    </>
                  )}
                </dl>
                <div className="actions backlog-actions">
                  <span className="notice">
                    {new Date(e.ts * 1000).toLocaleDateString(undefined, { dateStyle: 'medium' })} ·{' '}
                    {e.session === 'human' ? 'added by you' : 'filed by the operator'}
                  </span>
                  {e.status === 'open' || e.status === 'exported' ? (
                    <>
                      <Button size="sm" disabled={busy} title="Mark this suggestion as done" onClick={() => void setStatus(e, 'done')}>
                        Mark done
                      </Button>
                      <Button
                        size="sm"
                        variant="ghost"
                        disabled={busy}
                        title="Dismiss this suggestion as something Remotease won't do"
                        onClick={() => void setStatus(e, 'wontfix')}
                      >
                        Dismiss
                      </Button>
                    </>
                  ) : (
                    <Button
                      size="sm"
                      variant="ghost"
                      disabled={busy}
                      title="Reopen this suggestion as active again"
                      onClick={() => void setStatus(e, 'open')}
                    >
                      Reopen
                    </Button>
                  )}
                </div>
              </Card>
            </li>
          ))}
        </ul>
      )}
    </div>
  )
}
