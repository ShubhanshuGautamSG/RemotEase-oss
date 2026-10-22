import { useCallback, useEffect, useState } from 'react'
import { ApiError, api, type PasskeyStatus } from './api'
import {
  addPasskey,
  localhostUrl,
  passkeyErrorMessage,
  passkeyOriginOk,
  passkeysSupported,
  removePasskey,
} from './passkeys'
import { Badge, Button, Card, ErrorNote, Input } from './ui'

function when(ts: number | null) {
  return ts ? new Date(ts * 1000).toLocaleDateString(undefined, { dateStyle: 'medium' }) : 'never'
}

/** Approval protection: once a passkey is enrolled, destructive jobs can
 * only be approved with a passkey tap. A bearer token alone (which an
 * agent CLI with its own shell could read) is no longer enough. */
export function ApprovalSecurity() {
  const [status, setStatus] = useState<PasskeyStatus | null>(null)
  const [label, setLabel] = useState('')
  const [busy, setBusy] = useState(false)
  const [error, setError] = useState<string | null>(null)
  const [notice, setNotice] = useState<string | null>(null)

  const refresh = useCallback(async () => {
    try {
      setStatus(await api.passkeys())
    } catch (e) {
      setError(e instanceof ApiError ? e.message : 'could not load passkeys')
    }
  }, [])

  useEffect(() => {
    void refresh()
  }, [refresh])

  async function guard(fn: () => Promise<void>, done: string) {
    setBusy(true)
    setError(null)
    setNotice(null)
    try {
      await fn()
      setNotice(done)
      setLabel('')
      await refresh()
    } catch (e) {
      setError(e instanceof ApiError ? e.message : passkeyErrorMessage(e))
    } finally {
      setBusy(false)
    }
  }

  if (!status) return null
  const originOk = passkeyOriginOk()
  const supported = passkeysSupported()
  const canUse = originOk && supported

  return (
    <Card
      title={
        <>
          Approval passkey{' '}
          {status.required ? (
            <Badge tone="ok">Protected</Badge>
          ) : (
            <Badge tone="warn">Not protected</Badge>
          )}
        </>
      }
    >
      <div className="stack approval-security">
        {status.required ? (
          <p className="notice lede">
            Destructive jobs need a tap on one of your passkeys to be approved. Agents, scripts and
            anything else holding your session token can submit work, but only you can let it run.
          </p>
        ) : (
          <p className="notice lede">
            Right now anything with your session token can approve destructive jobs, including an
            agent CLI that has its own shell. Add a passkey (Touch ID, Windows Hello or a security
            key) and every approval will need your tap.
          </p>
        )}

        {!originOk && (
          <p className="notice" role="status">
            Passkeys only work when the app is opened on localhost.{' '}
            <a href={localhostUrl()}>Open it on localhost</a>
          </p>
        )}
        {originOk && !supported && (
          <p className="notice" role="status">This browser does not support passkeys.</p>
        )}
        {notice && (
          <p className="notice" role="status">
            {notice}
          </p>
        )}
        {error && (
          <ErrorNote message={error} onDismiss={() => setError(null)} />
        )}

        {status.passkeys.length > 0 && (
          <ul className="passkey-list">
            {status.passkeys.map((k) => (
              <li key={k.id}>
                <span className="passkey-name">{k.label}</span>
                <span className="notice">
                  added {when(k.created_at)} · last used {when(k.last_used_at)}
                </span>
                <Button
                  size="sm"
                  variant="ghost"
                  disabled={busy || !canUse}
                  title={`Remove the passkey "${k.label}"`}
                  onClick={() =>
                    void guard(
                      () => removePasskey(k.id),
                      status.passkeys.length === 1
                        ? 'Passkey removed. Approvals are no longer protected.'
                        : 'Passkey removed.',
                    )
                  }
                >
                  Remove
                </Button>
              </li>
            ))}
          </ul>
        )}

        <div className="actions passkey-add">
          <Input
            label="Name"
            value={label}
            placeholder="e.g. MacBook Touch ID"
            onChange={(e) => setLabel(e.target.value)}
          />
          <Button
            variant={status.required ? 'ghost' : 'primary'}
            disabled={busy || !canUse}
            title="Register this device's passkey (Touch ID, Windows Hello, or a security key) for approvals"
            onClick={() =>
              void guard(
                () => addPasskey(label.trim() || 'Passkey'),
                status.required ? 'Passkey added.' : 'Passkey added. Approvals are now protected.',
              )
            }
          >
            {status.required ? 'Add another passkey' : 'Add passkey'}
          </Button>
        </div>
        {status.required && (
          <p className="notice">
            Adding or removing a passkey needs one of your existing passkeys, so nothing can quietly
            add its own.
          </p>
        )}
      </div>
    </Card>
  )
}
