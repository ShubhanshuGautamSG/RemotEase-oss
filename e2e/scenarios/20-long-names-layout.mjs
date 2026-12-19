import { signedIn, startServer } from '../harness.mjs'

const LONG = 'a-very-long-server-name-that-keeps-going-and-going-for-layout-testing-purposes'

export default {
  name: 'layout: a very long box name never pushes actions out of the card, and a collapse toggle always sits beside a title',
  async run({ browser, check }) {
    const server = await startServer()
    try {
      const put = await server.api('POST', '/api/cap/secrets.put', { input: { kind: 'password', value: 'x' } })
      for (const name of ['short', LONG]) {
        await server.api('POST', '/api/cap/inventory.vps.add', {
          input: { name, provider: null, ip: '10.255.255.1', ssh_port: 22, ssh_user: 'root', key_ref: null, password_ref: put.body.ref },
        })
      }
      for (const [label, opts] of [
        ['desktop 1280', { width: 1280, height: 900 }],
        ['laptop 1024', { width: 1024, height: 800 }],
        ['phone', { width: 390, height: 844, mobile: true }],
      ]) {
        for (const view of ['inventory', 'dev']) {
          const page = await signedIn(browser, server, view, opts)
          try {
            check(!!(await page.waitForText(LONG, 8000)), `${label} ${view}: the long name is shown`)
            // Every row button must sit fully inside its card — no clipping, no inner scrollbar.
            const clipped = await page.eval(`(() => {
              const card = document.querySelector('.ui-card'); const cr = card.getBoundingClientRect()
              const body = card.querySelector('.ui-card-body')
              const bad = [...card.querySelectorAll('tbody button')].filter(b => b.offsetParent && b.getBoundingClientRect().right > cr.right + 1)
              return { clipped: bad.length, scroll: body.scrollWidth - body.clientWidth }
            })()`)
            check(clipped.clipped === 0 && clipped.scroll <= 1, `${label} ${view}: row actions fit inside the card (${JSON.stringify(clipped)})`)
            // A toggle with no title would leave an unlabeled empty box once collapsed.
            const lone = await page.eval(`[...document.querySelectorAll('.ui-card-head')].filter(h => h.querySelector('.ui-card-collapse') && !h.querySelector('.ui-card-title')).length`)
            check(lone === 0, `${label} ${view}: every collapse toggle has a card title`)
            if (label === 'desktop 1280') await page.shot(`long-name-${view}`)
          } finally {
            page.close()
          }
        }
      }
    } finally {
      await server.stop()
    }
  },
}
