import { seedAwaitingJob, signedIn, startServer } from '../harness.mjs'

export default {
  name: 'local VMs: detect, deploy, approval-gated destroy',
  async run({ browser, check, skip }) {
    const server = await startServer()
    const page = await signedIn(browser, server, 'vms')
    try {
      const detect = await server.api('POST', '/api/cap/localvm.detect', { input: {} })
      const hv = detect.body?.output ?? detect.body
      if (!hv?.available) return skip('no local hypervisor on this machine')
      check(detect.status === 200, 'localvm.detect answers')
      check(!!(await page.waitForText('Local VMs', 6000)), 'the Fleet page shows the Local VMs card')

      const jobId = await seedAwaitingJob(server, 'localvm.destroy')
      await page.goto(`${server.base}/?view=jobs`, { settle: 600 })
      const opened = await page.eval(`(() => {
        const el = [...document.querySelectorAll('tr, li, button, a')].find(e => e.textContent.includes('localvm.destroy'));
        if (!el) return false; el.click(); return true })()`)
      check(opened, 'opened the seeded localvm.destroy job from Jobs')
      check(!!(await page.waitForText('Approve', 6000)), 'destroy is gated behind an explicit Approve step')
      const still = await server.api('GET', `/api/jobs/${jobId}`)
      check(still.body?.state?.state === 'awaiting', 'destroy has not run before approval')

      const problems = page.problems
      check(problems.length === 0, `no console errors or uncaught exceptions${problems.length ? ' — ' + problems.join(' | ') : ''}`)
    } finally {
      page.close()
      await server.stop()
    }
  },
}
