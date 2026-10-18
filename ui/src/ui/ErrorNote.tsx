export interface ErrorNoteProps {
  message: string
  onDismiss: () => void
}

/** Inline error line with an X close button — for errors that sit next to
 * the thing that failed (forms, pages) rather than in the toaster. */
export function ErrorNote({ message, onDismiss }: ErrorNoteProps) {
  return (
    <p role="alert" className="error error-note">
      <span>{message}</span>
      <button
        type="button"
        className="ui-toast-close"
        aria-label="Dismiss error"
        onClick={onDismiss}
      >
        ×
      </button>
    </p>
  )
}
