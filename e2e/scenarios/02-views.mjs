import { signedIn, startServer } from '../harness.mjs'

const VIEWS = ['inventory', 'import', 'marketplace', 'dev', 'fleet', 'plugins', 'vms', 'jobs', 'terminal', 'activity', 'backlog']

export default {
  name: 'every view renders cleanly (desktop and phone)',
  async run({ browser, check }) {
    const server = await startServer()
    try {
      for (const [label, opts] of [
        ['desktop', { width: 1280, height: 900 }],
        ['phone', { width: 390, height: 844, mobile: true }],
      ]) {
        for (const view of VIEWS) {
          const page = await signedIn(browser, server, view, opts)
          try {
            await page.waitFor(`document.querySelector('main, [role=main]') && document.body.innerText.length > 40`, 6000)
            await new Promise((r) => setTimeout(r, 600))
            const text = await page.text()
            check(text.length > 40 && !/something went wrong|unexpected error/i.test(text), `${label} ${view}: renders content`)
            // A fresh install with no network can't reach the plugin catalog:
            // the browser logs that 503 itself, and the page must handle it.
            const problems = page.problems.filter((p) => !(view === 'plugins' && /plugin\.(outdated|index)/.test(p)))
            check(problems.length === 0, `${label} ${view}: no console errors or uncaught exceptions${problems.length ? ' — ' + problems.join(' | ') : ''}`)
            const rawAlerts = await page.eval(`[...document.querySelectorAll('[role=alert]')].map(e => e.innerText).filter(t => /\\b(50\\d|40\\d)\\b|Service Unavailable|HTTP \\d|undefined|\\[object/i.test(t))`)
            check(rawAlerts.length === 0, `${label} ${view}: no raw HTTP/JS error text in alerts${rawAlerts.length ? ' — ' + rawAlerts.join(' | ') : ''}`)
            const overflow = await page.eval(`document.documentElement.scrollWidth - document.documentElement.clientWidth`)
            check(overflow <= 1, `${label} ${view}: no horizontal page scroll (${overflow}px over)`)
            // Every control a keyboard user can reach has a name.
            const unnamed = await page.eval(`[...document.querySelectorAll('button, a[href], input, select, textarea')]
              .filter(e => !e.hidden && e.offsetParent !== null && !e.closest('details:not([open])'))
              .filter(e => !((e.getAttribute('aria-label') || e.getAttribute('title') || e.innerText || e.labels?.[0]?.innerText || e.getAttribute('placeholder') || '').trim()))
              .map(e => e.outerHTML.slice(0, 80))`)
            check(unnamed.length === 0, `${label} ${view}: every visible control has an accessible name${unnamed.length ? ' — ' + unnamed.join(' | ') : ''}`)
            if (view === 'inventory') await page.shot(`view-${label}-${view}`)
          } finally {
            page.close()
          }
        }
      }
    } finally {
      await server.stop()
    }
  },
}
