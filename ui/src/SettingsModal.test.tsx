import { fireEvent, render, screen } from '@testing-library/react'
import { describe, expect, it, vi } from 'vitest'
import { SettingsModal } from './SettingsModal'

function noop() {
  /* no-op */
}

describe('SettingsModal', () => {
  it('renders theme controls, version, and a Check for updates button inside a dialog', () => {
    const onCheckUpdate = vi.fn()
    render(
      <SettingsModal
        onClose={noop}
        mode="system"
        setMode={noop}
        accent="iris"
        setAccent={noop}
        version={{ version: '0.1.0', git_sha: 'abc123', build_date: '2026-01-01' }}
        checkingUpdate={false}
        onCheckUpdate={onCheckUpdate}
        update={null}
      />,
    )

    expect(screen.getByRole('dialog')).toBeInTheDocument()
    expect(screen.getByRole('button', { name: 'Dark' })).toBeInTheDocument()
    expect(screen.getByRole('button', { name: /iris accent/i })).toBeInTheDocument()
    expect(screen.getByText(/0\.1\.0/)).toBeInTheDocument()

    fireEvent.click(screen.getByRole('button', { name: 'Check for updates' }))
    expect(onCheckUpdate).toHaveBeenCalledTimes(1)
  })

  it('shows the update banner when one is available', () => {
    render(
      <SettingsModal
        onClose={noop}
        mode="system"
        setMode={noop}
        accent="iris"
        setAccent={noop}
        version={null}
        checkingUpdate={false}
        onCheckUpdate={noop}
        update={{
          current_version: '0.1.0',
          latest_version: '0.2.0',
          update_available: true,
          artifact_for_os: { name: 'remotease-0.2.0.tar.gz', sha256: 'ab'.repeat(32) },
        }}
      />,
    )

    expect(
      screen.getByText('remotease v0.2.0 is available — remotease-0.2.0.tar.gz'),
    ).toBeInTheDocument()
  })
})
