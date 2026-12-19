/** "Where do I get this?" — a link next to a field that needs a token or
 * secret the user has to fetch from another site. */
export function WhereLink({ href, children = 'Where do I get this?' }: { href: string; children?: string }) {
  return (
    <a className="where-link" href={href} target="_blank" rel="noopener noreferrer">
      {children}
    </a>
  )
}
