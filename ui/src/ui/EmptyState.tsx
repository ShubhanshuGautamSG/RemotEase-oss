import type { ReactNode } from 'react'

export interface EmptyStateProps {
  title: ReactNode
  hint?: ReactNode
  action?: ReactNode
}

export function EmptyState({ title, hint, action }: EmptyStateProps) {
  return (
    <div className="ui-empty">
      <svg className="ui-empty-art" viewBox="0 0 64 64" aria-hidden="true" focusable="false">
        <circle cx="32" cy="32" r="28" fill="var(--accent-soft)" />
        <rect x="16" y="22" width="32" height="10" rx="4" fill="none" stroke="var(--accent)" strokeWidth="2.5" />
        <rect x="16" y="35" width="32" height="10" rx="4" fill="none" stroke="var(--accent)" strokeWidth="2.5" opacity="0.55" />
        <circle cx="22" cy="27" r="1.6" fill="var(--accent)" />
        <circle cx="22" cy="40" r="1.6" fill="var(--accent)" opacity="0.55" />
        <path d="M46 14l1.4 3.2L50.6 18.6 47.4 20 46 23.2 44.6 20 41.4 18.6 44.6 17.2z" fill="var(--accent)" />
      </svg>
      <p className="ui-empty-title">{title}</p>
      {hint && <p className="ui-empty-hint">{hint}</p>}
      {action && <div className="ui-empty-action">{action}</div>}
    </div>
  )
}
