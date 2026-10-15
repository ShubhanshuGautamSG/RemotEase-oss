import { useEffect, useMemo, useRef, useState } from 'react'
import { Icon, type IconName } from './Icons'

export interface PaletteCommand {
  id: string
  label: string
  icon: IconName
  run: () => void
}

/** ⌘K jump-to palette. A real ARIA combobox: the input keeps focus while
 * arrow keys move `aria-activedescendant` through the listbox. */
export function CommandPalette({
  commands,
  onClose,
}: {
  commands: PaletteCommand[]
  onClose: () => void
}) {
  const [query, setQuery] = useState('')
  const [index, setIndex] = useState(0)
  const inputRef = useRef<HTMLInputElement>(null)

  const matches = useMemo(() => {
    const q = query.trim().toLowerCase()
    if (!q) return commands
    return commands.filter((c) => c.label.toLowerCase().includes(q))
  }, [commands, query])

  useEffect(() => {
    const restore = document.activeElement as HTMLElement | null
    inputRef.current?.focus()
    return () => restore?.focus?.()
  }, [])

  useEffect(() => setIndex(0), [query])

  const choose = (c: PaletteCommand | undefined) => {
    if (!c) return
    onClose()
    c.run()
  }

  return (
    <div
      className="dialog-backdrop palette-backdrop"
      onMouseDown={(e) => {
        if (e.target === e.currentTarget) onClose()
      }}
    >
      <div className="palette" role="dialog" aria-modal="true" aria-label="Command palette">
        <div className="palette-input">
          <Icon name="search" />
          <input
            ref={inputRef}
            role="combobox"
            aria-expanded="true"
            aria-controls="palette-list"
            aria-activedescendant={matches[index] ? `pal-${matches[index].id}` : undefined}
            aria-label="Search commands"
            placeholder="Where to?"
            value={query}
            onChange={(e) => setQuery(e.target.value)}
            onKeyDown={(e) => {
              if (e.key === 'Escape') {
                e.preventDefault()
                onClose()
              } else if (e.key === 'Tab') {
                // Modal: focus must not wander to the page behind it.
                e.preventDefault()
              } else if (e.key === 'ArrowDown') {
                e.preventDefault()
                setIndex((i) => Math.min(i + 1, matches.length - 1))
              } else if (e.key === 'ArrowUp') {
                e.preventDefault()
                setIndex((i) => Math.max(i - 1, 0))
              } else if (e.key === 'Enter') {
                e.preventDefault()
                choose(matches[index])
              }
            }}
          />
        </div>
        <ul className="palette-list" id="palette-list" role="listbox" aria-label="Commands">
          {matches.map((c, i) => (
            <li
              key={c.id}
              id={`pal-${c.id}`}
              role="option"
              aria-selected={i === index}
              onMouseMove={() => setIndex(i)}
              onClick={() => choose(c)}
            >
              <Icon name={c.icon} />
              {c.label}
            </li>
          ))}
        </ul>
        <p className="palette-empty" role="status">
          {matches.length === 0
            ? `Nothing matches “${query}”.`
            : `${matches.length} ${matches.length === 1 ? 'result' : 'results'}`}
        </p>
      </div>
    </div>
  )
}
