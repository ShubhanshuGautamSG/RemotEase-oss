import { useEffect, useState } from 'react'

export type ToastKind = 'ok' | 'err' | 'info'

export interface ToastAction {
  label: string
  onClick: () => void
}

interface Toast {
  id: number
  kind: ToastKind
  message: string
  action?: ToastAction
}

export const TOAST_MS = 5000
const TOAST_EVENT = 'remotease:toast'

let nextToastId = 1

/** Fire-and-forget toast — safe to call from anywhere, even outside React.
 * The mounted <Toaster/> picks it up via the window event. */
export function toast(kind: ToastKind, message: string, action?: ToastAction) {
  window.dispatchEvent(
    new CustomEvent(TOAST_EVENT, { detail: { kind, message, action } }),
  )
}

/** Mount once at the app root. Listens for `remotease:toast` CustomEvents,
 * keeps a queue, auto-dismisses each entry after TOAST_MS. */
export function Toaster() {
  const [toasts, setToasts] = useState<Toast[]>([])

  useEffect(() => {
    const timers = new Set<ReturnType<typeof setTimeout>>()
    function dismiss(id: number) {
      setToasts((q) => q.filter((t) => t.id !== id))
    }
    function onToast(e: Event) {
      const { kind, message, action } = (e as CustomEvent).detail as Omit<Toast, 'id'>
      const t: Toast = { id: nextToastId++, kind, message, action }
      setToasts((q) => [...q, t])
      timers.add(setTimeout(() => dismiss(t.id), action ? TOAST_MS * 3 : TOAST_MS))
    }
    window.addEventListener(TOAST_EVENT, onToast)
    return () => {
      window.removeEventListener(TOAST_EVENT, onToast)
      timers.forEach(clearTimeout)
    }
  }, [])

  return (
    <div className="ui-toaster" aria-live="polite">
      {toasts.map((t) => (
        <div
          key={t.id}
          className={`ui-toast ui-toast-${t.kind}`}
          role={t.kind === 'err' ? 'alert' : 'status'}
        >
          <span>{t.message}</span>
          {t.action && (
            <button
              type="button"
              className="ui-toast-action"
              onClick={() => {
                t.action?.onClick()
                setToasts((q) => q.filter((x) => x.id !== t.id))
              }}
            >
              {t.action.label}
            </button>
          )}
          <button
            type="button"
            className="ui-toast-close"
            aria-label="Dismiss"
            onClick={() =>
              setToasts((q) => q.filter((x) => x.id !== t.id))
            }
          >
            ×
          </button>
        </div>
      ))}
    </div>
  )
}
