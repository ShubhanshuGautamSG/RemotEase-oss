import { useState } from 'react'
import { api, errorText } from '../api'
import {
  Card,
  ErrorNote,
  Input,
  PageHeader,
  SshCredentialForm,
  type SshCredentialKind,
} from '../ui'

interface ImportProps {
  /** Called after a successful import (e.g. to jump to Inventory). */
  onImported?: (vpsId: number) => void
}

/** Import form — bring a box under management with its root password, or
 * (for boxes that only allow key login, like most cloud images) an SSH key
 * and user. Either secret is sealed in the age-encrypted store under an
 * opaque ref; it never lands in the DB, logs, or the response. */
export function Import({ onImported }: ImportProps) {
  const [ip, setIp] = useState('')
  const [sshPort, setSshPort] = useState('22')
  const [name, setName] = useState('')
  const [mode, setMode] = useState<SshCredentialKind>('password')
  const [sshUser, setSshUser] = useState('root')
  const [busy, setBusy] = useState(false)
  const [error, setError] = useState<string | null>(null)
  const [result, setResult] = useState<Record<string, unknown> | null>(null)

  /** Key login: seal the key, add the row, then probe — the same three
   * steps the Marketplace uses for a box it just created. */
  async function submitKey(privateKey: string, passphrase?: string) {
    const port = Number.parseInt(sshPort, 10)
    const putInput: Record<string, unknown> = { kind: 'key', value: privateKey }
    if (passphrase) putInput.passphrase = passphrase
    const put = await api.invoke('secrets.put', putInput)
    const row = (await api.invoke('inventory.vps.add', {
      name: name.trim() || ip.trim(),
      provider: null,
      ip: ip.trim(),
      ssh_port: Number.isInteger(port) ? port : 22,
      ssh_user: sshUser.trim() || 'root',
      key_ref: put.ref,
    })) as Record<string, unknown>
    const id = row.id as number
    try {
      const probe = await api.invoke('vps.probe', { vps_id: id })
      setResult({ vps: row, probe })
      if (onImported) onImported(id)
    } catch (e) {
      const why = errorText(e).replace(/^vps \d+ unreachable:\s*/, '')
      setResult({ vps: row })
      setError(
        `Saved, but couldn’t connect as ${sshUser.trim() || 'root'}@${ip.trim()}: ${why}. ` +
          (/encrypted/i.test(why)
            ? 'That key is passphrase-protected — enter its passphrase.'
            : 'Check the user, port, and that this is the key the box was created with.'),
      )
      // Stay here: moving on to the inventory would bury the reason.
    }
  }

  async function submitPassword(rootPassword: string) {
    const input: Record<string, unknown> = {
      ip: ip.trim(),
      root_password: rootPassword,
    }
    const port = Number.parseInt(sshPort, 10)
    if (Number.isInteger(port)) input.ssh_port = port
    if (name.trim()) input.name = name.trim()
    const out = await api.invoke('vps.import', input)
    setResult(out)
    const id = (out.vps as Record<string, unknown> | undefined)?.id
    if (typeof id === 'number' && onImported) onImported(id)
  }

  async function handleCredential(kind: SshCredentialKind, value: string, passphrase?: string) {
    setBusy(true)
    setError(null)
    setResult(null)
    try {
      if (kind === 'key') await submitKey(value, passphrase)
      else await submitPassword(value)
    } catch (e) {
      setError(errorText(e))
    } finally {
      setBusy(false)
    }
  }

  return (
    <div className="stack">
      <PageHeader title="Import a VPS" subtitle="Already have a server? Bring it along." />
      <p className="notice">
        The {mode === 'key' ? 'private key' : 'root password'} is stored encrypted (age) under an
        opaque ref — it is never written to the database, logs, or this UI again.
      </p>
      <Card collapsible storageKey="import-form">
        <SshCredentialForm
          idPrefix="import"
          passwordLabel="Root password"
          submitLabel={busy ? 'Importing…' : 'Import VPS'}
          busy={busy}
          onModeChange={setMode}
          onSubmit={handleCredential}
        >
          <div className="stack import-form">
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
            {mode === 'key' && (
              <Input
                label="SSH user"
                id="import-user"
                value={sshUser}
                onChange={(e) => setSshUser(e.target.value)}
                placeholder="ubuntu"
                hint="Cloud images usually use ubuntu, opc or ec2-user rather than root"
                required
              />
            )}
          </div>
        </SshCredentialForm>
      </Card>
      {error && <ErrorNote message={error} onDismiss={() => setError(null)} />}
      {result && (
        <Card title="Imported" collapsible storageKey="import-result">
          <div className="import-result">
            <pre>{JSON.stringify(result, null, 2)}</pre>
          </div>
        </Card>
      )}
    </div>
  )
}
