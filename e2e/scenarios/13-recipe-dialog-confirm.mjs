import { DatabaseSync } from 'node:sqlite'
import { join } from 'node:path'
import { signedIn, sleep, startServer } from '../harness.mjs'

/** A box nothing listens on: the dry run still renders, and a real run fails
 * fast with "connection refused" without touching any machine. */
async function addDeadBox(server, name = 'dead-box') {
  const put = await server.api('POST', '/api/cap/secrets.put', { input: { kind: 'password', value: 'x' } })
  const row = await server.api('POST', '/api/cap/inventory.vps.add', {
    input: { name, provider: null, ip: '127.0.0.1', ssh_port: 1, ssh_user: 'root', password_ref: put.body.ref },
  })
  return row.body.id
}

const jobs = async (server) => (await server.api('GET', '/api/jobs')).body

export default {
  name: 'recipe dialogs: Harden asks first, and a finished run can always be run again',
  async run({ browser, check }) {
    const server = await startServer()
    const page = await signedIn(browser, server, 'inventory')
    try {
      const vpsId = await addDeadBox(server)
      await page.goto(`${server.base}/?view=inventory`, { settle: 800 })

      // 1. One click on Harden only previews. Nothing real is submitted.
      check(await page.click('Harden'), 'clicked Harden')
      check(!!(await page.waitForText('waits for your approval', 10000)), 'the dialog previews the steps')
      const dialog = await page.eval(`document.querySelector('[role=dialog]').innerText`)
      check(/right away, before any approval/.test(dialog), 'it says which steps run before approval')
      check(/Firewall/.test(dialog) && /port 1\b/.test(dialog) && /every other incoming connection is blocked/.test(dialog), 'it warns that the firewall blocks everything but SSH, naming the port')
      check(/switch\s+off root and password login/.test(dialog.replace(/\s+/g, ' ')), 'it says root login is only switched off after approval')
      await sleep(1500)
      let list = await jobs(server)
      check(list.length === 1 && list[0].state.state === 'done', `only the dry-run preview job exists (${list.map((j) => j.state.state)})`)
      check(!(await page.eval(`localStorage.getItem('harden:${vpsId}')`)), 'no real job is remembered yet')
      await page.shot('harden-confirm-dialog')

      // 2. Cancel leaves the box alone.
      check(await page.click('Cancel'), 'Cancel closes the dialog')
      await sleep(800)
      list = await jobs(server)
      check(list.length === 1, 'cancelling submitted nothing')

      // 3. Run starts it for real (the dead box fails fast), and the dialog offers Run again.
      check(await page.click('Harden'), 'reopened Harden')
      await page.waitForText('waits for your approval', 10000)
      check(await page.click('Harden dead-box'), 'pressed the explicit Harden dead-box button')
      check(!!(await page.waitForText('Job failed', 15000)), 'the real run started and failed on the unreachable box')
      list = await jobs(server)
      check(list.length === 3, `a second preview and the real job exist (${list.length})`)
      check(!!(await page.waitFor(`[...document.querySelectorAll('[role=dialog] button')].some(b => b.innerText.trim() === 'Run again')`, 3000)), 'a failed run offers Run again')
      await page.shot('harden-run-failed-run-again')

      // 4. A cancelled job (or one interrupted by a restart) is not a dead end.
      const real = list.at(-1)
      const db = new DatabaseSync(join(server.dataDir, 'remotease.db'))
      db.exec('PRAGMA busy_timeout = 5000')
      db.prepare(`UPDATE jobs SET state = 'cancelled' WHERE id = ?`).run(real.id)
      db.close()
      await page.click('Close')
      await sleep(500)
      await page.goto(`${server.base}/?view=inventory`, { settle: 800 })
      check(await page.click('Harden'), 'reopened Harden after the job was cancelled')
      check(!!(await page.waitForText('This run was stopped', 8000)), 'the dialog says the earlier run was stopped')
      check(!!(await page.waitFor(`[...document.querySelectorAll('[role=dialog] button')].some(b => b.innerText.trim() === 'Run again')`, 3000)), 'and offers Run again')
      await page.shot('harden-cancelled-run-again')
      check(await page.click('Run again'), 'clicked Run again')
      check(!!(await page.waitForText('waits for your approval', 10000)), 'it goes back to the preview, not straight into a new run')
      check(!(await page.eval(`localStorage.getItem('harden:${vpsId}')`)), 'the stale job id was forgotten')
      list = await jobs(server)
      check(!list.some((j) => j.id > real.id && j.capability === 'vps.harden' && !(j.state.state === 'done' && j.requires_approval === false)), 'Run again submitted no real job by itself')
      check(await page.click('Harden dead-box'), 'Harden dead-box runs it again')
      check(!!(await page.waitForText('Job failed', 15000)), 'the new run started')

      // 5. A job id that no longer exists is dropped too.
      await page.click('Close')
      await page.eval(`localStorage.setItem('harden:${vpsId}', '99999')`)
      await page.goto(`${server.base}/?view=inventory`, { settle: 800 })
      check(await page.click('Harden'), 'reopened Harden with a stored id for a missing job')
      check(!!(await page.waitForText('waits for your approval', 10000)), 'it shows the preview instead of an error')
      check(!(await page.eval(`localStorage.getItem('harden:${vpsId}')`)), 'the unknown id was forgotten')
    } finally {
      page.close()
      await server.stop()
    }
  },
}
