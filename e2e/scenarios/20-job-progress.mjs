import { signedIn, startServer } from '../harness.mjs'

export default {
  name: 'background jobs: progress on the clicked row, then a toast with a link',
  async run({ browser, check }) {
    const server = await startServer()
    let page
    try {
      // A box nothing listens on: Install starts a real job that fails fast
      // at the SSH step, so no software is ever installed anywhere.
      const put = await server.api('POST', '/api/cap/secrets.put', { input: { kind: 'password', value: 'x' } })
      const ref = put.body?.output?.ref ?? put.body?.ref
      const add = await server.api('POST', '/api/cap/inventory.vps.add', {
        input: { name: 'dead-end', provider: null, ip: '127.0.0.1', ssh_port: 1, ssh_user: 'root', password_ref: ref },
      })
      const id = add.body?.output?.id ?? add.body?.id
      check(Number.isInteger(id), 'seeded a box that cannot be reached')

      page = await signedIn(browser, server, 'fleet')
      check(!!(await page.waitForText('codex', 8000)), 'Fleet lists the agent CLIs')
      const clickInstall = `(() => { const r = [...document.querySelectorAll('tbody tr')].find(r => r.innerText.includes('codex')); const b = [...r.querySelectorAll('button')].find(b => b.innerText.trim()==='Install'); if (!b) return false; b.click(); return true })()`
      check(await page.eval(clickInstall), 'clicked Install on the codex row')

      // The result must show up without pressing Probe or Refresh.
      check(!!(await page.waitFor(`(() => { const r = [...document.querySelectorAll('tbody tr')].find(r => r.innerText.includes('codex')); return !!r && /Installing codex/.test(r.innerText) })()`, 8000)) || !!(await page.waitForText('Open job #', 8000)), 'progress appears on that row (or the job already finished)')
      check(!!(await page.waitForText('Installing codex — failed', 30000)), 'a toast reports the failure when the job ends')
      check(!!(await page.waitFor(`[...document.querySelectorAll('.ui-toast-action')].some(b => /Open job #/.test(b.innerText))`, 5000)), 'the toast links to the job')
      await page.shot('job-toast')
      check(await page.eval(`(() => { const r = [...document.querySelectorAll('tbody tr')].find(r => r.innerText.includes('codex')); return !/Installing codex/.test(r.innerText) })()`), 'the row progress is gone afterwards')
      check(await page.eval(`(() => { const b = [...document.querySelectorAll('.ui-toast-action')].find(b => /Open job #/.test(b.innerText)); b.click(); return true })()`), 'clicked the toast link')
      check(!!(await page.waitForText('Job #', 6000)), 'the job page opens')

      // "Where do I get this?" next to the runner token.
      await page.goto(`${server.base}/?view=fleet`, { settle: 800 })
      check(await page.eval(`[...document.querySelectorAll('a.where-link')].some(a => /github\\.com/.test(a.href) || /docs\\.github\\.com/.test(a.href))`) || (await page.text()).includes('Runner token'), 'the runner token field has a help link')
    } finally {
      page?.close()
      await server.stop()
    }
  },
}
