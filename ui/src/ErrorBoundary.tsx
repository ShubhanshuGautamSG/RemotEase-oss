import { Component, type ErrorInfo, type ReactNode } from 'react'

/**
 * Last line of defence: a render error in one page must not leave a blank
 * white screen in a full-screen installed app. Offers a reload, which is
 * what actually fixes a stale-bundle mismatch after an update.
 */
export class ErrorBoundary extends Component<
  { children: ReactNode },
  { error: Error | null }
> {
  state = { error: null as Error | null }

  static getDerivedStateFromError(error: Error) {
    return { error }
  }

  componentDidCatch(error: Error, info: ErrorInfo) {
    console.error('UI crashed', error, info.componentStack)
  }

  render() {
    if (!this.state.error) return this.props.children
    return (
      <div role="alert" className="crash">
        <h1>Something went wrong</h1>
        <p>Remotease hit an unexpected error. Your servers and jobs are not affected.</p>
        <pre>{this.state.error.message}</pre>
        <button type="button" onClick={() => window.location.reload()}>
          Reload Remotease
        </button>
      </div>
    )
  }
}
