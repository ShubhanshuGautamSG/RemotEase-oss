import { useState, type ChangeEvent, type FormEvent } from 'react'
import { api, errorText } from '../api'
import { Button, Card, ErrorNote, Input, PageHeader } from '../ui'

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
  const [rootPassword, setRootPassword] = useState('')
  const [auth, setAuth] = useState<'password' | 'key'>('password')
  const [sshUser, setSshUser] = useState('root')
  const [privateKey, setPrivateKey] = useState('')
  const [passphrase, setPassphrase] = useState('')
  const [keyFile, setKeyFile] = useState<string | null>(null)
  const [busy, setBusy] = useState(false)
  const [error, setError] = useState<string | null>(null)
  const [result, setResult] = useState<Record<string, unknown> | null>(null)

  async function pickKey(e: ChangeEvent<HTMLInputElement>) {
    const file = e.target.files?.[0]
    if (!file) return
    setKeyFile(file.name)
    setPrivateKey((await file.text()).trim() + '\n')
    e.target.value = ''
  }

  const keyLooksRight = /-----BEGIN [A-Z ]*PRIVATE KEY-----/.test(privateKey)

  /** Key login: seal the key, add the row, then probe — the same three
   * steps the Marketplace uses for a box it just created. */
  async function submitKey() {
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

  async function submit(e: FormEvent) {
    e.preventDefault()
    setBusy(true)
    setError(null)
    setResult(null)
    if (auth === 'key') {
      try {
        await submitKey()
      } catch (err) {
        setError(errorText(err))
      } finally {
        setBusy(false)
      }
      return
    }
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
      setError(errorText(e))
    } finally {
      setBusy(false)
    }
  }

  return (
    <div className="stack">
      <PageHeader title="Import a VPS" subtitle="Already have a server? Bring it along." />
      <p className="notice">
        The {auth === 'key' ? 'private key' : 'root password'} is stored encrypted (age) under an
        opaque ref — it is never written to the database, logs, or this UI again.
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
          <fieldset className="import-auth">
            <legend className="ui-field-label">Sign in with</legend>
            <label>
              <input
                type="radio"
                name="import-auth"
                checked={auth === 'password'}
                onChange={() => setAuth('password')}
              />{' '}
              Password
            </label>
            <label>
              <input
                type="radio"
                name="import-auth"
                checked={auth === 'key'}
                onChange={() => setAuth('key')}
              />{' '}
              SSH key
            </label>
          </fieldset>
          {auth === 'password' ? (
            <Input
              label="Root password"
              id="import-password"
              type="password"
              value={rootPassword}
              onChange={(e) => setRootPassword(e.target.value)}
              required
            />
          ) : (
            <>
              <Input
                label="SSH user"
                id="import-user"
                value={sshUser}
                onChange={(e) => setSshUser(e.target.value)}
                placeholder="ubuntu"
                hint="Cloud images usually use ubuntu, opc or ec2-user rather than root"
                required
              />
              <div className="ui-field">
                <label className="ui-field-label" htmlFor="import-key">
                  Private key
                </label>
                <textarea
                  id="import-key"
                  className="ui-field-input oracle-paste"
                  rows={5}
                  spellCheck={false}
                  autoComplete="off"
                  placeholder={'-----BEGIN OPENSSH PRIVATE KEY-----\n…'}
                  value={privateKey}
                  onChange={(e) => setPrivateKey(e.target.value)}
                />
              </div>
              <Input
                label="Key passphrase (if protected)"
                id="import-passphrase"
                type="password"
                autoComplete="off"
                value={passphrase}
                onChange={(e) => setPassphrase(e.target.value)}
                hint="Used once to unlock the key; only the unlocked key is stored, encrypted"
              />
              <div className="actions">
                <label className="oracle-file">
                  <input type="file" onChange={(e) => void pickKey(e)} />
                  <span className="ui-btn ui-btn-ghost ui-btn-sm">
                    {keyFile ? `Key: ${keyFile}` : 'Choose key file…'}
                  </span>
                </label>
              </div>
            </>
          )}
          <div className="actions">
            <Button
              variant="primary"
              type="submit"
              loading={busy}
              disabled={auth === 'key' && !keyLooksRight}
              title="Add this server to the inventory and verify SSH access"
            >
              {busy ? 'Importing…' : 'Import VPS'}
            </Button>
          </div>
        </form>
      </Card>
      {error && (
        <ErrorNote message={error} onDismiss={() => setError(null)} />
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
