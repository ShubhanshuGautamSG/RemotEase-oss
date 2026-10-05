import { useCallback, useEffect, useState } from 'react'
import { ApiError, api, type PluginInfo } from '../api'
import { Badge, Button, Card, EmptyState, PageHeader } from '../ui'

/** Plugins — installed Wasm plugins with their consent state. A plugin
 * whose manifest requests `required_caps` never runs guest code until a
 * human approves those exact capabilities (re-approval is required any
 * time the wasm bytes change); a plugin with no required caps can only
 * add capabilities, so it activates on install. */
export function Plugins() {
  const [plugins, setPlugins] = useState<PluginInfo[] | null>(null)
  const [error, setError] = useState<string | null>(null)
  const [notice, setNotice] = useState<string | null>(null)
  const [busy, setBusy] = useState(false)

  const refresh = useCallback(async () => {
    setPlugins(await api.pluginList())
  }, [])

  useEffect(() => {
    ;(async () => {
      try {
        await refresh()
        setError(null)
      } catch (e) {
        setError(
          e instanceof ApiError ? e.message : 'could not load plugins',
        )
      }
    })()
  }, [refresh])

  async function guard(fn: () => Promise<void>) {
    if (busy) return
    setBusy(true)
    setError(null)
    setNotice(null)
    try {
      await fn()
    } catch (e) {
      setError(e instanceof ApiError ? `${e.code}: ${e.message}` : String(e))
    } finally {
      setBusy(false)
    }
  }

  const consent = (plugin: PluginInfo) =>
    guard(async () => {
      // Send back the sha of the bytes this row showed — the backend
      // refuses the grant if the file changed since listing, so approval
      // always covers the capabilities on screen.
      await api.pluginConsent(plugin.id, plugin.wasm_sha256)
      setNotice(`approved capabilities for ${plugin.name}`)
      await refresh()
    })

  const revoke = (plugin: PluginInfo) =>
    guard(async () => {
      await api.pluginRevoke(plugin.id)
      setNotice(`revoked ${plugin.name} — its capabilities are gone now`)
      await refresh()
    })

  return (
    <div className="stack">
      <PageHeader
        title="Plugins"
        actions={
          <Button disabled={busy} onClick={() => void guard(refresh)}>
            Refresh
          </Button>
        }
      />
      <p className="notice">
        Plugins that require no capabilities activate on install — consent
        is only asked for plugins that want to call back into Remotease,
        and again whenever their code changes.
      </p>
      {notice && <p className="notice">{notice}</p>}
      {error && (
        <p role="alert" className="error">
          {error}
        </p>
      )}

      {plugins === null ? (
        <p className="notice">Loading plugins…</p>
      ) : plugins.length === 0 ? (
        <EmptyState
          title="No plugins installed"
          hint="Drop a .wasm plugin into the plugins directory to see it here."
        />
      ) : (
        <Card>
          <table className="inventory plugins">
            <thead>
              <tr>
                <th>Plugin</th>
                <th>Version</th>
                <th>Provides</th>
                <th>Status</th>
                <th aria-label="actions" />
              </tr>
            </thead>
            <tbody>
              {plugins.map((p) => (
                <tr key={p.id}>
                  <td>
                    <span>{p.name}</span>
                    <span className="notice mono"> {p.id}</span>
                  </td>
                  <td className="mono">{p.version}</td>
                  <td>
                    {p.capabilities.map((c) => (
                      <Badge key={c} tone="muted">
                        {c}
                      </Badge>
                    ))}
                  </td>
                  <td>
                    {p.awaiting_consent ? (
                      <Badge tone="warn">awaiting consent</Badge>
                    ) : (
                      <Badge tone="ok">active</Badge>
                    )}
                  </td>
                  <td>
                    <div className="actions">
                      {p.awaiting_consent && (
                        <Button
                          size="sm"
                          variant="primary"
                          disabled={busy}
                          onClick={() => void consent(p)}
                        >
                          Approve capabilities
                        </Button>
                      )}
                      {!p.awaiting_consent && (
                        <Button
                          size="sm"
                          variant="danger"
                          disabled={busy}
                          onClick={() => void revoke(p)}
                        >
                          Revoke
                        </Button>
                      )}
                    </div>
                    {p.required_caps.length > 0 && (
                      <p className="required-caps">
                        requires:{' '}
                        {p.required_caps.map((c) => (
                          <Badge key={c} tone="warn">
                            {c}
                          </Badge>
                        ))}
                      </p>
                    )}
                  </td>
                </tr>
              ))}
            </tbody>
          </table>
        </Card>
      )}
    </div>
  )
}
