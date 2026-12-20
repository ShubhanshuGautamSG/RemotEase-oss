import { useCallback, useEffect, useState, type FormEvent } from 'react'
import {
  ApiError,
  api,
  type MarketPlan,
  type MarketSearchFilter,
  type ProviderInfo,
  errorText,
} from '../api'
import { JobRowStatus, useJobTracker } from '../jobTracker'
import { OracleFreeTier } from '../OracleFreeTier'
import { Badge, Button, Card, Dialog, EmptyState, ErrorNote, Input, PageHeader, WhereLink } from '../ui'

/** Where each provider hands out an API token (shown beside its token field). */
const TOKEN_PAGES: Record<string, string> = {
  hetzner: 'https://docs.hetzner.com/cloud/api/getting-started/generating-api-token/',
  digitalocean: 'https://docs.digitalocean.com/reference/api/create-personal-access-token/',
  vultr: 'https://my.vultr.com/settings/#settingsapi',
  linode: 'https://www.linode.com/docs/products/tools/api/guides/manage-api-tokens/',
}

interface MarketplaceProps {
  /** Open the job view for the provision job just submitted. */
  onOpenJob?: (jobId: number) => void
  /** Where first-run sent the user: the free Oracle card or the provider list. */
  focus?: 'oracle' | 'providers' | null
}

type SortKey = 'provider' | 'id' | 'vcpus' | 'ram_gb' | 'disk_gb' | 'price_monthly_usd'

const COLUMNS: { key: SortKey; label: string }[] = [
  { key: 'provider', label: 'Provider' },
  { key: 'id', label: 'Plan' },
  { key: 'vcpus', label: 'vCPU' },
  { key: 'ram_gb', label: 'RAM GB' },
  { key: 'disk_gb', label: 'Disk GB' },
  { key: 'price_monthly_usd', label: '$/mo' },
]

function money(n: number): string {
  return `$${n.toFixed(2)}`
}

/** Marketplace — browse the cached provider plan catalog, link a provider
 * API token, and order a box through an approval-gated `market.provision`
 * job. Tokens are typed once, sealed host-side under a `token:*` ref, and
 * never shown again — a linked card only ever says `linked`. */
export function Marketplace({ onOpenJob, focus = null }: MarketplaceProps) {
  const { track } = useJobTracker()
  const [providers, setProviders] = useState<ProviderInfo[] | null>(null)
  const [plans, setPlans] = useState<MarketPlan[] | null>(null)
  const [error, setError] = useState<string | null>(null)
  const [notice, setNotice] = useState<string | null>(null)
  const [busy, setBusy] = useState(false)

  // First-run hands the user to one part of this page: bring it into view.
  useEffect(() => {
    if (!focus || providers === null) return
    const el = document.getElementById(focus === 'oracle' ? 'oracle-free-tier' : 'provider-cards')
    if (el && typeof el.scrollIntoView === 'function') el.scrollIntoView({ block: 'start' })
  }, [focus, providers])

  const [fProvider, setFProvider] = useState('')
  const [fRegion, setFRegion] = useState('')
  const [fMinVcpu, setFMinVcpu] = useState('')
  const [fMinRam, setFMinRam] = useState('')
  const [fMinDisk, setFMinDisk] = useState('')
  const [fMaxPrice, setFMaxPrice] = useState('')

  const [sortKey, setSortKey] = useState<SortKey>('price_monthly_usd')
  const [sortAsc, setSortAsc] = useState(true)

  const [tokens, setTokens] = useState<Record<string, string>>({})
  const [confirmPlan, setConfirmPlan] = useState<MarketPlan | null>(null)
  const [provName, setProvName] = useState('')
  const [provRegion, setProvRegion] = useState('')
  const [oracleJobId, setOracleJobId] = useState<number | null>(null)

  const refreshProviders = useCallback(async () => {
    setProviders(await api.listProviders())
  }, [])

  const search = useCallback(async (filter: MarketSearchFilter) => {
    setPlans(await api.marketSearch(filter))
  }, [])

  useEffect(() => {
    ;(async () => {
      try {
        await Promise.all([refreshProviders(), search({})])
        setError(null)
      } catch (e) {
        setError(e instanceof ApiError ? e.message : 'could not load marketplace')
      }
    })()
  }, [refreshProviders, search])

  function filterInput(): MarketSearchFilter {
    const f: MarketSearchFilter = {}
    if (fProvider) f.provider = fProvider
    if (fRegion.trim()) f.region = fRegion.trim()
    const num = (v: string) => (v.trim() === '' ? undefined : Number(v))
    const minVcpu = num(fMinVcpu)
    const minRam = num(fMinRam)
    const minDisk = num(fMinDisk)
    const maxPrice = num(fMaxPrice)
    if (minVcpu !== undefined) f.min_vcpu = minVcpu
    if (minRam !== undefined) f.min_ram_gb = minRam
    if (minDisk !== undefined) f.min_disk_gb = minDisk
    if (maxPrice !== undefined) f.max_price_usd = maxPrice
    return f
  }

  async function applyFilters(e: FormEvent) {
    e.preventDefault()
    setBusy(true)
    setError(null)
    setNotice(null)
    try {
      await search(filterInput())
    } catch (err) {
      setError(errorText(err))
    } finally {
      setBusy(false)
    }
  }

  async function link(e: FormEvent, provider: string) {
    e.preventDefault()
    const token = (tokens[provider] ?? '').trim()
    if (!token || busy) return
    setBusy(true)
    setError(null)
    setNotice(null)
    try {
      await api.linkProvider(provider, token)
      setTokens((t) => ({ ...t, [provider]: '' }))
      await refreshProviders()
      setNotice(`${provider} linked`)
    } catch (err) {
      setError(errorText(err))
    } finally {
      setBusy(false)
    }
  }

  async function unlink(provider: string) {
    if (busy) return
    setBusy(true)
    setError(null)
    setNotice(null)
    try {
      await api.unlinkProvider(provider)
      await refreshProviders()
      setNotice(`${provider} unlinked`)
    } catch (err) {
      setError(errorText(err))
    } finally {
      setBusy(false)
    }
  }

  async function sync() {
    setBusy(true)
    setError(null)
    setNotice(null)
    try {
      const out = await api.syncProviders()
      const errs = out.errors.length ? `, ${out.errors.length} error(s)` : ''
      setNotice(`synced: ${out.synced.join(', ') || 'none'}${errs}`)
      await search(filterInput())
    } catch (err) {
      setError(errorText(err))
    } finally {
      setBusy(false)
    }
  }

  function openConfirm(plan: MarketPlan) {
    setConfirmPlan(plan)
    setProvName(`remotease-${plan.id}`)
    setProvRegion(plan.regions[0] ?? '')
  }

  async function provision(e: FormEvent) {
    e.preventDefault()
    if (!confirmPlan || busy) return
    setBusy(true)
    setError(null)
    try {
      const id = await api.marketProvision({
        provider: confirmPlan.provider,
        plan_id: confirmPlan.id,
        region: provRegion,
        name: provName.trim(),
      })
      track(id, {
        key: `market:${confirmPlan.provider}:${confirmPlan.id}`,
        label: `Ordering ${provName.trim() || confirmPlan.name}`,
      })
      setConfirmPlan(null)
    } catch (err) {
      setError(errorText(err))
    } finally {
      setBusy(false)
    }
  }

  async function orderOracle(input: { plan_id: string; name: string }) {
    setError(null)
    const id = await api.marketProvision({
      provider: 'oracle',
      plan_id: input.plan_id,
      region: 'home',
      name: input.name,
    })
    setOracleJobId(id)
  }

  function sortBy(key: SortKey) {
    if (key === sortKey) {
      setSortAsc(!sortAsc)
    } else {
      setSortKey(key)
      setSortAsc(true)
    }
  }

  const regionOptions = [
    ...new Set((providers ?? []).flatMap((p) => p.regions.map((r) => r.id))),
  ].sort()

  const sorted = [...(plans ?? [])].sort((a, b) => {
    const av = a[sortKey]
    const bv = b[sortKey]
    const cmp =
      typeof av === 'number' && typeof bv === 'number'
        ? av - bv
        : String(av).localeCompare(String(bv))
    return sortAsc ? cmp : -cmp
  })

  return (
    <div className="stack">
      <PageHeader
        title="Marketplace"
        subtitle="Find a home for your next box."
        actions={
          <Button disabled={busy} title="Refresh the cached plan catalog from every linked provider" onClick={() => void sync()}>
            Sync plans
          </Button>
        }
      />
      {notice && (
        <p className="notice" role="status">
          {notice}
        </p>
      )}
      {error && (
        <ErrorNote message={error} onDismiss={() => setError(null)} />
      )}

      {providers === null ? (
        <p className="notice loading" role="status">Loading providers…</p>
      ) : providers.length === 0 ? (
        <EmptyState
          title="No providers"
          hint="No provider adapters are registered on this serve."
          action={
            <Button variant="primary" title="Check again" onClick={() => void refreshProviders()}>
              Reload
            </Button>
          }
        />
      ) : (
        <>
          {providers.some((p) => p.id === 'oracle') && (
            <div id="oracle-free-tier" data-focus={focus === 'oracle'}>
            <OracleFreeTier
              linked={providers.find((p) => p.id === 'oracle')?.linked === true}
              busy={busy}
              onLinked={refreshProviders}
              onOrder={orderOracle}
              jobId={oracleJobId}
              onOpenJob={onOpenJob}
            />
            </div>
          )}
          {focus === 'providers' && (
            <p className="notice" role="status">
              Pick a provider below, open its card and paste an API token to link it
              {' '}— each card says where to get one.
            </p>
          )}
          <div className="provider-cards" id="provider-cards">
          {providers
            .filter((p) => p.id !== 'oracle')
            .map((p) => (
            <div className="provider-card" key={p.id}>
              <Card
                title={<span className="tool-cell"><span className="avatar" aria-hidden="true">{p.name.charAt(0).toUpperCase()}</span>{p.name}</span>}
                collapsible
                storageKey={`marketplace-provider-${p.id}`}
              >
                {p.linked ? (
                  <div className="stack">
                    <div>
                      <Badge tone="ok">linked</Badge>{' '}
                      {p.token_check === 'pending' && (
                        <Badge tone="warn" title="token saved without reaching the provider — ops may fail until it can be checked">
                          token unverified
                        </Badge>
                      )}
                      {p.token_check === 'rejected' && (
                        <Badge tone="err" title="the provider rejected this token — relink with a fresh one">
                          token rejected
                        </Badge>
                      )}
                    </div>
                    <div className="actions">
                      <Button
                        size="sm"
                        type="button"
                        disabled={busy}
                        title={`Remove the saved ${p.name} API token`}
                        onClick={() => void unlink(p.id)}
                      >
                        Unlink
                      </Button>
                    </div>
                  </div>
                ) : (
                  <form onSubmit={(e) => void link(e, p.id)}>
                    <Input
                      label="API token"
                      id={`token-${p.id}`}
                      type="password"
                      value={tokens[p.id] ?? ''}
                      onChange={(e) =>
                        setTokens((t) => ({ ...t, [p.id]: e.target.value }))
                      }
                      autoComplete="off"
                      hint="not linked"
                    />
                    {TOKEN_PAGES[p.id] && <WhereLink href={TOKEN_PAGES[p.id]} />}
                    <div className="actions">
                      <Button type="submit" size="sm" disabled={busy} title={`Save this token to link ${p.name}`}>
                        Link
                      </Button>
                    </div>
                  </form>
                )}
              </Card>
            </div>
          ))}
          </div>
        </>
      )}

      <form className="market-filters ui-card" onSubmit={(e) => void applyFilters(e)}>
        <div className="ui-field">
          <label className="ui-field-label" htmlFor="f-provider">
            Provider
          </label>
          <select
            id="f-provider"
            value={fProvider}
            onChange={(e) => setFProvider(e.target.value)}
          >
            <option value="">all</option>
            {(providers ?? []).map((p) => (
              <option key={p.id} value={p.id}>
                {p.name}
              </option>
            ))}
          </select>
        </div>
        <div className="ui-field">
          <label className="ui-field-label" htmlFor="f-region">
            Region
          </label>
          <select
            id="f-region"
            value={fRegion}
            onChange={(e) => setFRegion(e.target.value)}
          >
            <option value="">all</option>
            {regionOptions.map((r) => (
              <option key={r} value={r}>
                {r}
              </option>
            ))}
          </select>
        </div>
        <Input
          label="Min vCPU"
          id="f-vcpu"
          value={fMinVcpu}
          onChange={(e) => setFMinVcpu(e.target.value)}
          inputMode="numeric"
        />
        <Input
          label="Min RAM GB"
          id="f-ram"
          value={fMinRam}
          onChange={(e) => setFMinRam(e.target.value)}
          inputMode="numeric"
        />
        <Input
          label="Min disk GB"
          id="f-disk"
          value={fMinDisk}
          onChange={(e) => setFMinDisk(e.target.value)}
          inputMode="numeric"
        />
        <Input
          label="Max $/mo"
          id="f-price"
          value={fMaxPrice}
          onChange={(e) => setFMaxPrice(e.target.value)}
          inputMode="decimal"
        />
        <Button variant="primary" type="submit" disabled={busy} title="Search plans with these filters">
          Search
        </Button>
      </form>

      {plans === null ? (
        <p className="notice loading" role="status">Loading plans…</p>
      ) : sorted.length === 0 ? (
        <EmptyState
          title="No plans match"
          hint="Adjust the filters, or sync providers to refresh the catalog."
          action={
            <Button
              variant="primary"
              title="Clear every filter"
              onClick={() => {
                setFProvider('')
                setFRegion('')
                setFMinVcpu('')
                setFMinRam('')
                setFMinDisk('')
                setFMaxPrice('')
              }}
            >
              Clear filters
            </Button>
          }
        />
      ) : (
        <Card title="Plans" collapsible storageKey="marketplace-plans">
          <table className="inventory market-plans">
            <thead>
              <tr>
                {COLUMNS.map((c) => (
                  <th
                    key={c.key}
                    scope="col"
                    aria-sort={
                      sortKey === c.key
                        ? sortAsc
                          ? 'ascending'
                          : 'descending'
                        : undefined
                    }
                  >
                    <Button
                      variant="ghost"
                      size="sm"
                      title={`Sort by ${c.label}`}
                      onClick={() => sortBy(c.key)}
                    >
                      {c.label}
                      {sortKey === c.key ? (sortAsc ? ' ▲' : ' ▼') : ''}
                    </Button>
                  </th>
                ))}
                <th scope="col">Regions</th>
                <th aria-label="actions" scope="col" />
              </tr>
            </thead>
            <tbody>
              {sorted.map((p) => (
                <tr key={`${p.provider}:${p.id}`}>
                  <td>{p.provider}</td>
                  <td>
                    {p.id} <span className="notice">{p.name}</span>
                    {p.stale && (
                      <>
                        {' '}
                        <span title="Curated price — verified_at older than the 30-day catalog TTL">
                          <Badge tone="warn">stale</Badge>
                        </span>
                      </>
                    )}
                  </td>
                  <td>{p.vcpus}</td>
                  <td>{p.ram_gb}</td>
                  <td>{p.disk_gb}</td>
                  <td className="price">{money(p.price_monthly_usd)}</td>
                  <td>{p.regions.join(', ')}</td>
                  <td>
                    <div className="actions">
                      <Button
                        size="sm"
                        disabled={busy}
                        title={`Order this ${p.name} plan — gated behind an approval step before any charge`}
                        onClick={() => openConfirm(p)}
                      >
                        Provision
                      </Button>
                    </div>
                    <JobRowStatus rowKey={`market:${p.provider}:${p.id}`} />
                  </td>
                </tr>
              ))}
            </tbody>
          </table>
        </Card>
      )}

      {confirmPlan && (
        <Dialog
          label="Confirm provision"
          onClose={() => setConfirmPlan(null)}
        >
          <h3>Provision {confirmPlan.name}</h3>
          <p>
            provider <strong>{confirmPlan.provider}</strong>, plan{' '}
            <strong>{confirmPlan.id}</strong>, {money(confirmPlan.price_monthly_usd)}/mo —
            the job gates at <code>create</code> for approval before money moves.
          </p>
          <form onSubmit={(e) => void provision(e)}>
            <Input
              label="Name"
              id="prov-name"
              value={provName}
              onChange={(e) => setProvName(e.target.value)}
              required
            />
            <div className="ui-field">
              <label className="ui-field-label" htmlFor="prov-region">
                Region
              </label>
              <select
                id="prov-region"
                value={provRegion}
                onChange={(e) => setProvRegion(e.target.value)}
              >
                {confirmPlan.regions.map((r) => (
                  <option key={r} value={r}>
                    {r}
                  </option>
                ))}
              </select>
            </div>
            <div className="actions">
              <Button
                variant="primary"
                type="submit"
                disabled={busy || !provName.trim()}
                title="Submit the provision job (it still parks for approval before any charge)"
              >
                Confirm provision
              </Button>
              <Button
                type="button"
                disabled={busy}
                title="Close this dialog without provisioning"
                onClick={() => setConfirmPlan(null)}
              >
                Cancel
              </Button>
            </div>
          </form>
        </Dialog>
      )}
    </div>
  )
}
