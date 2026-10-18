import { seedAwaitingJob, signedIn, startServer, virtualPasskey, sleep } from '../harness.mjs'

export default {
  name: 'approvals: a passkey is required once one is enrolled',
  async run({ browser, check }) {
    const server = await startServer()
    const jobId = await seedAwaitingJob(server)
    const page = await signedIn(browser, server, 'jobs')
    try {
      check(!!(await virtualPasskey(page)), 'virtual authenticator attached')
      check(!!(await page.waitForText('Not protected', 6000)), 'Jobs says approvals are not protected before enrolment')

      // Before a passkey exists, the token alone gets past the gate (the job
      // has no live runner here, so the gate is all that is under test).
      const open = await server.api('GET', '/api/passkeys')
      check(open.body?.required === false, 'server does not yet require a passkey')

      check(await page.click('Add passkey'), 'clicked Add passkey')
      check(!!(await page.waitForText('Approvals are now protected', 8000)), 'UI confirms the passkey was added')
      const status = await server.api('GET', '/api/passkeys')
      check(status.body?.required === true && status.body.passkeys.length === 1, 'server now requires a passkey for approvals')
      await page.shot('passkey-protected')

      // What an agent that holds the token would try.
      const denied = await server.api('POST', `/api/jobs/${jobId}/approve`, {})
      check(denied.status === 403 && denied.body?.code === 'passkey_required', `token-only approval is refused (${denied.status} ${denied.body?.code})`)
      const still = await server.api('GET', `/api/jobs/${jobId}`)
      check(still.body?.state?.state === 'awaiting', 'the job is still parked after the refused approval')

      // A second passkey cannot be planted with the token alone.
      const plant = await server.api('POST', '/api/passkeys/register/options', {})
      check(
        plant.status === 200 && !!plant.body?.step_up,
        `adding another passkey demands an existing passkey's assertion first (step_up ${plant.body?.step_up ? 'present' : 'MISSING'}, keys: ${Object.keys(plant.body ?? {}).join(',')})`,
      )

      // The human path: open the job, press Approve, tap the key.
      const opened = await page.eval(`(() => {
        const el = [...document.querySelectorAll('tr, li, button, a')].find(e => e.textContent.includes('vps.harden'));
        if (!el) return false; el.click(); return true })()`)
      check(opened, 'opened the job from the Jobs list')
      await sleep(800)
      check(await page.click('Approve'), 'clicked Approve')
      let lastUsed = null
      for (let i = 0; i < 40 && !lastUsed; i++) {
        await sleep(250)
        lastUsed = (await server.api('GET', '/api/passkeys')).body?.passkeys?.[0]?.last_used_at
      }
      check(!!lastUsed, 'the passkey assertion was verified and recorded as used')
      await page.shot('passkey-approved')
    } finally {
      page.close()
      await server.stop()
    }
  },
}
