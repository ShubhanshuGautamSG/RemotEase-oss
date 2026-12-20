import { useCallback, useEffect, useState } from 'react'
import {
  ApiError,
  api,
  type PluginIndex,
  type PluginIndexEntry,
  type PluginInfo,
  type PluginStageResult,
  type PluginUpdateInfo,
  errorText,
} from '../api'
import { Badge, Button, Card, EmptyState, ErrorNote, PageHeader } from '../ui'

/** Mirrors the backend's semver pick (`resolve_entry`): numeric core,
 * then prerelease (`1.0.0-rc.1 < 1.0.0`); an unparseable version sorts
 * below every parseable one. */
function semverCompare(a: string, b: string): number {
  const parse = (v: string) => {
    const m = /^(\d+)\.(\d+)\.(\d+)(?:-([0-9A-Za-z.-]+))?(?:\+.*)?$/.exec(v)
    return m
      ? { core: [Number(m[1]), Number(m[2]), Number(m[3])], pre: m[4] }
      : null
  }
  const pa = parse(a)
  const pb = parse(b)
  if (!pa) return pb ? -1 : 0
  if (!pb) return 1
  for (let i = 0; i < 3; i++) {
    if (pa.core[i] !== pb.core[i]) return pa.core[i] - pb.core[i]
  }
  if (pa.pre === pb.pre) return 0
  if (!pa.pre) return 1
  if (!pb.pre) return -1
  return pa.pre < pb.pre ? -1 : 1
}

/** Plugins — installed Wasm plugins with their consent state. A plugin
 * whose manifest requests `required_caps` never runs guest code until a
 * human approves those exact capabilities (re-approval is required any
 * time the wasm bytes change); a plugin with no required caps can only
 * add capabilities, so it activates on install. */
export function Plugins({ onOpenJob }: { onOpenJob?: (id: number) => void }) {
  const [plugins, setPlugins] = useState<PluginInfo[] | null>(null)
  const [error, setError] = useState<string | null>(null)
  const [notice, setNotice] = useState<string | null>(null)
  const [busy, setBusy] = useState(false)
  const [pluginsDir, setPluginsDir] = useState<string | null>(null)
  useEffect(() => {
    api
      .setupHost()
      .then((h) => setPluginsDir(h.plugins_dir ?? null))
      .catch(() => {})
  }, [])
  // The Registry section: the release-key-verified catalog plus the
  // local publisher trust store and the outdated/drifted report. A
  // catalog failure never hides the installed list — it gets its own
  // error state.
  const [catalog, setCatalog] = useState<PluginIndex | null>(null)
  const [catalogError, setCatalogError] = useState<string | null>(null)
  const [trusted, setTrusted] = useState<ReadonlySet<string>>(new Set())
  const [updates, setUpdates] = useState<ReadonlyMap<string, PluginUpdateInfo>>(
    new Map(),
  )
  const [stageJob, setStageJob] = useState<{
    plugin: string
    id: number
  } | null>(null)

  const refresh = useCallback(async () => {
    setPlugins(await api.pluginList())
  }, [])

  const loadCatalog = useCallback(async () => {
    const [index, publishers, outdated] = await Promise.all([
      api.pluginIndex(),
      api.pluginPublishers(),
      api.pluginOutdated(),
    ])
    setCatalog(index)
    setTrusted(new Set(publishers.map((p) => p.name)))
    setUpdates(new Map(outdated.map((u) => [u.plugin_id, u])))
  }, [])

  // Installed list and catalog reload independently — a catalog failure
  // must not blank the installed plugins, and vice versa.
  const refreshAll = useCallback(async () => {
    try {
      await refresh()
      setError(null)
    } catch (e) {
      setError(e instanceof ApiError ? e.message : 'could not load plugins')
    }
    try {
      await loadCatalog()
      setCatalogError(null)
    } catch (e) {
      setCatalogError(
        e instanceof ApiError
          ? e.message
          : 'could not load the plugin catalog',
      )
    }
  }, [refresh, loadCatalog])

  useEffect(() => {
    void refreshAll()
  }, [refreshAll])

  async function guard(fn: () => Promise<void>) {
    if (busy) return
    setBusy(true)
    setError(null)
    setNotice(null)
    try {
      await fn()
    } catch (e) {
      setError(errorText(e))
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

  // Install/update from the catalog: submit the durable job, show it in
  // the row while it downloads+verifies, then report the staging verdict
  // — the signature state is surfaced but never grants consent.
  const stage = (
    cap: 'plugin.install' | 'plugin.update',
    entry: PluginIndexEntry,
  ) =>
    guard(async () => {
      const jobId =
        cap === 'plugin.install'
          ? await api.pluginInstall(entry.id)
          : await api.pluginUpdate(entry.id)
      setStageJob({ plugin: entry.id, id: jobId })
      try {
        const result = (await api.waitJob(jobId)) as PluginStageResult
        setNotice(
          `${cap === 'plugin.install' ? 'installed' : 'updated'} ` +
            `${result.plugin_id}@${result.version} — ` +
            `signature: ${result.signature}` +
            (result.awaiting_consent ? '; awaiting consent' : ''),
        )
        await refresh()
        await loadCatalog()
      } finally {
        setStageJob(null)
      }
    })

  // Trust hint for a catalog row, derived from the LOCAL publishers
  // store: a signed entry from a trusted publisher, a signed entry from
  // one we don't trust, or no signature at all. The signature itself
  // still verifies against the downloaded bytes at install time.
  const trustHint = (entry: PluginIndexEntry) => {
    if (!entry.sig) return <Badge tone="muted">unsigned</Badge>
    return trusted.has(entry.publisher) ? (
      <Badge tone="info">trusted: {entry.publisher}</Badge>
    ) : (
      <Badge tone="warn">untrusted: {entry.publisher}</Badge>
    )
  }

  return (
    <div className="stack">
      <PageHeader
        title="Plugins"
        subtitle="What each app is allowed to do."
        actions={
          <Button disabled={busy} title="Reload installed plugins and the catalog" onClick={() => void guard(refreshAll)}>
            Refresh
          </Button>
        }
      />
      <p className="notice lede">
        Plugins that require no capabilities activate on install — consent is
        only asked for plugins that want to call back into Remotease, and again
        whenever their code changes.
      </p>
      {notice && (
        <p className="notice" role="status">
          {notice}
        </p>
      )}
      {error && (
        <ErrorNote message={error} onDismiss={() => setError(null)} />
      )}

      <section aria-label="Installed plugins">
        {plugins === null ? (
          <p className="notice loading" role="status">Loading plugins…</p>
        ) : plugins.length === 0 ? (
          <EmptyState
            title="No plugins installed"
            hint={
              <>
                Install one from the Registry below, or drop a <code>.wasm</code> file into{' '}
                <code className="mono">{pluginsDir ?? 'the plugins folder in your Remotease data directory'}</code>.
              </>
            }
            action={
              <Button variant="primary" title="Jump to the signed plugin Registry" onClick={() => document.getElementById('plugin-registry')?.scrollIntoView?.({ block: 'start' })}>
                Browse the Registry
              </Button>
            }
          />
        ) : (
          <Card title="Installed plugins" collapsible storageKey="plugins-installed">
            <table className="inventory plugins">
              <thead>
                <tr>
                  <th scope="col">Plugin</th>
                  <th scope="col">Version</th>
                  <th scope="col">Provides</th>
                  <th scope="col">Status</th>
                  <th aria-label="actions" scope="col" />
                </tr>
              </thead>
              <tbody>
                {plugins.map((p) => (
                  <tr key={p.id}>
                    <td>
                      <span className="tool-cell">
                        <span className="avatar" aria-hidden="true">
                          {p.name.charAt(0).toUpperCase()}
                        </span>
                        <span>
                          <span>{p.name}</span>
                          <span className="notice mono"> {p.id}</span>
                        </span>
                      </span>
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
                      {p.signature_invalid ? (
                        <Badge tone="err">signature invalid</Badge>
                      ) : p.awaiting_consent ? (
                        <Badge tone="warn">awaiting consent</Badge>
                      ) : (
                        <Badge tone="ok">active</Badge>
                      )}
                      {p.verified_publisher ? (
                        <Badge tone="info">
                          verified: {p.verified_publisher}
                        </Badge>
                      ) : (
                        !p.signature_invalid && (
                          <Badge tone="muted">unsigned</Badge>
                        )
                      )}
                    </td>
                    <td>
                      <div className="actions">
                        {p.awaiting_consent && !p.signature_invalid && (
                          <Button
                            size="sm"
                            variant="primary"
                            disabled={busy}
                            title={`Grant ${p.name} the capabilities it requested`}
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
                            title={`Revoke ${p.name}'s capabilities`}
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
      </section>

      <section aria-label="Registry" id="plugin-registry">
        <Card title="Registry" collapsible storageKey="plugins-registry">
          {catalogError ? (
            /plugin index fetch failed|unavailable/i.test(catalogError) ? (
              <div className="stack">
                <p className="notice" role="status">
                  The online plugin catalog can’t be reached right now — it may not be published
                  yet, or you may be offline. Plugins you’ve installed keep working.
                </p>
                <details className="notice">
                  <summary>Details</summary>
                  <code className="wrap">{catalogError}</code>
                </details>
              </div>
            ) : (
              <ErrorNote message={catalogError} onDismiss={() => setCatalogError(null)} />
            )
          ) : catalog === null ? (
            <p className="notice loading" role="status">Loading catalog…</p>
          ) : (
            <>
              <p className="notice">
                Signed catalog {catalog.source} — trust hints come from your
                local publisher store, and installing never skips consent.
              </p>
              <table className="inventory plugins">
                <thead>
                  <tr>
                    <th scope="col">Plugin</th>
                    <th scope="col">Publisher</th>
                    <th scope="col">Version</th>
                    <th scope="col">Status</th>
                    <th aria-label="actions" scope="col" />
                  </tr>
                </thead>
                <tbody>
                  {catalog.entries.map((entry) => {
                    // `plugin.update` always targets the highest semver
                    // for the id — only that row may offer Update; an
                    // older row acting on the same id would install a
                    // version other than the one displayed.
                    const latest =
                      semverCompare(
                        entry.version,
                        catalog.entries
                          .filter((e) => e.id === entry.id)
                          .map((e) => e.version)
                          .reduce(
                            (max, v) => (semverCompare(v, max) > 0 ? v : max),
                            entry.version,
                          ),
                      ) === 0
                    const update = updates.get(entry.id)
                    // `installedId` covers every row of an installed
                    // plugin (Install must never be offered for it);
                    // `installed` marks the row matching its version.
                    const installedId = plugins?.some((p) => p.id === entry.id)
                    const installed = plugins?.some(
                      (p) => p.id === entry.id && p.version === entry.version,
                    )
                    const drifted =
                      update?.kind === 'drifted' &&
                      entry.version === update.installed_version
                    const outdated = update?.kind === 'outdated' && latest
                    const staging = stageJob?.plugin === entry.id
                    return (
                      <tr key={`${entry.id}@${entry.version}`}>
                        <td>
                          <span className="tool-cell">
                            <span className="avatar" aria-hidden="true">
                              {entry.name.charAt(0).toUpperCase()}
                            </span>
                            <span>
                              <span>{entry.name}</span>
                              <span className="notice mono"> {entry.id}</span>
                            </span>
                          </span>
                        </td>
                        <td>
                          {entry.publisher} {trustHint(entry)}
                        </td>
                        <td className="mono">
                          {entry.version}
                          {update && (
                            <span className="notice">
                              {' '}
                              installed {update.installed_version}
                            </span>
                          )}
                        </td>
                        <td>
                          {drifted ? (
                            <Badge tone="err">drifted</Badge>
                          ) : outdated ? (
                            <Badge tone="warn">update available</Badge>
                          ) : installed ? (
                            <Badge tone="muted">installed</Badge>
                          ) : null}
                        </td>
                        <td>
                          <div className="actions">
                            {staging ? (
                              <Button
                                size="sm"
                                variant="secondary"
                                title={`Open job #${stageJob.id} to watch the install/update progress`}
                                onClick={() => onOpenJob?.(stageJob.id)}
                              >
                                Installing… job #{stageJob.id}
                              </Button>
                            ) : outdated ? (
                              <Button
                                size="sm"
                                variant="primary"
                                disabled={busy}
                                title={`Download and verify the catalog's newer version of ${entry.name}`}
                                onClick={() =>
                                  void stage('plugin.update', entry)
                                }
                              >
                                Update
                              </Button>
                            ) : !installedId && !drifted ? (
                              <Button
                                size="sm"
                                variant="primary"
                                disabled={busy}
                                title={`Download and verify ${entry.name} from the signed catalog`}
                                onClick={() =>
                                  void stage('plugin.install', entry)
                                }
                              >
                                Install
                              </Button>
                            ) : null}
                          </div>
                          {drifted && (
                            <p className="notice">
                              local bytes differ from the catalog — reinstall
                              deliberately
                            </p>
                          )}
                          {entry.required_caps.length > 0 && (
                            <p className="required-caps">
                              requires:{' '}
                              {entry.required_caps.map((c) => (
                                <Badge key={c} tone="warn">
                                  {c}
                                </Badge>
                              ))}
                            </p>
                          )}
                        </td>
                      </tr>
                    )
                  })}
                </tbody>
              </table>
            </>
          )}
        </Card>
      </section>
    </div>
  )
}
