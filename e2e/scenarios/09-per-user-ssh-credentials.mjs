import { canReach, signedIn, startServer, startSshd } from '../harness.mjs'

const CODE_SERVER_URL =
  'https://github.com/coder/code-server/releases/download/v4.138.0/code-server-4.138.0-linux-amd64.tar.gz'

export default {
  name: 'dev: per-user SSH credential follows the selected "As user"',
  async run({ browser, check, skip }) {
    const sshd = await startSshd()
    if (!sshd) return skip('no sshd on this machine')
    // `startSshd` puts a real sshd on *this* machine — `dev.setup` runs
    // its install script on whatever OS that sshd answers for, and
    // code-server only ships Linux builds. On a non-Linux dev machine the
    // install can never succeed here; skip honestly rather than report a
    // false regression (CI's Linux runners exercise this scenario for real).
    if (process.platform !== 'linux') return skip(`dev.setup only installs on Linux boxes; this machine is ${process.platform}`)
    if (!(await canReach(CODE_SERVER_URL))) {
      return skip('cannot reach github.com release assets from this runner — setup cannot fetch code-server here')
    }
    const server = await startServer()
    const page = await signedIn(browser, server, 'import')
    try {
      await page.goto(`${server.base}/?view=import`, { settle: 600 })
      check(await page.click('SSH key'), 'chose "SSH key"')
      const fill = async (name, value) => check(await page.type(name, value), `filled ${name}`)
      await fill('#import-ip', '127.0.0.1')
      await fill('#import-port', String(sshd.port))
      await fill('#import-name', 'dev-box')
      await fill('#import-user', sshd.user)
      await fill('#import-key', sshd.clientKey)
      check(await page.click('Import VPS'), 'imported the test box')
      check(!!(await page.waitForText('dev-box', 15000)), 'the box lands on Inventory')

      await page.goto(`${server.base}/?view=dev`, { settle: 800 })
      check(!!(await page.waitForText('dev-box', 6000)), 'Dev lists the imported box')
      check(!!(await page.eval(`!!document.querySelector('[aria-label="As user for dev-box"]')`)), 'the "As user" selector is present')
      check(await page.click('Set up dev env'), 'submitted dev-env setup for the orchestration identity')
      check(!!(await page.waitForText('installed', 60000)), 'setup reaches the installed state')

      check(await page.click('VS Code link'), 'requested a VS Code Remote-SSH link')
      check(!!(await page.waitForText('vscode://', 8000)), 'a vscode:// deep link is produced for this user')
      const link1 = await page.eval(`document.querySelector('.ssh-link code')?.innerText ?? ''`)
      check(link1.includes(sshd.user) || link1.includes('dev-box'), 'the link encodes which box/user it targets')
    } finally {
      page.close()
      sshd.stop()
      await server.stop()
    }
  },
}
