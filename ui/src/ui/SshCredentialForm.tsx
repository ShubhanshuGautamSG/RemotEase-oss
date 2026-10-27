import { useId, useState, type ChangeEvent, type FormEvent, type ReactNode } from 'react'
import { Button } from './Button'
import { Input } from './Input'

export type SshCredentialKind = 'password' | 'key'

export interface SshCredentialFormProps {
  /** Stable prefix for this instance's field ids (`<prefix>-password`,
   * `<prefix>-key`, `<prefix>-passphrase`) — defaults to a generated id.
   * Pass one when an external consumer (e2e tests, docs) depends on a
   * fixed selector, e.g. `#import-key`. */
  idPrefix?: string
  /** Label for the password field — e.g. "Root password" vs "Password". */
  passwordLabel?: string
  /** Label for the submit button. */
  submitLabel: ReactNode
  /** Called with the sealed-ready value on submit; the caller does the
   * actual `secrets.put`/capability call and any follow-up (probe,
   * row create, …) — this component only collects the material. */
  onSubmit: (kind: SshCredentialKind, value: string, passphrase?: string) => void | Promise<void>
  /** Current auth mode, in case the caller needs to render fields of
   * its own alongside (e.g. an "SSH user" input only shown for keys). */
  onModeChange?: (mode: SshCredentialKind) => void
  busy?: boolean
  /** Extra fields rendered inside this component's own `<form>`, above
   * the "Sign in with" radio — e.g. IP/port/name. A second nested
   * `<form>` is invalid HTML, so callers needing more fields pass them
   * here rather than wrapping this component in their own `<form>`. */
  children?: ReactNode
}

/** Password-or-SSH-key credential entry: the radio, the password field,
 * or the key textarea + file picker + optional passphrase — the exact
 * form `Import` already built, extracted so the per-user Users panel can
 * reuse it unchanged. Material never leaves this component except via
 * `onSubmit`; it is never logged or stored here. */
export function SshCredentialForm({
  idPrefix,
  passwordLabel = 'Password',
  submitLabel,
  onSubmit,
  onModeChange,
  busy,
  children,
}: SshCredentialFormProps) {
  const [mode, setMode] = useState<SshCredentialKind>('password')
  const [password, setPassword] = useState('')
  const [privateKey, setPrivateKey] = useState('')
  const [passphrase, setPassphrase] = useState('')
  const [keyFile, setKeyFile] = useState<string | null>(null)
  const autoId = useId()
  const radioName = idPrefix ?? autoId

  function selectMode(next: SshCredentialKind) {
    setMode(next)
    onModeChange?.(next)
  }

  async function pickKey(e: ChangeEvent<HTMLInputElement>) {
    const file = e.target.files?.[0]
    if (!file) return
    setKeyFile(file.name)
    setPrivateKey((await file.text()).trim() + '\n')
    e.target.value = ''
  }

  const keyLooksRight = /-----BEGIN [A-Z ]*PRIVATE KEY-----/.test(privateKey)

  function submit(e: FormEvent) {
    e.preventDefault()
    if (mode === 'password') {
      void onSubmit('password', password)
    } else {
      void onSubmit('key', privateKey, passphrase || undefined)
    }
  }

  return (
    <form onSubmit={submit} className="stack ssh-credential-form">
      {children}
      <fieldset className="import-auth">
        <legend className="ui-field-label">Sign in with</legend>
        <label>
          <input
            type="radio"
            name={radioName}
            checked={mode === 'password'}
            onChange={() => selectMode('password')}
          />{' '}
          Password
        </label>
        <label>
          <input
            type="radio"
            name={radioName}
            checked={mode === 'key'}
            onChange={() => selectMode('key')}
          />{' '}
          SSH key
        </label>
      </fieldset>
      {mode === 'password' ? (
        <Input
          label={passwordLabel}
          id={`${radioName}-password`}
          type="password"
          value={password}
          onChange={(e) => setPassword(e.target.value)}
          required
        />
      ) : (
        <>
          <div className="ui-field">
            <label className="ui-field-label" htmlFor={`${radioName}-key`}>
              Private key
            </label>
            <textarea
              id={`${radioName}-key`}
              className="ui-field-input oracle-paste"
              rows={5}
              spellCheck={false}
              autoComplete="off"
              placeholder={'-----BEGIN OPENSSH PRIVATE KEY-----\n…'}
              value={privateKey}
              onChange={(e) => setPrivateKey(e.target.value)}
            />
          </div>
          <Input
            label="Key passphrase (if protected)"
            id={`${radioName}-passphrase`}
            type="password"
            autoComplete="off"
            value={passphrase}
            onChange={(e) => setPassphrase(e.target.value)}
            hint="Used once to unlock the key; only the unlocked key is stored, encrypted"
          />
          <div className="actions">
            <label className="oracle-file">
              <input type="file" onChange={(e) => void pickKey(e)} />
              <span className="ui-btn ui-btn-ghost ui-btn-sm">
                {keyFile ? `Key: ${keyFile}` : 'Choose key file…'}
              </span>
            </label>
          </div>
        </>
      )}
      <div className="actions">
        <Button
          variant="primary"
          type="submit"
          loading={busy}
          disabled={mode === 'key' && !keyLooksRight}
          title="Seal this credential — it is stored encrypted and never shown again"
        >
          {submitLabel}
        </Button>
      </div>
    </form>
  )
}
