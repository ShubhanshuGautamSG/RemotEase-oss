import { signedIn, sleep, startServer, startSshd } from '../harness.mjs'

export default {
  name: 'shell from a box: Inventory row button and the Terminal host picker',
  async run({ browser, check, skip }) {
    const sshd = await startSshd()
    if (!sshd) return skip('no sshd on this machine')
    const server = await startServer()
    let page
    try {
      const put = await server.api('POST', '/api/cap/secrets.put', { input: { kind: 'key', value: sshd.clientKey } })
      const keyRef = put.body?.output?.ref ?? put.body?.ref
      const add = await server.api('POST', '/api/cap/inventory.vps.add', {
        input: { name: 'shell-box', provider: null, ip: '127.0.0.1', ssh_port: sshd.port, ssh_user: sshd.user, key_ref: keyRef },
      })
      const id = add.body?.output?.id ?? add.body?.id
      check(Number.isInteger(id), 'seeded a box with a working key')
      await server.api('POST', '/api/cap/vps.probe', { input: { vps_id: id } })

      const live = async () =>
        ((await server.api('GET', '/api/shells')).body?.shells ?? []).filter((s) => !s.exited && s.vps_id === id)
      const waitLive = async (n) => {
        let l = []
        for (let i = 0; i < 40 && l.length < n; i++) {
          await sleep(250)
          l = await live()
        }
        return l
      }

      // 1. The Shell button on the Inventory row.
      page = await signedIn(browser, server, 'inventory')
      check(!!(await page.waitForText('shell-box', 8000)), 'the box is listed')
      await page.shot('inventory-shell-button')
      check(await page.eval(`(() => { const r = [...document.querySelectorAll('tbody tr')].find(r => r.cells[0].innerText.trim()==='shell-box'); const b = [...r.querySelectorAll('button')].find(b => b.innerText.trim()==='Shell'); if (!b) return false; b.click(); return true })()`), 'clicked Shell on the row')
      check(!!(await page.waitForText('connected', 15000)), 'the Terminal opens connected to it')
      const first = await waitLive(1)
      check(first.length === 1 && first[0].cli === 'sh', 'a plain sh session runs on that box')
      check((await page.eval(`document.querySelector('select[aria-label=Host]').selectedOptions[0].innerText`)).includes('shell-box'), 'the host picker shows the box')
      await page.shot('terminal-box-shell')

      // 2. End it, then use the host picker from a plain Terminal visit.
      check(await page.click('End session'), 'clicked End session')
      check(await page.eval(`(() => { const d = document.querySelector('[role=dialog]'); const b = [...d.querySelectorAll('button')].find(b => b.innerText.trim()==='End session'); b.click(); return true })()`), 'confirmed')
      for (let i = 0; i < 40 && (await live()).length; i++) await sleep(250)
      await page.goto(`${server.base}/?view=terminal`, { settle: 800 })
      check(await page.eval(`document.querySelector('select[aria-label=Host]').selectedOptions[0].innerText.includes('This computer')`), 'a fresh Terminal visit defaults to this computer')
      check(await page.eval(`(() => { const s = document.querySelector('select[aria-label=Host]'); const o = [...s.options].find(o => o.innerText.includes('shell-box')); if (!o) return false; const set = Object.getOwnPropertyDescriptor(HTMLSelectElement.prototype, 'value').set; set.call(s, o.value); s.dispatchEvent(new Event('change', { bubbles: true })); return true })()`), 'picked the box in the host picker')
      check(await page.eval(`(() => { const el = document.querySelector('input[name=cli][value=sh]'); el.click(); return true })()`), 'chose the plain shell')
      check(await page.click('Open shell'), 'clicked Open shell')
      const second = await waitLive(1)
      check(second.length === 1 && second[0].cli === 'sh', 'the picker started a plain shell on the box')
      await page.shot('terminal-host-picker')
    } finally {
      page?.close()
      sshd.stop()
      await server.stop()
    }
  },
}
