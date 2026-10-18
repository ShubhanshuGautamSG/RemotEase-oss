import { signedIn, startServer } from '../harness.mjs'

export default {
  name: 'PWA: installable, cached shell, honest when the server is down',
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

      // The server stops (the commonest "offline"): the worker still serves the
      // shell, and the page says what happened instead of "could not load".
      // Stopping the process is a real network failure in every Chrome mode;
      // emulated offline does not flip navigator.onLine in new headless.
      const port = server.port
      await server.stop()
      await page.goto(`http://localhost:${port}/?view=inventory`, { settle: 1500 })
      check((await page.text()).includes('Inventory'), 'with the server stopped, the cached app shell still renders')
      const said = await page.waitFor(`/can.t reach remotease/i.test(document.body.innerText)`, 8000)
      check(!!said, `the page says Remotease can't be reached (${JSON.stringify((await page.text()).slice(-160))})`)
      check(/remotease serve/.test(await page.text()), 'and says how to start it again')
      check(!/failed to fetch|could not load inventory/i.test(await page.text()), 'without the raw browser/network wording')
      await page.shot('pwa-server-down')
    } finally {
      page.close()
      await server.stop()
    }
  },
}
