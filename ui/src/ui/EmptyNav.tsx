import type { ChatPageKey } from '../api'
import { Button } from './Button'

/** The empty-state action for pages that need a box first: import one, or
 * browse the Marketplace. Renders nothing when the page can't navigate. */
export function EmptyNav({ onNavigate }: { onNavigate?: (view: ChatPageKey) => void }) {
  if (!onNavigate) return null
  return (
    <div className="actions">
      <Button variant="primary" title="Add a server you already own" onClick={() => onNavigate('import')}>
        Import a server
      </Button>
      <Button variant="ghost" title="Get a new server from the Marketplace" onClick={() => onNavigate('marketplace')}>
        Browse the Marketplace
      </Button>
    </div>
  )
}
