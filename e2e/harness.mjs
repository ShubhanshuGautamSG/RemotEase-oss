// Dependency-free browser E2E harness: starts the real `remotease` binary
// on a throwaway data dir and drives headless Chrome over the DevTools
// protocol (Node >= 22: global fetch and WebSocket). No npm install needed.
import { spawn } from 'node:child_process'
import { existsSync, mkdirSync, mkdtempSync, readFileSync, readdirSync, rmSync, writeFileSync } from 'node:fs'
import { createConnection, createServer } from 'node:net'
import { homedir, tmpdir } from 'node:os'
import { dirname, join, resolve } from 'node:path'
import { fileURLToPath } from 'node:url'

const here = dirname(fileURLToPath(import.meta.url))
export const OUT = resolve(process.env.E2E_OUT ?? join(here, 'out'))
export const sleep = (ms) => new Promise((r) => setTimeout(r, ms))

export function binary() {
  const p = process.env.REMOTEASE_BIN ?? resolve(here, '../target/debug/remotease')
  if (!existsSync(p)) throw new Error(`remotease binary not found at ${p} (set REMOTEASE_BIN)`)
  return p
}

async function freePort() {
  return new Promise((res, rej) => {
    const s = createServer()
    s.listen(0, '127.0.0.1', () => {
      const { port } = s.address()
      s.close(() => res(port))
    })
    s.on('error', rej)
  })
}

/** Start `remotease serve` in a fresh data dir. `seed(dataDir)` may write files first; `env` adds environment variables. */
export async function startServer({ seed, env = {} } = {}) {
  const root = mkdtempSync(join(tmpdir(), 'remotease-e2e-'))
  const dataDir = join(root, 'data')
  mkdirSync(dataDir, { recursive: true })
  const home = join(root, 'home')
  mkdirSync(home, { recursive: true })
  const port = await freePort()
  const token = [...crypto.getRandomValues(new Uint8Array(32))].map((b) => b.toString(16).padStart(2, '0')).join('')
  writeFileSync(join(dataDir, 'config.json'), JSON.stringify({ bind: `127.0.0.1:${port}`, session_token: token }))
  if (seed) await seed(dataDir)
  const log = []
  const child = spawn(binary(), ['--data-dir', dataDir, 'serve'], {
    // A private HOME and no session bus: the run never touches the
    // developer's keychain, ~/.ssh or ~/.remotease.
    env: { ...process.env, HOME: home, DBUS_SESSION_BUS_ADDRESS: '', RUST_LOG: 'warn', ...env },
    stdio: ['ignore', 'pipe', 'pipe'],
  })
  child.stdout.on('data', (d) => log.push(String(d)))
  child.stderr.on('data', (d) => log.push(String(d)))
  let exited = false
  child.on('exit', () => (exited = true))
  const server = {
    port,
    token,
    dataDir,
    home,
    base: `http://localhost:${port}`,
    log: () => log.join(''),
    config: () => JSON.parse(readFileSync(join(dataDir, 'config.json'), 'utf8')),
    async api(method, path, body, tok = server.token) {
      const res = await fetch(`http://127.0.0.1:${port}${path}`, {
        method,
        headers: { ...(tok ? { authorization: `Bearer ${tok}` } : {}), 'content-type': 'application/json' },
        body: body === undefined ? undefined : JSON.stringify(body),
      })
      return { status: res.status, body: await res.json().catch(() => null) }
    },
    async stop() {
      if (!exited) {
        child.kill('SIGTERM')
        for (let i = 0; i < 50 && !exited; i++) await sleep(100)
        if (!exited) child.kill('SIGKILL')
      }
      rmSync(root, { recursive: true, force: true })
    },
  }
  for (let i = 0; i < 150; i++) {
    if (exited) throw new Error(`remotease exited during startup:\n${server.log()}`)
    try {
      if ((await fetch(`http://127.0.0.1:${port}/api/health`)).ok) return server
    } catch {}
    await sleep(100)
  }
  await server.stop()
  throw new Error(`remotease did not become healthy:\n${server.log()}`)
}

function chromePath() {
  if (process.env.CHROME_BIN) return process.env.CHROME_BIN
  const names = ['google-chrome-stable', 'google-chrome', 'chromium', 'chromium-browser', 'chrome']
  for (const dir of (process.env.PATH ?? '').split(':')) {
    for (const n of names) if (existsSync(join(dir, n))) return join(dir, n)
  }
  // Playwright's download cache, handy on dev machines.
  const pw = join(homedir(), '.cache', 'ms-playwright')
  if (existsSync(pw)) {
    for (const d of readdirSync(pw).filter((d) => d.startsWith('chromium_headless_shell-')).sort().reverse()) {
      const p = join(pw, d, 'chrome-headless-shell-linux64', 'chrome-headless-shell')
      if (existsSync(p)) return p
    }
  }
  if (existsSync(pw)) {
    for (const d of readdirSync(pw).filter((d) => d.startsWith('chromium-')).sort().reverse()) {
      for (const sub of ['chrome-linux64/chrome', 'chrome-linux/chrome']) {
        const p = join(pw, d, sub)
        if (existsSync(p)) return p
      }
    }
  }
  throw new Error('no Chrome found (set CHROME_BIN)')
}

export async function startBrowser() {
  const profile = mkdtempSync(join(tmpdir(), 'remotease-e2e-chrome-'))
  const bin = chromePath()
  const child = spawn(
    bin,
    [
      // chrome-headless-shell is always headless and rejects the flag.
      ...(bin.endsWith('chrome-headless-shell') ? [] : ['--headless=new']),
      '--no-sandbox',
      '--disable-gpu',
      '--no-first-run',
      '--no-default-browser-check',
      '--remote-debugging-port=0',
      `--user-data-dir=${profile}`,
      'about:blank',
    ],
    { stdio: 'ignore' },
  )
  let port
  for (let i = 0; i < 200 && !port; i++) {
    await sleep(100)
    try {
      port = Number(readFileSync(join(profile, 'DevToolsActivePort'), 'utf8').split('\n')[0])
    } catch {}
  }
  if (!port) {
    child.kill('SIGKILL')
    throw new Error('Chrome did not expose a DevTools port')
  }
  return {
    port,
    profile,
    async newPage(opts) {
      const t = await (await fetch(`http://127.0.0.1:${port}/json/new?about:blank`, { method: 'PUT' })).json()
      return Page.attach(t, opts)
    },
    async stop() {
      child.kill('SIGKILL')
      await sleep(200)
      // Best-effort: Chrome helper processes can still be writing into the
      // profile after SIGKILL (ENOTEMPTY); a leaked /tmp dir must not fail a
      // run whose scenarios all passed.
      try {
        rmSync(profile, { recursive: true, force: true, maxRetries: 5, retryDelay: 200 })
      } catch (e) {
        console.warn(`e2e: could not remove ${profile}: ${e.message}`)
      }
    },
  }
}

export class Page {
  static async attach(target, { width = 1280, height = 900, mobile = false } = {}) {
    const ws = new WebSocket(target.webSocketDebuggerUrl)
    await new Promise((r, j) => {
      ws.onopen = r
      ws.onerror = j
    })
    const p = new Page(ws)
    await p.send('Page.enable')
    await p.send('Runtime.enable')
    await p.send('Network.enable')
    await p.send('Log.enable')
    await p.viewport(width, height, mobile)
    return p
  }

  constructor(ws) {
    this.ws = ws
    this.id = 0
    this.pending = new Map()
    this.events = []
    this.problems = []
    ws.onmessage = (m) => {
      const d = JSON.parse(m.data)
      if (d.id && this.pending.has(d.id)) {
        this.pending.get(d.id)(d)
        this.pending.delete(d.id)
      } else if (d.method) {
        this.events.push(d)
        this.#watch(d)
      }
    }
  }

  // Anything the app logs as an error, throws, or fails to load is a defect.
  #watch(e) {
    const p = e.params
    if (e.method === 'Runtime.exceptionThrown') {
      this.problems.push(`uncaught: ${p.exceptionDetails?.exception?.description ?? p.exceptionDetails?.text}`)
    } else if (e.method === 'Runtime.consoleAPICalled' && p.type === 'error') {
      this.problems.push(`console.error: ${p.args.map((a) => a.value ?? a.description).join(' ')}`)
    } else if (e.method === 'Log.entryAdded' && p.entry.level === 'error') {
      this.problems.push(`log: ${p.entry.text} ${p.entry.url ?? ''}`)
    }
  }

  send(method, params = {}) {
    return new Promise((resolve, reject) => {
      const id = ++this.id
      this.pending.set(id, (d) => (d.error ? reject(new Error(`${method}: ${d.error.message}`)) : resolve(d.result)))
      this.ws.send(JSON.stringify({ id, method, params }))
    })
  }

  viewport(width, height, mobile = false) {
    return this.send('Emulation.setDeviceMetricsOverride', { width, height, deviceScaleFactor: 1, mobile })
  }

  async eval(expression) {
    for (let attempt = 0; ; attempt++) {
      try {
        const r = await this.send('Runtime.evaluate', { expression, awaitPromise: true, returnByValue: true })
        if (r.exceptionDetails) throw new Error(`eval failed: ${r.exceptionDetails.exception?.description ?? r.exceptionDetails.text}`)
        return r.result.value
      } catch (e) {
        // A navigation can swap the execution context under a pending call.
        if (attempt < 3 && /navigated or closed|context/i.test(e.message)) {
          await sleep(200)
          continue
        }
        throw e
      }
    }
  }

  async goto(url, { settle = 400 } = {}) {
    const mark = this.events.length
    await this.send('Page.navigate', { url })
    // Wait for *this* navigation's load event; `readyState` alone can still
    // describe the page being navigated away from.
    const end = Date.now() + 15000
    while (Date.now() < end && !this.events.slice(mark).some((e) => e.method === 'Page.loadEventFired')) await sleep(50)
    await sleep(settle)
  }

  /** Poll an expression until it is truthy. Returns its value, or null on timeout. */
  async waitFor(expression, timeout = 8000) {
    const end = Date.now() + timeout
    for (;;) {
      try {
        const v = await this.eval(expression)
        if (v) return v
      } catch {}
      if (Date.now() > end) return null
      await sleep(100)
    }
  }

  text() {
    return this.eval('document.body.innerText')
  }

  waitForText(s, timeout) {
    return this.waitFor(`document.body.innerText.includes(${JSON.stringify(s)})`, timeout)
  }

  /** Click the first enabled button/link/tab whose visible text is exactly `label`. */
  async click(label, { timeout = 8000 } = {}) {
    const ok = await this.waitFor(
      `(() => {
        const el = [...document.querySelectorAll('button, a, summary, [role=tab], [role=menuitem], [role=radio], label')]
          .find(e => (e.innerText ?? e.textContent).trim() === ${JSON.stringify(label)} && !e.disabled && e.getAttribute('aria-disabled') !== 'true');
        if (!el) return false; el.click(); return true })()`,
      timeout,
    )
    return !!ok
  }

  /** Focus an input and type into it like a user (works with React-controlled inputs). */
  async type(selector, text) {
    const ok = await this.eval(`(() => { const e = document.querySelector(${JSON.stringify(selector)}); if (!e) return false; e.focus(); e.select?.(); return true })()`)
    if (!ok) return false
    await this.send('Input.insertText', { text })
    return true
  }

  async press(key) {
    const code = { Enter: 13, Escape: 27 }[key]
    const base = { key, code: key, windowsVirtualKeyCode: code, nativeVirtualKeyCode: code }
    await this.send('Input.dispatchKeyEvent', { type: 'keyDown', ...base, ...(key === 'Enter' ? { text: '\r' } : {}) })
    await this.send('Input.dispatchKeyEvent', { type: 'keyUp', ...base })
  }

  async shot(name) {
    mkdirSync(OUT, { recursive: true })
    const r = await this.send('Page.captureScreenshot', { format: 'png' })
    writeFileSync(join(OUT, `${name}.png`), Buffer.from(r.data, 'base64'))
  }

  close() {
    this.ws.close()
  }
}

/** Open the app already signed in (skips the sign-in and onboarding screens). */
export async function signedIn(browser, server, view = '', opts) {
  const page = await browser.newPage(opts)
  await page.goto(`${server.base}/`)
  await page.eval(
    `localStorage.setItem('remotease.session_token', ${JSON.stringify(server.token)}); localStorage.setItem('remotease.onboarded', '1')`,
  )
  await page.goto(`${server.base}/${view ? `?view=${view}` : ''}`, { settle: 800 })
  page.problems.length = 0
  return page
}

/** Insert a job parked at an approval gate (no live handler needed to test the gate). */
export async function seedAwaitingJob(server, capability = 'vps.harden', summary = null) {
  const { DatabaseSync } = await import('node:sqlite')
  const db = new DatabaseSync(join(server.dataDir, 'remotease.db'))
  db.exec('PRAGMA busy_timeout = 5000')
  const now = Math.floor(Date.now() / 1000)
  const r = db
    .prepare(
      `INSERT INTO jobs (capability, state, checkpoint, actor, requires_approval, summary, created_at, updated_at)
       VALUES (?, 'awaiting', 'lockout', 'human', 1, ?, ?, ?)`,
    )
    .run(capability, summary, now, now)
  db.close()
  return Number(r.lastInsertRowid)
}

/** Insert a `util_gh_runner` app_kv record directly — bypasses the setup
 * capability so a test can plant a record with a field that would never
 * come from a well-formed setup call (e.g. a tampered `service_name`),
 * the same way a corrupted disk/backup restore could. */
export async function seedGhRunnerRecord(server, record) {
  const { DatabaseSync } = await import('node:sqlite')
  const db = new DatabaseSync(join(server.dataDir, 'remotease.db'))
  db.exec('PRAGMA busy_timeout = 5000')
  db.prepare(
    `INSERT INTO app_kv (app_id, "key", value) VALUES ('util_gh_runner', ?, ?)
     ON CONFLICT (app_id, "key") DO UPDATE SET value = excluded.value`,
  ).run(`vps:${record.vps_id}:${record.name}`, JSON.stringify(record))
  db.close()
}

/** A software passkey that says yes to every prompt (Chrome's virtual authenticator). */
export async function virtualPasskey(page) {
  await page.send('WebAuthn.enable', { enableUI: false })
  const r = await page.send('WebAuthn.addVirtualAuthenticator', {
    options: {
      protocol: 'ctap2',
      transport: 'internal',
      hasResidentKey: true,
      hasUserVerification: true,
      isUserVerified: true,
      automaticPresenceSimulation: true,
    },
  })
  return r.authenticatorId
}

/** A private, unprivileged OpenSSH server on a high port for import tests; null if sshd is missing. */
export async function startSshd() {
  const bin = ['/usr/sbin/sshd', '/usr/local/sbin/sshd'].find((p) => existsSync(p))
  if (!bin) return null
  const { execFileSync } = await import('node:child_process')
  const { userInfo } = await import('node:os')
  const dir = mkdtempSync(join(tmpdir(), 'remotease-e2e-sshd-'))
  const key = (name) => {
    execFileSync('ssh-keygen', ['-q', '-t', 'ed25519', '-N', '', '-f', join(dir, name)])
    return readFileSync(join(dir, name), 'utf8')
  }
  key('host')
  const clientKey = key('client')
  const strangerKey = key('stranger')
  writeFileSync(join(dir, 'authorized_keys'), readFileSync(join(dir, 'client.pub')))
  const port = await freePort()
  writeFileSync(
    join(dir, 'sshd_config'),
    [
      `Port ${port}`,
      'ListenAddress 127.0.0.1',
      `HostKey ${join(dir, 'host')}`,
      `PidFile ${join(dir, 'sshd.pid')}`,
      `AuthorizedKeysFile ${join(dir, 'authorized_keys')}`,
      'PasswordAuthentication no',
      'KbdInteractiveAuthentication no',
      'PubkeyAuthentication yes',
      'UsePAM no',
      'StrictModes no',
      'LogLevel ERROR',
    ].join('\n'),
  )
  const log = []
  const child = spawn(bin, ['-D', '-e', '-f', join(dir, 'sshd_config')], { stdio: ['ignore', 'pipe', 'pipe'] })
  child.stdout.on('data', (d) => log.push(String(d)))
  child.stderr.on('data', (d) => log.push(String(d)))
  let exited = false
  child.on('exit', () => (exited = true))
  for (let i = 0; i < 100; i++) {
    if (exited) throw new Error(`sshd exited:\n${log.join('')}`)
    const up = await new Promise((r) => {
      const c = createConnection({ host: '127.0.0.1', port }, () => (c.destroy(), r(true)))
      c.on('error', () => r(false))
    })
    if (up) break
    await sleep(100)
  }
  return {
    port,
    user: userInfo().username,
    clientKey,
    strangerKey,
    stop() {
      child.kill('SIGTERM')
      rmSync(dir, { recursive: true, force: true })
    },
  }
}

/** A stand-in for a cloud provider's API (Hetzner's shape) on a loopback port.
 * Point the server at it with REMOTEASE_TEST_PROVIDER_BASE_URL (debug builds
 * only) — no real provider, token or money is ever involved. Records every
 * request so a scenario can prove exactly what was (not) called. */
export async function startMockProvider() {
  const { createServer: http } = await import('node:http')
  const requests = []
  const server = http((req, res) => {
    requests.push({ method: req.method, url: req.url, auth: req.headers.authorization ?? null })
    res.setHeader('content-type', 'application/json')
    if (req.method === 'GET' && req.url.startsWith('/servers')) {
      res.end(JSON.stringify({ servers: [], meta: { pagination: { next_page: null } } }))
    } else if (req.method === 'DELETE' && /^\/servers\/\d+$/.test(req.url)) {
      res.end(JSON.stringify({ action: { id: 1, status: 'running' } }))
    } else {
      res.statusCode = 404
      res.end(JSON.stringify({ error: { message: 'not found' } }))
    }
  })
  await new Promise((r) => server.listen(0, '127.0.0.1', r))
  const port = server.address().port
  return {
    url: `http://127.0.0.1:${port}`,
    requests,
    stop: () => new Promise((r) => server.close(r)),
  }
}
