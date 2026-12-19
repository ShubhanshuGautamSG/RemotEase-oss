import { useState } from 'react'
import { api, errorText, type VpsRow } from '../api'
import { explainConnectionError } from '../connectionError'
import {
  Button,
  Card,
  ErrorNote,
  Input,
  PageHeader,
  SshCredentialForm,
  type SshCredentialKind,
} from '../ui'

interface ImportProps {
  /** Open a plain shell on the new box. */
  onOpenShell?: (vpsId: number, boxName: string) => void
  /** Open the box in Fleet to install agents / set up GitHub. */
  onManageInFleet?: (vpsId: number) => void
  /** Go to Inventory (Harden lives on the row), optionally for one box. */
  onOpenInventory?: (vpsId?: number) => void
}

interface Connected {
  vps: VpsRow
  uname: string | null
  distro: string | null
  hostKey: string | null
}

/** Parse the SSH port field. An empty or invalid value is an error the user
 * sees — it never quietly becomes 22. */
export function parsePort(raw: string): number | string {
  const t = raw.trim()
  if (!/^\d+$/.test(t)) return 'SSH port must be a whole number from 1 to 65535.'
  const n = Number.parseInt(t, 10)
  if (n < 1 || n > 65535) return 'SSH port must be a whole number from 1 to 65535.'
  return n
}

/** Import form — bring a box under management with its root password, or
 * (for boxes that only allow key login, like most cloud images) an SSH key
 * and user. Either secret is sealed in the age-encrypted store under an
 * opaque ref; it never lands in the DB, logs, or the response.
 *
 * A box that cannot be reached is kept (as `unreachable`) so the user can fix
 * the credentials, but it is never duplicated: a retry updates that same row,
 * and "Remove" deletes it. */
export function Import({ onOpenShell, onManageInFleet, onOpenInventory }: ImportProps) {
  const [ip, setIp] = useState('')
  const [sshPort, setSshPort] = useState('22')
  const [name, setName] = useState('')
  const [mode, setMode] = useState<SshCredentialKind>('password')
  const [sshUser, setSshUser] = useState('root')
  const [busy, setBusy] = useState(false)
  const [error, setError] = useState<{ summary: string; cause: string | null } | null>(null)
  /** The row kept from a failed attempt, updated by the next one. */
  const [pending, setPending] = useState<VpsRow | null>(null)
  const [connected, setConnected] = useState<Connected | null>(null)

  async function attempt(kind: SshCredentialKind, value: string, passphrase?: string) {
    const port = parsePort(sshPort)
    if (typeof port === 'string') throw new Error(port)
    const host = ip.trim()
    if (!host) throw new Error('Enter the IP address or host name of the box.')
    const user = kind === 'key' ? sshUser.trim() || 'root' : 'root'

    const putInput: Record<string, unknown> =
      kind === 'key' ? { kind: 'key', value } : { kind: 'password', value }
    if (kind === 'key' && passphrase) putInput.passphrase = passphrase
    const put = await api.invoke('secrets.put', putInput)
    const creds =
      kind === 'key'
        ? { key_ref: put.ref, password_ref: null }
        : { key_ref: null, password_ref: put.ref }

    // Reuse the row from the last failed try, or any unreachable row for the
    // same address, instead of adding a duplicate.
    // The kept row is only updatable in place for the same address and name; if
    // the user fixed either, the old entry is replaced, not left behind.
    let row: VpsRow | null = pending
    if (row && (row.ip !== host || row.ssh_port !== port || row.name !== (name.trim() || host))) {
      await api.cleanupVps(row.id, true)
      setPending(null)
      row = null
    }
    if (!row) {
      const all = await api.listVps()
      const same = all.filter((v) => v.ip === host && v.ssh_port === port && v.status !== 'destroyed')
      const live = same.find((v) => v.status !== 'unreachable')
      if (live) {
        throw new Error(
          `${host}:${port} is already in your inventory as “${live.name}”. Open it from Inventory instead of importing it again.`,
        )
      }
      row = same[0] ?? null
      // A different name was typed: replace the old unreachable entry.
      if (row && name.trim() && name.trim() !== row.name) {
        await api.cleanupVps(row.id, true)
        row = null
      }
    }
    if (row) {
      await api.invoke('inventory.vps.set_credentials', { id: row.id, ssh_user: user, ...creds })
      row = { ...row, ssh_user: user }
    } else {
      row = (await api.invoke('inventory.vps.add', {
        name: name.trim() || host,
        provider: null,
        ip: host,
        ssh_port: port,
        ssh_user: user,
        ...creds,
      })) as unknown as VpsRow
    }
    try {
      const probe = await api.invoke('vps.probe', { vps_id: row.id })
      setPending(null)
      setConnected({
        vps: row,
        uname: (probe.uname as string | undefined) ?? null,
        distro: (probe.distro_id as string | undefined) ?? null,
        hostKey: (probe.host_key_fp as string | undefined) ?? null,
      })
    } catch (e) {
      setPending(row)
      const p = explainConnectionError(errorText(e))
      setError({ summary: `Saved, but couldn’t connect as ${user}@${host}:${port}. ${p.summary}`, cause: p.cause })
    }
  }

  async function handleCredential(kind: SshCredentialKind, value: string, passphrase?: string) {
    setBusy(true)
    setError(null)
    setConnected(null)
    try {
      await attempt(kind, value, passphrase)
    } catch (e) {
      const p = explainConnectionError(errorText(e))
      setError({ summary: p.summary, cause: p.cause })
    } finally {
      setBusy(false)
    }
  }

  async function removePending() {
    if (!pending) return
    setBusy(true)
    try {
      await api.cleanupVps(pending.id, true)
      setPending(null)
      setError(null)
    } catch (e) {
      setError({ summary: errorText(e), cause: null })
    } finally {
      setBusy(false)
    }
  }

  function another() {
    setConnected(null)
    setPending(null)
    setIp('')
    setName('')
  }

  return (
    <div className="stack">
      <PageHeader title="Import a VPS" subtitle="Already have a server? Bring it along." />
      <p className="notice">
        The {mode === 'key' ? 'private key' : 'root password'} is stored encrypted (age) under an
        opaque ref — it is never written to the database, logs, or this UI again.
      </p>
      <Card title="Connection details" collapsible storageKey="import-form">
        <SshCredentialForm
          idPrefix="import"
          passwordLabel="Root password"
          submitLabel={busy ? 'Connecting…' : pending ? 'Retry connection' : 'Import VPS'}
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
      {error && (
        <ErrorNote
          message={error.cause ? `${error.summary} Likely cause: ${error.cause}` : error.summary}
          onDismiss={() => setError(null)}
        />
      )}
      {pending && !connected && (
        <Card title={`Saved as “${pending.name}” — not reachable yet`}>
          <p className="notice">
            Fix the details above and press <strong>Retry connection</strong>: this same entry is updated, no
            second one is added. Or remove it.
          </p>
          <div className="actions">
            <Button
              variant="danger"
              title="Delete the saved entry and forget its credentials"
              onClick={() => void removePending()}
              disabled={busy}
            >
              Remove
            </Button>
          </div>
        </Card>
      )}
      {connected && (
        <Card title={`Connected to ${connected.vps.name}`}>
          <div className="stack import-result">
            <p>
              {connected.vps.ssh_user}@{connected.vps.ip}:{connected.vps.ssh_port}
              {connected.distro ? ` · ${connected.distro}` : ''}
              {connected.uname ? ` · ${connected.uname}` : ''}
            </p>
            {connected.hostKey && <p className="notice">Host key pinned: {connected.hostKey}</p>}
            <p>What next?</p>
            <div className="actions">
              <Button
                variant="primary"
                title="Open a plain shell on this box"
                onClick={() => onOpenShell?.(connected.vps.id, connected.vps.name)}
              >
                Open shell
              </Button>
              <Button
                variant="secondary"
                title="Go to Inventory, where Harden lives on the box's row"
                onClick={() => onOpenInventory?.(connected.vps.id)}
              >
                Harden
              </Button>
              <Button
                variant="secondary"
                title="Open this box in Fleet to set up GitHub access"
                onClick={() => onManageInFleet?.(connected.vps.id)}
              >
                Set up GitHub
              </Button>
              <Button
                variant="secondary"
                title="Open this box in Fleet to install agent CLIs"
                onClick={() => onManageInFleet?.(connected.vps.id)}
              >
                Install agents
              </Button>
              <Button variant="ghost" title="Import another box" onClick={another}>
                Import another
              </Button>
            </div>
          </div>
        </Card>
      )}
    </div>
  )
}
