import { signedIn, startServer, sleep } from '../harness.mjs'

export default {
  name: 'terminal: a live shell survives navigating away and the UI reconnects to it',
  async run({ browser, check }) {
    const server = await startServer()
    const page = await signedIn(browser, server, 'terminal')
    try {
      // The "sh" radio's label text is "sh" + an "installed" badge, so it
      // never matches Page.click's exact-text match — select the input
      // directly. (Default cli is "claude"; "sh" needs nothing installed.)
      check(await page.eval(`(() => { const el = document.querySelector('input[name=cli][value=sh]'); if (!el) return false; el.click(); return true })()`), 'picked the host shell')
      check(await page.click('Open shell'), 'opened a shell')
      check(!!(await page.waitForText('connected', 10000)), 'the shell connects')
      const before = await server.api('GET', '/api/shells')
      const liveBefore = (before.body?.shells ?? []).length
      check(liveBefore >= 1, 'the server has a live shell session')

      // Navigate away and back: unmount must detach, not kill, the session.
      await page.goto(`${server.base}/?view=inventory`, { settle: 500 })
      const mid = await server.api('GET', '/api/shells')
      check((mid.body?.shells ?? []).length === liveBefore, 'the session survives navigating away')

      await page.goto(`${server.base}/?view=terminal`, { settle: 800 })
      check(!!(await page.waitForText('connected', 10000)) || !!(await page.click('Reconnect')), 'the UI re-attaches to the existing session rather than erroring')
      const after = await server.api('GET', '/api/shells')
      check((after.body?.shells ?? []).length === liveBefore, 'still exactly one live session, not a leaked duplicate')
    } finally {
      page.close()
      await server.stop()
    }
  },
}
