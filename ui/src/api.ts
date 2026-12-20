import { parseChatStream } from './chat/stream'

// Typed client for the remotease-web HTTP/WS surface.
// Every /api/* call needs the session bearer token. The browser cannot
// set headers on `new WebSocket`, so each socket first mints a single-use
// ticket via `POST /api/ws-ticket` (bearer-authed, 30s TTL) and trades
// it via `?ticket=` — the session token never crosses the WS handshake
// at all, so a leaked upgrade URL grants nothing.

const TOKEN_KEY = 'remotease.session_token'

export function getToken(): string | null {
  return localStorage.getItem(TOKEN_KEY)
}

export function setToken(token: string) {
  localStorage.setItem(TOKEN_KEY, token)
}

export function clearToken() {
  localStorage.removeItem(TOKEN_KEY)
}

/** Fired once when an authenticated call is answered 401: the stored
 * session token is no longer valid (rotated, restored, or a different
 * data dir). `App` listens and returns to the sign-in screen. */
export const UNAUTHORIZED_EVENT = 'remotease:unauthorized'

export interface ApiErrorInfo {
  status: number
  code: string
  details: Record<string, unknown>
}

export class ApiError extends Error {
  readonly status: number
  readonly code: string
  readonly details: Record<string, unknown>

  constructor(info: ApiErrorInfo) {
    super(
      typeof info.details.message === 'string'
        ? info.details.message
        : `HTTP ${info.status}`,
    )
    this.name = 'ApiError'
    this.status = info.status
    this.code = info.code
    this.details = info.details
  }
}

/** A sentence for the user from any thrown value. Server errors arrive as
 * `internal error: invalid input: …`; the machine prefixes are noise, so
 * they are dropped (`code: message` is kept only where the code helps). */
export function errorText(e: unknown): string {
  if (!(e instanceof ApiError)) return e instanceof Error ? e.message : String(e)
  const message = e.message.replace(/(internal error|invalid input):\s*/gi, '')
  return e.code === 'internal' || e.code === 'invalid_input' || e.code === 'http_error' || e.code === 'unreachable'
    ? message
    : `${e.code}: ${message}`
}

async function send(path: string, init: RequestInit = {}): Promise<Response> {
  const token = getToken()
  const headers: Record<string, string> = {
    ...(init.body !== undefined ? { 'content-type': 'application/json' } : {}),
    ...(token ? { authorization: `Bearer ${token}` } : {}),
    ...(init.headers as Record<string, string> | undefined),
  }
  let res: Response
  try {
    res = await fetch(path, { ...init, headers })
  } catch (e) {
    // A rejected fetch is a network failure (server stopped, link down), not
    // a server answer. Say so, instead of "Failed to fetch" or a page's
    // generic "could not load …".
    if (e instanceof TypeError) {
      throw new ApiError({
        status: 0,
        code: 'unreachable',
        details: {
          message: 'Can’t reach Remotease. If you stopped it, start it again with `remotease serve`.',
        },
      })
    }
    throw e
  }
  // A 401 on a call made with the token we still hold means the token is
  // dead. A request that raced a rotation (sent with the old token while
  // the new one is already stored) must not sign the user out.
  if (res.status === 401 && token && getToken() === token) {
    window.dispatchEvent(new Event(UNAUTHORIZED_EVENT))
  }
  if (!res.ok) {
    let details: Record<string, unknown> = {}
    try {
      details = (await res.json()) as Record<string, unknown>
    } catch {
      // non-JSON error body — leave details empty
    }
    throw new ApiError({
      status: res.status,
      code: typeof details.code === 'string' ? details.code : 'http_error',
      details,
    })
  }
  return res
}

async function request<T>(path: string, init: RequestInit = {}): Promise<T> {
  return (await (await send(path, init)).json()) as T
}

export interface VpsRow {
  id: number
  name: string
  provider: string | null
  ip: string
  ssh_port: number
  ssh_user: string
  key_ref: string | null
  password_ref: string | null
  host_key_fp: string | null
  /** The provider's id for a server it created (null for imported boxes). */
  external_id?: string | null
  status: string
}

export interface VpsUser {
  name: string
  home: string
}

export interface UserCredentialInfo {
  os_user: string
  kind: 'password' | 'key'
}

export type JobState =
  | { state: 'queued' | 'running' | 'done' | 'interrupted' | 'cancelled' }
  | { state: 'awaiting'; step: string }
  | { state: 'failed'; error: string }

export type StepStatus = 'running' | 'skipped' | 'done' | 'failed'

export interface StepState {
  name: string
  status: StepStatus
}

export interface JobView {
  id: number
  capability: string
  state: JobState
  checkpoint: string | null
  log_ref: string | null
  actor: string
  requires_approval: boolean
  created_at: number
  updated_at: number
  steps: StepState[]
  /** One plain line saying what the job does and to which box. */
  summary?: string | null
}

export interface CapabilityMeta {
  name: string
  flags: { destructive: boolean; human_only: boolean; long_running: boolean }
  schema: { input: unknown; output: unknown }
}

export type ChatPageKey =
  | 'inventory'
  | 'import'
  | 'marketplace'
  | 'dev'
  | 'fleet'
  | 'plugins'
  | 'vms'
  | 'jobs'
  | 'terminal'
  | 'activity'
  | 'backlog'

export type ChatMessageRole = 'user' | 'assistant'
export type ChatMessageState = 'streaming' | 'complete' | 'interrupted' | 'failed'

export interface ChatMessage {
  id: number
  page_key: ChatPageKey
  turn_id: string
  role: ChatMessageRole
  attempt: number
  content: string
  state: ChatMessageState
  created_at: number
  updated_at: number
}

export interface PageChatConversation {
  page: ChatPageKey
  messages: ChatMessage[]
  generation_active: boolean
}

export type ChatEvent =
  | { type: 'delta'; text: string }
  | { type: 'done' }
  | { type: 'error'; message: string }

export type CliKind = 'claude' | 'devin' | 'codex' | 'gemini' | 'sh'

/** `provider.list` row — the adapter catalog plus the caller's link
 * status. The token ref behind `linked` never crosses the API.
 * `token_check` is the link-time validation verdict: `ok` (verified),
 * `pending` (provider unreachable at link time — badge it), `rejected`,
 * or null when unlinked. */
/** What an operator-mode launch achieved: whether the CLI is attached to
 * the Remotease MCP server, and whether its own tools were switched off. */
export interface OperatorInfo {
  mcp: boolean
  restricted: boolean
  /** Linux Landlock sandbox: the CLI can't read Remotease's data dir or ~/.ssh. */
  sandboxed?: boolean
}

/** A live shell session row from `GET /api/shells` — `seq` orders by
 * open time, so the last entry is the most recently opened. */
export interface ShellInfo {
  id: string
  cli: CliKind
  vps_id: number | null
  exited: boolean
  cwd: string | null
  operator: boolean
  seq: number
  history_id: number | null
}

export interface ProviderInfo {
  id: string
  name: string
  linked: boolean
  token_check: 'ok' | 'pending' | 'rejected' | null
  regions: { id: string; name: string }[]
}

/** `provider.plans`/`market.search` row — the `ProviderPlan` document
 * plus the catalog fields (`provider`, `source`, `fetched_at`). */
export interface MarketPlan {
  provider: string
  id: string
  name: string
  vcpus: number
  ram_gb: number
  disk_gb: number
  price_monthly_usd: number
  regions: string[]
  source?: string
  fetched_at?: string
  catalog_verified_at?: number
  stale?: boolean
}

/** `market.search` input — every field optional; absent = unconstrained. */
export interface MarketSearchFilter {
  provider?: string
  region?: string
  min_vcpu?: number
  min_ram_gb?: number
  min_disk_gb?: number
  max_price_usd?: number
}

export interface SyncResult {
  synced: string[]
  errors: { provider: string; error: string }[]
}

/** `inventory.dev.*` install record — the dev app's state row for one
 * managed box. Carries no secret material. */
export interface DevInstall {
  vps_id: number
  flavor: string
  version: string
  remote_port: number
  workspace: string | null
  /** `"installed"` or `"failed"`. */
  status: string
  installed_at: string
}

/** One tool inside a persisted `inventory.clis` row — only tools the
 * last probe found installed are stored. */
export interface ClisToolState {
  name: string
  version: string | null
}

/** `inventory.clis.get` record — one box's last-probed CLI fleet state. */
export interface ClisRecord {
  vps_id: number
  tools: ClisToolState[]
  probed_at: string
}

/** `util.gh_runner.*`'s persisted record — the state of one named runner
 * on one managed box. Carries no secret material. */
export interface GhRunnerRecord {
  vps_id: number
  name: string
  repo_url: string
  labels: string
  runner_version: string
  work_dir: string
  service_name: string
  installed_at: number
  status: string
}

/** `util.gh_runner.status`'s reply — best-effort live state; `record` is
 * null when nothing is installed under that name on that box. */
export interface GhRunnerStatus {
  installed: boolean
  service_state: string | null
  log_tail: string | null
  record: GhRunnerRecord | null
}

/** `util.github.status`'s reply — a live check for the box's SSH user. */
export interface GithubStatus {
  gh_installed: boolean
  authenticated: boolean
  account: string | null
  git_configured: boolean
}

/** `clis.list` probe row — every catalog tool, installed or not. */
export interface ClisProbeResult {
  name: string
  installed: boolean
  version: string | null
}

/** `cli.status` reply — managed-prefix + PATH presence per CLI. */
export interface SetupHost {
  ssh_client: boolean
  plugins_dir?: string | null
  claude: { installed: boolean; logged_in: boolean }
}

export interface CliStatus {
  node: boolean
  clis: Record<'claude' | 'devin' | 'codex' | 'gemini', boolean>
}

/** `plugin.list` row — an installed plugin's consent state. Consent is
 * keyed on the wasm content hash: `awaiting_consent` means non-empty
 * `required_caps` and no matching consent for the current bytes, so the
 * plugin was never activated. */
export interface PluginInfo {
  id: string
  name: string
  version: string
  /** Digest of the .wasm bytes this manifest came from — sent back on
   * consent so approval binds to the reviewed bytes. */
  wasm_sha256: string
  /** Capability names the plugin provides. */
  capabilities: string[]
  /** Capability names the plugin may reach through `cap_call`. */
  required_caps: string[]
  consented: boolean
  /** Trusted publisher the `.wasm.sig` sidecar verified against —
   * author identity only, never a permission. */
  verified_publisher: string | null
  /** A `.wasm.sig` exists but fails verification — denied until
   * re-installed or the sidecar removed. */
  signature_invalid: boolean
  awaiting_consent: boolean
}

/** `plugin.index` entry — one row of the signed plugins catalog. The
 * release key verified the whole index server-side before it was
 * served, so every field here came from a verified document. */
export interface PluginIndexEntry {
  id: string
  name: string
  version: string
  publisher: string
  wasm_url: string
  wasm_sha256: string
  sig: string
  abi: number
  required_caps: string[]
  description: string
  homepage: string | null
}

/** `plugin.index{}` reply — the verified catalog plus where it came
 * from, for display. */
export interface PluginIndex {
  generated_at: number
  source: string
  entries: PluginIndexEntry[]
}

/** `plugin.outdated` row — `outdated` means the catalog carries a newer
 * version; `drifted` means the same version but different bytes (local
 * tamper or a re-signed release — update refuses, a human reinstalls
 * deliberately). */
export interface PluginUpdateInfo {
  plugin_id: string
  installed_version: string
  latest_version: string
  kind: 'outdated' | 'drifted'
}

/** `plugin.publishers` row — a locally trusted publisher key (public
 * material only; the Registry rows derive their trust hint from it). */
export interface TrustedPublisher {
  name: string
  pubkey: string
  added_by: string | null
  added_at: number | null
}

/** `plugin.install`/`plugin.update` job result — the staging verdict.
 * `signature` attests author identity only; `awaiting_consent` still
 * gates activation. */
export interface PluginStageResult {
  plugin_id: string
  version: string
  wasm_sha256: string
  signature: 'verified' | 'signature_invalid' | 'unsigned'
  publisher: string | null
  consented: boolean
  awaiting_consent: boolean
  listed: boolean
}

export interface RenderedStep {
  name: string
  check: string | null
  run: string
  verify: string | null
  destructive: boolean
}

export interface DryRunResult {
  dry_run: boolean
  recipe: string
  version: string
  checksum: string
  steps: RenderedStep[]
}

/** `GET /api/version` — build identity, public like `/api/health`. */
export interface VersionInfo {
  version: string
  git_sha: string
  build_date: string
}

/** `update.check{}` report — the signed release manifest, verified
 * server-side before any field is trusted. `artifact_for_os` is the
 * manifest entry matching this host's target triple, or null when the
 * release ships no artifact for it. */
export interface UpdateCheck {
  current_version: string
  latest_version: string
  update_available: boolean
  artifact_for_os: { name: string; sha256: string } | null
}

/** One entry in the predefined, arch-tagged image catalog. */
export interface LocalVmImage {
  id: string
  arch: string
  kind: string
  boot: 'gui' | 'console'
  label: string
  size_mb: number
}

/** `localvm.detect{}` — host hypervisor report + the predefined spec
 * a one-click Deploy would launch. */
export interface LocalVmDetect {
  available: boolean
  qemu_bin: string | null
  qemu_img_bin: string | null
  accel: string
  arch: string
  defaults: {
    name: string
    cpus: number
    memory_mb: number
    disk_gb: number
    image_url: string
    image_sha256: string
    image_kind: 'iso' | 'qcow2' | 'raw'
  }
  images: LocalVmImage[]
  hint?: string | null
  fix_command?: string | null
}

/** A VM row as `localvm.list`/`localvm.status` returns it. */
export interface LocalVm {
  name: string
  state: string
  cpus: number
  memory_mb: number
  disk_gb: number
  image_kind: string
  image_sha256: string
  vnc_display: number
  vnc_port: number
  ssh_port: number
  created_at: number
}

/** A QEMU or VMware Fusion process `localvm.discover` found with no matching
 * tracked record — fields are best-effort argv parses, `null` when
 * unparseable. */
export interface UnmanagedVm {
  pid: number
  hypervisor: 'qemu' | 'vmware_fusion'
  name: string | null
  cpus: number | null
  memory_mb: number | null
  disk_path: string | null
  ssh_port: number | null
}

/** `localvm.console{}` — how to reach the guest's display + shell. */
export interface LocalVmConsole {
  vnc_host: string
  vnc_port: number
  vnc_url: string
  vnc_password: string
  ws_url: string
  ssh_port: number
  ssh_hint: string
  state: string
}

/** Input overrides for `localvm.deploy` — every field optional. */
export interface LocalVmDeployInput {
  name?: string
  cpus?: number
  memory_mb?: number
  disk_gb?: number
  image?: string
  image_url?: string
  image_sha256?: string
  image_kind?: 'iso' | 'qcow2' | 'raw'
}

/** `GET /ws/jobs/{id}` and server frames. */
export type JobEventFrame =
  | { kind: 'snapshot'; job: JobView }
  | { kind: 'log'; line: string }
  | { kind: 'state'; state: JobState }
  | { kind: 'step'; name: string; status: StepStatus }
  | { kind: 'error'; code: string; message?: string }

// The marker subprotocol the server selects and echoes during the
// upgrade — kept for future typed channels; the session token no longer
// rides alongside it.
export const WS_AUTH_PROTOCOL = 'remotease.bearer'

async function wsSocket(path: string): Promise<WebSocket> {
  const proto = location.protocol === 'https:' ? 'wss:' : 'ws:'
  const { ticket } = await api.wsTicket()
  return new WebSocket(
    `${proto}//${location.host}${path}?ticket=${encodeURIComponent(ticket)}`,
    [WS_AUTH_PROTOCOL],
  )
}

export type BacklogStatus = 'open' | 'exported' | 'done' | 'wontfix'

/** One "Remotease can't do this yet" suggestion (`backlog.*`). */
export interface BacklogEntry {
  id: number
  ts: number
  session: string
  title: string
  goal: string
  why_missing: string
  tried: string[]
  priority: 'low' | 'medium' | 'high' | null
  status: BacklogStatus
  note: string | null
  seen: number
}

/** A task summary the operator wrote with `audit.note`. */
export interface ActivityNote {
  id: number
  ts: number
  actor: string
  summary: string
  job_ids: number[]
  outcome: 'done' | 'partial' | 'blocked'
}

/** One capability call from the hash-only `audit` table. */
export interface AuditCall {
  id: number
  ts: number
  actor: string
  capability: string
  outcome: string
}

/** A registered passkey (public metadata only). */
export interface PasskeyInfo {
  id: number
  algorithm: number
  label: string
  created_at: number
  last_used_at: number | null
}

export interface PasskeyStatus {
  /** True once any passkey exists: approvals then need one. */
  required: boolean
  rp_id: string
  origins: string[]
  passkeys: PasskeyInfo[]
}

/** Server-issued WebAuthn request options (base64url fields). */
export interface RequestOptions {
  challenge_id: string
  publicKey: {
    challenge: string
    rpId: string
    allowCredentials: { type: 'public-key'; id: string }[]
    userVerification: 'required'
    timeout: number
  }
}

export interface RegisterOptions {
  challenge_id: string
  publicKey: {
    challenge: string
    rp: { id: string; name: string }
    user: { id: string; name: string; displayName: string }
    pubKeyCredParams: { type: 'public-key'; alg: number }[]
    authenticatorSelection: Record<string, string>
    attestation: 'none'
    excludeCredentials: { type: 'public-key'; id: string }[]
    timeout: number
  }
  step_up: RequestOptions | null
}

/** A `navigator.credentials.get()` result, base64url-encoded for the API. */
export interface PasskeyAssertion {
  challenge_id: string
  credential_id: string
  client_data_json: string
  authenticator_data: string
  signature: string
}

export const api = {
  health: () => request<{ ok: boolean }>('/api/health'),
  /** What this computer has: an ssh client and the Claude CLI + login. */
  setupHost: () => request<SetupHost>('/api/setup/host'),
  version: () => request<VersionInfo>('/api/version'),
  capabilities: () => request<CapabilityMeta[]>('/api/capabilities'),
  pageChat: (page: ChatPageKey) =>
    request<PageChatConversation>(`/api/ai-chat/${encodeURIComponent(page)}`),
  sendPageChat: async (
    page: ChatPageKey,
    turnId: string,
    content: string,
    signal: AbortSignal,
    onEvent: (event: ChatEvent) => void,
  ): Promise<void> => {
    const response = await send(
      `/api/ai-chat/${encodeURIComponent(page)}/messages`,
      {
        method: 'POST',
        body: JSON.stringify({ turn_id: turnId, content }),
        signal,
      },
    )
    if (!response.body) {
      throw new ApiError({
        status: 500,
        code: 'stream_unavailable',
        details: { message: 'Remotease returned no chat response stream.' },
      })
    }
    await parseChatStream(response.body.getReader(), onEvent)
  },
  retryPageChat: async (
    page: ChatPageKey,
    turnId: string,
    signal: AbortSignal,
    onEvent: (event: ChatEvent) => void,
  ): Promise<void> => {
    const response = await send(
      `/api/ai-chat/${encodeURIComponent(page)}/messages/${encodeURIComponent(turnId)}/retry`,
      { method: 'POST', signal },
    )
    if (!response.body) {
      throw new ApiError({
        status: 500,
        code: 'stream_unavailable',
        details: { message: 'Remotease returned no chat response stream.' },
      })
    }
    await parseChatStream(response.body.getReader(), onEvent)
  },
  stopPageChat: (page: ChatPageKey) =>
    request<{ stopped: boolean }>(
      `/api/ai-chat/${encodeURIComponent(page)}/generation`,
      { method: 'DELETE' },
    ),
  checkUpdate: () =>
    api.invoke('update.check', {}) as Promise<unknown> as Promise<UpdateCheck>,
  invoke: (name: string, input: unknown) =>
    request<Record<string, unknown>>(`/api/cap/${name}`, {
      method: 'POST',
      body: JSON.stringify({ input }),
    }),
  backlogList: async (status?: BacklogStatus) =>
    (await api.invoke('backlog.list', status ? { status } : {}))
      .entries as BacklogEntry[],
  backlogUpdate: async (id: number, status: BacklogStatus) =>
    (await api.invoke('backlog.update', { id, status })).entry as BacklogEntry,
  backlogExport: async (format: 'md' | 'json') =>
    (await api.invoke('backlog.export', { format })) as unknown as {
      format: string
      count: number
      document: string
    },
  activity: async (actor?: string) =>
    (await api.invoke('audit.list', actor ? { actor } : {})) as unknown as {
      notes: ActivityNote[]
      calls: AuditCall[]
    },
  listVps: async () => (await api.invoke('vps.list', {})).vps as VpsRow[],
  // `force` drops the row even if the box is healthy (inventory only —
  // the box itself is never touched).
  cleanupVps: async (vps_id: number, force = false) => {
    await api.invoke('vps.cleanup', force ? { vps_id, force: true } : { vps_id })
  },
  // Real OS login users on a box (root + uid>=1000), sorted with the
  // box's ssh_user first — the "as user" pickers' source of truth.
  listUsers: async (vps_id: number) =>
    (await api.invoke('vps.list_users', { vps_id })).users as VpsUser[],
  // Never returns ref strings or material — just which users have their
  // own credential configured, and of what kind.
  listUserCredentials: async (vps_id: number) =>
    (await api.invoke('vps.user_credentials.list', { vps_id }))
      .credentials as UserCredentialInfo[],
  addUserCredential: async (
    vps_id: number,
    os_user: string,
    kind: 'password' | 'key',
    value: string,
    passphrase?: string,
  ) =>
    (await api.invoke('vps.user_credentials.add', {
      vps_id,
      os_user,
      kind,
      value,
      passphrase,
    })) as unknown as UserCredentialInfo,
  removeUserCredential: (vps_id: number, os_user: string) =>
    api.invoke('vps.user_credentials.remove', { vps_id, os_user }),
  // provider.list returns a bare array, not an object — cast past the
  // invoke() Record type.
  listProviders: async () =>
    (await api.invoke('provider.list', {})) as unknown as ProviderInfo[],
  linkProvider: (provider: string, token: string) =>
    api.invoke('provider.link', { provider, token }),
  providerPreflight: async (provider: string) =>
    (await api.invoke('provider.preflight', { provider })) as unknown as {
      ok: boolean
      items: { label: string; ok: boolean; detail: string }[]
    },
  unlinkProvider: (provider: string) =>
    api.invoke('provider.unlink', { provider }),
  syncProviders: (provider?: string) =>
    api.invoke(
      'provider.sync',
      provider ? { provider } : {},
    ) as Promise<unknown> as Promise<SyncResult>,
  marketSearch: async (filter: MarketSearchFilter) =>
    (await api.invoke('market.search', filter)).plans as MarketPlan[],
  /** Submit the approval-gated teardown of a provider-created server. */
  marketDestroy: async (provider: string, server_id: string) =>
    (await api.invoke('market.destroy', { provider, server_id })).job_id as number,
  marketProvision: async (input: {
    provider: string
    plan_id: string
    region: string
    name: string
  }) => (await api.invoke('market.provision', input)).job_id as number,
  devInstalls: async () =>
    (await api.invoke('inventory.dev.list', {})).installs as DevInstall[],
  devSetup: async (vps_id: number, workspace?: string, user?: string) =>
    (await api.invoke('dev.setup', { vps_id, workspace, user })).job_id as number,
  devOpen: (vps_id: number, workspace?: string) =>
    api.invoke('dev.open', {
      vps_id,
      workspace,
    }) as Promise<unknown> as Promise<{
      url: string
      local_port: number
    }>,
  devClose: async (vps_id: number) =>
    (await api.invoke('dev.close', { vps_id })).stopped as number,
  devRemoteSsh: (vps_id: number, workspace?: string) =>
    api.invoke('dev.remote_ssh', {
      vps_id,
      workspace,
    }) as Promise<unknown> as Promise<{
      alias: string
      url: string
    }>,
  devUninstall: async (vps_id: number, user?: string) =>
    (await api.invoke('dev.uninstall', { vps_id, user })).job_id as number,
  setupGhRunner: async (
    vps_id: number,
    repo_url: string,
    token: string,
    name?: string,
    labels?: string,
  ) =>
    (
      await api.invoke('util.gh_runner.setup', {
        vps_id,
        repo_url,
        token,
        name,
        labels,
      })
    ).job_id as number,
  ghRunnerStatus: (vps_id: number, name: string) =>
    api.invoke('util.gh_runner.status', {
      vps_id,
      name,
    }) as Promise<unknown> as Promise<GhRunnerStatus>,
  removeGhRunner: async (vps_id: number, name: string, token: string) =>
    (await api.invoke('util.gh_runner.remove', { vps_id, name, token }))
      .job_id as number,
  githubStatus: (vps_id: number) =>
    api.invoke('util.github.status', {
      vps_id,
    }) as Promise<unknown> as Promise<GithubStatus>,
  githubLogout: (vps_id: number) =>
    api.invoke('util.github.logout', { vps_id }) as Promise<unknown> as Promise<{
      signed_out: boolean
    }>,
  clisRecord: async (vps_id: number) =>
    (await api.invoke('inventory.clis.get', { vps_id }))
      .record as ClisRecord | null,
  clisProbe: async (vps_id: number) =>
    (await api.invoke('clis.list', { vps_id })).tools as ClisProbeResult[],
  clisInstall: async (vps_id: number, tool: string, user?: string) =>
    (await api.invoke('clis.install', { vps_id, tool, user })).job_id as number,
  clisUpgrade: async (vps_id: number, tool: string, user?: string) =>
    (await api.invoke('clis.upgrade', { vps_id, tool, user })).job_id as number,
  clisRemove: async (vps_id: number, tool: string, user?: string) =>
    (await api.invoke('clis.remove', { vps_id, tool, user })).job_id as number,
  pluginList: async () =>
    (await api.invoke('plugin.list', {})).plugins as PluginInfo[],
  // `plugin.consent` is human_only — the backend records the calling
  // actor and binds consent to the plugin's current wasm sha256. The
  // listed sha is sent back so a file swapped after listing is refused
  // rather than approved unseen.
  pluginConsent: (plugin_id: string, wasm_sha256?: string) =>
    api.invoke('plugin.consent', {
      plugin_id,
      wasm_sha256,
    }) as Promise<unknown> as Promise<{
      granted: boolean
    }>,
  pluginRevoke: (plugin_id: string) =>
    api.invoke('plugin.revoke', { plugin_id }) as Promise<unknown> as Promise<{
      revoked: boolean
    }>,
  // The signed catalog: every field was verified under the release key
  // before serving — an unverifiable index is an error, never a partial.
  pluginIndex: () =>
    api.invoke('plugin.index', {}) as Promise<unknown> as Promise<PluginIndex>,
  // Locally trusted publishers — the Registry rows' trust hints.
  pluginPublishers: async () =>
    (await api.invoke('plugin.publishers', {}))
      .publishers as TrustedPublisher[],
  pluginOutdated: async () =>
    (await api.invoke('plugin.outdated', {})).updates as PluginUpdateInfo[],
  // Install/update run as durable jobs — the id comes back at submit
  // time; `waitJob` polls it to a terminal state for inline surfaces.
  pluginInstall: async (plugin_id: string) =>
    (await api.invoke('plugin.install', { plugin_id })).job_id as number,
  pluginUpdate: async (plugin_id: string) =>
    (await api.invoke('plugin.update', { plugin_id })).job_id as number,
  // Poll a submitted job (`/api/jobs/{id}`) until it reaches a terminal
  // state and return its result — used by surfaces that stage work
  // inline (plugin install/update) instead of navigating to JobView.
  // Bounded: jobs carry their own 300s timeout, but a wedged job must
  // not spin this loop (and its HTTP polls) forever.
  waitJob: async (id: number, intervalMs = 500): Promise<unknown> => {
    const deadline = Date.now() + 10 * 60 * 1000
    for (;;) {
      const job = await api.getJob(id)
      if (job.state.state === 'done') return (await api.jobResult(id)).result
      if (job.state.state === 'failed')
        throw new ApiError({
          status: 0,
          code: 'job_failed',
          details: { message: job.state.error },
        })
      if (job.state.state === 'cancelled')
        throw new ApiError({
          status: 0,
          code: 'job_cancelled',
          details: { message: 'job was cancelled' },
        })
      if (job.state.state === 'interrupted')
        throw new ApiError({
          status: 0,
          code: 'job_interrupted',
          details: { message: 'job was interrupted — re-run to retry' },
        })
      if (Date.now() > deadline)
        throw new ApiError({
          status: 0,
          code: 'job_timeout',
          details: { message: `job ${id} did not finish within 10 minutes` },
        })
      await new Promise((r) => setTimeout(r, intervalMs))
    }
  },
  cliStatus: async () =>
    (await api.invoke('cli.status', {})) as unknown as CliStatus,
  // `cli.bootstrap` runs as a durable job — returns the job id to poll.
  cliBootstrap: async (cli: CliKind) =>
    (await api.invoke('cli.bootstrap', { cli })).job_id as number,
  listJobs: () => request<JobView[]>('/api/jobs'),
  getJob: (id: number) => request<JobView>(`/api/jobs/${id}`),
  jobResult: (id: number) =>
    request<{ result: unknown }>(`/api/jobs/${id}/result`),
  jobLog: (id: number) => request<{ lines: string[] }>(`/api/jobs/${id}/log`),
  /** `step` is the gate the approver is looking at: the server refuses the
   * approval if the job has moved on to a different step since. */
  approveJob: (id: number, assertion?: PasskeyAssertion, step?: string) =>
    request<{ ok: boolean }>(`/api/jobs/${id}/approve`, {
      method: 'POST',
      body: JSON.stringify({ ...(assertion ? { assertion } : {}), ...(step ? { step } : {}) }),
    }),
  cancelJob: (id: number) =>
    request<{ ok: boolean }>(`/api/jobs/${id}/cancel`, { method: 'POST' }),
  passkeys: () => request<PasskeyStatus>('/api/passkeys'),
  passkeyRegisterOptions: (label: string) =>
    request<RegisterOptions>('/api/passkeys/register/options', {
      method: 'POST',
      body: JSON.stringify({ label }),
    }),
  passkeyRegister: (body: {
    challenge_id: string
    client_data_json: string
    attestation_object: string
    step_up?: PasskeyAssertion
  }) =>
    request<{ passkey: PasskeyInfo }>('/api/passkeys/register', {
      method: 'POST',
      body: JSON.stringify(body),
    }),
  passkeyAssertOptions: (
    target:
      | { purpose: 'approve'; job_id: number }
      | { purpose: 'remove'; passkey_id: number }
      | { purpose: 'rotate_token' }
      | { purpose: 'backup' },
  ) =>
    request<RequestOptions>('/api/passkeys/assert/options', {
      method: 'POST',
      body: JSON.stringify(target),
    }),
  downloadBackup: async (assertion?: PasskeyAssertion): Promise<Blob> =>
    (
      await send('/api/backup', {
        method: 'POST',
        body: JSON.stringify({ assertion }),
      })
    ).blob(),
  rotateToken: (assertion?: PasskeyAssertion) =>
    request<{ token: string }>('/api/token/rotate', {
      method: 'POST',
      body: JSON.stringify({ assertion }),
    }),
  passkeyRemove: (id: number, assertion: PasskeyAssertion) =>
    request<{ ok: boolean }>(`/api/passkeys/${id}/remove`, {
      method: 'POST',
      body: JSON.stringify(assertion),
    }),
  // Single-use WS ticket (30s TTL, bound to this session): minted right
  // before each `new WebSocket` so the token never leaves the HTTP
  // surface — see `wsSocket`.
  wsTicket: () =>
    request<{ ticket: string }>('/api/ws-ticket', { method: 'POST' }),
  openShell: (
    cli: CliKind,
    vpsId?: number,
    operator?: boolean,
    osUser?: string,
  ) =>
    request<{ id: string; operator?: OperatorInfo }>('/api/shells', {
      method: 'POST',
      body: JSON.stringify({
        cli,
        ...(vpsId === undefined ? {} : { vps_id: vpsId }),
        ...(operator ? { operator: true } : {}),
        ...(osUser ? { user: osUser } : {}),
      }),
    }),
  // `token` lets an unmount cleanup close a shell even after Sign out
  // has cleared localStorage — sign-out never revokes server-side, so
  // the token captured at open() still authenticates the DELETE.
  closeShell: (id: string, token?: string) =>
    request<{ ok: boolean }>(`/api/shells/${id}`, {
      method: 'DELETE',
      headers: token ? { authorization: `Bearer ${token}` } : {},
    }),
  listShells: async () =>
    (await request<{ shells: ShellInfo[] }>('/api/shells')).shells,
  jobSocket: (id: number) => wsSocket(`/ws/jobs/${id}`),
  shellSocket: (id: string) => wsSocket(`/ws/shells/${id}`),

  // The `localvm` app — local GUI VMs on this host.
  localvmDetect: async () =>
    (await api.invoke('localvm.detect', {})) as unknown as LocalVmDetect,
  localvmDeploy: async (input: LocalVmDeployInput = {}) =>
    (await api.invoke('localvm.deploy', input)).job_id as number,
  localvmList: async () =>
    (await api.invoke('localvm.list', {})).vms as LocalVm[],
  localvmStatus: async (name: string) =>
    (await api.invoke('localvm.status', { name })) as unknown as LocalVm,
  localvmStart: (name: string) => api.invoke('localvm.start', { name }),
  localvmStop: (name: string, force = false) =>
    api.invoke('localvm.stop', { name, force }),
  localvmConsole: async (name: string) =>
    (await api.invoke('localvm.console', { name })) as unknown as LocalVmConsole,
  localvmDestroy: async (name: string) =>
    (await api.invoke('localvm.destroy', { name })).job_id as number,
  localvmDiscover: async () =>
    (await api.invoke('localvm.discover', {})).unmanaged as UnmanagedVm[],
  localvmAdopt: async (pid: number, name: string) => {
    await api.invoke('localvm.adopt', { pid, name })
  },
  localvmCleanup: async (name: string) => {
    await api.invoke('localvm.cleanup', { name })
  },
  // noVNC's RFB wants a URL, not a socket — mint the ticket here and
  // hand back the full ws(s):// URL carrying `?ticket=`.
  localvmVncUrl: async (name: string): Promise<string> => {
    const proto = location.protocol === 'https:' ? 'wss:' : 'ws:'
    const { ticket } = await api.wsTicket()
    return `${proto}//${location.host}/ws/localvm/${encodeURIComponent(name)}/vnc?ticket=${encodeURIComponent(ticket)}`
  },
}
