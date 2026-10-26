import type { UpdateCheck, VersionInfo } from './api'
import { Icon, type IconName } from './Icons'
import { ACCENTS, type Accent, type ThemeMode } from './theme'
import { Button, Dialog } from './ui'

const MODES: { key: ThemeMode; label: string; icon: IconName }[] = [
  { key: 'system', label: 'Auto', icon: 'auto' },
  { key: 'light', label: 'Light', icon: 'sun' },
  { key: 'dark', label: 'Dark', icon: 'moon' },
]

export interface SettingsModalProps {
  onClose: () => void
  mode: ThemeMode
  setMode: (m: ThemeMode) => void
  accent: Accent
  setAccent: (a: Accent) => void
  version: VersionInfo | null
  checkingUpdate: boolean
  onCheckUpdate: () => void
  update: UpdateCheck | null
}

/** Theme, accent, and update-check controls — moved out of the sidebar
 * footer so the primary nav stays focused on navigation. */
export function SettingsModal({
  onClose,
  mode,
  setMode,
  accent,
  setAccent,
  version,
  checkingUpdate,
  onCheckUpdate,
  update,
}: SettingsModalProps) {
  return (
    <Dialog label="Settings" onClose={onClose}>
      <h3>Settings</h3>
      <div className="appearance" role="group" aria-label="Appearance">
        <div className="segmented">
          {MODES.map((m) => (
            <button
              key={m.key}
              type="button"
              aria-pressed={mode === m.key}
              title={`${m.label} theme`}
              onClick={() => setMode(m.key)}
            >
              <Icon name={m.icon} />
              <span>{m.label}</span>
            </button>
          ))}
        </div>
        <div className="swatches">
          {ACCENTS.map((a) => (
            <button
              key={a.key}
              type="button"
              className="swatch"
              style={{ background: a.swatch }}
              aria-pressed={accent === a.key}
              aria-label={`${a.label} accent`}
              title={a.label}
              onClick={() => setAccent(a.key)}
            />
          ))}
        </div>
      </div>
      {update?.update_available && (
        <div className="approval-banner" role="status">
          remotease v{update.latest_version} is available
          {update.artifact_for_os ? ` — ${update.artifact_for_os.name}` : ''}
        </div>
      )}
      {version && (
        <p className="app-version notice">
          v{version.version} ({version.git_sha})
        </p>
      )}
      <Button
        variant="ghost"
        size="sm"
        title="Check the signed release manifest for a newer version"
        onClick={onCheckUpdate}
        disabled={checkingUpdate}
      >
        {checkingUpdate ? 'Checking…' : 'Check for updates'}
      </Button>
    </Dialog>
  )
}
