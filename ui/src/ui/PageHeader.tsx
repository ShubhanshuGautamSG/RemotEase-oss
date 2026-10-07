import type { ReactNode } from 'react'

export interface PageHeaderProps {
  title: ReactNode
  /** One friendly line under the title — what this place is for. */
  subtitle?: ReactNode
  actions?: ReactNode
}

/** Page-level header: the page's title on the left, its primary actions
 * on the right. Every page root starts with one inside `<div className="stack">`. */
export function PageHeader({ title, subtitle, actions }: PageHeaderProps) {
  return (
    <header className="ui-page-head">
      <div className="ui-page-titles">
        <h2 className="ui-page-title">{title}</h2>
        {subtitle && <p className="ui-page-sub">{subtitle}</p>}
      </div>
      {actions && <div className="ui-page-actions">{actions}</div>}
    </header>
  )
}
