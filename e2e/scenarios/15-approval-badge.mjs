import { seedAwaitingJob, signedIn, sleep, startServer } from '../harness.mjs'

export default {
  name: 'approvals: a waiting job shows a nav badge, floats to the top of Jobs and says what it does',
  async run({ browser, check }) {
    const server = await startServer()
    let page
    try {
      page = await signedIn(browser, server, 'inventory')
      const badge = () => page.eval(`document.querySelector('.nav-badge')?.innerText ?? null`)
      check((await badge()) === null, 'no badge while nothing waits')

      // A job parks for approval while the user is on another page.
      const first = await seedAwaitingJob(server, 'vps.harden', 'Harden box web-1')
      check(!!(await page.waitFor(`document.querySelector('.nav-badge')?.innerText === '1'`, 12000)), 'the Jobs nav item shows 1 within a few seconds, without a reload')
      await page.shot('approval-badge')

      await page.eval(`[...document.querySelectorAll('.app-nav button')].find(b => b.innerText.trim().startsWith('Jobs')).click()`)
      check(!!(await page.waitForText('1 job is waiting for your approval', 6000)), 'Jobs opens with a waiting-for-approval panel')
      check(!!(await page.waitForText('Harden box web-1', 3000)), 'the job says what it does and to which box')

      // Live refresh on the Jobs page, newest waiting job first, and an older finished one last.
      const second = await seedAwaitingJob(server, 'market.destroy', 'Destroy web-2 (server 4242 at hetzner)')
      check(!!(await page.waitForText('2 jobs are waiting for your approval', 12000)), 'a second job appears live on the open Jobs page')
      check((await badge()) === '2', 'and the badge counts it')
      const order = await page.eval(`[...document.querySelectorAll('tr.job-row')].map(r => r.cells[0].innerText.trim())`)
      check(order[0] === `#${second}` && order[1] === `#${first}`, `newest waiting job is first (${order.join(', ')})`)
      await page.shot('approval-jobs-list')

      // Review opens the job with the same plain description in its banner.
      check(await page.eval(`(() => { const b = [...document.querySelectorAll('.jobs-waiting button')].find(b => b.innerText.trim()==='Review'); b.click(); return true })()`), 'clicked Review')
      check(!!(await page.waitForText('Awaiting approval', 6000)), 'the job page shows the approval banner')
      check(!!(await page.waitForText('Destroy web-2', 3000)), 'the banner names what is about to happen')
      await page.shot('approval-job-banner')
      await sleep(100)
    } finally {
      page?.close()
      await server.stop()
    }
  },
}
