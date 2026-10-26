import { act, cleanup, fireEvent, render, screen } from '@testing-library/react'
import { afterEach, describe, expect, it, vi } from 'vitest'
import {
  Badge,
  Button,
  Card,
  EmptyState,
  ErrorNote,
  Input,
  PageHeader,
  Spinner,
  Toaster,
  toast,
} from './index'
import tokensCss from './tokens.css?raw'

afterEach(cleanup)

describe('Button', () => {
  it('maps variant to a class', () => {
    render(<Button variant="danger">Delete</Button>)
    expect(screen.getByRole('button', { name: 'Delete' })).toHaveClass(
      'ui-btn-danger',
    )
  })

  it('is disabled while loading', () => {
    render(<Button loading>Save</Button>)
    expect(screen.getByRole('button')).toBeDisabled()
  })

  it('passes through native button props', () => {
    render(<Button type="submit">Go</Button>)
    expect(screen.getByRole('button')).toHaveAttribute('type', 'submit')
  })
})

describe('Card', () => {
  it('renders title, actions, and children', () => {
    render(
      <Card title="Hosts" actions={<button>New</button>}>
        <p>body</p>
      </Card>,
    )
    expect(screen.getByText('Hosts')).toBeTruthy()
    expect(screen.getByRole('button', { name: 'New' })).toBeTruthy()
    expect(screen.getByText('body')).toBeTruthy()
  })

  it('is not collapsible by default — no minimize button, body always visible', () => {
    render(
      <Card title="Hosts">
        <p>body</p>
      </Card>,
    )
    expect(screen.queryByRole('button', { name: /minimize|expand/i })).toBeNull()
    expect(screen.getByText('body')).toBeTruthy()
  })

  it('collapsible: renders a toggle that hides and shows the body', async () => {
    localStorage.clear()
    render(
      <Card title="Hosts" collapsible storageKey="hosts-test">
        <p>body</p>
      </Card>,
    )
    const toggle = screen.getByRole('button', { name: /minimize/i })
    expect(toggle).toHaveAttribute('aria-expanded', 'true')
    expect(screen.getByText('body')).toBeTruthy()

    fireEvent.click(toggle)
    expect(toggle).toHaveAttribute('aria-expanded', 'false')
    expect(toggle).toHaveAccessibleName(expect.stringMatching(/expand/i))
    expect(screen.queryByText('body')).toBeNull()

    fireEvent.click(toggle)
    expect(toggle).toHaveAttribute('aria-expanded', 'true')
    expect(screen.getByText('body')).toBeTruthy()
  })

  it('persists collapsed state across remounts under the same storageKey', () => {
    localStorage.clear()
    const { unmount } = render(
      <Card title="Hosts" collapsible storageKey="hosts-persist">
        <p>body</p>
      </Card>,
    )
    fireEvent.click(screen.getByRole('button', { name: /minimize/i }))
    expect(screen.queryByText('body')).toBeNull()
    unmount()

    render(
      <Card title="Hosts" collapsible storageKey="hosts-persist">
        <p>body</p>
      </Card>,
    )
    expect(screen.queryByText('body')).toBeNull()
    expect(screen.getByRole('button', { name: /expand/i })).toBeInTheDocument()
  })
})

describe('Input', () => {
  it('renders its label and marks the input aria-invalid on error', () => {
    render(<Input label="Host" error="Host is required" />)
    const input = screen.getByLabelText('Host')
    expect(input).toHaveAttribute('aria-invalid', 'true')
    expect(screen.getByRole('alert')).toHaveTextContent('Host is required')
  })

  it('renders a hint instead when there is no error', () => {
    render(<Input label="Host" hint="e.g. 203.0.113.7" />)
    expect(screen.getByText('e.g. 203.0.113.7')).toBeTruthy()
    expect(screen.getByLabelText('Host')).not.toHaveAttribute('aria-invalid')
  })
})

describe('Badge', () => {
  it('maps tone to a class', () => {
    render(<Badge tone="warn">Degraded</Badge>)
    expect(screen.getByText('Degraded')).toHaveClass('ui-badge-warn')
  })
})

describe('Spinner', () => {
  it('renders with a status role', () => {
    render(<Spinner />)
    expect(screen.getByRole('status')).toBeTruthy()
  })
})

describe('EmptyState', () => {
  it('renders title, hint, and the action slot', () => {
    render(
      <EmptyState
        title="No boxes yet"
        hint="Import a VPS to get started."
        action={<button>Import</button>}
      />,
    )
    expect(screen.getByText('No boxes yet')).toBeTruthy()
    expect(screen.getByText('Import a VPS to get started.')).toBeTruthy()
    expect(screen.getByRole('button', { name: 'Import' })).toBeTruthy()
  })
})

describe('PageHeader', () => {
  it('renders the title as a heading and the actions slot', () => {
    render(<PageHeader title="Fleet" actions={<button>Sync</button>} />)
    expect(screen.getByRole('heading', { name: 'Fleet' })).toBeTruthy()
    expect(screen.getByRole('button', { name: 'Sync' })).toBeTruthy()
  })

  it('renders without actions', () => {
    render(<PageHeader title="Inventory" />)
    expect(
      screen.getByRole('heading', { name: 'Inventory' }),
    ).toBeTruthy()
  })
})

describe('Toaster', () => {
  it('shows a toast fired via toast() and auto-dismisses it', () => {
    vi.useFakeTimers()
    try {
      render(<Toaster />)
      act(() => {
        toast('ok', 'CLI installed')
      })
      expect(screen.getByText('CLI installed')).toBeTruthy()
      act(() => {
        vi.advanceTimersByTime(5000)
      })
      expect(screen.queryByText('CLI installed')).toBeNull()
    } finally {
      vi.useRealTimers()
    }
  })

  it('dismisses a toast via its close button', () => {
    render(<Toaster />)
    act(() => {
      toast('err', 'Download failed')
    })
    act(() => {
      screen.getByRole('button', { name: 'Dismiss' }).click()
    })
    expect(screen.queryByText('Download failed')).toBeNull()
  })
})

describe('tokens.css', () => {
  it('defines the core token set', () => {
    for (const token of [
      '--bg',
      '--bg-elev',
      '--fg',
      '--fg-muted',
      '--border',
      '--accent',
      '--ok',
      '--warn',
      '--err',
      '--font-mono',
    ]) {
      expect(tokensCss).toMatch(new RegExp(`${token}\\s*:`))
    }
  })

  it('defines light defaults plus dark overrides via media query and data-theme', () => {
    expect(tokensCss).toMatch(/@media\s*\(prefers-color-scheme:\s*dark\)/)
    expect(tokensCss).toMatch(/\[data-theme=.?dark.?\]/)
    expect(tokensCss).toMatch(/\[data-theme=.?light.?\]/)
  })
})

describe('ErrorNote', () => {
  afterEach(cleanup)

  it('shows the message and calls onDismiss from the X button', () => {
    const onDismiss = vi.fn()
    render(<ErrorNote message="boom" onDismiss={onDismiss} />)
    expect(screen.getByRole('alert').textContent).toContain('boom')
    fireEvent.click(screen.getByRole('button', { name: 'Dismiss error' }))
    expect(onDismiss).toHaveBeenCalledTimes(1)
  })
})
