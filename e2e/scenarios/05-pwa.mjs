import { signedIn, sleep, startServer } from '../harness.mjs'

export default {
  name: 'PWA: installable, cached shell, honest offline state',
  async run({ browser, check }) {
    const server = await startServer()
    const page = await signedIn(browser, server, 'inventory')
    try {
      await page.waitFor(`navigator.serviceWorker.getRegistration().then(r => !!r && !!r.active)`, 10000)
      const mf = await page.send('Page.getAppManifest')
      check(!mf.errors?.length, `the manifest parses without errors ${JSON.stringify(mf.errors ?? [])}`)
      const inst = await page.send('Page.getInstallabilityErrors')
      check(!inst.installabilityErrors?.length, `the app is installable ${JSON.stringify(inst.installabilityErrors ?? [])}`)
      check((await page.eval(`navigator.serviceWorker.getRegistration().then(r => r && r.active ? 'active' : 'inactive')`)) === 'active', 'the service worker is active')
      const cached = await page.eval(`caches.keys().then(async ks => { const c = await caches.open(ks[0]); return (await c.keys()).map(r => new URL(r.url).pathname) })`)
      check(Array.isArray(cached) && cached.includes('/index.html'), `the app shell is cached (${JSON.stringify(cached)})`)
      check(!cached.some((u) => u.startsWith('/api')), 'no API response is ever cached')
      const csp = page.events.filter((e) => e.method === 'Log.entryAdded' && /Content Security Policy/i.test(JSON.stringify(e.params)))
      check(csp.length === 0, `no CSP violations while loading and registering the worker (${csp.length})`)

      // Offline: the shell comes from the worker and the page says what is wrong.
      await page.send('Network.emulateNetworkConditions', { offline: true, latency: 0, downloadThroughput: 0, uploadThroughput: 0 })
      await page.goto(`${server.base}/?view=inventory`, { settle: 1500 })
      const body = await page.text()
      check(body.length > 20, 'an offline reload still renders the app shell')
      check(/offline|can.t reach|unreachable|connection/i.test(body), `the offline state is explained (${JSON.stringify(body.slice(0, 120))})`)
      await page.shot('pwa-offline')
      await page.send('Network.emulateNetworkConditions', { offline: false, latency: 0, downloadThroughput: -1, uploadThroughput: -1 })
      await sleep(200)
    } finally {
      page.close()
      await server.stop()
    }
  },
}
