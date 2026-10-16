import { useState } from 'react'
import { ApiError } from './api'
import { downloadBackup, passkeyErrorMessage, rotateSessionToken } from './passkeys'
import { Button, Card } from './ui'

/** Rotate the session token: every other client (CLI bridges, agent
 * shells holding the old token) stops working immediately. */
export function SessionToken() {
  const [busy, setBusy] = useState(false)
  const [notice, setNotice] = useState<string | null>(null)
  const [error, setError] = useState<string | null>(null)

  async function rotate() {
    setBusy(true)
    setError(null)
    setNotice(null)
    try {
      await rotateSessionToken()
      setNotice('Session token rotated. Other clients must sign in again.')
    } catch (e) {
      setError(e instanceof ApiError ? e.message : passkeyErrorMessage(e))
    } finally {
      setBusy(false)
    }
  }

  async function backup() {
    setBusy(true)
    setError(null)
    setNotice(null)
    try {
      await downloadBackup()
      setNotice('Backup downloaded. It does not contain your master key.')
    } catch (e) {
      setError(e instanceof ApiError ? e.message : passkeyErrorMessage(e))
    } finally {
      setBusy(false)
    }
  }

  return (
    <Card>
      <h2>Session token</h2>
      <p>
        If the token may have leaked, rotate it. Open sessions, WebSocket tickets and
        running <code>remotease mcp</code> bridges stop working at once; this browser keeps
        its access.
      </p>
      <Button onClick={() => void rotate()} disabled={busy}>
        Rotate session token
      </Button>
      <h2>Backup</h2>
      <p>
        Download your server inventory and sealed secrets. The master key is not included:
        keep <code>secrets.key</code> safe, or run <code>remotease backup</code> on this
        machine to include it. Restore with <code>remotease restore</code>.
      </p>
      <Button onClick={() => void backup()} disabled={busy}>
        Download backup
      </Button>
      {notice && (
        <p className="notice" role="status">
          {notice}
        </p>
      )}
      {error && <p className="notice err" role="alert">{error}</p>}
    </Card>
  )
}
