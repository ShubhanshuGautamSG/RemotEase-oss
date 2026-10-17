/** "just now", "5 min ago", "3 h ago", "2 d ago", else a short date. */
export function relativeTime(unixSecs: number, nowMs: number = Date.now()): string {
  const secs = Math.max(0, Math.floor(nowMs / 1000 - unixSecs))
  if (secs < 45) return 'just now'
  if (secs < 90 * 60) return `${Math.max(1, Math.round(secs / 60))} min ago`
  if (secs < 36 * 3600) return `${Math.round(secs / 3600)} h ago`
  if (secs < 14 * 86400) return `${Math.round(secs / 86400)} d ago`
  return new Date(unixSecs * 1000).toLocaleDateString(undefined, { dateStyle: 'medium' })
}

/** Full local date-time, for tooltips. */
export function fullTime(unixSecs: number): string {
  return new Date(unixSecs * 1000).toLocaleString()
}
