import { cleanup, fireEvent, render, screen } from '@testing-library/react'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { __resetInstallCapture, InstallApp } from './InstallApp'

const UA = Object.getOwnPropertyDescriptor(window.navigator, 'userAgent')

function stubUserAgent(ua: string) {
  Object.defineProperty(window.navigator, 'userAgent', {
    configurable: true,
    value: ua,
  })
}

function fireInstallPrompt() {
  const event = new Event('beforeinstallprompt', { cancelable: true })
  const prompt = vi.fn().mockResolvedValue(undefined)
  Object.assign(event, {
    prompt,
    userChoice: Promise.resolve({ outcome: 'accepted' }),
  })
  fireEvent(window, event)
  return { event, prompt }
}

describe('InstallApp', () => {
  beforeEach(() => {
    localStorage.clear()
    // deferredPrompt/installed live in module state shared across tests.
    __resetInstallCapture()
  })
  afterEach(() => {
    cleanup()
    if (UA) {
      Object.defineProperty(window.navigator, 'userAgent', UA)
    }
    vi.unstubAllGlobals()
  })

  it('shows the Install button when beforeinstallprompt fired before mount', () => {
    // First-load ordering: the browser can offer install while the token
    // gate is still up — the module-level listener captures it so the
    // sidebar renders the button on the very first sign-in.
    const { prompt } = fireInstallPrompt()

    render(<InstallApp />)

    const button = screen.getByRole('button', { name: 'Install app' })
    fireEvent.click(button)
    expect(prompt).toHaveBeenCalledOnce()
  })

  it('fires the native prompt and prevents the browser default banner', () => {
    render(<InstallApp />)
    const { event, prompt } = fireInstallPrompt()

    const button = screen.getByRole('button', { name: 'Install app' })
    expect(event.defaultPrevented).toBe(true)

    fireEvent.click(button)
    expect(prompt).toHaveBeenCalledOnce()
  })

  it('shows a dismissible Add-to-Home-Screen hint on iOS', () => {
    stubUserAgent('Mozilla/5.0 (iPhone; CPU iPhone OS 18_0 like Mac OS X)')
    render(<InstallApp />)

    expect(screen.getByText(/Add to Home Screen/)).toBeTruthy()

    fireEvent.click(
      screen.getByRole('button', { name: 'Dismiss install hint' }),
    )
    expect(screen.queryByText(/Add to Home Screen/)).toBeNull()
    expect(localStorage.getItem('remotease.install-hint-dismissed')).toBe('1')
  })

  it('does not resurface a dismissed iOS hint', () => {
    localStorage.setItem('remotease.install-hint-dismissed', '1')
    stubUserAgent('Mozilla/5.0 (iPhone; CPU iPhone OS 18_0 like Mac OS X)')
    const { container } = render(<InstallApp />)
    expect(container).toBeEmptyDOMElement()
  })
})
