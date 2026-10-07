import { useCallback, useEffect, useState } from 'react'

export type ThemeMode = 'system' | 'light' | 'dark'
export type Accent = 'iris' | 'moss' | 'coral' | 'ocean'

export const ACCENTS: { key: Accent; label: string; swatch: string }[] = [
  { key: 'iris', label: 'Iris', swatch: 'oklch(0.56 0.19 280)' },
  { key: 'moss', label: 'Moss', swatch: 'oklch(0.56 0.19 150)' },
  { key: 'coral', label: 'Coral', swatch: 'oklch(0.56 0.19 30)' },
  { key: 'ocean', label: 'Ocean', swatch: 'oklch(0.56 0.19 235)' },
]

const MODE_KEY = 'remotease.theme'
const ACCENT_KEY = 'remotease.accent'

function read<T extends string>(key: string, allowed: readonly T[], fallback: T): T {
  try {
    const v = localStorage.getItem(key)
    if (v && (allowed as readonly string[]).includes(v)) return v as T
  } catch {
    /* storage can be blocked — theme just won't persist */
  }
  return fallback
}

function write(key: string, value: string) {
  try {
    localStorage.setItem(key, value)
  } catch {
    /* ignore */
  }
}

/** Apply to <html> and keep the browser/OS chrome (theme-color) in step
 * so the installed window's title bar matches the page surface. */
export function applyTheme(mode: ThemeMode, accent: Accent) {
  const root = document.documentElement
  if (mode === 'system') root.removeAttribute('data-theme')
  else root.setAttribute('data-theme', mode)
  if (accent === 'iris') root.removeAttribute('data-accent')
  else root.setAttribute('data-accent', accent)

  // Read the resolved surface color back from CSS so there is one source of truth.
  const surface = getComputedStyle(root).getPropertyValue('--bg').trim()
  if (surface) {
    document
      .querySelectorAll<HTMLMetaElement>('meta[name="theme-color"]')
      .forEach((m) => {
        m.removeAttribute('media')
        m.content = surface
      })
  }
}

/** Run before first paint (main.tsx) so there is no theme flash. */
export function initTheme() {
  applyTheme(
    read<ThemeMode>(MODE_KEY, ['system', 'light', 'dark'], 'system'),
    read<Accent>(ACCENT_KEY, ['iris', 'moss', 'coral', 'ocean'], 'iris'),
  )
}

export function useTheme() {
  const [mode, setModeState] = useState<ThemeMode>(() =>
    read(MODE_KEY, ['system', 'light', 'dark'], 'system'),
  )
  const [accent, setAccentState] = useState<Accent>(() =>
    read(ACCENT_KEY, ['iris', 'moss', 'coral', 'ocean'], 'iris'),
  )

  useEffect(() => {
    applyTheme(mode, accent)
  }, [mode, accent])

  // Re-sync theme-color when the OS flips while following "system".
  useEffect(() => {
    if (mode !== 'system' || typeof window.matchMedia !== 'function') return
    const mq = window.matchMedia('(prefers-color-scheme: dark)')
    const onChange = () => applyTheme('system', accent)
    mq.addEventListener?.('change', onChange)
    return () => mq.removeEventListener?.('change', onChange)
  }, [mode, accent])

  const setMode = useCallback((m: ThemeMode) => {
    write(MODE_KEY, m)
    setModeState(m)
  }, [])
  const setAccent = useCallback((a: Accent) => {
    write(ACCENT_KEY, a)
    setAccentState(a)
  }, [])
  return { mode, accent, setMode, setAccent }
}
