import { useEffect, useRef } from 'react'
import type { ReactNode } from 'react'

const FOCUSABLE =
  'button, [href], input, select, textarea, [tabindex]:not([tabindex="-1"])'

export interface DialogProps {
  /** Accessible name for the modal (aria-label). */
  label: string
  /** Called on Escape — the dialog unmounts when the parent clears its
   * open state; focus then returns to whatever had it before. */
  onClose: () => void
  children: ReactNode
}

/**
 * Modal dialog: `.dialog-backdrop` + `role="dialog" aria-modal`, with
 * the keyboard behavior every confirm in the app shares — focus moves
 * inside on open, Tab/Shift+Tab cycle within the dialog, Escape closes,
 * and focus returns to the previously focused element on unmount.
 *
 * Mark an inner control `data-autofocus` to pick the initial focus;
 * otherwise the first enabled focusable element wins.
 */
export function Dialog({ label, onClose, children }: DialogProps) {
  const ref = useRef<HTMLDivElement>(null)
  const onCloseRef = useRef(onClose)
  onCloseRef.current = onClose

  useEffect(() => {
    const restore = document.activeElement as HTMLElement | null
    const root = ref.current
    if (!root) return

    const focusables = () =>
      Array.from(root.querySelectorAll<HTMLElement>(FOCUSABLE)).filter(
        (el) => !el.hasAttribute('disabled') && !el.getAttribute('aria-hidden'),
      )

    ;(
      root.querySelector<HTMLElement>('[data-autofocus]') ?? focusables()[0]
    )?.focus()

    const onKey = (e: KeyboardEvent) => {
      if (e.key === 'Escape') {
        e.stopPropagation()
        onCloseRef.current()
        return
      }
      if (e.key !== 'Tab') return
      const els = focusables()
      if (els.length === 0) {
        e.preventDefault()
        return
      }
      const first = els[0]
      const last = els[els.length - 1]
      if (e.shiftKey && document.activeElement === first) {
        e.preventDefault()
        last.focus()
      } else if (!e.shiftKey && document.activeElement === last) {
        e.preventDefault()
        first.focus()
      }
    }
    root.addEventListener('keydown', onKey)
    return () => {
      root.removeEventListener('keydown', onKey)
      // This cleanup is passive — it runs after the dialog's DOM is
      // gone and focus has already fallen back to <body>. Restore to
      // the opener when it is still on the page (a view change that
      // removed it too leaves focus where it landed).
      if (restore?.isConnected) restore.focus()
    }
    // eslint-disable-next-line react-hooks/exhaustive-deps -- mount-time
    // behavior only; onClose is read through a ref.
  }, [])

  return (
    <div className="dialog-backdrop">
      <div
        className="dialog"
        role="dialog"
        aria-modal="true"
        aria-label={label}
        ref={ref}
      >
        {children}
      </div>
    </div>
  )
}
