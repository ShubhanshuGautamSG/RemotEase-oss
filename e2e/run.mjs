// node e2e/run.mjs [scenario-name-filter]
// Exit code is the number of failed checks (capped at 1) so CI can gate on it.
import { readdirSync } from 'node:fs'
import { dirname, join } from 'node:path'
import { fileURLToPath } from 'node:url'
import { startBrowser } from './harness.mjs'

const here = dirname(fileURLToPath(import.meta.url))
const filter = process.argv[2]
const files = readdirSync(join(here, 'scenarios')).filter((f) => f.endsWith('.mjs')).sort()

let failed = 0
let passed = 0
let skipped = 0
const browser = await startBrowser()
try {
  for (const f of files) {
    const scenario = (await import(join(here, 'scenarios', f))).default
    if (filter && !scenario.name.includes(filter)) continue
    console.log(`\n# ${scenario.name}`)
    const ctx = {
      browser,
      check(ok, msg) {
        console.log(`${ok ? 'PASS' : 'FAIL'}  ${msg}`)
        ok ? passed++ : failed++
        return ok
      },
      skip(why) {
        console.log(`SKIP  ${why}`)
        skipped++
      },
    }
    const started = Date.now()
    try {
      await scenario.run(ctx)
    } catch (e) {
      failed++
      console.log(`FAIL  scenario threw: ${e.stack ?? e}`)
    }
    console.log(`      (${((Date.now() - started) / 1000).toFixed(1)}s)`)
  }
} finally {
  await browser.stop()
}
console.log(`\n${passed} passed, ${failed} failed, ${skipped} skipped`)
process.exit(failed ? 1 : 0)
