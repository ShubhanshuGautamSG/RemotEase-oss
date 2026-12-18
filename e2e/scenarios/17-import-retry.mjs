import { signedIn, sleep, startServer, startSshd } from '../harness.mjs'

export default {
  name: 'import: a failed connection is retried on the same entry, never duplicated',
  async run({ browser, check, skip }) {
    const sshd = await startSshd()
    if (!sshd) return skip('no sshd on this machine')
    const server = await startServer()
    let page
    try {
      page = await signedIn(browser, server, 'import')
      const fill = async (sel, v) => {
        if (!(await page.type(sel, v))) throw new Error(`no field ${sel}`)
      }
      const rowsNow = async () => {
        const r = await server.api('POST', '/api/cap/inventory.vps.list', { input: {} })
        const rows = r.body?.output ?? r.body ?? []
        return Array.isArray(rows) ? rows : rows.vps ?? []
      }

      // An invalid port is refused with a message, not turned into 22.
      check(await page.click('SSH key'), 'chose SSH key')
      await fill('#import-ip', '127.0.0.1')
      await fill('#import-port', 'abc')
      await fill('#import-name', 'retry-box')
      await fill('#import-user', sshd.user)
      await fill('#import-key', sshd.strangerKey)
      await page.click('Import VPS')
      check(!!(await page.waitForText('SSH port must be a whole number', 6000)), 'a bad port is rejected out loud')
      check((await rowsNow()).length === 0, 'and nothing was saved')

      // The wrong key: saved once, explained, with Remove offered.
      await page.eval(`(() => { const e = document.querySelector('#import-port'); e.focus(); e.select(); return true })()`)
      await page.type('#import-port', String(sshd.port))
      await page.click('Import VPS')
      check(!!(await page.waitForText('Likely cause', 15000)), 'a rejected key explains the likely cause')
      check(!!(await page.waitForText('not reachable yet', 3000)), 'the kept entry is shown with Fix / Remove choices')
      await page.shot('import-failed')
      check((await rowsNow()).length === 1, 'exactly one entry exists after the failure')

      // Fix the credentials and retry: the same entry is updated.
      await page.eval(`(() => { const e = document.querySelector('#import-key'); e.focus(); e.select(); return true })()`)
      await page.type('#import-key', sshd.clientKey)
      check(await page.click('Retry connection'), 'clicked Retry connection')
      check(!!(await page.waitForText('Connected to retry-box', 15000)), 'the retry connects')
      const rows = await rowsNow()
      check(rows.length === 1 && rows[0].status !== 'unreachable', `still exactly one entry, now reachable (${rows.length}, ${rows[0]?.status})`)
      await page.shot('import-success-card')

      // Open shell goes straight to a plain shell on that box.
      check(await page.click('Open shell'), 'clicked Open shell')
      check(!!(await page.waitForText('connected', 15000)), 'the shell connects')
      let live = []
      for (let i = 0; i < 20 && live.length === 0; i++) {
        await sleep(250)
        live = ((await server.api('GET', '/api/shells')).body?.shells ?? []).filter((s) => !s.exited && s.vps_id === rows[0].id)
      }
      check(live.length === 1 && live[0].cli === 'sh', 'a plain sh session is running on the imported box')
      await page.shot('import-open-shell')
    } finally {
      page?.close()
      sshd.stop()
      await server.stop()
    }
  },
}
