import { useEffect, useState } from 'react'

const UPDATE_EVENT = 'remotease:sw-update'
let waiting: ServiceWorker | null = null

/** Register the service worker for the production build only — in dev,
 * Vite's module graph must stay uncached. A newly installed worker is
 * held in "waiting" and surfaced through <UpdateReady/>, so a reload
 * never swaps code out from under a running terminal session. */
export function registerServiceWorker() {
  if (!import.meta.env.PROD || !('serviceWorker' in navigator)) return
  window.addEventListener('load', () => {
    // First visit: nothing controls the page yet, and the worker's
    // `clients.claim()` fires `controllerchange` a moment after load. That
    // is an install, not an update, and reloading then wipes whatever the
    // visitor has already typed (the sign-in token).
    const hadController = navigator.serviceWorker.controller !== null
    navigator.serviceWorker
      .register('/sw.js')
      .then((reg) => {
        const announce = (w: ServiceWorker | null) => {
          // A worker waiting while another controls the page = an update.
          if (w && navigator.serviceWorker.controller) {
            waiting = w
            window.dispatchEvent(new Event(UPDATE_EVENT))
          }
        }
        announce(reg.waiting)
        reg.addEventListener('updatefound', () => {
          const w = reg.installing
          w?.addEventListener('statechange', () => {
            if (w.state === 'installed') announce(w)
          })
        })
        // Installed PWAs stay open for days — poll for new builds hourly.
        setInterval(() => void reg.update().catch(() => {}), 60 * 60 * 1000)
      })
      .catch(() => {
        // A failed registration is non-fatal — the app still works online.
      })
    let reloading = false
    navigator.serviceWorker.addEventListener('controllerchange', () => {
      if (reloading || !hadController) return
      reloading = true
      window.location.reload()
    })
  })
}

export function UpdateReady() {
  const [ready, setReady] = useState(waiting !== null)
  useEffect(() => {
    const on = () => setReady(true)
    window.addEventListener(UPDATE_EVENT, on)
    return () => window.removeEventListener(UPDATE_EVENT, on)
  }, [])
  if (!ready) return null
  return (
    <div className="update-ready" role="status">
      <span>A fresh version is ready.</span>
      <button type="button" onClick={() => waiting?.postMessage('SKIP_WAITING')}>
        Reload
      </button>
      <button type="button" aria-label="Later" onClick={() => setReady(false)}>
        Later
      </button>
    </div>
  )
}
