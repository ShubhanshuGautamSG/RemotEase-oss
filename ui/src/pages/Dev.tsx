import { useCallback, useEffect, useState } from 'react'
import { ApiError, api, type DevInstall, type VpsRow } from '../api'

interface DevProps {
  /** Open the job view for a job just submitted (setup/uninstall). */
  onOpenJob?: (jobId: number) => void
}

function chipKind(install: DevInstall | null): string {
  if (install === null) return 'none'
  if (install.status === 'installed') return 'installed'
  if (install.status === 'failed') return 'failed'
  return 'other'
}

function chipText(install: DevInstall | null): string {
  if (install === null) return 'not set up'
  return install.status
}

/** Dev — every managed box joined with its `inventory.dev` install row.
 * `dev.setup`/`dev.uninstall` submit jobs (uninstall gates at the
 * `uninstall` step on the Jobs page); `dev.open` spawns the managed SSH
 * local forward and opens the loopback URL it returns; `dev.remote_ssh`
 * emits a `vscode://` deep link for native VS Code Remote-SSH. */
export function Dev({ onOpenJob }: DevProps) {
  const [boxes, setBoxes] = useState<VpsRow[] | null>(null)
  const [installs, setInstalls] = useState<DevInstall[] | null>(null)
  const [error, setError] = useState<string | null>(null)
  const [notice, setNotice] = useState<string | null>(null)
  const [jobId, setJobId] = useState<number | null>(null)
  const [busy, setBusy] = useState(false)
  const [sshLinks, setSshLinks] = useState<Record<number, string>>({})
  const [confirmUninstall, setConfirmUninstall] = useState<VpsRow | null>(null)

  const refresh = useCallback(async () => {
    const [vps, devInstalls] = await Promise.all([
      api.listVps(),
      api.devInstalls(),
    ])
    setBoxes(vps)
    setInstalls(devInstalls)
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
    setError(e instanceof ApiError ? `${e.code}: ${e.message}` : String(e))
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
      const id = await api.devSetup(box.id)
      setJobId(id)
      setNotice(`setup job submitted for ${box.name}`)
    })

  const openIde = (box: VpsRow) =>
    guard(async () => {
      const out = await api.devOpen(box.id)
      window.open(out.url, '_blank', 'noopener')
      setNotice(`IDE open for ${box.name} at ${out.url}`)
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
      const id = await api.devUninstall(box.id)
      setConfirmUninstall(null)
      setJobId(id)
      setNotice(
        `uninstall job submitted for ${box.name} — it parks at the uninstall step for approval`,
      )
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
    <section>
      <h2>Dev</h2>
      <p className="notice">
        code-server on the box, reached only through a managed SSH loopback
        forward — or your own VS Code via Remote-SSH.
      </p>
      {notice && (
        <p className="notice">
          {notice}
          {jobId !== null && (
            <>
              {' — '}
              <button className="link" onClick={() => onOpenJob?.(jobId)}>
                view job #{jobId}
              </button>
            </>
          )}
        </p>
      )}
      {error && (
        <p role="alert" className="error">
          {error}
        </p>
      )}

      <button disabled={busy} onClick={() => void guard(refresh)}>
        Refresh
      </button>

      {boxes === null ? (
        <p>Loading boxes…</p>
      ) : boxes.length === 0 ? (
        <p>No managed boxes yet.</p>
      ) : (
        <table className="inventory dev-boxes">
          <thead>
            <tr>
              <th>Box</th>
              <th>Host</th>
              <th>Dev env</th>
              <th aria-label="actions" />
            </tr>
          </thead>
          <tbody>
            {boxes.map((b) => {
              const inst = byVps.get(b.id) ?? null
              const installed = inst?.status === 'installed'
              return (
                <tr key={b.id}>
                  <td>{b.name}</td>
                  <td className="mono">
                    {b.ssh_user}@{b.ip}
                  </td>
                  <td>
                    <span className={`chip chip-${chipKind(inst)}`}>
                      {chipText(inst)}
                    </span>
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
                        <button
                          disabled={busy}
                          onClick={() => void setup(b)}
                        >
                          Set up dev env
                        </button>
                      )}
                      {installed && (
                        <>
                          <button
                            disabled={busy}
                            onClick={() => void openIde(b)}
                          >
                            Open IDE
                          </button>
                          <button
                            disabled={busy}
                            onClick={() => void closeTunnel(b)}
                          >
                            Close tunnel
                          </button>
                        </>
                      )}
                      <button
                        disabled={busy}
                        onClick={() => void remoteSsh(b)}
                      >
                        VS Code link
                      </button>
                      {inst && (
                        <button
                          disabled={busy}
                          onClick={() => setConfirmUninstall(b)}
                        >
                          Uninstall
                        </button>
                      )}
                    </div>
                    {sshLinks[b.id] && (
                      <p className="ssh-link">
                        <code>{sshLinks[b.id]}</code>
                        {navigator.clipboard && (
                          <button
                            className="link"
                            onClick={() => void copyLink(b.id)}
                          >
                            copy
                          </button>
                        )}
                      </p>
                    )}
                  </td>
                </tr>
              )
            })}
          </tbody>
        </table>
      )}

      {confirmUninstall && (
        <div className="dialog-backdrop">
          <div className="dialog" role="dialog" aria-label="Confirm uninstall">
            <h3>Uninstall dev env on {confirmUninstall.name}</h3>
            <p>
              Removes code-server and its state on the box and closes any
              open tunnel. The job parks at <code>uninstall</code> for
              approval before anything is deleted.
            </p>
            <div className="actions">
              <button disabled={busy} onClick={() => void uninstall()}>
                Confirm uninstall
              </button>
              <button
                disabled={busy}
                onClick={() => setConfirmUninstall(null)}
              >
                Cancel
              </button>
            </div>
          </div>
        </div>
      )}
    </section>
  )
}
