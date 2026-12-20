import { signedIn, sleep, startMockProvider, startServer } from '../harness.mjs'

export default {
  name: 'destroy a provider server from Inventory (mock provider, approval-gated)',
  async run({ browser, check }) {
    const provider = await startMockProvider()
    const server = await startServer({ env: { REMOTEASE_TEST_PROVIDER_BASE_URL: provider.url } })
    let page
    try {
      const link = await server.api('POST', '/api/cap/provider.link', { input: { provider: 'hetzner', token: 'mock-token' } })
      check(link.status === 200, `linked the mock provider (${link.status})`)
      const add = (name, prov, ext) =>
        server.api('POST', '/api/cap/inventory.vps.add', {
          input: { name, provider: prov, ip: '203.0.113.9', ssh_port: 22, ssh_user: 'root', external_id: ext },
        })
      await add('cloud-box', 'hetzner', '4242')
      await add('other-cloud', 'vultr', 'abc-1') // provider not linked
      await add('my-own', null, null)

      page = await signedIn(browser, server, 'inventory')
      const buttons = () => page.eval(`[...document.querySelectorAll('tbody tr')].map(r => r.cells[0].innerText.trim() + ': ' + [...r.querySelectorAll('button')].map(b => b.innerText.trim()).join(' | '))`)
      const rows = await buttons()
      check(rows.find((r) => r.startsWith('cloud-box'))?.includes('Destroy server | Test connection') || rows.find((r) => r.startsWith('cloud-box'))?.includes('Destroy server'), 'a provider box offers Destroy server')
      check(rows.find((r) => r.startsWith('cloud-box'))?.includes('Forget'), 'and Forget instead of Clean up')
      check(!rows.find((r) => r.startsWith('my-own'))?.includes('Destroy server'), 'an imported box has no Destroy server')

      // Unlinked provider: explained and blocked.
      await page.eval(`[...document.querySelectorAll('tbody tr')].find(r => r.cells[0].innerText.trim()==='other-cloud').querySelector('button.ui-btn-danger').click()`)
      check(!!(await page.waitForText('is not linked', 5000)), 'an unlinked provider says it cannot delete the server')
      await page.shot('destroy-unlinked')
      await page.click('Cancel')

      // Linked provider: type the name to enable.
      await page.eval(`[...document.querySelectorAll('tbody tr')].find(r => r.cells[0].innerText.trim()==='cloud-box').querySelector('button.ui-btn-danger').click()`)
      await page.waitForText('permanently deletes', 5000)
      const enabled = () => page.eval(`[...document.querySelectorAll('[role=dialog] button')].find(b => b.innerText.trim()==='Destroy server').disabled === false`)
      check(!(await enabled()), 'Destroy server is disabled until the name is typed')
      await page.type('[role=dialog] input', 'wrong-name')
      check(!(await enabled()), 'a wrong name keeps it disabled')
      await page.type('[role=dialog] input', 'cloud-box')
      check(!!(await enabled()), 'the exact name enables it')
      await page.shot('destroy-confirm')
      check(await page.eval(`[...document.querySelectorAll('[role=dialog] button')].find(b => b.innerText.trim()==='Destroy server').click() || true`), 'submitted the destroy job')

      // It parks for approval; nothing was deleted at the provider yet.
      check(!!(await page.waitForText('Awaiting approval', 10000)), 'the job waits for approval')
      await sleep(1000)
      check(!provider.requests.some((r) => r.method === 'DELETE'), 'the provider has not been asked to delete anything yet')
      await page.shot('destroy-awaiting')

      check(await page.click('Approve'), 'approved the job')
      check(!!(await page.waitFor(`document.body.innerText.includes('server 4242 destroyed')`, 15000)), 'the job finished')
      const del = provider.requests.filter((r) => r.method === 'DELETE')
      check(del.length === 1 && del[0].url === '/servers/4242', `exactly one DELETE /servers/4242 reached the mock (${JSON.stringify(del.map((d) => d.url))})`)
      check(del[0]?.auth === 'Bearer mock-token', 'with the linked token')

      // The row is marked destroyed; forgetting it is now plain housekeeping.
      await page.goto(`${server.base}/?view=inventory`, { settle: 800 })
      const after = await buttons()
      const row = after.find((r) => r.startsWith('cloud-box'))
      check(!!row && !row.includes('Destroy server'), `the destroyed box no longer offers Destroy (${row})`)
      check((await page.text()).includes('destroyed'), 'its status reads destroyed')
    } finally {
      page?.close()
      await server.stop()
      await provider.stop()
    }
  },
}
