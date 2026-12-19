import { JobTrackerProvider } from '../jobTracker'
import { render, screen, waitFor, within } from '@testing-library/react'
import userEvent from '@testing-library/user-event'
import { beforeEach, describe, expect, it, vi } from 'vitest'
import { seedToken } from '../test/mocks'
import { Vms } from './Vms'

const DETECT = {
  available: true,
  qemu_bin: '/usr/bin/qemu-system-x86_64',
  qemu_img_bin: '/usr/bin/qemu-img',
  accel: 'kvm',
  arch: 'x86_64',
  defaults: {
    name: 'desktop',
    cpus: 2,
    memory_mb: 2048,
    disk_gb: 8,
    image_url: 'https://tinycorelinux.net/16.x/x86_64/release/TinyCorePure64-16.2.iso',
    image_sha256: 'ab'.repeat(32),
    image_kind: 'iso',
  },
  images: [
    { id: 'tinycore-desktop', arch: 'x86_64', kind: 'iso', boot: 'gui', label: 'TinyCore Pure64 16.2', size_mb: 42 },
    { id: 'alpine-virt-x86_64', arch: 'x86_64', kind: 'iso', boot: 'console', label: 'Alpine virt 3.24.2', size_mb: 55 },
    { id: 'void-xfce-x86_64', arch: 'x86_64', kind: 'iso', boot: 'gui', label: 'Void Linux live XFCE 20250202', size_mb: 950 },
    { id: 'alpine-virt-aarch64', arch: 'aarch64', kind: 'iso', boot: 'console', label: 'Alpine virt 3.24.2', size_mb: 55 },
    { id: 'void-xfce-aarch64', arch: 'aarch64', kind: 'iso', boot: 'gui', label: 'Void Linux live XFCE 20250202', size_mb: 950 },
  ],
  hint: null,
}

const VM = {
  name: 'desktop',
  state: 'running',
  cpus: 2,
  memory_mb: 2048,
  disk_gb: 8,
  image_kind: 'iso',
  image_sha256: 'ab'.repeat(32),
  vnc_display: 0,
  vnc_port: 5900,
  ssh_port: 45678,
  created_at: 1_700_000_000,
}

function json(value: unknown, status = 200) {
  return new Response(JSON.stringify(value), {
    status,
    headers: { 'content-type': 'application/json' },
  })
}

// vps.list fixture: one loopback (onboarded local VM) row and one
// cloud row — 203.0.113.x is TEST-NET-3, safe as an obviously-fake
// cloud IP in a fixture.
const VPS_ROWS = [
  {
    id: 101,
    name: 'imported-local',
    provider: null,
    ip: '127.0.0.1',
    ssh_port: 2222,
    ssh_user: 'vboxuser',
    key_ref: null,
    password_ref: 'secret:101',
    host_key_fp: 'fp101',
    status: 'reachable',
  },
  {
    id: 102,
    name: 'cloud-box',
    provider: 'digitalocean',
    ip: '203.0.113.5',
    ssh_port: 22,
    ssh_user: 'root',
    key_ref: 'ssh_key:102',
    password_ref: null,
    host_key_fp: 'fp102',
    status: 'reachable',
  },
]

function mockLocalvm(
  vms: unknown[] = [VM],
  detect: unknown = DETECT,
  vpsRows: unknown[] = VPS_ROWS,
  unmanaged: unknown[] = [],
) {
  const fn = vi.fn(async (input: RequestInfo | URL, _init?: RequestInit) => {
    const url = typeof input === 'string' ? input : input.toString()
    const cap = url.replace('/api/cap/', '')
    switch (cap) {
      case 'localvm.detect':
        return json(detect)
      case 'localvm.list':
        return json({ vms })
      case 'vps.list':
        return json({ vps: vpsRows })
      case 'localvm.deploy':
        return json({ job_id: 21 })
      case 'localvm.destroy':
        return json({ job_id: 22 })
      case 'localvm.start':
      case 'localvm.stop':
        return json({ name: 'desktop', state: 'running' })
      case 'localvm.console':
        return json({
          vnc_host: '127.0.0.1',
          vnc_port: 5900,
          vnc_url: 'vnc://127.0.0.1:5900',
          vnc_password: 'vncpass1',
          ws_url: '/ws/localvm/desktop/vnc',
          ssh_port: 45678,
          ssh_hint: 'ssh -p 45678 <user>@127.0.0.1',
          state: 'running',
        })
      case 'localvm.discover':
        return json({ unmanaged })
      case 'localvm.adopt':
        return json({ name: 'mystery', pid: 4242, origin: 'adopted' })
      case 'localvm.cleanup':
        return json({ name: 'desktop', cleaned_up: true })
      default:
        return json({ code: 'not_found' }, 404)
    }
  })
  vi.stubGlobal('fetch', fn)
  return fn
}

function capCalls(fetchMock: ReturnType<typeof mockLocalvm>, cap: string) {
  return fetchMock.mock.calls.filter(
    ([url]) => String(url) === `/api/cap/${cap}`,
  )
}

describe('Vms', () => {
  beforeEach(() => {
    seedToken()
  })

  it('offers one-click deploy and submits an empty (defaults) deploy', async () => {
    const fetchMock = mockLocalvm()
    const onOpenJob = vi.fn()
    render(
      <JobTrackerProvider onOpenJob={onOpenJob}>
        <Vms onOpenJob={onOpenJob} />
      </JobTrackerProvider>,
    )

    const deployBtn = await screen.findByRole('button', { name: 'Deploy VM' })
    expect(deployBtn).toBeEnabled()
    await userEvent.click(deployBtn)

    await waitFor(() => expect(capCalls(fetchMock, 'localvm.deploy')).toHaveLength(1))
    const body = JSON.parse(
      (capCalls(fetchMock, 'localvm.deploy')[0][1] as RequestInit).body as string,
    ) as { input: Record<string, unknown> }
    expect(body.input).toEqual({})
    expect(await screen.findByText(/Deploying the VM/)).toBeInTheDocument()
    await userEvent.click(screen.getByRole('button', { name: /^job #21/ }))
    expect(onOpenJob).toHaveBeenCalledWith(21)
  })

  it('shows the empty state when no VMs exist', async () => {
    mockLocalvm([])
    render(<Vms />)
    await screen.findByText('No VMs yet')
  })

  it('disables deploy when no hypervisor is present', async () => {
    mockLocalvm([], { ...DETECT, available: false, qemu_bin: null, hint: 'install qemu' })
    render(<Vms />)
    await screen.findByText('install qemu')
    expect(screen.getByRole('button', { name: 'Deploy VM' })).toBeDisabled()
  })

  it('shows a copyable fix command when one is known for this host', async () => {
    Object.assign(navigator, { clipboard: { writeText: vi.fn() } })
    mockLocalvm([], {
      ...DETECT,
      available: false,
      qemu_bin: null,
      hint: 'QEMU not found — install qemu-system + qemu-img to deploy local VMs',
      fix_command: 'brew install qemu',
    })
    render(<Vms />)
    await screen.findByText('brew install qemu')
    await userEvent.click(screen.getByRole('button', { name: 'copy' }))
    expect(navigator.clipboard.writeText).toHaveBeenCalledWith('brew install qemu')
  })

  it('shows no fix command when none is known for this host', async () => {
    mockLocalvm([], { ...DETECT, available: false, qemu_bin: null, hint: 'install qemu', fix_command: null })
    render(<Vms />)
    await screen.findByText('install qemu')
    expect(screen.queryByRole('button', { name: 'copy' })).not.toBeInTheDocument()
  })

  it('lists a running VM and submits the gated destroy job', async () => {
    const fetchMock = mockLocalvm()
    render(
      <JobTrackerProvider onOpenJob={vi.fn()}>
        <Vms />
      </JobTrackerProvider>,
    )

    await screen.findByText('desktop')
    expect(screen.getByText('running')).toBeInTheDocument()
    await userEvent.click(screen.getByRole('button', { name: 'Destroy' }))
    await waitFor(() =>
      expect(capCalls(fetchMock, 'localvm.destroy')).toHaveLength(1),
    )
    expect(await screen.findByText(/Destroying /)).toBeInTheDocument()
  })

  it('advanced panel only offers images matching the detected host arch', async () => {
    const fetchMock = mockLocalvm()
    render(<Vms />)
    await userEvent.click(await screen.findByRole('button', { name: 'Advanced' }))
    const select = await screen.findByRole('combobox', { name: 'Image' })
    const options = within(select).getAllByRole('option')
    const values = options.map((o) => o.textContent)
    expect(values.some((v) => v?.includes('TinyCore'))).toBe(true)
    expect(values.some((v) => v?.includes('Void'))).toBe(true)
    expect(values.some((v) => v?.includes('alpine-virt-aarch64'))).toBe(false)

    await userEvent.selectOptions(select, 'void-xfce-x86_64')
    await userEvent.click(
      screen.getByRole('button', { name: 'Deploy with these settings' }),
    )
    await waitFor(() =>
      expect(capCalls(fetchMock, 'localvm.deploy')).toHaveLength(1),
    )
    const body = JSON.parse(
      (capCalls(fetchMock, 'localvm.deploy')[0][1] as RequestInit).body as string,
    ) as { input: Record<string, unknown> }
    expect(body.input.image).toBe('void-xfce-x86_64')
    expect(body.input.image_url).toBeUndefined()
  })

  it('shows console endpoints without opening RFB by default', async () => {
    mockLocalvm()
    render(<Vms />)
    const consoleBtn = await screen.findByRole('button', { name: 'Console' })
    // RFB loads dynamically — in tests it just mounts the pane.
    await userEvent.click(consoleBtn)
    await screen.findByTestId('vm-console')
    await screen.findByText(/vnc:\/\/127\.0\.0\.1:5900/)
  })

  it('lists an onboarded loopback vps row as a local VM, hiding a cloud row', async () => {
    mockLocalvm() // extended to also route vps.list
    render(<Vms />)
    expect(await screen.findByText('desktop')).toBeInTheDocument() // existing localvm.list row
    expect(await screen.findByText(/onboarded local vms/i)).toBeInTheDocument()
    expect(screen.getByText(/127\.0\.0\.1/)).toBeInTheDocument()
    expect(screen.queryByText(/203\.0\.113/)).not.toBeInTheDocument() // the cloud-IP row must not appear
  })

  it('shows a discovered unmanaged process with a working Adopt button', async () => {
    const fetchMock = mockLocalvm([VM], DETECT, VPS_ROWS, [
      { pid: 4242, hypervisor: 'qemu', name: 'mystery', cpus: 2, memory_mb: 1024, disk_path: null, ssh_port: null },
    ])
    vi.spyOn(window, 'prompt').mockReturnValue('mystery')
    render(<Vms />)

    expect(await screen.findByText(/unmanaged/i)).toBeInTheDocument()
    expect(screen.getByText('4242')).toBeInTheDocument()
    await userEvent.click(screen.getByRole('button', { name: /adopt/i }))

    await waitFor(() => expect(capCalls(fetchMock, 'localvm.adopt')).toHaveLength(1))
    const body = JSON.parse(
      (capCalls(fetchMock, 'localvm.adopt')[0][1] as RequestInit).body as string,
    ) as { input: Record<string, unknown> }
    expect(body.input).toEqual({ pid: 4242, name: 'mystery' })
  })

  it('labels a discovered VMware Fusion guest', async () => {
    mockLocalvm([VM], DETECT, VPS_ROWS, [
      { pid: 1615, hypervisor: 'vmware_fusion', name: 'Ubuntu 64-bit Arm', cpus: null, memory_mb: null, disk_path: null, ssh_port: null },
    ])
    render(<Vms />)

    expect(await screen.findByText('Ubuntu 64-bit Arm')).toBeInTheDocument()
    expect(screen.getByText('VMware Fusion')).toBeInTheDocument()
  })

  it('offers Clean up only on a stopped VM', async () => {
    const fetchMock = mockLocalvm([{ ...VM, state: 'stopped' }])
    render(<Vms />)
    await screen.findByText('desktop')
    await userEvent.click(screen.getByRole('button', { name: 'Clean up' }))
    await waitFor(() => expect(capCalls(fetchMock, 'localvm.cleanup')).toHaveLength(1))
  })

  it('manage in fleet calls the handoff callback with the box id', async () => {
    const onManageInFleet = vi.fn()
    mockLocalvm()
    render(<Vms onManageInFleet={onManageInFleet} />)
    await userEvent.click(await screen.findByRole('button', { name: /manage in fleet/i }))
    expect(onManageInFleet).toHaveBeenCalledWith(expect.any(Number))
  })
})
