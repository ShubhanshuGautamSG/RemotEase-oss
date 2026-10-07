export function Logo() {
  return (
    <svg className="app-logo" viewBox="0 0 32 32" aria-hidden="true" focusable="false">
      <rect width="32" height="32" rx="10" fill="var(--accent)" />
      <path
        d="M9.5 21.5v-11h6.2a3.6 3.6 0 0 1 0 7.2H9.5m6.4 0 3.6 3.8"
        fill="none"
        stroke="var(--accent-fg)"
        strokeWidth="2.6"
        strokeLinecap="round"
        strokeLinejoin="round"
      />
      <circle cx="23" cy="10" r="1.9" fill="var(--accent-fg)" opacity="0.75" />
    </svg>
  )
}
