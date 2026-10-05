import type { ReactNode } from 'react'

export interface PageHeaderProps {
  title: ReactNode
  actions?: ReactNode
}

/** Page-level header: the page's title on the left, its primary actions
 * on the right. Every page root starts with one inside `<div className="stack">`. */
export function PageHeader({ title, actions }: PageHeaderProps) {
  return (
    <header className="ui-page-head">
      <h2 className="ui-page-title">{title}</h2>
      {actions && <div className="ui-page-actions">{actions}</div>}
    </header>
  )
}
