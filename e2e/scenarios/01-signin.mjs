import { startServer } from '../harness.mjs'

export default {
  name: 'first run: sign-in and onboarding',
  async run({ browser, check }) {
    const server = await startServer()
    const page = await browser.newPage()
    try {
      await page.goto(`${server.base}/`, { settle: 800 })
      const text = await page.text()
      check(text.includes('Sign in') && text.includes('remotease token show'), 'signed-out visitor sees the sign-in card with the command to get the token')
      check(!(await page.eval(`localStorage.getItem('remotease.session_token')`)), 'nothing stored before signing in')

      // First visit installs the service worker, which claims the page. That
      // must not reload it: the visitor may already be pasting their token.
      await page.eval(`window.__sameDocument = true`)
      await page.type('#session-token', 'half-typed')
      await new Promise((r) => setTimeout(r, 3500))
      check((await page.eval(`window.__sameDocument === true`)) === true, 'the first visit does not reload the page under the visitor')
      check((await page.eval(`document.querySelector('#session-token')?.value`)) === 'half-typed', 'what the visitor typed is still there')

      // A wrong token is refused and not remembered.
      await page.type('#session-token', 'definitely-not-the-token')
      await page.press('Enter')
      check(!!(await page.waitFor(`/invalid|incorrect|rejected|wrong|not accepted/i.test(document.body.innerText)`, 5000)), 'wrong token is rejected with a message')
      check(!(await page.eval(`localStorage.getItem('remotease.session_token')`)), 'the rejected token was not stored')

      // The right one signs in and lands on onboarding, which leads with the free server.
      await page.type('#session-token', server.token)
      await page.press('Enter')
      check(!!(await page.waitForText('Welcome to Remotease', 8000)), 'the right token opens onboarding')
      check(await page.click('Get started'), 'onboarding can be started')
      check(!!(await page.waitForText('Get a free server', 5000)), 'onboarding leads with “Get a free server”')
      check((await page.eval(`localStorage.getItem('remotease.session_token')`)) === server.token, 'the right token is remembered')
      await page.shot('signin-onboarding')

      // Reload keeps the session (no second sign-in).
      await page.goto(`${server.base}/`, { settle: 800 })
      check(!(await page.text()).includes('Enter your session token'), 'reload stays signed in')

      // Signing out returns to the sign-in card and forgets the token.
      await page.eval(`localStorage.setItem('remotease.onboarded','1')`)
      await page.goto(`${server.base}/`, { settle: 800 })
      check(await page.click('Sign out'), 'sign out is reachable')
      check(!!(await page.waitForText('Enter your session token', 5000)), 'sign out shows the sign-in card')
      check(!(await page.eval(`localStorage.getItem('remotease.session_token')`)), 'sign out forgets the token')
    } finally {
      page.close()
      await server.stop()
    }
  },
}
