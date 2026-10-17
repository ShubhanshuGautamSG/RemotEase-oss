import { describe, expect, it } from 'vitest'
import { relativeTime } from './time'

const now = 1_800_000_000_000
const ago = (s: number) => now / 1000 - s

describe('relativeTime', () => {
  it('reads naturally at each scale', () => {
    expect(relativeTime(ago(5), now)).toBe('just now')
    expect(relativeTime(ago(60), now)).toBe('1 min ago')
    expect(relativeTime(ago(10 * 60), now)).toBe('10 min ago')
    expect(relativeTime(ago(3 * 3600), now)).toBe('3 h ago')
    expect(relativeTime(ago(2 * 86400), now)).toBe('2 d ago')
    expect(relativeTime(ago(30 * 86400), now)).toMatch(/\d{4}/)
  })
  it('never goes negative with clock skew', () => {
    expect(relativeTime(ago(-500), now)).toBe('just now')
  })
})
