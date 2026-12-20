import { useCallback, useEffect, useRef, useState } from 'react'
import { JobRowStatus, useJobTracker } from '../jobTracker'
import {
  ApiError,
  api,
  type LocalVm,
  type LocalVmConsole,
  type LocalVmDeployInput,
  type LocalVmDetect,
  type UnmanagedVm,
  type VpsRow,
  errorText,
} from '../api'
import { Badge, Button, Card, EmptyState, ErrorNote, Input, PageHeader } from '../ui'

interface VmsProps {
  /** Open the job view for a job just submitted (deploy/destroy). */
  onOpenJob?: (jobId: number) => void
  /** Hand off to the Fleet page with this box pre-selected. */
  onManageInFleet?: (vpsId: number) => void
}

function stateTone(state: string): 'ok' | 'err' | 'muted' {
  if (state === 'running') return 'ok'
  if (state === 'stopped') return 'muted'
  return 'muted'
}

/** A `vps` row with a loopback IP can only be a port-forwarded local VM
 * (VirtualBox/VMware/bare QEMU) — a real cloud box is never reachable at
 * 127.0.0.1/::1 from this machine. There is no dedicated "local" flag on
 * the row (Import.tsx leaves `provider` null for both its auth paths), so
 * this is the only structural signal available. */
function isLocalVpsRow(v: VpsRow): boolean {
  return v.ip === '127.0.0.1' || v.ip === '::1'
}

/** Local VMs — one-click GUI VMs on this host. `localvm.detect` reports
 * the hypervisor and the predefined spec; `localvm.deploy` runs as a
 * durable job; the console is a noVNC session proxied over
 * `/ws/localvm/<name>/vnc` (dynamically imported so the RFB bundle only
 * loads when a console actually opens). `localvm.destroy` submits the
 * approval-gated teardown job. */
export function Vms({ onManageInFleet }: VmsProps) {
  const [detect, setDetect] = useState<LocalVmDetect | null>(null)
  const [vms, setVms] = useState<LocalVm[] | null>(null)
  const [unmanaged, setUnmanaged] = useState<UnmanagedVm[]>([])
  const [onboardedLocal, setOnboardedLocal] = useState<VpsRow[] | null>(null)
  const [error, setError] = useState<string | null>(null)
  const [notice, setNotice] = useState<string | null>(null)
  const { track } = useJobTracker()
  const [busy, setBusy] = useState(false)
  const [showAdvanced, setShowAdvanced] = useState(false)
  const [consoleFor, setConsoleFor] = useState<string | null>(null)
  const [form, setForm] = useState<LocalVmDeployInput>({})

  const refresh = useCallback(async () => {
    const [d, list, allVps, discovered] = await Promise.all([
      api.localvmDetect(),
      api.localvmList(),
      api.listVps(),
      api.localvmDiscover(),
    ])
    setDetect(d)
    setVms(list)
    setOnboardedLocal(allVps.filter(isLocalVpsRow))
    setUnmanaged(discovered)
    // Seed the form's advanced fields from the server's predefined spec
    // so the user edits real defaults, not guesses.
    setForm((f) =>
      f.name !== undefined || f.image_url !== undefined
        ? f
        : { ...d.defaults },
    )
  }, [])

  useEffect(() => {
    ;(async () => {
      try {
        await refresh()
        setError(null)
      } catch (e) {
        setError(e instanceof ApiError ? e.message : 'could not load VMs')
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
      await refresh()
    } catch (e) {
      fail(e)
    } finally {
      setBusy(false)
    }
  }

  const deploy = (input: LocalVmDeployInput) =>
    guard(async () => {
      const id = await api.localvmDeploy(input)
      track(id, {
        key: 'vms:deploy',
        label: 'Deploying the VM',
        onSettled: () => void refresh().catch(() => {}),
      })
    })

  async function copyFixCommand(command: string) {
    if (!navigator.clipboard) return
    try {
      await navigator.clipboard.writeText(command)
    } catch {
      // clipboard unavailable — the command stays visible for manual copy
    }
  }

  const start = (vm: LocalVm) =>
    guard(async () => {
      await api.localvmStart(vm.name)
      setNotice(`started ${vm.name}`)
    })

  const stop = (vm: LocalVm, force: boolean) =>
    guard(async () => {
      await api.localvmStop(vm.name, force)
      setNotice(
        force ? `force-stopped ${vm.name}` : `sent power-down to ${vm.name}`,
      )
    })

  const destroy = (vm: LocalVm) =>
    guard(async () => {
      const id = await api.localvmDestroy(vm.name)
      track(id, {
        key: `vms:${vm.name}`,
        label: `Destroying ${vm.name}`,
        onSettled: () => void refresh().catch(() => {}),
      })
    })

  const cleanup = (vm: LocalVm) =>
    guard(async () => {
      await api.localvmCleanup(vm.name)
      setNotice(`cleaned up ${vm.name}`)
    })

  const adopt = (found: UnmanagedVm) =>
    guard(async () => {
      const name = window.prompt(
        'Name for this VM',
        found.name ?? `vm-${found.pid}`,
      )
      if (!name) return
      await api.localvmAdopt(found.pid, name)
      setNotice(`adopted pid ${found.pid} as ${name}`)
    })

  const deployable = detect?.available === true

  return (
    <div className="stack">
      <PageHeader
        title="Local VMs"
        subtitle="Little machines that live on this computer."
        actions={
          <Button disabled={busy} title="Reload the local VM list and hypervisor status" onClick={() => void guard(refresh)}>
            Refresh
          </Button>
        }
      />
      <p className="notice lede">
        Lightweight graphical VMs on this machine — QEMU under the hood,
        display over a loopback VNC console.
      </p>
      {notice && (
        <p className="notice" role="status">
          {notice}
        </p>
      )}
      {error && (
        <ErrorNote message={error} onDismiss={() => setError(null)} />
      )}

      <Card title="Deploy" collapsible storageKey="vms-deploy">
        {detect === null ? (
          <p className="notice">Checking for a hypervisor…</p>
        ) : (
          <>
            {detect.hint && <p className="notice">{detect.hint}</p>}
            {detect.fix_command && (
              <p className="notice">
                <code>{detect.fix_command}</code>
                {navigator.clipboard && (
                  <Button
                    variant="ghost"
                    size="sm"
                    title="Copy the install command to the clipboard"
                    onClick={() => void copyFixCommand(detect.fix_command!)}
                  >
                    copy
                  </Button>
                )}
              </p>
            )}
            <div className="actions">
              <Button
                variant="primary"
                disabled={busy || !deployable}
                title="Deploy a VM with the default spec"
                onClick={() => void deploy({})}
              >
                Deploy VM
              </Button>
              <Button
                variant="ghost"
                size="sm"
                title="Show or hide CPU/RAM/disk/image settings before deploying"
                onClick={() => setShowAdvanced((s) => !s)}
              >
                {showAdvanced ? 'Hide advanced' : 'Advanced'}
              </Button>
            </div>
            <JobRowStatus rowKey="vms:deploy" />
            {deployable && (
              <p className="notice">
                Default: TinyCore desktop — {detect.defaults.cpus} vCPU,{' '}
                {detect.defaults.memory_mb} MiB RAM, {detect.defaults.disk_gb}{' '}
                GiB disk, {detect.accel} accel.
              </p>
            )}
            {showAdvanced && (
              <div className="vm-advanced">
                <Input
                  label="Name"
                  value={form.name ?? ''}
                  onChange={(e) =>
                    setForm((f) => ({ ...f, name: e.target.value }))
                  }
                  hint="^[a-z0-9][a-z0-9-]{0,31}$"
                />
                <Input
                  label="vCPUs"
                  type="number"
                  value={form.cpus ?? ''}
                  onChange={(e) =>
                    setForm((f) => ({ ...f, cpus: Number(e.target.value) }))
                  }
                />
                <Input
                  label="RAM (MiB)"
                  type="number"
                  value={form.memory_mb ?? ''}
                  onChange={(e) =>
                    setForm((f) => ({
                      ...f,
                      memory_mb: Number(e.target.value),
                    }))
                  }
                />
                <Input
                  label="Disk (GiB)"
                  type="number"
                  value={form.disk_gb ?? ''}
                  onChange={(e) =>
                    setForm((f) => ({ ...f, disk_gb: Number(e.target.value) }))
                  }
                />
                <div className="ui-field">
                  <label className="ui-field-label" htmlFor="vm-image-select">
                    Image
                  </label>
                  <select
                    id="vm-image-select"
                    className="ui-field-input"
                    value={form.image ?? ''}
                    onChange={(e) => {
                      const id = e.target.value
                      setForm((f) => ({
                        ...f,
                        image: id || undefined,
                        image_url: undefined,
                        image_sha256: undefined,
                      }))
                    }}
                  >
                    <option value="">Default for this host</option>
                    {(detect?.images ?? [])
                      .filter((img) => img.arch === detect?.arch)
                      .map((img) => (
                        <option key={img.id} value={img.id}>
                          {img.label} ({img.boot}, {img.size_mb} MB)
                        </option>
                      ))}
                  </select>
                </div>
                <Input
                  label="Image URL (https)"
                  value={form.image_url ?? ''}
                  onChange={(e) =>
                    setForm((f) => ({
                      ...f,
                      image_url: e.target.value,
                      image: undefined,
                    }))
                  }
                />
                <Button
                  disabled={busy || !deployable}
                  title="Deploy a VM with the settings above"
                  onClick={() => void deploy(form)}
                >
                  Deploy with these settings
                </Button>
              </div>
            )}
          </>
        )}
      </Card>

      {vms === null ? (
        <p className="notice loading" role="status">Loading VMs…</p>
      ) : vms.length === 0 ? (
        <EmptyState
          title="No VMs yet"
          hint="Deploy one above — a working GUI desktop in about a minute."
          action={
            <Button
              variant="primary"
              disabled={busy || !deployable}
              title={deployable ? 'Deploy a VM with the default spec' : 'Install QEMU first (see the notice above)'}
              onClick={() => void deploy({})}
            >
              Create my first VM
            </Button>
          }
        />
      ) : (
        <Card title="Your VMs" collapsible storageKey="vms-list">
          <table className="inventory localvms">
            <thead>
              <tr>
                <th scope="col">Name</th>
                <th scope="col">State</th>
                <th scope="col">Spec</th>
                <th aria-label="actions" scope="col" />
              </tr>
            </thead>
            <tbody>
              {vms.map((vm) => (
                <tr key={vm.name}>
                  <td>
                    <span className="tool-cell">
                      <span className="avatar" aria-hidden="true">{vm.name.charAt(0).toUpperCase()}</span>
                      <span>{vm.name}</span>
                    </span>
                  </td>
                  <td>
                    <Badge tone={stateTone(vm.state)}>{vm.state}</Badge>
                  </td>
                  <td className="notice">
                    {vm.cpus} vCPU · {vm.memory_mb} MiB · {vm.disk_gb} GiB
                  </td>
                  <td>
                    <div className="actions">
                      {vm.state === 'running' && (
                        <Button
                          size="sm"
                          title={consoleFor === vm.name ? 'Hide the VNC console' : 'Open the VNC console for this VM'}
                          onClick={() =>
                            setConsoleFor((c) =>
                              c === vm.name ? null : vm.name,
                            )
                          }
                        >
                          {consoleFor === vm.name ? 'Hide console' : 'Console'}
                        </Button>
                      )}
                      {vm.state === 'stopped' && (
                        <Button
                          size="sm"
                          disabled={busy}
                          title="Start this VM"
                          onClick={() => void start(vm)}
                        >
                          Start
                        </Button>
                      )}
                      {vm.state === 'running' && (
                        <>
                          <Button
                            size="sm"
                            variant="ghost"
                            disabled={busy}
                            title="Send a graceful power-down to this VM"
                            onClick={() => void stop(vm, false)}
                          >
                            Stop
                          </Button>
                          <Button
                            size="sm"
                            variant="ghost"
                            disabled={busy}
                            title="Force-stop this VM immediately"
                            onClick={() => void stop(vm, true)}
                          >
                            Force stop
                          </Button>
                        </>
                      )}
                      <Button
                        size="sm"
                        variant="ghost"
                        disabled={busy}
                        title="Destroy this VM and its disk (parks for approval before deleting anything)"
                        onClick={() => void destroy(vm)}
                      >
                        Destroy
                      </Button>
                      <Button
                        size="sm"
                        variant="ghost"
                        disabled={busy || vm.state !== 'stopped'}
                        title={
                          vm.state === 'stopped'
                            ? 'Delete this VM’s record and state (it is already stopped)'
                            : 'Stop this VM before cleaning it up'
                        }
                        onClick={() => void cleanup(vm)}
                      >
                        Clean up
                      </Button>
                    </div>
                    <JobRowStatus rowKey={`vms:${vm.name}`} />
                  </td>
                </tr>
              ))}
            </tbody>
          </table>
        </Card>
      )}

      {onboardedLocal && onboardedLocal.length > 0 && (
        <Card>
          <h3>Onboarded local VMs</h3>
          <p className="notice">
            VMs from another hypervisor (VirtualBox, VMware Fusion, a
            hand-run QEMU guest) brought under management via Import.
          </p>
          <table className="inventory">
            <thead>
              <tr>
                <th scope="col">Name</th>
                <th scope="col">Address</th>
                <th scope="col">Status</th>
                <th aria-label="actions" scope="col" />
              </tr>
            </thead>
            <tbody>
              {onboardedLocal.map((v) => (
                <tr key={v.id}>
                  <td>{v.name}</td>
                  <td>
                    {v.ssh_user}@{v.ip}:{v.ssh_port}
                  </td>
                  <td>
                    <Badge tone={v.status === 'reachable' ? 'ok' : 'muted'}>
                      {v.status}
                    </Badge>
                  </td>
                  <td>
                    <Button
                      size="sm"
                      title="Open this box on the Fleet page to manage its agent CLIs and GH Actions runner"
                      onClick={() => onManageInFleet?.(v.id)}
                    >
                      Manage in Fleet
                    </Button>
                  </td>
                </tr>
              ))}
            </tbody>
          </table>
        </Card>
      )}

      {unmanaged.length > 0 && (
        <Card>
          <h3>Unmanaged</h3>
          <p className="notice">
            QEMU and VMware Fusion VMs running on this machine that RemotEase
            didn't launch. Adopt one to start tracking it — Start and Console
            aren't available for an adopted VM, since its original image and
            VNC setup aren't known.
          </p>
          <table className="inventory">
            <thead>
              <tr>
                <th scope="col">PID</th>
                <th scope="col">Name</th>
                <th scope="col">Hypervisor</th>
                <th scope="col">Spec</th>
                <th aria-label="actions" scope="col" />
              </tr>
            </thead>
            <tbody>
              {unmanaged.map((found) => (
                <tr key={found.pid}>
                  <td>{found.pid}</td>
                  <td>{found.name ?? '—'}</td>
                  <td>{found.hypervisor === 'vmware_fusion' ? 'VMware Fusion' : 'QEMU'}</td>
                  <td className="notice">
                    {found.cpus ?? '?'} vCPU · {found.memory_mb ?? '?'} MiB
                  </td>
                  <td>
                    <Button
                      size="sm"
                      disabled={busy}
                      title="Start tracking this process as a VM (Start/Console won't be available)"
                      onClick={() => void adopt(found)}
                    >
                      Adopt
                    </Button>
                  </td>
                </tr>
              ))}
            </tbody>
          </table>
        </Card>
      )}

      {consoleFor && (
        <VmConsole name={consoleFor} onClose={() => setConsoleFor(null)} />
      )}
    </div>
  )
}

/** The in-browser VNC console for one running VM — noVNC's RFB client
 * over the platform's ticket-authed `/ws/localvm/<name>/vnc` proxy,
 * plus the native-viewer/SSH endpoints for anyone who'd rather use a
 * real client. */
function VmConsole({ name, onClose }: { name: string; onClose(): void }) {
  const hostRef = useRef<HTMLDivElement | null>(null)
  const rfbRef = useRef<{ disconnect(): void } | null>(null)
  const [status, setStatus] = useState('connecting…')
  const [info, setInfo] = useState<LocalVmConsole | null>(null)

  useEffect(() => {
    let cancelled = false
    ;(async () => {
      // The console info carries the VNC-auth password the RFB client
      // needs, plus the endpoint hints shown below the console.
      let consoleInfo: LocalVmConsole | null = null
      try {
        consoleInfo = await api.localvmConsole(name)
        if (!cancelled) setInfo(consoleInfo)
      } catch {
        /* no info — status below still reports the console attempt */
      }
      try {
        const url = await api.localvmVncUrl(name)
        if (cancelled || !hostRef.current) return
        const { default: RFB } = await import('@novnc/novnc')
        if (cancelled || !hostRef.current) return
        const rfb = new RFB(hostRef.current, url, {
          shared: true,
          wsProtocols: ['binary'],
          // The VM's VNC listener requires VNC-auth; the password only
          // ever travels through the token-authed API + this WS proxy.
          credentials: consoleInfo?.vnc_password
            ? { password: consoleInfo.vnc_password }
            : {},
        })
        rfb.scaleViewport = true
        rfb.addEventListener('connect', () => setStatus('connected'))
        rfb.addEventListener('disconnect', () => setStatus('disconnected'))
        rfb.addEventListener('securityfailure', () =>
          setStatus('security failure'),
        )
        rfbRef.current = rfb
      } catch (e) {
        if (!cancelled)
          setStatus(
            `console failed: ${e instanceof Error ? e.message : String(e)}`,
          )
      }
    })()
    return () => {
      cancelled = true
      rfbRef.current?.disconnect()
      rfbRef.current = null
    }
  }, [name])

  return (
    <Card
      title={`Console — ${name}`}
      actions={
        <div className="actions">
          <Badge tone="muted">{status}</Badge>
          <Button variant="ghost" size="sm" title="Close the console" onClick={onClose}>
            Close
          </Button>
        </div>
      }
    >
      <div ref={hostRef} className="vm-console" data-testid="vm-console" />
      {info && (
        <p className="notice">
          Native viewer: <span className="mono">{info.vnc_url}</span>
          {' · '}VNC password:{' '}
          <span className="mono">{info.vnc_password || '—'}</span>
          {' · '}SSH: <span className="mono">{info.ssh_hint}</span>
        </p>
      )}
    </Card>
  )
}
