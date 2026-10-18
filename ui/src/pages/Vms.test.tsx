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

function mockLocalvm(vms: unknown[] = [VM], detect: unknown = DETECT) {
  const fn = vi.fn(async (input: RequestInfo | URL, _init?: RequestInit) => {
    const url = typeof input === 'string' ? input : input.toString()
    const cap = url.replace('/api/cap/', '')
    switch (cap) {
      case 'localvm.detect':
        return json(detect)
      case 'localvm.list':
        return json({ vms })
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
    render(<Vms onOpenJob={onOpenJob} />)

    const deployBtn = await screen.findByRole('button', { name: 'Deploy VM' })
    expect(deployBtn).toBeEnabled()
    await userEvent.click(deployBtn)

    await waitFor(() => expect(capCalls(fetchMock, 'localvm.deploy')).toHaveLength(1))
    const body = JSON.parse(
      (capCalls(fetchMock, 'localvm.deploy')[0][1] as RequestInit).body as string,
    ) as { input: Record<string, unknown> }
    expect(body.input).toEqual({})
    await screen.findByText(/deploy job submitted/)
    await userEvent.click(screen.getByRole('button', { name: /view job #21/ }))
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
    render(<Vms />)

    await screen.findByText('desktop')
    expect(screen.getByText('running')).toBeInTheDocument()
    await userEvent.click(screen.getByRole('button', { name: 'Destroy' }))
    await waitFor(() =>
      expect(capCalls(fetchMock, 'localvm.destroy')).toHaveLength(1),
    )
    await screen.findByText(/destroy job submitted/)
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
})
