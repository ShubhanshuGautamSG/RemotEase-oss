// Typed client for the remotease-web HTTP/WS surface (Task-7 routes).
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
    super(typeof info.details.message === 'string' ? info.details.message : `HTTP ${info.status}`)
    this.name = 'ApiError'
    this.status = info.status
    this.code = info.code
    this.details = info.details
  }
}

async function request<T>(path: string, init: RequestInit = {}): Promise<T> {
  const token = getToken()
  const headers: Record<string, string> = {
    ...(init.body !== undefined ? { 'content-type': 'application/json' } : {}),
    ...(token ? { authorization: `Bearer ${token}` } : {}),
    ...(init.headers as Record<string, string> | undefined),
  }
  const res = await fetch(path, { ...init, headers })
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
  return (await res.json()) as T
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
  status: string
}

export type JobState =
  | { state: 'queued' | 'running' | 'done' | 'interrupted' }
  | { state: 'awaiting'; step: string }
  | { state: 'failed'; error: string }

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
}

export interface CapabilityMeta {
  name: string
  flags: { destructive: boolean; human_only: boolean; long_running: boolean }
  schema: { input: unknown; output: unknown }
}

export type CliKind =
  | 'claude'
  | 'devin'
  | 'aider'
  | 'codex'
  | 'gemini'
  | 'sh'

/** `provider.list` row — the adapter catalog plus the caller's link
 * status. The token ref behind `linked` never crosses the API. */
export interface ProviderInfo {
  id: string
  name: string
  linked: boolean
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

/** `clis.list` probe row — every catalog tool, installed or not. */
export interface ClisProbeResult {
  name: string
  installed: boolean
  version: string | null
}

/** `cli.status` reply — managed-prefix + PATH presence per CLI. */
export interface CliStatus {
  node: boolean
  clis: Record<'claude' | 'devin' | 'aider' | 'codex' | 'gemini', boolean>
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
  awaiting_consent: boolean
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

/** `GET /ws/jobs/{id}` and server frames. */
export type JobEventFrame =
  | { kind: 'snapshot'; job: JobView }
  | { kind: 'log'; line: string }
  | { kind: 'state'; state: JobState }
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

export const api = {
  health: () => request<{ ok: boolean }>('/api/health'),
  capabilities: () => request<CapabilityMeta[]>('/api/capabilities'),
  invoke: (name: string, input: unknown) =>
    request<Record<string, unknown>>(`/api/cap/${name}`, {
      method: 'POST',
      body: JSON.stringify({ input }),
    }),
  listVps: async () => (await api.invoke('vps.list', {})).vps as VpsRow[],
  // provider.list returns a bare array, not an object — cast past the
  // invoke() Record type.
  listProviders: async () =>
    (await api.invoke('provider.list', {})) as unknown as ProviderInfo[],
  linkProvider: (provider: string, token: string) =>
    api.invoke('provider.link', { provider, token }),
  unlinkProvider: (provider: string) =>
    api.invoke('provider.unlink', { provider }),
  syncProviders: (provider?: string) =>
    api.invoke('provider.sync', provider ? { provider } : {}) as Promise<unknown> as Promise<SyncResult>,
  marketSearch: async (filter: MarketSearchFilter) =>
    (await api.invoke('market.search', filter)).plans as MarketPlan[],
  marketProvision: async (input: {
    provider: string
    plan_id: string
    region: string
    name: string
  }) => (await api.invoke('market.provision', input)).job_id as number,
  devInstalls: async () =>
    (await api.invoke('inventory.dev.list', {})).installs as DevInstall[],
  devSetup: async (vps_id: number, workspace?: string) =>
    (await api.invoke('dev.setup', { vps_id, workspace })).job_id as number,
  devOpen: (vps_id: number, workspace?: string) =>
    api.invoke('dev.open', { vps_id, workspace }) as Promise<unknown> as Promise<{
      url: string
      local_port: number
    }>,
  devClose: async (vps_id: number) =>
    (await api.invoke('dev.close', { vps_id })).stopped as number,
  devRemoteSsh: (vps_id: number, workspace?: string) =>
    api.invoke('dev.remote_ssh', { vps_id, workspace }) as Promise<unknown> as Promise<{
      alias: string
      url: string
    }>,
  devUninstall: async (vps_id: number) =>
    (await api.invoke('dev.uninstall', { vps_id })).job_id as number,
  clisRecord: async (vps_id: number) =>
    (await api.invoke('inventory.clis.get', { vps_id })).record as
      | ClisRecord
      | null,
  clisProbe: async (vps_id: number) =>
    (await api.invoke('clis.list', { vps_id })).tools as ClisProbeResult[],
  clisInstall: async (vps_id: number, tool: string) =>
    (await api.invoke('clis.install', { vps_id, tool })).job_id as number,
  clisUpgrade: async (vps_id: number, tool: string) =>
    (await api.invoke('clis.upgrade', { vps_id, tool })).job_id as number,
  clisRemove: async (vps_id: number, tool: string) =>
    (await api.invoke('clis.remove', { vps_id, tool })).job_id as number,
  pluginList: async () =>
    (await api.invoke('plugin.list', {})).plugins as PluginInfo[],
  // `plugin.consent` is human_only — the backend records the calling
  // actor and binds consent to the plugin's current wasm sha256. The
  // listed sha is sent back so a file swapped after listing is refused
  // rather than approved unseen.
  pluginConsent: (plugin_id: string, wasm_sha256?: string) =>
    api.invoke('plugin.consent', { plugin_id, wasm_sha256 }) as Promise<unknown> as Promise<{
      granted: boolean
    }>,
  pluginRevoke: (plugin_id: string) =>
    api.invoke('plugin.revoke', { plugin_id }) as Promise<unknown> as Promise<{
      revoked: boolean
    }>,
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
  approveJob: (id: number) =>
    request<{ ok: boolean }>(`/api/jobs/${id}/approve`, { method: 'POST' }),
  // Single-use WS ticket (30s TTL, bound to this session): minted right
  // before each `new WebSocket` so the token never leaves the HTTP
  // surface — see `wsSocket`.
  wsTicket: () =>
    request<{ ticket: string }>('/api/ws-ticket', { method: 'POST' }),
  openShell: (cli: CliKind, vpsId?: number) =>
    request<{ id: string }>('/api/shells', {
      method: 'POST',
      body: JSON.stringify(
        vpsId === undefined ? { cli } : { cli, vps_id: vpsId },
      ),
    }),
  // `token` lets an unmount cleanup close a shell even after Sign out
  // has cleared localStorage — sign-out never revokes server-side, so
  // the token captured at open() still authenticates the DELETE.
  closeShell: (id: string, token?: string) =>
    request<{ ok: boolean }>(`/api/shells/${id}`, {
      method: 'DELETE',
      headers: token ? { authorization: `Bearer ${token}` } : {},
    }),
  jobSocket: (id: number) => wsSocket(`/ws/jobs/${id}`),
  shellSocket: (id: string) => wsSocket(`/ws/shells/${id}`),
}
