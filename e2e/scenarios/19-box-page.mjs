import { signedIn, sleep, startServer, startSshd } from '../harness.mjs'

export default {
  name: 'box page: click a row for status, agents, GitHub, IDE and a Shell',
  async run({ browser, check, skip }) {
    const sshd = await startSshd()
    if (!sshd) return skip('no sshd on this machine')
    const server = await startServer()
    let page
    try {
      const put = await server.api('POST', '/api/cap/secrets.put', { input: { kind: 'key', value: sshd.clientKey } })
      const keyRef = put.body?.output?.ref ?? put.body?.ref
      const add = await server.api('POST', '/api/cap/inventory.vps.add', {
        input: { name: 'page-box', provider: null, ip: '127.0.0.1', ssh_port: sshd.port, ssh_user: sshd.user, key_ref: keyRef },
      })
      const id = add.body?.output?.id ?? add.body?.id
      await server.api('POST', '/api/cap/vps.probe', { input: { vps_id: id } })

      page = await signedIn(browser, server, 'inventory')
      check(!!(await page.waitForText('page-box', 8000)), 'the box is listed')
      // Click the row itself (not a button).
      check(await page.eval(`(() => { const r = [...document.querySelectorAll('tbody tr')].find(r => r.cells[0].innerText.trim()==='page-box'); r.cells[2].click(); return true })()`), 'clicked the row')
      check(!!(await page.waitForText('← all boxes', 5000)), 'the box page opens')
      const text = await page.text()
      check(text.includes(`${sshd.user}@127.0.0.1:${sshd.port}`), 'it shows where the box is and who signs in')
      for (const section of ['Agents', 'IDE', 'GitHub', 'Harden and remove']) {
        check(text.includes(section), `it has a ${section} section`)
      }
      for (const b of ['Shell', 'Open IDE', 'Test connection', 'Dry-run harden', 'Harden', 'Add to my SSH config', 'Clean up', 'Manage agents', 'Check GitHub access']) {
        check(await page.eval(`[...document.querySelectorAll('.box-detail button')].some(x => x.innerText.trim()===${JSON.stringify(b)})`), `button: ${b}`)
      }
      await page.shot('box-page')

      check(await page.click('Check GitHub access'), 'checked GitHub access on the box')
      check(!!(await page.waitForText('git ', 15000)) && /gh (not )?installed/.test(await page.text()), 'the GitHub status comes back')

      check(await page.click('Test connection'), 'tested the connection from the page')
      check(!!(await page.waitForText('page-box is reachable', 15000)), 'the connection test result is reported')

      check(await page.click('Open IDE'), 'tried Open IDE')
      check(!!(await page.waitForText('Couldn’t open the IDE', 10000)), 'an IDE that is not set up says so instead of failing silently')

      check(await page.eval(`(() => { const b = [...document.querySelectorAll('.box-detail button')].find(x => x.innerText.trim()==='Shell'); b.click(); return true })()`), 'clicked Shell')
      check(!!(await page.waitForText('connected', 15000)), 'the Terminal connects to the box')
      let live = []
      for (let i = 0; i < 20 && !live.length; i++) {
        await sleep(250)
        live = ((await server.api('GET', '/api/shells')).body?.shells ?? []).filter((s) => !s.exited && s.vps_id === id)
      }
      check(live.length === 1 && live[0].cli === 'sh', 'a plain shell runs on the box')
    } finally {
      page?.close()
      sshd.stop()
      await server.stop()
    }
  },
}
