import { useEffect, useState, type ReactNode } from 'react'
import {
  api,
  errorText,
  type ClisRecord,
  type DevInstall,
  type GhRunnerStatus,
  type GithubStatus,
  type VpsRow,
} from '../api'
import { JobRowStatus, useJobTracker } from '../jobTracker'
import { openWindowFor } from '../popup'
import { Badge, Button, Card, ErrorNote } from '../ui'

export interface BoxDetailActions {
  onBack: () => void
  onShell?: () => void
  onProbe: () => void
  onDryRun: () => void
  onHarden: () => void
  onWriteProfile: () => void
  /** Present only for boxes a provider created and still knows by id. */
  onDestroy?: () => void
  onForget: () => void
  /** Open Fleet on this box (install agents, GitHub access, runner). */
  onManageInFleet?: () => void
  /** Open the Dev page (code-server setup). */
  onSetupIde?: () => void
  /** Open the Plugins page (to get or approve the herdr plugin). */
  onOpenPlugins?: () => void
}

interface BoxDetailProps extends BoxDetailActions {
  box: VpsRow
  busy: boolean
  canHarden: boolean
  forgetLabel: string
  statusTone: 'ok' | 'info' | 'warn' | 'err' | 'muted'
}

type Loaded<T> = { state: 'loading' } | { state: 'ready'; value: T } | { state: 'unavailable' }

function useLoaded<T>(load: () => Promise<T>, key: unknown): Loaded<T> {
  const [v, setV] = useState<Loaded<T>>({ state: 'loading' })
  useEffect(() => {
    let alive = true
    setV({ state: 'loading' })
    load()
      .then((value) => alive && setV({ state: 'ready', value }))
      .catch(() => alive && setV({ state: 'unavailable' }))
    return () => {
      alive = false
    }
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [key])
  return v
}

function Section({ title, children, action }: { title: string; children: ReactNode; action?: ReactNode }) {
  return (
    <Card title={title}>
      <div className="stack">
        {children}
        {action && <div className="actions">{action}</div>}
      </div>
    </Card>
  )
}

/** One box on one page: where it is, what state it is in, what runs on it,
 * and every action on it — the shell, the IDE, agents, GitHub, the runner,
 * hardening and removal — instead of five pages with their own pickers. */
export function BoxDetail(props: BoxDetailProps) {
  const { box } = props
  const [ideNote, setIdeNote] = useState<string | null>(null)
  const [ideError, setIdeError] = useState<string | null>(null)
  const [ideLink, setIdeLink] = useState<string | null>(null)
  const [gh, setGh] = useState<GithubStatus | null>(null)
  const [ghError, setGhError] = useState<string | null>(null)

  const agents = useLoaded<ClisRecord | null>(() => api.clisRecord(box.id), box.id)
  const ide = useLoaded<DevInstall | null>(
    async () => (await api.devInstalls()).find((d) => d.vps_id === box.id) ?? null,
    box.id,
  )
  const runner = useLoaded<GhRunnerStatus>(() => api.ghRunnerStatus(box.id, 'default'), box.id)

  async function openIde() {
    setIdeError(null)
    setIdeNote(null)
    try {
      const { url, blocked } = await openWindowFor(async () => (await api.devOpen(box.id)).url)
      setIdeNote(blocked ? null : `IDE open at ${url}`)
      setIdeLink(blocked ? url : null)
    } catch (e) {
      setIdeError(errorText(e))
    }
  }

  async function checkGithub() {
    setGhError(null)
    try {
      setGh(await api.githubStatus(box.id))
    } catch (e) {
      setGhError(errorText(e))
    }
  }

  async function signOutGithub() {
    if (!window.confirm(`Sign ${box.name} out of GitHub? git there will stop being able to pull and push until you set it up again.`)) return
    setGhError(null)
    try {
      await api.githubLogout(box.id)
      setGh(await api.githubStatus(box.id))
    } catch (e) {
      setGhError(errorText(e))
    }
  }

  const installedAgents = agents.state === 'ready' ? (agents.value?.tools.filter((t) => t.version) ?? []) : []

  return (
    <div className="stack box-detail">
      <div>
        <Button variant="ghost" size="sm" title="Back to the list of all boxes" onClick={props.onBack}>
          ← all boxes
        </Button>
      </div>
      <Card title={box.name}>
        <div className="stack">
          <p>
            <Badge tone={props.statusTone}>{box.status}</Badge>{' '}
            <span className="mono">
              {box.ssh_user}@{box.ip}:{box.ssh_port}
            </span>
            {box.provider ? ` · ${box.provider}${box.external_id ? ` server ${box.external_id}` : ''}` : ' · imported'}
          </p>
          <p className="notice mono">Host key: {box.host_key_fp ?? 'not pinned yet'}</p>
          <div className="actions">
            {props.onShell && box.status !== 'destroyed' && (
              <Button variant="primary" title={`Open a shell on ${box.name}`} disabled={props.busy} onClick={props.onShell}>
                Shell
              </Button>
            )}
            <Button
              title={
                ide.state === 'ready' && ide.value
                  ? 'Open code-server on this box through a managed SSH tunnel'
                  : 'Open code-server (needs to be set up on this box first)'
              }
              disabled={props.busy}
              onClick={() => void openIde()}
            >
              Open IDE
            </Button>
            <Button title="Check that this box is reachable over SSH and refresh its host key" disabled={props.busy} onClick={props.onProbe}>
              Test connection
            </Button>
          </div>
        </div>
      </Card>
      {ideError && (
        <ErrorNote
          message={`Couldn’t open the IDE: ${ideError}${ide.state === 'ready' && !ide.value ? ' — set it up first.' : ''}`}
          onDismiss={() => setIdeError(null)}
        />
      )}
      {ideLink && (
        <p className="notice" role="status">
          Your browser blocked the window.{' '}
          <a href={ideLink} target="_blank" rel="noopener noreferrer">
            Open the IDE
          </a>
        </p>
      )}
      {ideNote && (
        <p className="notice" role="status">
          {ideNote}
        </p>
      )}

      <Section
        title="Agents"
        action={
          props.onManageInFleet && (
            <Button title="Install, upgrade or remove agent CLIs on this box in Fleet" onClick={props.onManageInFleet}>
              Manage agents
            </Button>
          )
        }
      >
        {agents.state === 'loading' && <p className="notice">Loading…</p>}
        {agents.state === 'unavailable' && <p className="notice">Couldn’t read the agent state.</p>}
        {agents.state === 'ready' &&
          (installedAgents.length > 0 ? (
            <p>
              {installedAgents.map((t) => (
                <Badge key={t.name} tone="ok">
                  {t.name} {t.version}
                </Badge>
              ))}
            </p>
          ) : (
            <p className="notice">No agent CLIs recorded on this box yet.</p>
          ))}
      </Section>

      <Section
        title="IDE"
        action={
          props.onSetupIde && (
            <Button title="Set up or remove code-server on the Dev page" onClick={props.onSetupIde}>
              {ide.state === 'ready' && ide.value ? 'Manage IDE' : 'Set up IDE'}
            </Button>
          )
        }
      >
        {ide.state === 'loading' && <p className="notice">Loading…</p>}
        {ide.state === 'unavailable' && <p className="notice">Couldn’t read the IDE state.</p>}
        {ide.state === 'ready' &&
          (ide.value ? (
            <p>
              code-server {ide.value.version} <Badge tone={ide.value.status === 'installed' ? 'ok' : 'err'}>{ide.value.status}</Badge>
            </p>
          ) : (
            <p className="notice">code-server is not set up on this box.</p>
          ))}
      </Section>

      <Section
        title="GitHub"
        action={
          <>
            <Button title="Check, on the box, whether gh is installed and signed in" onClick={() => void checkGithub()}>
              Check GitHub access
            </Button>
            {props.onManageInFleet && (
              <Button title="Set up GitHub access or a runner in Fleet" onClick={props.onManageInFleet}>
                Set up in Fleet
              </Button>
            )}
          </>
        }
      >
        {gh?.authenticated && (
          <div className="actions">
            <Button
              variant="danger"
              title="Sign this box out of GitHub (gh auth logout)"
              onClick={() => void signOutGithub()}
            >
              Sign out of GitHub
            </Button>
          </div>
        )}
        {gh && (
          <p>
            gh {gh.gh_installed ? 'installed' : 'not installed'} ·{' '}
            {gh.authenticated ? `signed in as ${gh.account ?? 'unknown'}` : 'not signed in'} ·{' '}
            git {gh.git_configured ? 'configured' : 'not configured'}
          </p>
        )}
        {ghError && <p className="error">{ghError}</p>}
        {!gh && !ghError && <p className="notice">Not checked yet — the check runs a command on the box.</p>}
        <p>
          Runner:{' '}
          {runner.state === 'loading'
            ? 'checking…'
            : runner.state === 'ready' && runner.value.installed
              ? `installed${runner.value.service_state ? ` (${runner.value.service_state})` : ''}`
              : 'none'}
        </p>
      </Section>

      <HerdrSection box={box} onOpenPlugins={props.onOpenPlugins} />

      <Section title="Harden and remove">
        <div className="actions">
          <Button
            disabled={props.busy || !props.canHarden}
            title={props.canHarden ? 'Show what hardening would change, without applying it' : 'This box is already hardened.'}
            onClick={props.onDryRun}
          >
            Dry-run harden
          </Button>
          <Button
            disabled={props.busy || !props.canHarden}
            title={props.canHarden ? 'Apply hardening: lock down SSH, create the deploy user, disable root login' : 'This box is already hardened.'}
            onClick={props.onHarden}
          >
            Harden
          </Button>
          <Button
            disabled={props.busy}
            title="Write an ~/.ssh/config.d entry so plain ssh and VS Code Remote-SSH work for this host"
            onClick={props.onWriteProfile}
          >
            Add to my SSH config
          </Button>
          {props.onDestroy && (
            <Button variant="danger" disabled={props.busy} title={`Delete this server at ${box.provider} and stop its billing (asks you to approve first)`} onClick={props.onDestroy}>
              Destroy server
            </Button>
          )}
          <Button variant="ghost" disabled={props.busy} title="Remove this box from RemotEase (the server itself is not touched)" onClick={props.onForget}>
            {props.forgetLabel}
          </Button>
        </div>
      </Section>
    </div>
  )
}

interface HerdrRecord {
  installed: boolean
  version: string | null
  hc_available?: boolean
}

/** herdr keeps terminal agents running when the window closes. It is a
 * plugin, so this card meets the user wherever they are: no plugin yet →
 * point to Plugins; waiting for approval → say so; ready → check, install
 * or upgrade it on this box with the same job progress as everywhere. */
function HerdrSection({ box, onOpenPlugins }: { box: VpsRow; onOpenPlugins?: () => void }) {
  const { track } = useJobTracker()
  const [plugin, setPlugin] = useState<'loading' | 'missing' | 'awaiting' | 'ready'>('loading')
  const [rec, setRec] = useState<HerdrRecord | null>(null)
  const [err, setErr] = useState<string | null>(null)
  const [busy, setBusy] = useState(false)
  const rowKey = `herdr:${box.id}`

  const loadRecord = async () => {
    try {
      const out = await api.invoke('herdr.recorded', { vps_id: box.id })
      const boxes = (out.boxes as (HerdrRecord & { vps_id: number })[] | undefined) ?? []
      setRec(boxes.find((b) => b.vps_id === box.id) ?? null)
    } catch {
      setRec(null)
    }
  }

  useEffect(() => {
    let alive = true
    setPlugin('loading')
    api
      .pluginList()
      .then(async (list) => {
        if (!alive) return
        const h = list.find((p) => p.id === 'herdr')
        if (!h) setPlugin('missing')
        else if (h.awaiting_consent) setPlugin('awaiting')
        else {
          setPlugin('ready')
          await loadRecord()
        }
      })
      .catch(() => alive && setPlugin('missing'))
    return () => {
      alive = false
    }
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [box.id])

  const run = async (cap: 'herdr.status' | 'herdr.install' | 'herdr.upgrade') => {
    setBusy(true)
    setErr(null)
    try {
      const out = await api.invoke(cap, { vps_id: box.id })
      if (cap === 'herdr.status') {
        setRec(out as unknown as HerdrRecord)
      } else {
        track(out.job_id as number, {
          key: rowKey,
          label: cap === 'herdr.install' ? 'Installing herdr' : 'Upgrading herdr',
          onSettled: () => void run('herdr.status'),
        })
      }
    } catch (e) {
      setErr(errorText(e))
    } finally {
      setBusy(false)
    }
  }

  return (
    <Section
      title="Persistent agent sessions (herdr)"
      action={
        plugin === 'ready' ? (
          <>
            <Button title="Ask the box whether herdr is installed" disabled={busy} onClick={() => void run('herdr.status')}>
              Check herdr
            </Button>
            <Button
              variant="primary"
              title={rec?.installed ? 'Upgrade herdr on this box' : 'Install herdr on this box (no root needed)'}
              disabled={busy}
              onClick={() => void run(rec?.installed ? 'herdr.upgrade' : 'herdr.install')}
            >
              {rec?.installed ? 'Upgrade herdr' : 'Install herdr'}
            </Button>
          </>
        ) : (
          plugin !== 'loading' &&
          onOpenPlugins && (
            <Button title="Open the Plugins page" onClick={onOpenPlugins}>
              {plugin === 'awaiting' ? 'Approve in Plugins' : 'Get the herdr plugin'}
            </Button>
          )
        )
      }
    >
      <p className="notice">herdr keeps your coding agents running on this box after you close the window.</p>
      {plugin === 'loading' && <p className="notice">Loading…</p>}
      {plugin === 'missing' && <p className="notice">The herdr plugin is not installed yet — add it from Plugins.</p>}
      {plugin === 'awaiting' && <p className="notice">The herdr plugin is waiting for your approval in Plugins.</p>}
      {plugin === 'ready' && (
        <p>
          {rec ? (
            <>
              herdr <Badge tone={rec.installed ? 'ok' : 'muted'}>{rec.installed ? `installed ${rec.version ?? ''}`.trim() : 'not installed'}</Badge>
            </>
          ) : (
            'Not checked yet.'
          )}
        </p>
      )}
      <JobRowStatus rowKey={rowKey} />
      {err && <p className="error">{err}</p>}
    </Section>
  )
}
