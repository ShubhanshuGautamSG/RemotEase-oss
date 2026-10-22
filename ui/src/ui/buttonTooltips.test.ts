import { describe, expect, it } from 'vitest'

/* Every `<Button ...>` call site anywhere in the UI must carry a
 * `title` prop so hovering it explains what it does — this is a
 * static source scan, not a render test, so it also catches the
 * ones behind conditional branches no single render would hit. */

const sources = import.meta.glob('../**/*.tsx', {
  eager: true,
  query: '?raw',
  import: 'default',
}) as Record<string, string>

/** Find every `<Button` open-tag span (up to its closing `>`) in source text. */
function findButtonTags(src: string): string[] {
  const tags: string[] = []
  const re = /<Button[\s>]/g
  let m: RegExpExecArray | null
  while ((m = re.exec(src))) {
    const start = m.index
    // Walk forward tracking brace depth until the tag's own closing
    // `>` (not one nested inside a `{...}` expression).
    let i = start + '<Button'.length
    let depth = 0
    while (i < src.length) {
      const ch = src[i]
      if (ch === '{') depth++
      else if (ch === '}') depth--
      else if (ch === '>' && depth === 0) {
        i++
        break
      }
      i++
    }
    tags.push(src.slice(start, i))
  }
  return tags
}

describe('every <Button> has a hover tooltip', () => {
  const violations: string[] = []

  for (const [path, src] of Object.entries(sources)) {
    if (path.endsWith('.test.tsx')) continue
    for (const tag of findButtonTags(src)) {
      if (!/\btitle=/.test(tag)) {
        const line = src.slice(0, src.indexOf(tag)).split('\n').length
        violations.push(`${path.replace(/^\.\.\//, '')}:${line}`)
      }
    }
  }

  it('reports zero buttons missing a title prop', () => {
    expect(violations).toEqual([])
  })
})
