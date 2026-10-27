import { cleanup, fireEvent, render, screen } from '@testing-library/react'
import { afterEach, describe, expect, it, vi } from 'vitest'
import { SshCredentialForm } from './SshCredentialForm'

afterEach(cleanup)

describe('SshCredentialForm', () => {
  it('submits the password path with (kind, value)', () => {
    const onSubmit = vi.fn()
    render(<SshCredentialForm submitLabel="Save" onSubmit={onSubmit} />)
    fireEvent.change(screen.getByLabelText('Password', { selector: 'input[type="password"]' }), {
      target: { value: 'secret123' },
    })
    fireEvent.click(screen.getByRole('button', { name: 'Save' }))
    expect(onSubmit).toHaveBeenCalledWith('password', 'secret123')
  })

  it('submits the key path with (kind, value, passphrase)', () => {
    const onSubmit = vi.fn()
    render(<SshCredentialForm submitLabel="Save" onSubmit={onSubmit} />)
    fireEvent.click(screen.getByLabelText('SSH key'))
    const pem = '-----BEGIN OPENSSH PRIVATE KEY-----\nabc\n-----END OPENSSH PRIVATE KEY-----\n'
    fireEvent.change(screen.getByLabelText('Private key'), {
      target: { value: pem },
    })
    fireEvent.change(screen.getByLabelText(/Key passphrase/), {
      target: { value: 'unlock-me' },
    })
    fireEvent.click(screen.getByRole('button', { name: 'Save' }))
    expect(onSubmit).toHaveBeenCalledWith('key', pem, 'unlock-me')
  })

  it('gates submit on a PEM-looking key before any passphrase is entered', () => {
    render(<SshCredentialForm submitLabel="Save" onSubmit={vi.fn()} />)
    fireEvent.click(screen.getByLabelText('SSH key'))
    expect(screen.getByRole('button', { name: 'Save' })).toBeDisabled()
    fireEvent.change(screen.getByLabelText('Private key'), {
      target: { value: '-----BEGIN OPENSSH PRIVATE KEY-----\nabc\n' },
    })
    expect(screen.getByRole('button', { name: 'Save' })).toBeEnabled()
  })

  it('reports mode changes via onModeChange', () => {
    const onModeChange = vi.fn()
    render(
      <SshCredentialForm submitLabel="Save" onSubmit={vi.fn()} onModeChange={onModeChange} />,
    )
    fireEvent.click(screen.getByLabelText('SSH key'))
    expect(onModeChange).toHaveBeenCalledWith('key')
  })

  it('renders children above the sign-in radio', () => {
    render(
      <SshCredentialForm submitLabel="Save" onSubmit={vi.fn()}>
        <input aria-label="extra field" />
      </SshCredentialForm>,
    )
    expect(screen.getByLabelText('extra field')).toBeInTheDocument()
  })
})
