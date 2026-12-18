import { mkdirSync, mkdtempSync, writeFileSync, chmodSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { signedIn, sleep, startServer } from '../harness.mjs'

export default {
  name: 'sessions: an operator session survives navigation and reload; only End session stops it',
  async run({ browser, check }) {
    // A stand-in agent CLI that stays alive, so the operator session is
    // deterministic and never talks to a real model. The real `claude` is
    // kept off PATH.
    const bin = join(mkdtempSync(join(tmpdir(), 'remotease-e2e-bin-')), 'bin')
    mkdirSync(bin)
    writeFileSync(join(bin, 'claude'), '#!/bin/sh\necho "fake claude ready $$"\nexec cat\n')
    chmodSync(join(bin, 'claude'), 0o755)
    const server = await startServer({ env: { PATH: `${bin}:/usr/local/bin:/usr/bin:/bin` } })
    let page
    try {
      page = await signedIn(browser, server, 'terminal')
      const shells = async () => (await server.api('GET', '/api/shells')).body?.shells ?? []
      const nav = (label) =>
        page.eval(`[...document.querySelectorAll('.app-nav button')].find(b => b.innerText.trim().startsWith(${JSON.stringify(label)})).click()`)

      check(await page.eval(`(() => { const el = document.querySelector('.operator-toggle input'); if (!el) return false; el.click(); return true })()`), 'ticked Ask Remotease')
      check(await page.click('Open shell'), 'opened an operator session')
      check(!!(await page.waitForText('connected', 10000)), 'the session connects')
      const first = (await shells()).filter((s) => !s.exited)
      check(first.length === 1 && first[0].operator === true, 'the server has exactly one live operator session')
      const id = first[0].id
      await page.shot('session-live')

      // Leave the page inside the app (this unmounts the Terminal) and return.
      await nav('Inventory')
      await sleep(600)
      const mid = (await shells()).filter((s) => !s.exited)
      check(mid.length === 1 && mid[0].id === id, 'the operator session keeps running while on another page')
      await nav('Terminal')
      check(!!(await page.waitForText('connected', 10000)), 'coming back reattaches to it')
      check(!!(await page.waitFor(`[...document.querySelectorAll('button')].some(b => b.innerText.trim()==='End session')`, 5000)), 'End session is offered for the live session')
      const back = (await shells()).filter((s) => !s.exited)
      check(back.length === 1 && back[0].id === id, 'no second session was started')

      // A full reload also finds it again.
      await page.goto(`${server.base}/?view=terminal`, { settle: 800 })
      check(!!(await page.waitForText('connected', 10000)), 'a reload reattaches too')
      check((await shells()).filter((s) => !s.exited).length === 1, 'still one session after the reload')
      check(await page.eval(`document.querySelector('.operator-toggle input').checked`), 'and it is shown as an operator session')

      // Replacing or ending it asks first; keeping it changes nothing.
      check(await page.click('New session'), 'clicked New session')
      check(!!(await page.waitForText('Replace this session?', 4000)), 'it asks before replacing the running session')
      await page.shot('session-new-confirm')
      check(await page.click('Keep it running'), 'chose to keep it')
      await sleep(300)
      const kept = (await shells()).filter((s) => !s.exited)
      check(kept.length === 1 && kept[0].id === id, 'the session is untouched')

      check(await page.click('End session'), 'clicked End session')
      check(await page.eval(`(() => { const d = document.querySelector('[role=dialog]'); const b = [...d.querySelectorAll('button')].find(b => b.innerText.trim()==='End session'); if (!b) return false; b.click(); return true })()`), 'confirmed')
      let live = 1
      for (let i = 0; i < 40 && live > 0; i++) {
        await sleep(250)
        live = (await shells()).filter((s) => !s.exited).length
      }
      check(live === 0, 'only now is the server-side session gone')
      check(!!(await page.waitFor(`[...document.querySelectorAll('button')].some(b => b.innerText.trim()==='Open shell')`, 5000)), 'the page offers Open shell again')
    } finally {
      page?.close()
      await server.stop()
    }
  },
}
