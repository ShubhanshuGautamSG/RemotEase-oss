import { signedIn, startServer } from '../harness.mjs'

export default {
  name: 'a rotated token sends the visitor back to sign-in with the reason',
  async run({ browser, check }) {
    const server = await startServer()
    const page = await signedIn(browser, server, 'inventory')
    try {
      check((await page.text()).includes('Every box you look after'), 'signed in on Inventory')

      // Another client rotates the token while this tab is open.
      const rot = await server.api('POST', '/api/token/rotate', {})
      const fresh = rot.body?.token
      check(rot.status === 200 && !!fresh, 'the token was rotated from elsewhere')

      // The next thing the visitor does fails with 401 — it must not strand them on "HTTP 401".
      check(await page.click('Fleet'), 'clicked Fleet')
      check(!!(await page.waitForText('Enter your session token', 8000)), 'back on the sign-in screen')
      const text = await page.text()
      check(/no longer valid/.test(text) && text.includes('remotease token show'), 'it says the token is no longer valid and how to get the new one')
      check(!/HTTP 401/.test(text), 'no bare “HTTP 401” is shown')
      check(!(await page.eval(`localStorage.getItem('remotease.session_token')`)), 'the dead token was forgotten')
      await page.shot('stale-token-signin')

      // Pasting the new token returns to the app.
      await page.type('#session-token', fresh)
      await page.press('Enter')
      check(!!(await page.waitForText('Your AI coding CLIs', 8000)), 'the new token signs back in, on the page the visitor was heading to')
      check(!(await page.text()).includes('no longer valid'), 'the notice is gone after signing in')
    } finally {
      page.close()
      await server.stop()
    }
  },
}
