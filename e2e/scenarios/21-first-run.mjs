import { signedIn, startServer } from '../harness.mjs'

export default {
  name: 'first run: setup check, the chosen task itself, empty states with actions',
  async run({ browser, check }) {
    const server = await startServer()
    let page
    try {
      // Fresh install: no flag, nothing to manage → the wizard.
      page = await browser.newPage()
      await page.goto(`${server.base}/`, { settle: 800 })
      await page.eval(`localStorage.setItem('remotease.session_token', ${JSON.stringify(server.token)})`)
      await page.goto(`${server.base}/`, { settle: 800 })
      check(!!(await page.waitForText('Welcome to Remotease', 8000)), 'a fresh install opens the wizard')

      // Setup check: SSH client, Claude login, optional CLIs, QEMU.
      check(await page.click('Check this computer'), 'the welcome step offers a setup check')
      check(!!(await page.waitForText('SSH client', 8000)), 'the check lists the SSH client')
      check((await page.text()).includes('Claude login'), 'the check lists the Claude login')
      check((await page.text()).includes('QEMU'), 'the check lists QEMU for local VMs')
      await page.shot('first-run-setup-check')

      // The host report is behind the session token.
      const bare = await fetch(`${server.base}/api/setup/host`)
      check(bare.status === 401, '/api/setup/host needs the session token')
      const host = await server.api('GET', '/api/setup/host')
      check(typeof host.body?.ssh_client === 'boolean' && host.body?.claude && typeof host.body.plugins_dir === 'string', 'the host report has ssh, claude and the plugins path')

      // Free server and link-a-provider go to different places, with no
      // extra confirmation page in between.
      check(await page.click('Get started'), 'moved on to choosing a first box')
      check(await page.click('Link a provider'), 'chose Link a provider')
      check(!!(await page.waitForText('paste an API token to link it', 8000)), 'Link a provider lands on the provider list with its instruction')
      check(!(await page.text()).includes('all set'), 'there is no extra “all set” step')
      await page.shot('first-run-link-provider')

      // Empty states carry an action.
      await page.close()
      page = await signedIn(browser, server, 'fleet')
      check(!!(await page.waitForText('No managed boxes yet', 8000)), 'Fleet is empty on a fresh install')
      check(await page.click('Import a server'), 'the Fleet empty state offers Import a server')
      check(!!(await page.waitForText('Import', 5000)), 'it leads to Import')

      // Plugins shows the real folder.
      await page.close()
      page = await signedIn(browser, server, 'plugins')
      check(!!(await page.waitFor(`document.body.innerText.includes(${JSON.stringify(host.body.plugins_dir)})`, 8000)), 'Plugins shows the real plugins folder')
      await page.shot('first-run-plugins-path')
    } finally {
      page?.close()
      await server.stop()
    }
  },
}
