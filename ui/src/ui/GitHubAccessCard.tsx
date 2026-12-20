import { useState } from 'react'
import { api, errorText, type GithubStatus } from '../api'
import { Badge } from './Badge'
import { Button } from './Button'
import { Card } from './Card'
import { ErrorNote } from './ErrorNote'
import { Input } from './Input'
import { RecipeRunModal } from './RecipeRunModal'

export interface GitHubAccessCardProps {
  vpsId: number
  boxName: string
  onViewFullLog?: (jobId: number) => void
}

/** One-click GitHub setup for the box's SSH user. Render with
 * `key={vpsId}` so a typed token never carries over to another box. */
export function GitHubAccessCard({ vpsId, boxName, onViewFullLog }: GitHubAccessCardProps) {
  const [status, setStatus] = useState<GithubStatus | null>(null)
  const [checking, setChecking] = useState(false)
  const [error, setError] = useState<string | null>(null)
  const [token, setToken] = useState('')
  const [gitName, setGitName] = useState('')
  const [gitEmail, setGitEmail] = useState('')
  const [open, setOpen] = useState(false)
  const storageKey = `github_setup:${vpsId}`
  const halfIdentity = !gitName.trim() !== !gitEmail.trim()

  async function signOut() {
    if (!window.confirm(`Sign ${boxName} out of GitHub? git on that machine will stop being able to pull and push until you set it up again.`)) return
    setChecking(true)
    setError(null)
    try {
      await api.githubLogout(vpsId)
      setStatus(await api.githubStatus(vpsId))
    } catch (e) {
      setError(errorText(e))
    } finally {
      setChecking(false)
    }
  }

  async function check() {
    setChecking(true)
    setError(null)
    try {
      setStatus(await api.githubStatus(vpsId))
    } catch (e) {
      setStatus(null)
      setError(errorText(e))
    } finally {
      setChecking(false)
    }
  }

  /** Closing keeps a live job to come back to. A finished one is
   * forgotten, so the next click starts a new run (say, a new token). */
  async function close() {
    setOpen(false)
    const jobId = Number(localStorage.getItem(storageKey))
    if (!jobId) return
    try {
      const { state } = await api.getJob(jobId)
      if (['done', 'failed', 'cancelled', 'interrupted'].includes(state.state)) {
        localStorage.removeItem(storageKey)
        if (state.state === 'done') await check()
      }
    } catch {
      localStorage.removeItem(storageKey)
    }
  }

  const input = {
    vps_id: vpsId,
    token: token.trim(),
    ...(gitName.trim() && gitEmail.trim()
      ? { git_name: gitName.trim(), git_email: gitEmail.trim() }
      : {}),
  }
  const submit = (dry_run?: true) =>
    api
      .invoke('util.github.setup', dry_run ? { ...input, dry_run } : input)
      .then((r) => r.job_id as number)

  return (
    <Card>
      <h3>GitHub access</h3>
      <p className="notice">
        Let git on this machine pull from and push to GitHub, as its SSH user.
      </p>
      {error && <ErrorNote message={error} onDismiss={() => setError(null)} />}
      {status && (
        <p>
          <Badge tone={status.authenticated ? 'ok' : 'muted'}>
            {status.authenticated
              ? `signed in${status.account ? ` as ${status.account}` : ''}`
              : 'not signed in'}
          </Badge>{' '}
          <Badge tone={status.git_configured ? 'ok' : 'muted'}>
            {status.git_configured ? 'git uses gh credentials' : 'git not configured'}
          </Badge>
        </p>
      )}
      <Button
        size="sm"
        loading={checking}
        title="Ask the machine whether GitHub is set up"
        onClick={() => void check()}
      >
        Check status
      </Button>
      {status?.authenticated && (
        <Button
          size="sm"
          variant="danger"
          disabled={checking}
          title="Sign this machine out of GitHub (gh auth logout)"
          onClick={() => void signOut()}
        >
          Sign out of GitHub
        </Button>
      )}
      <Input
        label="GitHub access token"
        type="password"
        autoComplete="off"
        hint="Stored on the machine by gh. Use a token limited to the repositories it needs."
        value={token}
        onChange={(e) => setToken(e.target.value)}
      />
      <Input
        label="Commit name (optional)"
        value={gitName}
        onChange={(e) => setGitName(e.target.value)}
      />
      <Input
        label="Commit email (optional)"
        error={halfIdentity ? 'Give both a commit name and email, or neither.' : undefined}
        value={gitEmail}
        onChange={(e) => setGitEmail(e.target.value)}
      />
      <Button
        disabled={!token.trim() || halfIdentity}
        title="Install gh, sign in, and point git at it (parks for approval before signing in)"
        onClick={() => setOpen(true)}
      >
        Set up GitHub
      </Button>
      <RecipeRunModal
        open={open}
        onClose={() => void close()}
        title={`Set up GitHub on ${boxName}`}
        runLabel="Set up GitHub"
        intro={
          <p>
            Installs <code>gh</code> for this box’s SSH user if it is missing, signs in
            with your token, and points git at it. Signing in waits for your approval;
            the token is sent to the box once and never shown in logs.
          </p>
        }
        storageKey={storageKey}
        submit={() => submit()}
        preview={() => submit(true)}
        onViewFullLog={onViewFullLog}
      />
    </Card>
  )
}
