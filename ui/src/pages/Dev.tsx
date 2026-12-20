import { useCallback, useEffect, useState } from 'react'
import { ApiError, api, type ChatPageKey, type DevInstall, type VpsRow, type VpsUser, errorText } from '../api'
import { JobRowStatus, useJobTracker } from '../jobTracker'
import { openWindowFor } from '../popup'
import { Badge, Button, Card, Dialog, EmptyNav, EmptyState, ErrorNote, PageHeader } from '../ui'

interface DevProps {
  /** Open the job view for a job just submitted (setup/uninstall). */
  onOpenJob?: (jobId: number) => void
  /** Go to another page (empty-state actions). */
  onNavigate?: (view: ChatPageKey) => void
}

function badgeTone(install: DevInstall | null): 'ok' | 'err' | 'muted' {
  if (install === null) return 'muted'
  if (install.status === 'installed') return 'ok'
  if (install.status === 'failed') return 'err'
  return 'muted'
}

function statusText(install: DevInstall | null): string {
  if (install === null) return 'not set up'
  return install.status
}

/** Dev — every managed box joined with its `inventory.dev` install row.
 * `dev.setup`/`dev.uninstall` submit jobs (uninstall gates at the
 * `uninstall` step on the Jobs page); `dev.open` spawns the managed SSH
 * local forward and opens the loopback URL it returns; `dev.remote_ssh`
 * emits a `vscode://` deep link for native VS Code Remote-SSH. */
export function Dev({ onNavigate }: DevProps) {
  const [boxes, setBoxes] = useState<VpsRow[] | null>(null)
  const [installs, setInstalls] = useState<DevInstall[] | null>(null)
  const [error, setError] = useState<string | null>(null)
  const [notice, setNotice] = useState<string | null>(null)
  const { track } = useJobTracker()
  /** Set when the browser blocked the IDE window: a plain link instead. */
  const [ideLinks, setIdeLinks] = useState<Record<number, string>>({})
  const [busy, setBusy] = useState(false)
  const [sshLinks, setSshLinks] = useState<Record<number, string>>({})
  const [confirmUninstall, setConfirmUninstall] = useState<VpsRow | null>(null)
  /** Discovered OS users per box, loaded best-effort once boxes are
   * known — drives each row's "as user" picker. */
  const [usersByBox, setUsersByBox] = useState<Record<number, VpsUser[]>>({})
  const [targetUserByBox, setTargetUserByBox] = useState<Record<number, string>>({})

  const refresh = useCallback(async () => {
    const [vps, devInstalls] = await Promise.all([
      api.listVps(),
      api.devInstalls(),
    ])
    setBoxes(vps)
    setInstalls(devInstalls)
    setTargetUserByBox((prev) => {
      const next = { ...prev }
      for (const b of vps) if (!(b.id in next)) next[b.id] = b.ssh_user
      return next
    })
    await Promise.all(
      vps.map(async (b) => {
        try {
          const users = await api.listUsers(b.id)
          setUsersByBox((prev) => ({ ...prev, [b.id]: users }))
        } catch {
          // Best-effort enrichment — an unreachable box just keeps the
          // picker limited to its own ssh_user.
        }
      }),
    )
  }, [])

  useEffect(() => {
    ;(async () => {
      try {
        await refresh()
        setError(null)
      } catch (e) {
        setError(
          e instanceof ApiError ? e.message : 'could not load dev page',
        )
      }
    })()
  }, [refresh])

  function fail(e: unknown) {
    setError(errorText(e))
  }

  async function guard(fn: () => Promise<void>) {
    if (busy) return
    setBusy(true)
    setError(null)
    setNotice(null)
    try {
      await fn()
    } catch (e) {
      fail(e)
    } finally {
      setBusy(false)
    }
  }

  const setup = (box: VpsRow) =>
    guard(async () => {
      const target = targetUserByBox[box.id]
      const user = target && target !== box.ssh_user ? target : undefined
      const id = await api.devSetup(box.id, undefined, user)
      track(id, {
        key: `dev:${box.id}`,
        label: `Setting up code-server on ${box.name}`,
        onSettled: () => void refresh().catch(() => {}),
      })
    })

  const openIde = (box: VpsRow) =>
    guard(async () => {
      // The window opens inside the click, before the await, so popup
      // blockers allow it; a blocked one falls back to a visible link.
      const { url, blocked } = await openWindowFor(async () => (await api.devOpen(box.id)).url)
      if (blocked) setIdeLinks((m) => ({ ...m, [box.id]: url }))
      else setNotice(`IDE open for ${box.name} at ${url}`)
    })

  const remoteSsh = (box: VpsRow) =>
    guard(async () => {
      const out = await api.devRemoteSsh(box.id)
      setSshLinks((m) => ({ ...m, [box.id]: out.url }))
    })

  const closeTunnel = (box: VpsRow) =>
    guard(async () => {
      const stopped = await api.devClose(box.id)
      setNotice(
        stopped > 0
          ? `tunnel closed for ${box.name}`
          : `no tunnel was open for ${box.name}`,
      )
    })

  const uninstall = () =>
    guard(async () => {
      if (!confirmUninstall) return
      const box = confirmUninstall
      const target = targetUserByBox[box.id]
      const user = target && target !== box.ssh_user ? target : undefined
      const id = await api.devUninstall(box.id, user)
      setConfirmUninstall(null)
      track(id, {
        key: `dev:${box.id}`,
        label: `Removing code-server from ${box.name}`,
        onSettled: () => void refresh().catch(() => {}),
      })
    })

  async function copyLink(vpsId: number) {
    const url = sshLinks[vpsId]
    if (!url || !navigator.clipboard) return
    try {
      await navigator.clipboard.writeText(url)
    } catch {
      // clipboard unavailable — the url stays visible for manual copy
    }
  }

  const byVps = new Map((installs ?? []).map((i) => [i.vps_id, i]))

  return (
    <div className="stack">
      <PageHeader
        title="Dev"
        subtitle="Code-server and SSH, one click away."
        actions={
          <Button disabled={busy} title="Reload boxes and dev-env install status" onClick={() => void guard(refresh)}>
            Refresh
          </Button>
        }
      />
      <p className="notice lede">
        code-server on the box, reached only through a managed SSH loopback
        forward — or your own VS Code via Remote-SSH.
      </p>
      {notice && (
        <p className="notice" role="status">
          {notice}
        </p>
      )}
      {error && (
        <ErrorNote message={error} onDismiss={() => setError(null)} />
      )}

      {boxes === null ? (
        <p className="notice loading" role="status">Loading boxes…</p>
      ) : boxes.length === 0 ? (
        <EmptyState
          title="No managed boxes yet"
          hint="Import or provision a box from Inventory first."
          action={<EmptyNav onNavigate={onNavigate} />}
        />
      ) : (
        <Card title="Boxes" collapsible storageKey="dev-boxes">
          <table className="inventory dev-boxes">
            <thead>
              <tr>
                <th scope="col">Box</th>
                <th scope="col">Host</th>
                <th scope="col">As user</th>
                <th scope="col">Dev env</th>
                <th aria-label="actions" scope="col" />
              </tr>
            </thead>
            <tbody>
              {boxes.map((b) => {
                const inst = byVps.get(b.id) ?? null
                const installed = inst?.status === 'installed'
                return (
                  <tr key={b.id}>
                    <td>
                      <span className="tool-cell">
                        <span className="avatar" aria-hidden="true">{b.name.charAt(0).toUpperCase()}</span>
                        <span>{b.name}</span>
                      </span>
                    </td>
                    <td className="mono">
                      {b.ssh_user}@{b.ip}
                    </td>
                    <td>
                      <select
                        aria-label={`As user for ${b.name}`}
                        value={targetUserByBox[b.id] ?? b.ssh_user}
                        disabled={busy}
                        onChange={(e) =>
                          setTargetUserByBox((prev) => ({
                            ...prev,
                            [b.id]: e.target.value,
                          }))
                        }
                      >
                        {(usersByBox[b.id] ?? [{ name: b.ssh_user, home: '' }]).map(
                          (u) => (
                            <option key={u.name} value={u.name}>
                              {u.name}
                            </option>
                          ),
                        )}
                      </select>
                    </td>
                    <td>
                      <Badge tone={badgeTone(inst)}>{statusText(inst)}</Badge>
                      {inst && (
                        <span className="notice">
                          {' '}
                          {inst.flavor} {inst.version}
                        </span>
                      )}
                    </td>
                    <td>
                      <div className="actions">
                        {(!inst || !installed) && (
                          <Button
                            size="sm"
                            disabled={busy}
                            title="Install code-server on this box as a background job"
                            onClick={() => void setup(b)}
                          >
                            Set up dev env
                          </Button>
                        )}
                        {installed && (
                          <>
                            <Button
                              size="sm"
                              disabled={busy}
                              title="Open code-server through a managed SSH local forward"
                              onClick={() => void openIde(b)}
                            >
                              Open IDE
                            </Button>
                            <Button
                              size="sm"
                              disabled={busy}
                              title="Close the SSH tunnel to this box's code-server"
                              onClick={() => void closeTunnel(b)}
                            >
                              Close tunnel
                            </Button>
                          </>
                        )}
                        <Button
                          size="sm"
                          disabled={busy}
                          title="Get a vscode:// deep link for native VS Code Remote-SSH"
                          onClick={() => void remoteSsh(b)}
                        >
                          VS Code link
                        </Button>
                        {inst && (
                          <Button
                            size="sm"
                            variant="danger"
                            disabled={busy}
                            title="Remove code-server and its state from this box"
                            onClick={() => setConfirmUninstall(b)}
                          >
                            Uninstall
                          </Button>
                        )}
                      </div>
                      <JobRowStatus rowKey={`dev:${b.id}`} />
                      {ideLinks[b.id] && (
                        <p className="notice">
                          Your browser blocked the window.{' '}
                          <a href={ideLinks[b.id]} target="_blank" rel="noopener noreferrer">
                            Open the IDE
                          </a>
                        </p>
                      )}
                      {sshLinks[b.id] && (
                        <p className="ssh-link">
                          <code>{sshLinks[b.id]}</code>
                          {navigator.clipboard && (
                            <Button
                              variant="ghost"
                              size="sm"
                              title="Copy the VS Code link to the clipboard"
                              onClick={() => void copyLink(b.id)}
                            >
                              copy
                            </Button>
                          )}
                        </p>
                      )}
                    </td>
                  </tr>
                )
              })}
            </tbody>
          </table>
        </Card>
      )}

      {confirmUninstall && (
        <Dialog
          label="Confirm uninstall"
          onClose={() => setConfirmUninstall(null)}
        >
          <h3>Uninstall dev env on {confirmUninstall.name}</h3>
          <p>
            Removes code-server and its state on the box and closes any
            open tunnel. The job parks at <code>uninstall</code> for
            approval before anything is deleted.
          </p>
          <div className="actions">
            <Button
              variant="danger"
              disabled={busy}
              title="Submit the uninstall job (it still parks for approval before deleting anything)"
              onClick={() => void uninstall()}
            >
              Confirm uninstall
            </Button>
            <Button
              disabled={busy}
              title="Close this dialog without uninstalling"
              onClick={() => setConfirmUninstall(null)}
            >
              Cancel
            </Button>
          </div>
        </Dialog>
      )}
    </div>
  )
}
