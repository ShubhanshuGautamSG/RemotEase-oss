import type { ReactNode } from 'react'

export interface BadgeProps {
  tone?: 'ok' | 'warn' | 'err' | 'info' | 'muted'
  /** Optional native tooltip explaining the badge. */
  title?: string
  children: ReactNode
}

export function Badge({ tone = 'muted', title, children }: BadgeProps) {
  return (
    <span className={`ui-badge ui-badge-${tone}`} title={title}>
      {children}
    </span>
  )
}
