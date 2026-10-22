import { useCallback, useEffect, useRef, useState } from 'react'
import {
  ApiError,
  api,
  type CliKind,
  type ClisRecord,
  type VpsRow,
  errorText,
} from '../api'
import { Badge, Button, Card, Dialog, EmptyState, ErrorNote, PageHeader } from '../ui'

interface FleetProps {
  /** Open the job view for a fleet job just submitted. */
  onOpenJob?: (jobId: number) => void
  /** Open the terminal view bound to a remote shell on the box. */
  onOpenShell?: (vpsId: number, cli: CliKind, boxName: string) => void
}

/** The fleet catalog — mirrors the `clis` app's CATALOG order and the
 * `tool` enum the `clis.*` inputs accept; `cli` is the matching
 * `POST /api/shells` kind for a remote shell running that tool. */
const FLEET_TOOLS: { name: string; label: string; cli: CliKind }[] = [
  { name: 'claude-code', label: 'Claude Code', cli: 'claude' },
  { name: 'codex', label: 'Codex', cli: 'codex' },
  { name: 'gemini-cli', label: 'Gemini CLI', cli: 'gemini' },
  { name: 'aider', label: 'Aider', cli: 'aider' },
]

interface ConfirmRemove {
  box: VpsRow
  tool: string
}

/** Fleet — the `clis` app per box: pick a managed box, see each catalog
 * tool's last-probed status, and install/upgrade/remove it as durable
 * jobs (remove gates at the `remove` step on the Jobs page). "Open
 * shell" hands the box + CLI to the terminal view, which posts the
 * shell with `vps_id` so it runs on the box. */
export function Fleet({ onOpenJob, onOpenShell }: FleetProps) {
  const [boxes, setBoxes] = useState<VpsRow[] | null>(null)
  const [selected, setSelected] = useState<number | null>(null)
  /** undefined = loading, null = no persisted row for the box. */
  const [record, setRecord] = useState<ClisRecord | null | undefined>(
    undefined,
  )
  const [error, setError] = useState<string | null>(null)
  const [notice, setNotice] = useState<string | null>(null)
  const [jobId, setJobId] = useState<number | null>(null)
  const [busy, setBusy] = useState(false)
  const [confirmRemove, setConfirmRemove] = useState<ConfirmRemove | null>(
    null,
  )

  // Generation of the latest record request — a slow fetch for box A
  // must not overwrite the record a later pick of box B already
  // loaded, or land after the view moved on.
  const recordReqRef = useRef(0)

  const loadRecord = useCallback(async (vpsId: number) => {
    const req = ++recordReqRef.current
    setRecord(undefined)
    try {
      const next = await api.clisRecord(vpsId)
      if (req === recordReqRef.current) setRecord(next)
    } catch (e) {
      // Settle to the unprobed grid so the view isn't stuck on
      // "Loading fleet state…" beside the error banner.
      if (req === recordReqRef.current) setRecord(null)
      throw e
    }
  }, [])

  useEffect(() => {
    ;(async () => {
      try {
        const vps = await api.listVps()
        setBoxes(vps)
        const first = vps[0]?.id ?? null
        setSelected(first)
        if (first !== null) await loadRecord(first)
        setError(null)
      } catch (e) {
        setError(
          e instanceof ApiError ? e.message : 'could not load fleet page',
        )
      }
    })()
  }, [loadRecord])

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

  const selectBox = (vpsId: number) =>
    guard(async () => {
      setSelected(vpsId)
      await loadRecord(vpsId)
    })

  const probe = () =>
    guard(async () => {
      if (selected === null) return
      // clis.list persists the record server-side — refetch the stored
      // row rather than synthesizing one from the probe output.
      await api.clisProbe(selected)
      await loadRecord(selected)
      setNotice('probe complete — fleet state updated')
    })

  const install = (tool: string) =>
    guard(async () => {
      if (selected === null) return
      const id = await api.clisInstall(selected, tool)
      setJobId(id)
      setNotice(`install job submitted for ${tool}`)
    })

  const upgrade = (tool: string) =>
    guard(async () => {
      if (selected === null) return
      const id = await api.clisUpgrade(selected, tool)
      setJobId(id)
      setNotice(`upgrade job submitted for ${tool}`)
    })

  const remove = () =>
    guard(async () => {
      if (!confirmRemove) return
      const { box, tool } = confirmRemove
      const id = await api.clisRemove(box.id, tool)
      setConfirmRemove(null)
      setJobId(id)
      setNotice(
        `remove job submitted for ${tool} on ${box.name} — it parks at the remove step for approval`,
      )
    })

  const selectedBox = boxes?.find((b) => b.id === selected) ?? null
  const installed = new Map(
    (record ?? undefined)?.tools.map((t) => [t.name, t.version]) ?? [],
  )

  return (
    <div className="stack">
      <PageHeader title="Fleet" subtitle="Your AI coding CLIs, ready on every machine." />
      <p className="notice lede">
        Agentic CLIs on each managed box — probe, install, upgrade, or
        remove them as durable jobs, then open a remote shell on the box.
      </p>
      {notice && (
        <p className="notice" role="status">
          {notice}
          {jobId !== null && (
            <>
              {' — '}
              <Button
                variant="ghost"
                size="sm"
                title={`Open job #${jobId} to watch its progress`}
                onClick={() => onOpenJob?.(jobId)}
              >
                view job #{jobId}
              </Button>
            </>
          )}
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
          hint="Import or provision a box from Inventory to manage its agent CLIs."
        />
      ) : (
        <>
          <div className="fleet-picker">
            <div className="ui-field">
              <label className="ui-field-label" htmlFor="fleet-box">
                Box
              </label>
              <select
                id="fleet-box"
                value={selected ?? ''}
                disabled={busy}
                onChange={(e) => void selectBox(Number(e.target.value))}
              >
                {boxes.map((b) => (
                  <option key={b.id} value={b.id}>
                    {b.name} — {b.ssh_user}@{b.ip}
                  </option>
                ))}
              </select>
            </div>
            <Button disabled={busy} title="Check which agent CLIs are installed on this box" onClick={() => void probe()}>
              Probe
            </Button>
          </div>

          {record === undefined ? (
            <p className="notice loading" role="status">Loading fleet state…</p>
          ) : (
            <Card>
              <table className="inventory fleet-grid">
                <thead>
                  <tr>
                    <th scope="col">Tool</th>
                    <th scope="col">Status</th>
                    <th aria-label="actions" scope="col" />
                  </tr>
                </thead>
                <tbody>
                  {FLEET_TOOLS.map((tool) => {
                    const version = installed.get(tool.name)
                    const isInstalled = installed.has(tool.name)
                    return (
                      <tr key={tool.name}>
                        <td>
                          <span className="tool-cell">
                            <span className="avatar" aria-hidden="true">
                              {tool.name.charAt(0).toUpperCase()}
                            </span>
                            <span>{tool.name}</span>
                          </span>
                        </td>
                        <td>
                          <Badge tone={isInstalled ? 'ok' : 'muted'}>
                            {record === null
                              ? 'not probed'
                              : isInstalled
                                ? 'installed'
                                : 'not installed'}
                          </Badge>
                          {isInstalled && version && (
                            <span className="notice"> {version}</span>
                          )}
                        </td>
                        <td>
                          <div className="actions">
                            {!isInstalled && (
                              <Button
                                size="sm"
                                disabled={busy}
                                title={`Install ${tool.label} on this box as a background job`}
                                onClick={() => void install(tool.name)}
                              >
                                Install
                              </Button>
                            )}
                            {isInstalled && (
                              <>
                                <Button
                                  size="sm"
                                  disabled={busy}
                                  title={`Upgrade ${tool.label} to the latest version`}
                                  onClick={() => void upgrade(tool.name)}
                                >
                                  Upgrade
                                </Button>
                                <Button
                                  size="sm"
                                  variant="danger"
                                  disabled={busy}
                                  title={`Remove ${tool.label} from this box`}
                                  onClick={() =>
                                    selectedBox &&
                                    setConfirmRemove({
                                      box: selectedBox,
                                      tool: tool.name,
                                    })
                                  }
                                >
                                  Remove
                                </Button>
                                <Button
                                  size="sm"
                                  disabled={busy}
                                  title={`Open a remote shell running ${tool.label} on this box`}
                                  onClick={() =>
                                    selectedBox &&
                                    onOpenShell?.(
                                      selectedBox.id,
                                      tool.cli,
                                      selectedBox.name,
                                    )
                                  }
                                >
                                  Open shell
                                </Button>
                              </>
                            )}
                          </div>
                        </td>
                      </tr>
                    )
                  })}
                </tbody>
              </table>
            </Card>
          )}
        </>
      )}

      {confirmRemove && (
        <Dialog label="Confirm remove" onClose={() => setConfirmRemove(null)}>
          <h3>
            Remove {confirmRemove.tool} from {confirmRemove.box.name}
          </h3>
          <p>
            Removes the tool and its managed state on the box. The job
            parks at <code>remove</code> for approval before anything is
            deleted.
          </p>
          <div className="actions">
            <Button
              variant="danger"
              disabled={busy}
              title="Submit the remove job (it still parks for approval before deleting anything)"
              onClick={() => void remove()}
            >
              Confirm remove
            </Button>
            <Button
              disabled={busy}
              title="Close this dialog without removing"
              onClick={() => setConfirmRemove(null)}
            >
              Cancel
            </Button>
          </div>
        </Dialog>
      )}
    </div>
  )
}
