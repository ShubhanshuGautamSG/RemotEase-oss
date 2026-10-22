import { useEffect, useState } from 'react'
import { Button } from './ui'

/** Fired by Chromium/Android when the app becomes installable. Not in the
 * TS DOM lib (still non-standard); Safari never fires it at all. */
interface BeforeInstallPromptEvent extends Event {
  prompt(): Promise<void>
  userChoice: Promise<{ outcome: 'accepted' | 'dismissed' }>
}

const DISMISS_KEY = 'remotease.install-hint-dismissed'

/* Module-level capture. `beforeinstallprompt` typically fires while the
 * token gate is still up — long before InstallApp mounts inside the
 * signed-in shell — so a component-local listener would miss it and the
 * Install button would never appear on first load. Importing this module
 * (via App.tsx) registers the listeners immediately and stashes the
 * deferred event until the sidebar renders. */
let deferredPrompt: BeforeInstallPromptEvent | null = null
let installed = false
const listeners = new Set<() => void>()
const emit = () => listeners.forEach((l) => l())

if (typeof window !== 'undefined') {
  window.addEventListener('beforeinstallprompt', (e) => {
    e.preventDefault()
    deferredPrompt = e as BeforeInstallPromptEvent
    emit()
  })
  window.addEventListener('appinstalled', () => {
    deferredPrompt = null
    installed = true
    emit()
  })
}

/** Test hook: reset the module-level capture. Production never needs
 * this — the flags legitimately live for the page's lifetime — but
 * vitest shares one module instance across a file's tests. */
export function __resetInstallCapture() {
  deferredPrompt = null
  installed = false
}

function isIos(): boolean {
  const ua = navigator.userAgent
  // iPadOS reports as MacIntel — the touch-points check catches it.
  return (
    /iphone|ipad|ipod/i.test(ua) ||
    (navigator.platform === 'MacIntel' && navigator.maxTouchPoints > 1)
  )
}

function isStandalone(): boolean {
  return (
    (typeof window.matchMedia === 'function' &&
      window.matchMedia('(display-mode: standalone)').matches) ||
    (navigator as { standalone?: boolean }).standalone === true
  )
}

/** Sidebar "Install app" affordance. Three cases:
 * - Chromium/Android: `beforeinstallprompt` → an Install button that
 *   triggers the native prompt.
 * - iOS Safari: no install API — a one-time hint pointing at Share →
 *   "Add to Home Screen", dismissible.
 * - Already installed, or nothing to offer: renders nothing. */
export function InstallApp() {
  const [promptEvt, setPromptEvt] = useState<BeforeInstallPromptEvent | null>(
    deferredPrompt,
  )
  const [isInstalled, setInstalled] = useState(installed)
  const [hintDismissed, setHintDismissed] = useState(
    () => localStorage.getItem(DISMISS_KEY) !== null,
  )

  useEffect(() => {
    const update = () => {
      setPromptEvt(deferredPrompt)
      setInstalled(installed)
    }
    listeners.add(update)
    return () => {
      listeners.delete(update)
    }
  }, [])

  if (isStandalone() || isInstalled) return null

  if (promptEvt) {
    return (
      <Button
        variant="ghost"
        size="sm"
        title="Install Remotease as a standalone app on this device"
        onClick={() => {
          promptEvt.prompt().finally(() => {
            deferredPrompt = null
            setPromptEvt(null)
          })
        }}
      >
        Install app
      </Button>
    )
  }

  if (isIos() && !hintDismissed) {
    return (
      <p className="notice install-hint">
        Install: Share → Add to Home Screen{' '}
        <button
          type="button"
          className="install-hint-dismiss"
          aria-label="Dismiss install hint"
          onClick={() => {
            localStorage.setItem(DISMISS_KEY, '1')
            setHintDismissed(true)
          }}
        >
          ×
        </button>
      </p>
    )
  }

  return null
}
