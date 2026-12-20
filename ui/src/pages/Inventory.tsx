import { useCallback, useEffect, useState } from 'react'
import { ApiError, api, type CliKind, type ProviderInfo, type VpsRow, errorText } from '../api'
import { Badge, Button, Card, Dialog, EmptyState, ErrorNote, Input, PageHeader } from '../ui'
import { RecipeRunModal } from '../ui/RecipeRunModal'
import { BoxDetail } from './BoxDetail'

/** A row can only be cleaned up once it's confirmed unreachable or
 * already destroyed — never while it might still be live. */
export const canCleanUp = (v: VpsRow) =>
  v.status === 'unreachable' || v.status === 'destroyed'

/** Badge tone for a box status — values are the server's `VpsStatus`. */
export function statusTone(status: string): 'ok' | 'info' | 'warn' | 'err' | 'muted' {
  switch (status) {
    case 'hardened':
    case 'reachable':
      return 'ok'
    case 'hardening':
      return 'info'
    case 'unreachable':
      return 'err'
    case 'imported':
    case 'destroyed':
      return 'muted'
    default:
      return 'warn'
  }
}

/** A box a cloud provider created for you. Clean up only makes RemotEase
 * forget it — the server keeps running, and billing, at the provider. */
export const stillBilledAtProvider = (v: VpsRow) =>
  v.provider !== null && v.provider !== '' && v.status !== 'destroyed'

/** A box a provider created and still knows by id: RemotEase can delete
 * the server itself (an approval-gated job), not just forget it. */
export const canDestroyAtProvider = (v: VpsRow) =>
  stillBilledAtProvider(v) && typeof v.external_id === 'string' && v.external_id !== ''

/** Hardening works from a root login, or from a user with passwordless sudo
 * (cloud images' `ubuntu`/`opc`). A box that is already hardened signs in as
 * the `deploy` user, which has no passwordless sudo, and has nothing left to
 * do — so it is the one case we grey out. (The job itself also checks sudo
 * before changing anything.) */
export const canHarden = (v: VpsRow) => v.status !== 'hardened'
const HARDEN_WHY_NOT = () => 'This box is already hardened.'

interface InventoryProps {
  /** Open the job view for a job the action just submitted. */
  onOpenJob?: (jobId: number) => void
  /** Jump to another page (empty-state shortcuts). */
  onNavigate?: (view: 'import' | 'marketplace' | 'dev' | 'plugins') => void
  /** Open Fleet on a box (agents, GitHub access, runner). */
  onManageInFleet?: (vpsId: number) => void
  /** Open the page for this box straight away. */
  initialBoxId?: number
  /** Open a shell on a box in the Terminal. */
  onOpenShell?: (vpsId: number, cli: CliKind, boxName: string) => void
}

/** Inventory list — every managed box with name/ip/status and the golden-
 * path actions (probe, dry-run + real harden, profile write). */
export function Inventory({
  onOpenJob,
  onNavigate,
  onOpenShell,
  onManageInFleet,
  initialBoxId,
}: InventoryProps) {
  const [selectedId, setSelectedId] = useState<number | null>(initialBoxId ?? null)
  const [rows, setRows] = useState<VpsRow[] | null>(null)
  const [error, setError] = useState<string | null>(null)
  const [busy, setBusy] = useState<string | null>(null)
  const [notice, setNotice] = useState<string | null>(null)
  const [hardenModalVps, setHardenModalVps] = useState<VpsRow | null>(null)
  const [confirmCleanup, setConfirmCleanup] = useState<VpsRow | null>(null)
  const [destroyVps, setDestroyVps] = useState<VpsRow | null>(null)
  const [destroyTyped, setDestroyTyped] = useState('')
  const [providers, setProviders] = useState<ProviderInfo[] | null>(null)

  const refresh = useCallback(async () => {
    try {
      setRows(await api.listVps())
      setError(null)
    } catch (e) {
      setError(e instanceof ApiError ? e.message : 'could not load inventory')
    }
  }, [])

  useEffect(() => {
    void refresh()
    // Whether the provider is linked decides if Destroy can work; a
    // failure here just leaves the dialog to report it.
    api.listProviders().then(setProviders).catch(() => {})
  }, [refresh])

  async function act(key: string, fn: () => Promise<void>) {
    setBusy(key)
    setNotice(null)
    setError(null)
    try {
      await fn()
    } catch (e) {
      setError(errorText(e))
    } finally {
      setBusy(null)
    }
  }

  const harden = (vps: VpsRow, dryRun: boolean) =>
    act(`harden-${vps.id}`, async () => {
      const out = await api.invoke('vps.harden', { vps_id: vps.id, dry_run: dryRun })
      const jobId = out.job_id as number
      if (onOpenJob) onOpenJob(jobId)
    })

  const destroy = (vps: VpsRow) =>
    act(`destroy-${vps.id}`, async () => {
      const jobId = await api.marketDestroy(vps.provider ?? '', vps.external_id ?? '')
      setDestroyVps(null)
      setDestroyTyped('')
      if (onOpenJob) onOpenJob(jobId)
      else setNotice(`destroy job #${jobId} submitted — approve it on the Jobs page`)
    })

  const cleanup = (vps: VpsRow) =>
    act(`cleanup-${vps.id}`, async () => {
      await api.cleanupVps(vps.id, !canCleanUp(vps))
      setConfirmCleanup(null)
      await refresh()
      setNotice(`cleaned up ${vps.name}`)
    })

  // One click clears every stale row. Each goes through `vps.cleanup`, which
  // re-probes unreachable boxes first and restores any that answer, so a
  // network blip can't delete a live box. One failure doesn't stop the rest.
  const cleanupAllStale = (stale: VpsRow[]) =>
    act('cleanup-all', async () => {
      let removed = 0
      const kept: string[] = []
      const cloud: string[] = []
      for (const v of stale) {
        try {
          await api.cleanupVps(v.id)
          removed += 1
          if (stillBilledAtProvider(v)) cloud.push(v.name)
        } catch {
          kept.push(v.name)
        }
      }
      await refresh()
      setNotice(
        `cleaned up ${removed} stale ${removed === 1 ? 'box' : 'boxes'}` +
          (kept.length > 0 ? `; kept ${kept.join(', ')} (still answering, or failed)` : '') +
          (cloud.length > 0
            ? `. ${cloud.join(', ')} still ${cloud.length === 1 ? 'exists' : 'exist'} at the cloud provider and keep billing until deleted there`
            : ''),
      )
    })

  if (error && rows === null) {
    return (
      <div className="stack">
        <PageHeader title="Inventory" subtitle="Every box you look after, in one place." />
        <EmptyState
          title="Couldn’t load your boxes"
          hint={<span role="alert">{error}</span>}
          action={
            <Button variant="primary" title="Reload the inventory list" onClick={() => void refresh()}>
              Try again
            </Button>
          }
        />
      </div>
    )
  }
  if (rows === null) {
    return <p className="notice loading" role="status">Loading inventory…</p>
  }
  const selectedBox = selectedId === null ? null : (rows.find((r) => r.id === selectedId) ?? null)
  return (
    <div className="stack">
      <PageHeader title="Inventory" subtitle="Every box you look after, in one place." />
      {notice && (
        <p className="notice" role="status">
          {notice}
        </p>
      )}
      {error && <ErrorNote message={error} onDismiss={() => setError(null)} />}
      {selectedBox ? (
        <BoxDetail
          box={selectedBox}
          busy={busy !== null}
          canHarden={canHarden(selectedBox)}
          forgetLabel={canDestroyAtProvider(selectedBox) ? 'Forget' : 'Clean up'}
          statusTone={statusTone(selectedBox.status)}
          onBack={() => setSelectedId(null)}
          onShell={onOpenShell && (() => onOpenShell(selectedBox.id, 'sh', selectedBox.name))}
          onProbe={() =>
            void act(`probe-${selectedBox.id}`, async () => {
              await api.invoke('vps.probe', { vps_id: selectedBox.id })
              await refresh()
              setNotice(`${selectedBox.name} is reachable — connection tested`)
            })
          }
          onDryRun={() => void harden(selectedBox, true)}
          onHarden={() => setHardenModalVps(selectedBox)}
          onOpenPlugins={onNavigate && (() => onNavigate('plugins'))}
          onWriteProfile={() =>
            void act(`profile-${selectedBox.id}`, async () => {
              const out = await api.invoke('vps.profile.write', { vps_id: selectedBox.id })
              setNotice(`ssh profile written: ${(out.host as string) ?? `remotease-${selectedBox.name}`}`)
            })
          }
          onDestroy={
            canDestroyAtProvider(selectedBox)
              ? () => {
                  setDestroyTyped('')
                  setDestroyVps(selectedBox)
                }
              : undefined
          }
          onForget={() => setConfirmCleanup(selectedBox)}
          onManageInFleet={onManageInFleet && (() => onManageInFleet(selectedBox.id))}
          onSetupIde={onNavigate && (() => onNavigate('dev'))}
        />
      ) : rows.length === 0 ? (
        <EmptyState
          title="No boxes yet"
          hint="Import a server you already own, or provision one from the Marketplace."
          action={
            onNavigate && (
              <div className="actions">
                <Button variant="primary" title="Go to the Import page to add a server you already own" onClick={() => onNavigate('import')}>
                  Import a server
                </Button>
                <Button variant="ghost" title="Go to the Marketplace to provision a new box" onClick={() => onNavigate('marketplace')}>
                  Browse the Marketplace
                </Button>
              </div>
            )
          }
        />
      ) : (
        <Card title="Your boxes" collapsible storageKey="inventory-hosts">
          {rows.some(canCleanUp) && (
            <div className="actions">
              <Button
                variant="danger"
                disabled={busy !== null}
                title="Delete every unreachable or destroyed box from the inventory in one go. Servers created at a cloud provider are not deleted there."
                onClick={() => void cleanupAllStale(rows.filter(canCleanUp))}
              >
                Clean up all stale ({rows.filter(canCleanUp).length})
              </Button>
            </div>
          )}
          <table className="inventory inventory-boxes">
            <thead>
              <tr>
                <th scope="col">Name</th>
                <th scope="col">IP</th>
                <th scope="col">SSH</th>
                <th scope="col">Status</th>
                <th scope="col">Host key</th>
                <th aria-label="actions" scope="col" />
              </tr>
            </thead>
            <tbody>
              {rows.map((v) => (
                <tr
                  key={v.id}
                  className="box-row"
                  onClick={(e) => {
                    if ((e.target as HTMLElement).closest('button, a, input')) return
                    setSelectedId(v.id)
                  }}
                >
                  <td>
                    <button
                      type="button"
                      className="box-link"
                      title={`Open the page for ${v.name}`}
                      onClick={() => setSelectedId(v.id)}
                    >
                      {v.name}
                    </button>
                  </td>
                  <td>{v.ip}</td>
                  <td>
                    {v.ssh_user}@{v.ip}:{v.ssh_port}
                  </td>
                  <td>
                    <Badge
                      tone={statusTone(v.status)}
                    >
                      {v.status}
                    </Badge>
                  </td>
                  <td className="mono">{v.host_key_fp ? v.host_key_fp.slice(0, 20) + '…' : '—'}</td>
                  <td>
                    <div className="actions">
                      {onOpenShell && v.status !== 'destroyed' && (
                        <Button
                          size="sm"
                          variant="primary"
                          disabled={busy !== null}
                          title={`Open a shell on ${v.name} in the Terminal`}
                          onClick={() => onOpenShell(v.id, 'sh', v.name)}
                        >
                          Shell
                        </Button>
                      )}
                      <Button
                        size="sm"
                        disabled={busy !== null}
                        title="Check that this box is reachable over SSH and refresh its host key"
                        onClick={() =>
                          act(`probe-${v.id}`, async () => {
                            await api.invoke('vps.probe', { vps_id: v.id })
                            await refresh()
                            setNotice(`probed ${v.name}`)
                          })
                        }
                      >
                        Test connection
                      </Button>
                      <Button
                        size="sm"
                        disabled={busy !== null || !canHarden(v)}
                        title={canHarden(v) ? 'Show what hardening would change, without applying it' : HARDEN_WHY_NOT()}
                        onClick={() => void harden(v, true)}
                      >
                        Dry-run harden
                      </Button>
                      <Button
                        size="sm"
                        disabled={busy !== null || !canHarden(v)}
                        title={canHarden(v) ? 'Apply hardening: lock down SSH, create the deploy user, disable root login' : HARDEN_WHY_NOT()}
                        onClick={() => setHardenModalVps(v)}
                      >
                        Harden
                      </Button>
                      <Button
                        size="sm"
                        disabled={busy !== null}
                        title="Write an ~/.ssh/config.d entry (and key file) so plain ssh/VS Code Remote-SSH work for this host"
                        onClick={() =>
                          act(`profile-${v.id}`, async () => {
                            const out = await api.invoke('vps.profile.write', { vps_id: v.id })
                            setNotice(`ssh profile written: ${(out.host as string) ?? `remotease-${v.name}`}`)
                          })
                        }
                      >
                        Add to my SSH config
                      </Button>
                      {canDestroyAtProvider(v) && (
                        <Button
                          size="sm"
                          variant="danger"
                          disabled={busy !== null}
                          title={`Delete this server at ${v.provider} and stop its billing (asks you to approve first)`}
                          onClick={() => {
                            setDestroyTyped('')
                            setDestroyVps(v)
                          }}
                        >
                          Destroy server
                        </Button>
                      )}
                      <Button
                        size="sm"
                        variant="ghost"
                        disabled={busy !== null}
                        title={
                          canCleanUp(v)
                            ? 'Delete this box from the inventory'
                            : 'Remove this box from RemotEase (the server itself is not touched)'
                        }
                        onClick={() => setConfirmCleanup(v)}
                      >
                        {canDestroyAtProvider(v) ? 'Forget' : 'Clean up'}
                      </Button>
                    </div>
                  </td>
                </tr>
              ))}
            </tbody>
          </table>
        </Card>
      )}
      {hardenModalVps && (
        <RecipeRunModal
          open={true}
          onClose={() => {
            setHardenModalVps(null)
            void refresh()
          }}
          title={`Harden ${hardenModalVps.name}`}
          runLabel={`Harden ${hardenModalVps.name}`}
          intro={
            <p>
              Hardening makes this box safer to leave on the internet. Pressing{' '}
              <strong>Harden</strong> starts it now: it creates a <code>deploy</code>{' '}
              user with a fresh key, turns on the firewall, installs fail2ban and
              automatic security updates, then checks that it can sign in as{' '}
              <code>deploy</code>. Only after you approve the last step does it switch
              off root and password login.
            </p>
          }
          warning={
            <>
              <strong>Firewall:</strong> only SSH (port {hardenModalVps.ssh_port}) stays
              open and every other incoming connection is blocked. If this box serves a
              website or anything else, it stops being reachable from outside until you
              open those ports.
            </>
          }
          storageKey={`harden:${hardenModalVps.id}`}
          submit={() =>
            api.invoke('vps.harden', { vps_id: hardenModalVps.id, dry_run: false })
              .then((r) => r.job_id as number)
          }
          preview={() =>
            api.invoke('vps.harden', { vps_id: hardenModalVps.id, dry_run: true })
              .then((r) => r.job_id as number)
          }
          onViewFullLog={onOpenJob}
        />
      )}

      {destroyVps && (
        <Dialog label="Destroy server" onClose={() => setDestroyVps(null)}>
          <h3>Destroy {destroyVps.name} at {destroyVps.provider}</h3>
          <p>
            This permanently deletes the server at {destroyVps.provider} — the machine,
            its disk and everything on it — and stops its billing. It cannot be undone.
          </p>
          <p>
            Nothing happens yet: this submits a job that waits for your approval before
            it deletes anything.
          </p>
          {providers && providers.find((p) => p.id === destroyVps.provider)?.linked === false && (
            <p className="approval-banner" role="alert">
              <span>
                {destroyVps.provider} is not linked, so RemotEase can’t delete this server.
                Link it on the Marketplace page first, or delete the server in{' '}
                {destroyVps.provider}’s console.
              </span>
            </p>
          )}
          <Input
            label={`Type “${destroyVps.name}” to confirm`}
            value={destroyTyped}
            autoComplete="off"
            onChange={(e) => setDestroyTyped(e.target.value)}
          />
          <div className="actions">
            <Button
              variant="danger"
              disabled={
                busy !== null ||
                destroyTyped.trim() !== destroyVps.name ||
                providers?.find((p) => p.id === destroyVps.provider)?.linked === false
              }
              title="Submit the destroy job; it still waits for your approval before deleting"
              onClick={() => void destroy(destroyVps)}
            >
              Destroy server
            </Button>
            <Button
              disabled={busy !== null}
              title="Close this dialog without destroying anything"
              onClick={() => setDestroyVps(null)}
            >
              Cancel
            </Button>
          </div>
        </Dialog>
      )}

      {confirmCleanup && (
        <Dialog label="Confirm clean up" onClose={() => setConfirmCleanup(null)}>
          <h3>Clean up {confirmCleanup.name}</h3>
          <p>
            Deletes this box from the inventory and erases its stored
            credentials.{' '}
            {confirmCleanup.status === 'unreachable'
              ? 'If it answers one more check first, it is restored instead of deleted.'
              : confirmCleanup.status === 'destroyed'
                ? 'The box itself was already deprovisioned.'
                : 'This box is not marked unreachable, so it will be removed without a re-check. The server itself is not touched, but RemotEase forgets it and its credentials.'}
          </p>
          {stillBilledAtProvider(confirmCleanup) && (
            <p className="approval-banner" role="alert">
              <span>
                <strong>This does not delete the server.</strong> It was created
                at {confirmCleanup.provider} and keeps running there — and
                billing you — until you delete it in {confirmCleanup.provider}’s
                console. Once it is cleaned up here, RemotEase no longer has the
                login or the provider record needed to do that for you.
                {canDestroyAtProvider(confirmCleanup) &&
                  ' To delete the server and stop billing, cancel and use Destroy server instead.'}
              </span>
            </p>
          )}
          <div className="actions">
            <Button
              variant="danger"
              disabled={busy !== null}
              title="Delete this inventory row"
              onClick={() => void cleanup(confirmCleanup)}
            >
              Confirm clean up
            </Button>
            <Button
              disabled={busy !== null}
              title="Close this dialog without cleaning up"
              onClick={() => setConfirmCleanup(null)}
            >
              Cancel
            </Button>
          </div>
        </Dialog>
      )}
    </div>
  )
}
