import { fireEvent, render, screen } from '@testing-library/react'
import { describe, expect, it, vi } from 'vitest'
import { CommandPalette } from './CommandPalette'

const commands = [
  { id: 'a', label: 'Inventory', icon: 'inventory' as const, run: vi.fn() },
  { id: 'b', label: 'Jobs', icon: 'jobs' as const, run: vi.fn() },
]

describe('CommandPalette a11y', () => {
  it('keeps focus in the modal and announces result counts', () => {
    render(<CommandPalette commands={commands} onClose={() => {}} />)
    const input = screen.getByRole('combobox')
    expect(input).toHaveFocus()
    expect(screen.getByRole('status')).toHaveTextContent('2 results')

    // Tab must not move focus to the page behind the modal.
    expect(fireEvent.keyDown(input, { key: 'Tab' })).toBe(false)

    fireEvent.change(input, { target: { value: 'zzz' } })
    expect(screen.getByRole('status')).toHaveTextContent('Nothing matches')
    // The listbox only ever contains options.
    expect(screen.queryAllByRole('option')).toHaveLength(0)
  })
})
