import { mkdirSync, mkdtempSync, readdirSync, readFileSync } from 'node:fs'
import { execFileSync } from 'node:child_process'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { signedIn, sleep, startServer, virtualPasskey } from '../harness.mjs'

export default {
  name: 'security: token rotation and backup download',
  async run({ browser, check }) {
    const server = await startServer()
    const downloads = mkdtempSync(join(tmpdir(), 'remotease-e2e-dl-'))
    const page = await signedIn(browser, server, 'jobs')
    try {
      await page.send('Browser.setDownloadBehavior', { behavior: 'allow', downloadPath: downloads })
      await virtualPasskey(page)
      const stored = () => page.eval(`localStorage.getItem('remotease.session_token')`)
      const old = server.token

      check(await page.click('Session token & backup'), 'opened the “Session token & backup” section')

      // 1. Rotate with no passkey enrolled: the browser follows to the new token.
      check(await page.click('Rotate session token'), 'clicked Rotate (no passkey yet)')
      await page.waitFor(`localStorage.getItem('remotease.session_token') !== ${JSON.stringify(old)}`, 8000)
      const t1 = await stored()
      check(!!t1 && t1 !== old, 'the browser holds a new token')
      check((await server.api('GET', '/api/jobs', undefined, old)).status === 401, 'the old token is rejected immediately')
      check((await server.api('GET', '/api/jobs', undefined, t1)).status === 200, 'the new token works')
      check(readFileSync(join(server.dataDir, 'config.json'), 'utf8').includes(t1), 'the new token is persisted to config.json')
      check(!!(await page.waitForText('Session token rotated', 5000)), 'the UI confirms the rotation')

      // 2. Enrol a passkey: token-only rotation and backup are now refused.
      check(await page.click('Add passkey'), 'clicked Add passkey')
      await page.waitForText('Approvals are now protected', 8000)
      const rot = await server.api('POST', '/api/token/rotate', {}, t1)
      check(rot.status === 403, `token-only rotation is refused (${rot.status})`)
      const bak = await server.api('POST', '/api/backup', {}, t1)
      check(bak.status === 403, `token-only backup download is refused (${bak.status})`)

      // 3. With a passkey tap, rotation works again.
      check(await page.click('Rotate session token'), 'clicked Rotate (passkey enrolled)')
      await page.waitFor(`localStorage.getItem('remotease.session_token') !== ${JSON.stringify(t1)}`, 10000)
      const t2 = await stored()
      check(!!t2 && t2 !== t1, 'a passkey-approved rotation produced another token')
      check((await server.api('GET', '/api/jobs', undefined, t2)).status === 200, 'the token after a passkey rotation works')

      // 4. The backup the browser saves holds data and secrets, not the master key or the token.
      check(await page.click('Download backup'), 'clicked Download backup')
      let files = []
      for (let i = 0; i < 40 && !files.length; i++) {
        await sleep(250)
        files = readdirSync(downloads).filter((f) => f.endsWith('.tar.gz'))
      }
      check(files.length === 1, `the browser saved one backup (${files.join(', ') || 'none'})`)
      if (files.length) {
        const listing = execFileSync('tar', ['tzf', join(downloads, files[0])]).toString()
        check(listing.includes('remotease.db') && listing.includes('secrets/secrets.age'), 'the archive has the database and the sealed secrets')
        check(!listing.includes('secrets.key') && !listing.includes('config.json'), 'the archive has no master key and no config/token')
      }
    } finally {
      page.close()
      await server.stop()
    }
  },
}
