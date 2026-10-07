import { useState, type FormEvent } from 'react'
import { ApiError, api } from '../api'
import { Button, Card, Input, PageHeader } from '../ui'

interface ImportProps {
  /** Called after a successful import (e.g. to jump to Inventory). */
  onImported?: (vpsId: number) => void
}

/** Import form — bring a box under management with its root password.
 * The password is sealed in the age-encrypted store under an opaque
 * `password:<ulid>` ref; it never lands in the DB, logs, or the response. */
export function Import({ onImported }: ImportProps) {
  const [ip, setIp] = useState('')
  const [sshPort, setSshPort] = useState('22')
  const [name, setName] = useState('')
  const [rootPassword, setRootPassword] = useState('')
  const [busy, setBusy] = useState(false)
  const [error, setError] = useState<string | null>(null)
  const [result, setResult] = useState<Record<string, unknown> | null>(null)

  async function submit(e: FormEvent) {
    e.preventDefault()
    setBusy(true)
    setError(null)
    setResult(null)
    const input: Record<string, unknown> = {
      ip: ip.trim(),
      root_password: rootPassword,
    }
    const port = Number.parseInt(sshPort, 10)
    if (Number.isInteger(port)) input.ssh_port = port
    if (name.trim()) input.name = name.trim()
    try {
      const out = await api.invoke('vps.import', input)
      setResult(out)
      const id = (out.vps as Record<string, unknown> | undefined)?.id
      if (typeof id === 'number' && onImported) onImported(id)
    } catch (e) {
      setError(e instanceof ApiError ? `${e.code}: ${e.message}` : String(e))
    } finally {
      setBusy(false)
    }
  }

  return (
    <div className="stack">
      <PageHeader title="Import a VPS" subtitle="Already have a server? Bring it along." />
      <p className="notice">
        The root password is stored encrypted (age) under an opaque ref — it is never
        written to the database, logs, or this UI again.
      </p>
      <Card>
        <form onSubmit={submit} className="stack import-form">
          <Input
            label="IP address"
            id="import-ip"
            value={ip}
            onChange={(e) => setIp(e.target.value)}
            placeholder="203.0.113.10"
            required
          />
          <Input
            label="SSH port"
            id="import-port"
            value={sshPort}
            onChange={(e) => setSshPort(e.target.value)}
            inputMode="numeric"
          />
          <Input
            label="Name (optional)"
            id="import-name"
            value={name}
            onChange={(e) => setName(e.target.value)}
            placeholder="web-1"
          />
          <Input
            label="Root password"
            id="import-password"
            type="password"
            value={rootPassword}
            onChange={(e) => setRootPassword(e.target.value)}
            required
          />
          <div className="actions">
            <Button variant="primary" type="submit" loading={busy}>
              {busy ? 'Importing…' : 'Import VPS'}
            </Button>
          </div>
        </form>
      </Card>
      {error && (
        <p role="alert" className="error">
          {error}
        </p>
      )}
      {result && (
        <Card title="Imported">
          <div className="import-result">
            <pre>{JSON.stringify(result, null, 2)}</pre>
          </div>
        </Card>
      )}
    </div>
  )
}
