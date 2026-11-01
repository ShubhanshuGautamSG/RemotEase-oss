import { useState } from 'react'
import type { ReactNode } from 'react'

export interface CardProps {
  title?: ReactNode
  actions?: ReactNode
  children: ReactNode
  /** Opt in to a minimize/expand toggle in the card header. Requires
   * `storageKey` so collapsed state can persist. */
  collapsible?: boolean
  /** Stable, explicit key for persisting collapsed state in localStorage —
   * independent of `title` so renaming a title never orphans saved state. */
  storageKey?: string
}

function storageKeyFor(storageKey: string): string {
  return `card-collapsed:${storageKey}`
}

function readCollapsed(storageKey: string): boolean {
  try {
    return localStorage.getItem(storageKeyFor(storageKey)) === '1'
  } catch {
    return false
  }
}

function Chevron({ collapsed }: { collapsed: boolean }) {
  return (
    <svg
      viewBox="0 0 24 24"
      width="1.25em"
      height="1.25em"
      fill="none"
      stroke="currentColor"
      strokeWidth="1.75"
      strokeLinecap="round"
      strokeLinejoin="round"
      aria-hidden="true"
      focusable="false"
      style={{
        transform: collapsed ? 'rotate(-90deg)' : 'none',
        transition: 'transform 0.15s ease',
      }}
    >
      <path d="m6 9 6 6 6-6" />
    </svg>
  )
}

export function Card({ title, actions, children, collapsible, storageKey }: CardProps) {
  const [collapsed, setCollapsed] = useState(
    () => collapsible && storageKey ? readCollapsed(storageKey) : false,
  )

  function toggle() {
    if (!storageKey) return
    setCollapsed((c) => {
      const next = !c
      try {
        localStorage.setItem(storageKeyFor(storageKey), next ? '1' : '0')
      } catch {
        /* ignore */
      }
      return next
    })
  }

  return (
    <section className="ui-card">
      {(title || actions || collapsible) && (
        <header className="ui-card-head">
          {title && <h2 className="ui-card-title">{title}</h2>}
          {(actions || collapsible) && (
            <div className="ui-card-actions">
              {actions}
              {collapsible && (
                <button
                  type="button"
                  className="ui-card-collapse"
                  aria-expanded={!collapsed}
                  aria-label={collapsed ? 'Expand' : 'Minimize'}
                  title={collapsed ? 'Expand' : 'Minimize'}
                  onClick={toggle}
                >
                  <Chevron collapsed={collapsed} />
                </button>
              )}
            </div>
          )}
        </header>
      )}
      {!collapsed && <div className="ui-card-body">{children}</div>}
    </section>
  )
}
