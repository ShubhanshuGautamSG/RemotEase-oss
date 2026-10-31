import { signedIn, startServer, startSshd, sleep } from '../harness.mjs'

export default {
  name: 'a job awaiting approval shows on Backlog/Jobs and Approve resumes it to completion',
  async run({ browser, check, skip }) {
    const sshd = await startSshd()
    if (!sshd) return skip('no sshd on this machine')
    const server = await startServer()
    const page = await signedIn(browser, server, 'import')
    try {
      // A real box with a live, resumable job behind its approval gate —
      // `seedAwaitingJob`'s direct-sqlite row has no in-process task handle,
      // so approving it only proves the gate exists, not that approval
      // actually resumes work (the runner heals a handle-less "awaiting"
      // job straight to `interrupted` on approve — see runner.rs's
      // `approve_inner`). dev.uninstall's teardown script is always-exit-0
      // even when nothing was ever installed, so it completes cleanly here.
      await page.goto(`${server.base}/?view=import`, { settle: 600 })
      check(await page.click('SSH key'), 'chose "SSH key"')
      const fill = async (name, value) => check(await page.type(name, value), `filled ${name}`)
      await fill('#import-ip', '127.0.0.1')
      await fill('#import-port', String(sshd.port))
      await fill('#import-name', 'approval-box')
      await fill('#import-user', sshd.user)
      await fill('#import-key', sshd.clientKey)
      check(await page.click('Import VPS'), 'imported the test box')
      check(!!(await page.waitForText('approval-box', 15000)), 'the box lands on Inventory')
      const list = await server.api('POST', '/api/cap/inventory.vps.list', { input: {} })
      const rows = list.body?.output ?? list.body ?? []
      const row = (Array.isArray(rows) ? rows : rows.vps ?? []).find((v) => v.name === 'approval-box')
      check(!!row, 'the box is in inventory')

      const submitted = await server.api('POST', '/api/cap/dev.uninstall', { input: { vps_id: row.id } })
      check(submitted.status === 200, 'dev.uninstall job submitted')
      const jobId = submitted.body?.output?.job_id ?? submitted.body?.job_id
      check(Number.isInteger(jobId), 'got a job id')

      await page.goto(`${server.base}/?view=jobs`, { settle: 800 })
      check(!!(await page.waitForText('dev.uninstall', 6000)), 'the awaiting job is listed')
      const opened = await page.eval(`(() => {
        const el = [...document.querySelectorAll('tr, li, button, a')].find(e => e.textContent.includes('dev.uninstall'));
        if (!el) return false; el.click(); return true })()`)
      check(opened, 'opened the job')
      await sleep(500)
      check(!!(await page.waitForText('Approve', 6000)), 'JobView shows the Approve action')
      check(await page.click('Approve'), 'clicked Approve')

      let state = 'awaiting'
      for (let i = 0; i < 120 && (state === 'awaiting' || state === 'running'); i++) {
        await sleep(250)
        state = (await server.api('GET', `/api/jobs/${jobId}`)).body?.state?.state
      }
      check(state === 'done', `the gate cleared and the job actually ran to completion (state=${state})`)
      await page.shot('job-approved')
    } finally {
      page.close()
      sshd.stop()
      await server.stop()
    }
  },
}
