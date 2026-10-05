import type { ReactNode } from 'react'

export interface BadgeProps {
  tone?: 'ok' | 'warn' | 'err' | 'info' | 'muted'
  children: ReactNode
}

export function Badge({ tone = 'muted', children }: BadgeProps) {
  return <span className={`ui-badge ui-badge-${tone}`}>{children}</span>
}
