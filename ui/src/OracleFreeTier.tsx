import { useCallback, useEffect, useState, type ChangeEvent, type FormEvent } from 'react'
import { ApiError, api } from './api'
import { Badge, Button, Card, ErrorNote } from './ui'

const SIGNUP_URL = 'https://signup.cloud.oracle.com/'
const API_KEYS_URL = 'https://cloud.oracle.com/identity/domains/my-profile/api-keys'

/** The Always Free sizes (see `crates/remotease-providers/catalog/oracle.json`). */
export const ORACLE_SIZES = [
  { id: 'a1-2-12', label: '2 vCPU · 12 GB', note: 'ARM · the biggest free box', recommended: true },
  { id: 'a1-1-6', label: '1 vCPU · 6 GB', note: 'ARM · leaves room for a second box' },
  { id: 'e2-micro', label: '1/8 vCPU · 1 GB', note: 'AMD x86 · almost always available' },
] as const

/** Steps start open on roomy screens and folded on phones, where the card
 * would otherwise push the whole plan table off-screen. */
function wideScreen(): boolean {
  return typeof window.matchMedia !== 'function' || window.matchMedia('(min-width: 720px)').matches
}

interface Props {
  linked: boolean
  busy: boolean
  /** Called after a successful link so the provider list refreshes. */
  onLinked: () => Promise<void> | void
  /** Submit the (approval-gated) provision job. */
  onOrder: (input: { plan_id: string; name: string }) => Promise<void>
  /** The job just submitted by this card, if any — shown as a callout
   * right here, since a banner at the top of the page is easy to miss. */
  jobId?: number | null
  /** Open the job page so the user can approve it. */
  onOpenJob?: (jobId: number) => void
}

/** A guided path to a free Oracle Cloud server: sign up → paste the API
 * key details → one click. The pasted text (and the key file) go straight
 * to the local serve, which seals them; nothing is kept in the browser. */
export function OracleFreeTier({ linked, busy, onLinked, onOrder, jobId = null, onOpenJob }: Props) {
  const [paste, setPaste] = useState('')
  const [keyFile, setKeyFile] = useState<string | null>(null)
  const [plan, setPlan] = useState<string>(ORACLE_SIZES[0].id)
  const [name, setName] = useState('free-1')
  const [working, setWorking] = useState(false)
  const [error, setError] = useState<string | null>(null)

  const [report, setReport] = useState<
    { label: string; ok: boolean; detail: string }[] | null
  >(null)
  const [checking, setChecking] = useState(false)

  const runCheck = useCallback(async () => {
    setChecking(true)
    try {
      setReport((await api.providerPreflight('oracle')).items)
    } catch (err) {
      setReport([
        {
          label: 'Check',
          ok: false,
          detail: err instanceof ApiError ? err.message : 'could not run the check',
        },
      ])
    } finally {
      setChecking(false)
    }
  }, [])

  // As soon as an account is connected, look at it — read-only — so a
  // problem shows up before anyone orders anything.
  useEffect(() => {
    if (linked) void runCheck()
  }, [linked, runCheck])

  const hasKey = /-----BEGIN [A-Z ]*PRIVATE KEY-----/.test(paste)

  async function pickKey(e: ChangeEvent<HTMLInputElement>) {
    const file = e.target.files?.[0]
    if (!file) return
    setKeyFile(file.name)
    const text = await file.text()
    setPaste((p) => `${p.replace(/-----BEGIN[\s\S]*?PRIVATE KEY-----[\s\S]*?-----END[\s\S]*?PRIVATE KEY-----\s*/g, '').trimEnd()}\n\n${text.trim()}\n`)
    e.target.value = ''
  }

  async function connect(e: FormEvent) {
    e.preventDefault()
    if (!paste.trim() || !hasKey || working) return
    setWorking(true)
    setError(null)
    try {
      await api.linkProvider('oracle', paste.trim())
      setPaste('')
      setKeyFile(null)
      await onLinked()
    } catch (err) {
      setError(err instanceof ApiError ? err.message : 'could not connect Oracle')
    } finally {
      setWorking(false)
    }
  }

  async function create(e: FormEvent) {
    e.preventDefault()
    if (!name.trim() || working) return
    setWorking(true)
    setError(null)
    try {
      await onOrder({ plan_id: plan, name: name.trim() })
    } catch (err) {
      setError(err instanceof ApiError ? err.message : 'could not start the job')
    } finally {
      setWorking(false)
    }
  }

  const disabled = busy || working

  return (
    <Card
      title={
        <>
          Free server on Oracle Cloud <Badge tone="ok">$0 / month, always</Badge>
        </>
      }
    >
      <div className="stack oracle-free">
        <p className="notice lede">
          Oracle’s Always Free tier gives you a real server — up to 2 ARM cores and 12 GB of RAM —
          for nothing. Remotease sets up the network and installs your SSH key; you just connect
          your account once.
        </p>

        {!linked ? (
          <form className="stack" onSubmit={(e) => void connect(e)}>
            <details className="oracle-howto" open={wideScreen()}>
              <summary>How to get these details (3 steps)</summary>
            <ol className="oracle-steps">
              <li>
                <a href={SIGNUP_URL} target="_blank" rel="noopener noreferrer">
                  Create your free Oracle account
                </a>{' '}
                (a card is needed for identity checks; Always Free resources are never charged).
              </li>
              <li>
                Open your{' '}
                <a href={API_KEYS_URL} target="_blank" rel="noopener noreferrer">
                  profile’s API keys page
                </a>
                , choose <strong>Add API key → Generate API key pair</strong>, download the private
                key, then <strong>Add</strong>.
              </li>
              <li>
                Copy the <strong>Configuration file preview</strong> text Oracle shows, paste it
                below, and pick the key file you downloaded.
              </li>
            </ol>
            </details>
            <div className="ui-field">
              <label className="ui-field-label" htmlFor="oracle-paste">
                Oracle configuration
              </label>
              <textarea
                id="oracle-paste"
                className="ui-field-input oracle-paste"
                rows={6}
                spellCheck={false}
                autoComplete="off"
                placeholder={'[DEFAULT]\nuser=ocid1.user.oc1..…\nfingerprint=aa:bb:…\ntenancy=ocid1.tenancy.oc1..…\nregion=us-ashburn-1'}
                value={paste}
                onChange={(e) => setPaste(e.target.value)}
              />
            </div>
            <div className="actions">
              <label className="oracle-file">
                <input type="file" accept=".pem,.key,text/plain" onChange={(e) => void pickKey(e)} />
                <span className="ui-btn ui-btn-ghost ui-btn-sm">
                  {keyFile ? `Key: ${keyFile}` : 'Choose private key file…'}
                </span>
              </label>
              <Button type="submit" variant="primary" disabled={disabled || !paste.trim() || !hasKey} title="Seal this API key and link your Oracle Cloud account">
                Connect Oracle
              </Button>
            </div>
            <p className="notice">
              Stays on this machine: it is sealed by your local Remotease and never shown again.
            </p>
          </form>
        ) : (
          <form className="stack" onSubmit={(e) => void create(e)}>
            <p>
              <Badge tone="ok">connected</Badge> Pick a size and Remotease will create the server in
              your home region. You’ll approve it once.
            </p>
            <div className="oracle-report" aria-live="polite">
              {checking && !report ? (
                <p className="notice loading" role="status">
                  Checking your Oracle account…
                </p>
              ) : (
                report && (
                  <ul>
                    {report.map((r) => (
                      <li key={r.label} className={r.ok ? 'ok' : 'bad'}>
                        <span aria-hidden="true">{r.ok ? '✓' : '✗'}</span>
                        <span className="sr-only">{r.ok ? 'OK: ' : 'Problem: '}</span>
                        <strong>{r.label}</strong> <span className="notice">{r.detail}</span>
                      </li>
                    ))}
                  </ul>
                )
              )}
              <Button type="button" variant="ghost" size="sm" disabled={checking} title="Re-run the Oracle account preflight check" onClick={() => void runCheck()}>
                Check again
              </Button>
            </div>
            <fieldset className="oracle-sizes">
              <legend className="ui-field-label">Size</legend>
              {ORACLE_SIZES.map((s) => (
                <label key={s.id} className="oracle-size">
                  <input
                    type="radio"
                    name="oracle-size"
                    value={s.id}
                    checked={plan === s.id}
                    onChange={() => setPlan(s.id)}
                  />
                  <span>
                    <strong>{s.label}</strong>
                    {'recommended' in s && s.recommended && <> <Badge tone="info">recommended</Badge></>}
                    <br />
                    <span className="notice">{s.note}</span>
                  </span>
                </label>
              ))}
            </fieldset>
            <div className="ui-field">
              <label className="ui-field-label" htmlFor="oracle-name">
                Name
              </label>
              <input
                id="oracle-name"
                className="ui-field-input"
                value={name}
                onChange={(e) => setName(e.target.value)}
                autoComplete="off"
              />
            </div>
            <div className="actions">
              <Button type="submit" variant="primary" disabled={disabled || !name.trim()} title="Submit the order (gated behind a single approval before it creates anything)">
                Create free server
              </Button>
            </div>
            <p className="notice">
              ARM capacity is sometimes full; Remotease tries every zone and tells you if it is — the
              AMD size is nearly always available. Oracle can reclaim a free server that sits idle
              for a week, so give it something to do.
            </p>
          </form>
        )}

        {jobId !== null && (
          <div role="alert" className="approval-banner">
            <span>
              Job #{jobId} is creating your server and is waiting for your approval.
            </span>
            <Button
              variant="primary"
              size="sm"
              title={`Open job #${jobId} to approve it`}
              onClick={() => onOpenJob?.(jobId)}
            >
              Open job #{jobId} to approve
            </Button>
          </div>
        )}

        {error && (
          <ErrorNote message={error} onDismiss={() => setError(null)} />
        )}
      </div>
    </Card>
  )
}
