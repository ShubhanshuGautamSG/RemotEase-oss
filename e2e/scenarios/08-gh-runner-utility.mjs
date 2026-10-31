import { execSync } from 'node:child_process'
import { canReach, seedGhRunnerRecord, signedIn, startServer, startSshd } from '../harness.mjs'

const RUNNER_TARBALL_URL =
  'https://github.com/actions/runner/releases/download/v2.338.1/actions-runner-linux-x64-2.338.1.tar.gz'

// gh_runner.setup refuses to run any step for a non-root login until it
// confirms passwordless sudo (`sudo -n true`) — see gh_runner_setup.rs. The
// test box signs in as whatever user runs this suite, so the approval-park
// assertion only makes sense when that's actually available here.
function hasPasswordlessSudo() {
  try {
    execSync('sudo -n true', { stdio: 'ignore' })
    return true
  } catch {
    return false
  }
}

export default {
  name: 'GitHub Actions runner utility: setup form parks for approval, status rejects an injected service name',
  async run({ browser, check, skip }) {
    const sshd = await startSshd()
    if (!sshd) return skip('no sshd on this machine')
    const server = await startServer()
    const page = await signedIn(browser, server, 'import')
    try {
      // Reuse the import flow to get a real box backed by the test sshd.
      await page.goto(`${server.base}/?view=import`, { settle: 600 })
      check(await page.click('SSH key'), 'chose "SSH key"')
      const fill = async (name, value) => check(await page.type(name, value), `filled ${name}`)
      await fill('#import-ip', '127.0.0.1')
      await fill('#import-port', String(sshd.port))
      await fill('#import-name', 'runner-box')
      await fill('#import-user', sshd.user)
      await fill('#import-key', sshd.clientKey)
      check(await page.click('Import VPS'), 'imported the test box')
      check(!!(await page.waitForText('runner-box', 15000)), 'the box lands on Inventory')
      const list = await server.api('POST', '/api/cap/inventory.vps.list', { input: {} })
      const rows = list.body?.output ?? list.body ?? []
      const row = (Array.isArray(rows) ? rows : rows.vps ?? []).find((v) => v.name === 'runner-box')
      check(!!row, 'the box is in inventory')

      await page.goto(`${server.base}/?view=fleet`, { settle: 800 })
      check(!!(await page.waitForText('GitHub Actions runner', 6000)), 'Fleet shows the GH runner card')
      check(!!(await page.waitForText('No runner installed', 6000)), 'no runner is installed yet')
      check(await page.type('input[placeholder*="github.com"]', 'https://github.com/acme/widgets'), 'filled repo URL')
      check(await page.type('input[type=password]', 'ghp_faketoken'), 'filled runner token')
      check(await page.click('Set up GH runner'), 'opened the setup modal')
      check(!!(await page.waitForText('register_and_start', 8000)), 'the preview shows the approval step')
      if (!hasPasswordlessSudo()) {
        skip('no passwordless sudo for the login user on this machine — setup cannot progress past its sudo precheck here')
      } else if (!(await canReach(RUNNER_TARBALL_URL))) {
        skip('cannot reach github.com release assets from this runner — setup cannot fetch the runner tarball here')
      } else {
        check(!!(await page.waitForText('Awaiting approval', 60000)), 'setup job parks for approval instead of running unattended')
      }

      // The injected-service-name regression (finding #1 / Task 2), proven live.
      // `name` is only ever a KV lookup key — never shell-interpolated — so
      // the real attack surface is a tampered `service_name` *inside* a
      // stored record (e.g. a corrupted disk/backup restore). Plant one
      // directly, bypassing setup, the same way a bad restore would.
      await seedGhRunnerRecord(server, {
        vps_id: row.id,
        name: 'default',
        repo_url: 'https://github.com/acme/widgets',
        labels: 'self-hosted',
        runner_version: '2.338.1',
        work_dir: '/opt/gh-runner/default',
        service_name: 'actions.runner.default;touch /tmp/remotease-status-pwned',
        installed_at: Math.floor(Date.now() / 1000),
        status: 'installed',
      })
      const malicious = await server.api('POST', '/api/cap/util.gh_runner.status', {
        input: { vps_id: row.id, name: 'default' },
      })
      check(malicious.status >= 400 && malicious.body?.code === 'invalid_input', `tampered stored service_name is rejected (${malicious.status} ${malicious.body?.code})`)
      const exec = await server.api('POST', '/api/cap/ssh.exec', { input: { vps_id: row.id, cmd: 'test -f /tmp/remotease-status-pwned && echo PWNED || echo clean' } })
      check(JSON.stringify(exec.body).includes('clean'), 'no injected command ran on the box')
    } finally {
      page.close()
      sshd.stop()
      await server.stop()
    }
  },
}
