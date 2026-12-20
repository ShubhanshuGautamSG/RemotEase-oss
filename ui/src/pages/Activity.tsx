import { useCallback, useEffect, useState } from 'react'
import { ApiError, api, type ActivityNote, type AuditCall } from '../api'
import { Badge, Button, Card, EmptyState, ErrorNote, PageHeader } from '../ui'

interface ActivityProps {
  onOpenJob?: (jobId: number) => void
  /** Start an "Ask Remotease" operator session in Terminal. */
  onAsk?: () => void
}

type Tab = 'notes' | 'calls'

const OUTCOME: Record<ActivityNote['outcome'], { label: string; tone: 'ok' | 'warn' | 'err' }> = {
  done: { label: 'Done', tone: 'ok' },
  partial: { label: 'Partly done', tone: 'warn' },
  blocked: { label: 'Blocked', tone: 'err' },
}

/** `human` → "You"; `agent:<session>` → "Operator · <last 6>". */
export function who(actor: string) {
  if (actor === 'human') return 'You'
  const id = actor.startsWith('agent:') ? actor.slice(6) : actor
  return `Operator · ${id.slice(-6).toLowerCase()}`
}

function when(ts: number) {
  return new Date(ts * 1000).toLocaleString(undefined, {
    dateStyle: 'medium',
    timeStyle: 'short',
  })
}

/** Activity — what was done on your behalf. Operator notes (`audit.note`)
 * read as a timeline; "Every call" shows the hash-only audit rows the
 * registry writes for each capability call, so a summary can always be
 * checked against what actually ran. */
export function Activity({ onOpenJob, onAsk }: ActivityProps) {
  const [notes, setNotes] = useState<ActivityNote[] | null>(null)
  const [calls, setCalls] = useState<AuditCall[]>([])
  const [tab, setTab] = useState<Tab>('notes')
  const [error, setError] = useState<string | null>(null)
  const [busy, setBusy] = useState(false)

  const refresh = useCallback(async () => {
    setBusy(true)
    try {
      const out = await api.activity()
      setNotes(out.notes)
      setCalls(out.calls)
      setError(null)
    } catch (e) {
      setError(e instanceof ApiError ? e.message : 'could not load activity')
    } finally {
      setBusy(false)
    }
  }, [])

  useEffect(() => {
    void refresh()
  }, [refresh])

  return (
    <div className="stack">
      <PageHeader
        title="Activity"
        subtitle="What was done on your behalf, in plain words."
        actions={
          <Button disabled={busy} title="Reload operator notes and audit calls" onClick={() => void refresh()}>
            Refresh
          </Button>
        }
      />
      {error && (
        <ErrorNote message={error} onDismiss={() => setError(null)} />
      )}

      <div className="segmented filter-tabs" role="group" aria-label="Activity view">
        <button type="button" aria-pressed={tab === 'notes'} onClick={() => setTab('notes')}>
          Operator notes
        </button>
        <button type="button" aria-pressed={tab === 'calls'} onClick={() => setTab('calls')}>
          Every call
        </button>
      </div>

      {notes === null ? (
        <p className="notice loading" role="status">Loading activity…</p>
      ) : tab === 'notes' ? (
        notes.length === 0 ? (
          <EmptyState
            title="Nothing recorded yet"
            hint="Ask Remotease for something in plain words. It writes a short note here when it finishes."
            action={
              onAsk ? (
                <Button variant="primary" title="Open a chat session to ask Remotease to do something" onClick={onAsk}>
                  Ask Remotease
                </Button>
              ) : undefined
            }
          />
        ) : (
          <ol className="activity-timeline">
            {notes.map((n) => (
              <li key={n.id}>
                <Card>
                  <div className="activity-head">
                    <Badge tone={OUTCOME[n.outcome].tone}>{OUTCOME[n.outcome].label}</Badge>
                    <span className="notice">
                      {when(n.ts)} · {who(n.actor)}
                    </span>
                  </div>
                  <p className="activity-summary">{n.summary}</p>
                  {n.job_ids.length > 0 && (
                    <div className="actions activity-jobs">
                      {n.job_ids.map((id) => (
                        <Button key={id} size="sm" variant="ghost" title={`Open job #${id} that this note refers to`} onClick={() => onOpenJob?.(id)}>
                          View job #{id}
                        </Button>
                      ))}
                    </div>
                  )}
                </Card>
              </li>
            ))}
          </ol>
        )
      ) : calls.length === 0 ? (
        <EmptyState
          title="No calls yet"
          hint="Every capability call, by you or the operator, is listed here."
          action={
            onAsk ? (
              <Button variant="primary" title="Open a chat session to ask Remotease to do something" onClick={onAsk}>
                Ask Remotease
              </Button>
            ) : undefined
          }
        />
      ) : (
        <Card title="Recent calls" collapsible storageKey="activity-calls">
          <table className="inventory activity-calls">
            <thead>
              <tr>
                <th scope="col">When</th>
                <th scope="col">Who</th>
                <th scope="col">Capability</th>
                <th scope="col">Result</th>
              </tr>
            </thead>
            <tbody>
              {calls.map((c) => (
                <tr key={c.id}>
                  <td className="notice">{when(c.ts)}</td>
                  <td>{who(c.actor)}</td>
                  <td>
                    <code>{c.capability}</code>
                  </td>
                  <td>
                    <Badge tone={c.outcome === 'ok' ? 'ok' : 'err'}>
                      {c.outcome === 'ok' ? 'ok' : c.outcome.replace(/^error:/, '')}
                    </Badge>
                  </td>
                </tr>
              ))}
            </tbody>
          </table>
        </Card>
      )}
    </div>
  )
}
