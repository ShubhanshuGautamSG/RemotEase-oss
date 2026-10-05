export interface SpinnerProps {
  size?: number
}

export function Spinner({ size = 16 }: SpinnerProps) {
  return (
    <span
      className="ui-spinner"
      role="status"
      aria-label="Loading"
      style={{ width: size, height: size }}
    />
  )
}
