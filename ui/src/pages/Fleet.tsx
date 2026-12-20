import { useCallback, useEffect, useRef, useState } from 'react'
import {
  ApiError,
  api,
  type CliKind,
  type ClisRecord,
  type GhRunnerStatus,
  type UserCredentialInfo,
  type VpsRow,
  type VpsUser,
  errorText,
  type ChatPageKey,
} from '../api'
import {
  Badge,
  Button,
  Card,
  Dialog,
  EmptyState,
  ErrorNote,
  Input,
  PageHeader,
  SshCredentialForm,
  WhereLink,
  type SshCredentialKind,
  EmptyNav,
} from '../ui'
import { JobRowStatus, useJobTracker } from '../jobTracker'
import { GitHubAccessCard } from '../ui/GitHubAccessCard'
import { RecipeRunModal } from '../ui/RecipeRunModal'

interface FleetProps {
  /** Open the job view for a fleet job just submitted. */
  onOpenJob?: (jobId: number) => void
  /** Open the terminal view bound to a remote shell on the box. */
  onOpenShell?: (vpsId: number, cli: CliKind, boxName: string) => void
  /** Go to another page (empty-state actions). */
  onNavigate?: (view: ChatPageKey) => void
  /** Pre-select this box on mount (e.g. handed off from the Vms page's
   * "Manage in Fleet" action) instead of defaulting to the first box. */
  initialVpsId?: number
}

/** The fleet catalog — mirrors the `clis` app's CATALOG order and the
 * `tool` enum the `clis.*` inputs accept; `cli` is the matching
 * `POST /api/shells` kind for a remote shell running that tool. */
const FLEET_TOOLS: { name: string; label: string; cli: CliKind }[] = [
  { name: 'claude-code', label: 'Claude Code', cli: 'claude' },
  { name: 'codex', label: 'Codex', cli: 'codex' },
  { name: 'gemini-cli', label: 'Gemini CLI', cli: 'gemini' },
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
export function Fleet({ onOpenJob, onOpenShell, initialVpsId, onNavigate }: FleetProps) {
  const { track } = useJobTracker()
  const [boxes, setBoxes] = useState<VpsRow[] | null>(null)
  const [selected, setSelected] = useState<number | null>(null)
  /** undefined = loading, null = no persisted row for the box. */
  const [record, setRecord] = useState<ClisRecord | null | undefined>(
    undefined,
  )
  const [error, setError] = useState<string | null>(null)
  const [notice, setNotice] = useState<string | null>(null)
  const [busy, setBusy] = useState(false)
  const [confirmRemove, setConfirmRemove] = useState<ConfirmRemove | null>(
    null,
  )
  /** undefined = loading, null = no runner / status fetch failed. */
  const [ghStatus, setGhStatus] = useState<GhRunnerStatus | null | undefined>(
    undefined,
  )
  const [ghRepoUrl, setGhRepoUrl] = useState('')
  const [ghToken, setGhToken] = useState('')
  const [ghRemoveToken, setGhRemoveToken] = useState('')
  const [confirmGhRemove, setConfirmGhRemove] = useState(false)
  const [setupModalOpen, setSetupModalOpen] = useState(false)
  const [removeModalOpen, setRemoveModalOpen] = useState(false)
  /** Real OS users on the box, from `vps.list_users`; `null` while unknown
   * or unloaded. Drives the "as user" picker and the Users panel. */
  const [vpsUsers, setVpsUsers] = useState<VpsUser[] | null>(null)
  const [userCreds, setUserCreds] = useState<UserCredentialInfo[] | null>(null)
  /** Which user install/upgrade/remove targets — defaults to the box's
   * own ssh_user (today's behavior) whenever the box selection changes. */
  const [targetUser, setTargetUser] = useState<string>('')
  const [installAllUsers, setInstallAllUsers] = useState(false)
  const [addCredUser, setAddCredUser] = useState<string | null>(null)

  // Generation of the latest record request — a slow fetch for box A
  // must not overwrite the record a later pick of box B already
  // loaded, or land after the view moved on.
  const recordReqRef = useRef(0)
  const ghReqRef = useRef(0)
  const usersReqRef = useRef(0)

  const loadUsers = useCallback(async (vpsId: number) => {
    const req = ++usersReqRef.current
    try {
      const [users, creds] = await Promise.all([
        api.listUsers(vpsId),
        api.listUserCredentials(vpsId),
      ])
      if (req === usersReqRef.current) {
        setVpsUsers(users)
        setUserCreds(creds)
      }
    } catch {
      // Best-effort enrichment — a probe-unreachable box must not block
      // the rest of the page; the picker just falls back to the box's
      // own ssh_user.
      if (req === usersReqRef.current) {
        setVpsUsers(null)
        setUserCreds(null)
      }
    }
  }, [])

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

  const loadGhStatus = useCallback(async (vpsId: number) => {
    const req = ++ghReqRef.current
    setGhStatus(undefined)
    try {
      const next = await api.ghRunnerStatus(vpsId, 'default')
      if (req === ghReqRef.current) setGhStatus(next)
    } catch {
      if (req === ghReqRef.current) setGhStatus(null)
    }
  }, [])

  useEffect(() => {
    ;(async () => {
      try {
        const vps = await api.listVps()
        setBoxes(vps)
        const preferred =
          initialVpsId !== undefined && vps.some((b) => b.id === initialVpsId)
            ? initialVpsId
            : (vps[0]?.id ?? null)
        setSelected(preferred)
        const preferredBox = vps.find((b) => b.id === preferred)
        setTargetUser(preferredBox?.ssh_user ?? '')
        if (preferred !== null) {
          await loadRecord(preferred)
          await loadGhStatus(preferred)
          await loadUsers(preferred)
        }
        setError(null)
      } catch (e) {
        setError(
          e instanceof ApiError ? e.message : 'could not load fleet page',
        )
      }
    })()
  }, [loadRecord, loadGhStatus, loadUsers, initialVpsId])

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
      setTargetUser(boxes?.find((b) => b.id === vpsId)?.ssh_user ?? '')
      setInstallAllUsers(false)
      await loadRecord(vpsId)
      await loadGhStatus(vpsId)
      await loadUsers(vpsId)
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

  /** Follow install/upgrade/remove jobs on the tool's own row, and refresh
   * the grid when they finish — no manual Probe afterwards. */
  const followJobs = (ids: number[], boxId: number, tool: string, label: string) => {
    for (const id of ids) {
      track(id, {
        key: `fleet:${boxId}:${tool}`,
        label,
        onSettled: () => {
          void api.clisProbe(boxId).then(() => loadRecord(boxId)).catch(() => {})
        },
      })
    }
  }

  const install = (tool: string) =>
    guard(async () => {
      if (selected === null) return
      if (installAllUsers && vpsUsers && vpsUsers.length > 0) {
        const ids = await Promise.all(
          vpsUsers.map((u) => api.clisInstall(selected, tool, u.name)),
        )
        followJobs(ids, selected, tool, `Installing ${tool} for ${ids.length} users`)
        return
      }
      const userParam = targetUser && targetUser !== selectedBox?.ssh_user ? targetUser : undefined
      const id = await api.clisInstall(selected, tool, userParam)
      followJobs([id], selected, tool, `Installing ${tool}`)
    })

  const upgrade = (tool: string) =>
    guard(async () => {
      if (selected === null) return
      if (installAllUsers && vpsUsers && vpsUsers.length > 0) {
        const ids = await Promise.all(
          vpsUsers.map((u) => api.clisUpgrade(selected, tool, u.name)),
        )
        followJobs(ids, selected, tool, `Upgrading ${tool} for ${ids.length} users`)
        return
      }
      const userParam = targetUser && targetUser !== selectedBox?.ssh_user ? targetUser : undefined
      const id = await api.clisUpgrade(selected, tool, userParam)
      followJobs([id], selected, tool, `Upgrading ${tool}`)
    })

  const remove = () =>
    guard(async () => {
      if (!confirmRemove) return
      const { box, tool } = confirmRemove
      if (installAllUsers && vpsUsers && vpsUsers.length > 0) {
        const ids = await Promise.all(
          vpsUsers.map((u) => api.clisRemove(box.id, tool, u.name)),
        )
        setConfirmRemove(null)
        followJobs(ids, box.id, tool, `Removing ${tool} for ${ids.length} users`)
        return
      }
      const userParam = targetUser && targetUser !== box.ssh_user ? targetUser : undefined
      const id = await api.clisRemove(box.id, tool, userParam)
      setConfirmRemove(null)
      followJobs([id], box.id, tool, `Removing ${tool}`)
    })

  async function addUserCredential(kind: SshCredentialKind, value: string, passphrase?: string) {
    if (selected === null || addCredUser === null) return
    await guard(async () => {
      await api.addUserCredential(selected, addCredUser, kind, value, passphrase)
      setAddCredUser(null)
      await loadUsers(selected)
      setNotice(`credential saved for ${addCredUser}`)
    })
  }

  const removeUserCredential = (osUser: string) =>
    guard(async () => {
      if (selected === null) return
      await api.removeUserCredential(selected, osUser)
      await loadUsers(selected)
      setNotice(`credential removed for ${osUser} — it falls back to sudo`)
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
          action={<EmptyNav onNavigate={onNavigate} />}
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
            <div className="ui-field">
              <label className="ui-field-label" htmlFor="fleet-user">
                As user
              </label>
              <select
                id="fleet-user"
                value={targetUser}
                disabled={busy || installAllUsers}
                onChange={(e) => setTargetUser(e.target.value)}
              >
                {(vpsUsers ?? (selectedBox ? [{ name: selectedBox.ssh_user, home: '' }] : [])).map(
                  (u) => (
                    <option key={u.name} value={u.name}>
                      {u.name}
                      {u.name === selectedBox?.ssh_user
                        ? ' (orchestration)'
                        : userCreds?.some((c) => c.os_user === u.name)
                          ? ' (direct)'
                          : ' (via sudo)'}
                    </option>
                  ),
                )}
              </select>
            </div>
            <label className="fleet-all-users" title="Install, upgrade, or remove this tool for every discovered user on the box, one job each">
              <input
                type="checkbox"
                checked={installAllUsers}
                disabled={busy}
                onChange={(e) => setInstallAllUsers(e.target.checked)}
              />{' '}
              Install for all users
            </label>
          </div>

          {vpsUsers && vpsUsers.length > 0 && (
            <Card title="Users">
              <ul className="user-cred-list">
                {vpsUsers.map((u) => {
                  const cred = userCreds?.find((c) => c.os_user === u.name)
                  const isOrchestration = u.name === selectedBox?.ssh_user
                  return (
                    <li key={u.name} className="user-cred-row">
                      <span>{u.name}</span>
                      <Badge tone={cred ? 'ok' : isOrchestration ? 'muted' : 'warn'}>
                        {cred
                          ? `direct (${cred.kind})`
                          : isOrchestration
                            ? 'orchestration'
                            : 'via sudo'}
                      </Badge>
                      <div className="actions">
                        {cred ? (
                          <Button
                            size="sm"
                            variant="danger"
                            disabled={busy}
                            title={`Remove ${u.name}'s own credential — it falls back to sudo`}
                            onClick={() => void removeUserCredential(u.name)}
                          >
                            Remove credential
                          </Button>
                        ) : (
                          !isOrchestration && (
                            <Button
                              size="sm"
                              disabled={busy}
                              title={`Add a direct SSH credential for ${u.name}`}
                              onClick={() => setAddCredUser(u.name)}
                            >
                              Add credential
                            </Button>
                          )
                        )}
                      </div>
                    </li>
                  )
                })}
              </ul>
            </Card>
          )}

          {record === undefined ? (
            <p className="notice loading" role="status">Loading fleet state…</p>
          ) : (
            <Card title="Tools" collapsible storageKey="fleet-grid">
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
                          <JobRowStatus rowKey={`fleet:${selected}:${tool.name}`} />
                        </td>
                      </tr>
                    )
                  })}
                </tbody>
              </table>
            </Card>
          )}

          <Card>
            <h3>GitHub Actions runner</h3>
            {ghStatus === undefined ? (
              <p className="notice loading" role="status">
                Loading runner status…
              </p>
            ) : ghStatus === null || !ghStatus.installed ? (
              <>
                <p className="notice">No runner installed on this box.</p>
                <div className="ui-field">
                  <Input
                    label="Repo URL"
                    placeholder="https://github.com/acme/widgets"
                    value={ghRepoUrl}
                    disabled={busy}
                    onChange={(e) => setGhRepoUrl(e.target.value)}
                  />
                </div>
                <div className="ui-field">
                  <Input
                    label="Runner token"
                    type="password"
                    value={ghToken}
                    disabled={busy}
                    onChange={(e) => setGhToken(e.target.value)}
                  />
                  <WhereLink href="https://docs.github.com/en/actions/hosting-your-own-runners/managing-self-hosted-runners/adding-self-hosted-runners" />
                </div>
                <Button
                  disabled={busy || !ghRepoUrl.trim() || !ghToken.trim()}
                  title="Install and register a self-hosted GitHub Actions runner on this box"
                  onClick={() => setSetupModalOpen(true)}
                >
                  Set up GH runner
                </Button>
              </>
            ) : (
              <>
                <p>
                  <Badge tone="ok">installed</Badge>{' '}
                  {ghStatus.service_state && (
                    <span className="notice">{ghStatus.service_state}</span>
                  )}
                </p>
                {ghStatus.record && (
                  <p className="notice">
                    {ghStatus.record.repo_url} — v
                    {ghStatus.record.runner_version}
                  </p>
                )}
                <Button
                  size="sm"
                  variant="danger"
                  disabled={busy}
                  title="Remove this runner from the box"
                  onClick={() => setConfirmGhRemove(true)}
                >
                  Remove runner
                </Button>
              </>
            )}
          </Card>

          {selected !== null && (
            <GitHubAccessCard
              key={selected}
              vpsId={selected}
              boxName={selectedBox?.name ?? 'this box'}
              onViewFullLog={onOpenJob}
            />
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

      {confirmGhRemove && (
        <Dialog
          label="Confirm GH runner removal"
          onClose={() => setConfirmGhRemove(false)}
        >
          <h3>Remove the GH runner from {selectedBox?.name}</h3>
          <p>
            Deregisters the runner and deletes its install directory. The
            job parks for approval before anything is removed.
          </p>
          <div className="ui-field">
            <Input
              label="Removal token"
              type="password"
              value={ghRemoveToken}
              disabled={busy}
              onChange={(e) => setGhRemoveToken(e.target.value)}
            />
            <WhereLink href="https://docs.github.com/en/actions/hosting-your-own-runners/managing-self-hosted-runners/removing-self-hosted-runners" />
          </div>
          <div className="actions">
            <Button
              variant="danger"
              disabled={busy || !ghRemoveToken.trim()}
              title="Submit the remove job (it still parks for approval)"
              onClick={() => {
                setConfirmGhRemove(false)
                setRemoveModalOpen(true)
              }}
            >
              Confirm remove
            </Button>
            <Button
              disabled={busy}
              title="Close this dialog without removing"
              onClick={() => setConfirmGhRemove(false)}
            >
              Cancel
            </Button>
          </div>
        </Dialog>
      )}

      {selected !== null && (
        <RecipeRunModal
          open={setupModalOpen}
          onClose={() => {
            setSetupModalOpen(false)
            void loadGhStatus(selected)
          }}
          title={`Set up GH runner on ${selectedBox?.name}`}
          runLabel="Set up runner"
          intro={
            <p>
              Installs a self-hosted GitHub Actions runner for{' '}
              <code>{ghRepoUrl.trim()}</code> on this box. Creating its user and
              downloading it start as soon as you press <strong>Set up runner</strong>;
              registering and starting it waits for your approval.
            </p>
          }
          storageKey={`gh_runner_setup:${selected}:default`}
          submit={() =>
            api
              .invoke('util.gh_runner.setup', {
                vps_id: selected,
                repo_url: ghRepoUrl.trim(),
                token: ghToken,
              })
              .then((r) => r.job_id as number)
          }
          preview={() =>
            api
              .invoke('util.gh_runner.setup', {
                vps_id: selected,
                repo_url: ghRepoUrl.trim(),
                token: ghToken,
                dry_run: true,
              })
              .then((r) => r.job_id as number)
          }
          onViewFullLog={onOpenJob}
        />
      )}

      {selected !== null && (
        <RecipeRunModal
          open={removeModalOpen}
          onClose={() => {
            setRemoveModalOpen(false)
            void loadGhStatus(selected)
          }}
          title={`Remove GH runner from ${selectedBox?.name}`}
          runLabel="Remove runner"
          intro={
            <p>
              Deregisters the runner from GitHub and deletes it from this box.
              Nothing is changed until you approve the step.
            </p>
          }
          storageKey={`gh_runner_remove:${selected}:default`}
          submit={() =>
            api
              .invoke('util.gh_runner.remove', {
                vps_id: selected,
                name: 'default',
                token: ghRemoveToken,
              })
              .then((r) => r.job_id as number)
          }
          preview={() =>
            api
              .invoke('util.gh_runner.remove', {
                vps_id: selected,
                name: 'default',
                token: ghRemoveToken,
                dry_run: true,
              })
              .then((r) => r.job_id as number)
          }
          onViewFullLog={onOpenJob}
        />
      )}

      {addCredUser && (
        <Dialog label="Add credential" onClose={() => setAddCredUser(null)}>
          <h3>Add a credential for {addCredUser}</h3>
          <p>
            Stored encrypted under an opaque ref — install/upgrade/remove
            targeting {addCredUser} will connect directly as this user
            instead of via sudo.
          </p>
          <SshCredentialForm
            submitLabel={busy ? 'Saving…' : 'Save credential'}
            busy={busy}
            onSubmit={addUserCredential}
          />
        </Dialog>
      )}
    </div>
  )
}
