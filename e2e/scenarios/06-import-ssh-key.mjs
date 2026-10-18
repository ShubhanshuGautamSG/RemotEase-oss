import { signedIn, startServer, startSshd } from '../harness.mjs'

export default {
  name: 'import a server by SSH key (real sshd)',
  async run({ browser, check, skip }) {
    const sshd = await startSshd()
    if (!sshd) return skip('no sshd on this machine')
    const server = await startServer()
    const page = await signedIn(browser, server, 'import')
    try {
      const fill = async (name, value) => {
        const ok = await page.type(name, value)
        if (!ok) throw new Error(`no field ${name}`)
      }
      const importWith = async (key, name) => {
        await page.goto(`${server.base}/?view=import`, { settle: 600 })
        check(await page.click('SSH key'), 'chose “SSH key”')
        await fill('#import-ip', '127.0.0.1')
        await fill('#import-port', String(sshd.port))
        await fill('#import-name', name)
        await fill('#import-user', sshd.user)
        await fill('#import-key', key)
        check(!!(await page.eval(`!document.querySelector('form button[type=submit]').disabled`)), 'Import is enabled once the key looks like a private key')
        check(await page.click('Import VPS'), 'clicked Import VPS')
      }

      // A key the box does not accept: saved, with a message that says what to check.
      await importWith(sshd.strangerKey, 'stranger')
      check(!!(await page.waitForText('Saved, but couldn', 15000)), 'a rejected key says it was saved but could not connect')
      const text = await page.text()
      check(/Check the user, port/.test(text), 'the message says what to check')
      check(await page.eval(`document.querySelector('#import-key').value.includes('PRIVATE KEY')`), 'the page stays on the form so the key can be corrected')
      const err = await page.eval(`document.querySelector('[role=alert]')?.innerText ?? ''`)
      check(!err.includes('PRIVATE KEY') && !err.includes('BEGIN'), 'the error does not echo key material')

      // The authorised key connects, probes, and pins the host key.
      await importWith(sshd.clientKey, 'real-sshd')
      check(!!(await page.waitForText('real-sshd', 15000)) && (await page.text()).includes('Every box you look after'), 'the authorised key imports and lands on the Inventory')
      const list = await server.api('POST', '/api/cap/inventory.vps.list', { input: {} })
      const rows = list.body?.output ?? list.body ?? []
      const row = (Array.isArray(rows) ? rows : rows.vps ?? []).find((v) => v.name === 'real-sshd')
      check(!!row, 'the server is in the inventory')
      check(row?.status === 'reachable' || row?.status === 'imported', `its status is sensible (${row?.status})`)
      check(!!row?.host_key_fp, 'the host key was pinned on first connect')
      check(JSON.stringify(rows).indexOf('PRIVATE KEY') < 0, 'no key material appears in the inventory API')
      const exec = await server.api('POST', '/api/cap/ssh.exec', { input: { vps_id: row?.id, cmd: 'echo hello-from-sshd' } })
      check(JSON.stringify(exec.body).includes('hello-from-sshd'), 'a command runs on the imported server')

      await page.goto(`${server.base}/?view=inventory`, { settle: 800 })
      check((await page.text()).includes('real-sshd'), 'Inventory lists the server')
      await page.shot('import-inventory')
    } finally {
      page.close()
      sshd.stop()
      await server.stop()
    }
  },
}
