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
              Probe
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
            Write profile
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
