import {
  api,
  setToken,
  type PasskeyAssertion,
  type RegisterOptions,
  type RequestOptions,
} from './api'

/** Passkeys only work on `localhost` (WebAuthn rejects IP-address origins). */
export function passkeyOriginOk(): boolean {
  return window.location.hostname === 'localhost'
}

/** The same page on localhost, for the "open on localhost" hint. */
export function localhostUrl(): string {
  const u = new URL(window.location.href)
  u.hostname = 'localhost'
  return u.toString()
}

export function passkeysSupported(): boolean {
  return typeof window.PublicKeyCredential === 'function' && !!navigator.credentials
}

const enc = (buf: ArrayBuffer | ArrayBufferView): string => {
  const bytes =
    buf instanceof ArrayBuffer ? new Uint8Array(buf) : new Uint8Array(buf.buffer, buf.byteOffset, buf.byteLength)
  let s = ''
  for (const b of bytes) s += String.fromCharCode(b)
  return btoa(s).replace(/\+/g, '-').replace(/\//g, '_').replace(/=+$/, '')
}

const dec = (s: string): ArrayBuffer => {
  const b64 = s.replace(/-/g, '+').replace(/_/g, '/') + '==='.slice((s.length + 3) % 4)
  const bin = atob(b64)
  const out = new Uint8Array(bin.length)
  for (let i = 0; i < bin.length; i++) out[i] = bin.charCodeAt(i)
  return out.buffer
}

/** Turn a passkey prompt's DOMException into a sentence for the user. */
export function passkeyErrorMessage(e: unknown): string {
  if (e instanceof DOMException) {
    if (e.name === 'NotAllowedError') return 'Passkey prompt was cancelled or timed out.'
    if (e.name === 'InvalidStateError') return 'This passkey is already registered.'
    if (e.name === 'SecurityError') return 'Passkeys need the app opened on http://localhost.'
    return e.message
  }
  return e instanceof Error ? e.message : String(e)
}

/** Ask the authenticator to sign the server's challenge. */
export async function getAssertion(opts: RequestOptions): Promise<PasskeyAssertion> {
  const pk = opts.publicKey
  const cred = (await navigator.credentials.get({
    publicKey: {
      challenge: dec(pk.challenge),
      rpId: pk.rpId,
      allowCredentials: pk.allowCredentials.map((c) => ({ type: c.type, id: dec(c.id) })),
      userVerification: pk.userVerification,
      timeout: pk.timeout,
    },
  })) as PublicKeyCredential | null
  if (!cred) throw new Error('No passkey was used.')
  const r = cred.response as AuthenticatorAssertionResponse
  return {
    challenge_id: opts.challenge_id,
    credential_id: enc(cred.rawId),
    client_data_json: enc(r.clientDataJSON),
    authenticator_data: enc(r.authenticatorData),
    signature: enc(r.signature),
  }
}

/** Create a passkey; when others exist, an existing one approves it first. */
export async function addPasskey(label: string): Promise<void> {
  const opts: RegisterOptions = await api.passkeyRegisterOptions(label)
  const step_up = opts.step_up ? await getAssertion(opts.step_up) : undefined
  const pk = opts.publicKey
  const cred = (await navigator.credentials.create({
    publicKey: {
      challenge: dec(pk.challenge),
      rp: pk.rp,
      user: { id: dec(pk.user.id), name: pk.user.name, displayName: pk.user.displayName },
      pubKeyCredParams: pk.pubKeyCredParams,
      authenticatorSelection: pk.authenticatorSelection as AuthenticatorSelectionCriteria,
      attestation: pk.attestation,
      excludeCredentials: pk.excludeCredentials.map((c) => ({ type: c.type, id: dec(c.id) })),
      timeout: pk.timeout,
    },
  })) as PublicKeyCredential | null
  if (!cred) throw new Error('No passkey was created.')
  const r = cred.response as AuthenticatorAttestationResponse
  await api.passkeyRegister({
    challenge_id: opts.challenge_id,
    client_data_json: enc(r.clientDataJSON),
    attestation_object: enc(r.attestationObject),
    step_up,
  })
}

/** Approve a parked job, with a passkey tap when one is required. */
export async function approveJob(jobId: number, step?: string): Promise<void> {
  const status = await api.passkeys()
  if (!status.required) {
    await api.approveJob(jobId, undefined, step)
    return
  }
  const opts = await api.passkeyAssertOptions({ purpose: 'approve', job_id: jobId })
  await api.approveJob(jobId, await getAssertion(opts), step)
}

export async function removePasskey(id: number): Promise<void> {
  const opts = await api.passkeyAssertOptions({ purpose: 'remove', passkey_id: id })
  await api.passkeyRemove(id, await getAssertion(opts))
}

/** Rotate the session token (passkey tap when one is enrolled) and keep
 * this browser signed in with the new one. */
export async function rotateSessionToken(): Promise<void> {
  const status = await api.passkeys()
  const assertion = status.required
    ? await getAssertion(await api.passkeyAssertOptions({ purpose: 'rotate_token' }))
    : undefined
  const { token } = await api.rotateToken(assertion)
  setToken(token)
}

/** Download a backup (database + sealed secrets, never the master key),
 * with a passkey tap when one is enrolled. */
export async function downloadBackup(): Promise<void> {
  const status = await api.passkeys()
  const assertion = status.required
    ? await getAssertion(await api.passkeyAssertOptions({ purpose: 'backup' }))
    : undefined
  const blob = await api.downloadBackup(assertion)
  const url = URL.createObjectURL(blob)
  const a = document.createElement('a')
  a.href = url
  a.download = `remotease-backup-${new Date().toISOString().slice(0, 10)}.tar.gz`
  a.click()
  URL.revokeObjectURL(url)
}
