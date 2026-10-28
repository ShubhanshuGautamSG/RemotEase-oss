# Backlog: Compute Deals Intelligence

Status: **backlog / idea capture, not a design.** Each epic below needs its own
brainstorm → spec → plan before any code (see the workflow in `CLAUDE.md`).

- [ ] Approved by user

## Why

Today the Marketplace buys from provider catalogs (DigitalOcean, Hetzner,
Vultr). The cheapest compute on the internet is not in those catalogs: it is in
server auctions, outlet/refurb lists, and community offer threads. Finding it,
judging whether it is actually a good deal, and acting before it is gone is
manual work. RemotEase should do it for the user, inside the app.

## Epics

### E1. Deals marketplace (resale, auctions, promotions)

Aggregate offers for bare metal, VPS and dedicated servers from:

| Source | Kind | Notes |
|---|---|---|
| GTHost Server Auction | auction / instant bare metal | |
| EU Game Host Server Auction | auction | |
| Gigahost AS Server Auction | auction | |
| OVHcloud Eco (Kimsufi / SoYouStart) | low-cost dedicated | stock flips quickly |
| OneProvider | dedicated, many DCs | |
| Leaseweb Reference / Outlet | refurb / reference servers | |
| LowEndTalk | community offers and promos | unstructured text |

- One `deal_source` adapter per source (same adapter shape as `remotease-providers`).
  Prefer official APIs, public feeds and RSS; scrape only where the source's terms
  allow it, with polite rate limits and a per-source kill switch.
- LowEndTalk needs an extraction step (offer post → structured spec + price +
  location + promo code). Mark extracted fields with a confidence score and keep
  the link to the original post.
- Deals are read-only discovery; buying stays on the provider site (affiliate or
  plain link) unless a source later offers a purchase API.

### E2. Historical price and availability tracking

- Snapshot every offer on each poll into SQLite: source, normalized spec, price,
  currency, billing period, location, stock/availability, seen-at.
- Offers get a stable identity (source + SKU/listing id) so a price series and
  "first seen / last seen / times restocked" can be computed.
- Views: price over time per compute class (e.g. "8c/64GB/2xNVMe in EU"),
  availability heatmap, "how often does this config appear and at what price".
- Retention policy and compaction (raw snapshots → daily rollups) so the DB stays small
  on a laptop.

### E3. Normalization and cross-provider comparison

- Normalize heterogeneous listings into one spec model: CPU model (→ benchmark score),
  cores/threads, RAM (type/ECC), storage (type, count, size), network (port speed,
  traffic cap), IPv4 count, location, billing period, setup fee, contract minimum.
- Compare table with "best return per dollar" across providers: price per
  core-score, per GB RAM, per TB storage, per Gbps; plus a configurable weighted
  score (user picks what they care about).
- True cost (TCO) view: monthly + amortized setup fee + contract length + bandwidth
  overage + extra IPs, in the user's currency, over a chosen horizon (1 / 12 / 36 months).

### E4. Learn: what hardware is good for what

- In-app guides and short, skimmable summaries per compute category: shared VPS,
  dedicated vCPU, bare metal, high-RAM, storage-heavy, GPU, ARM, 10G+ network.
- "Good for / not good for" cards by workload (web app, CI runner, database, game
  server, media/transcode, AI inference, build farm, home-lab proxy).
- Inline glossary and tooltips on every spec field in E1/E3 tables ("what is ECC",
  "NVMe vs SATA", "what is steal time") so a deal is explained where it appears.
- Category comparison views (e.g. VPS vs bare metal for a given workload) with a
  recommended spec range, not a single product.
- Static markdown content shipped with the app, versioned and reviewable.

### E5. Undervalued-deal detection, quality and ratings

- **Value score:** compare each offer to the market baseline for the same normalized
  spec (from E2 history). Flag offers N% below the rolling median/percentile.
- **Quality signals** attached to every deal: provider age, support reputation,
  network/peering notes, DC tier, abuse/KYC friction, stock reliability, past
  incident count. Shown as a transparent score with its inputs, not a black box.
- **Ratings:** local-first user ratings and notes per provider and per deal, with
  optional import of community sentiment (LowEndTalk threads) clearly labelled as
  external and unverified.
- Hard-warning flags: too-good-to-be-true prices, brand-new providers, oversold
  signals (known shared-CPU on "dedicated"), no-refund terms.

### E6. Rent-out yield calculator (buy hardware, sublet as VPS)

- Input: a similar spec bought in Singapore or India (hardware cost, colo or home
  power and bandwidth, local electricity rate, import duty/GST, financing).
- Model: how many VPS slices the box yields, assumed sell price per slice from
  comparable market listings (E2), utilization and churn assumptions.
- Output: monthly gross/net, payback period, break-even utilization, and a
  buy-vs-rent comparison against the same spec from E1 over 12/36 months.
- All assumptions editable and shown; sensible regional presets (SG, IN).

## Additional features worth considering

Ordered roughly by value to someone hunting deals.

1. **Deal alerts (the "as soon as they come" feature).** Saved searches with
   thresholds (spec floor, price ceiling, region, value score ≥ X). Notify via
   in-app, desktop notification, email/Telegram/Discord webhook. Quiet hours and
   per-search dedupe so one deal does not alert twice.
2. **Restock / back-in-stock watch.** Watch a specific SKU (e.g. a Kimsufi plan that
   sells out in minutes) and alert on stock transitions; show historical
   restock cadence to predict the next drop.
3. **Price-drop and promo-code tracking.** Detect price cuts on already-seen offers;
   track promo codes and their expiry dates; "expires in 2h" countdowns.
4. **Auction intelligence.** For auction sources: track price decay over time, show
   "typical lowest price for this config", suggest wait vs buy now.
5. **Shortlist and compare basket.** Pin deals side by side, add notes, export to
   CSV / share a link-free summary.
6. **Workload fit finder.** User picks a workload and budget; app returns ranked
   deals with a plain-language reason ("good for CI: high single-thread score, NVMe").
7. **Benchmark-backed CPU scoring.** Local table of CPU model → benchmark score so
   "Xeon E3-1270 v6" and "Ryzen 5 3600" compare on performance, not core count.
8. **Hidden-cost checks.** Flag IPv4 surcharges, metered bandwidth, setup fees,
   port-speed caps that undercut the headline price, minimum commitments.
9. **Location and latency fit.** Show distance/latency from the user's region and
   data-residency notes; filter by region.
10. **Currency and tax normalization.** Show everything in the user's currency
    with VAT/GST toggles; note FX date used.
11. **Provider reliability tracker.** Link to status pages, record user-reported
    outages, and carry them into the quality score.
12. **Deal-to-provision handoff.** After buying, one click to import the new box
    into RemotEase Inventory / Fleet (reuses the existing import flow), closing the
    loop from "found a deal" to "running my agents on it".
13. **Portfolio view.** For boxes the user already owns: current cost vs today's
    market price for the same spec ("you could pay 30% less"), renewal reminders.
14. **Data freshness and source health.** Every list shows last-polled time per
    source; broken scrapers surface as a health warning instead of silently
    going stale.

## Cross-cutting constraints

- **Local-first.** Data and scoring live in the user's SQLite DB; no account
  required. Nothing is sent anywhere without an explicit action (same posture as
  the existing Backlog export).
- **Respect sources.** Honour robots.txt and terms, identify the client, cache
  aggressively, back off on errors. Sources that disallow automated access are
  link-out only.
- **Trust and honesty.** Scores show their inputs; extracted/community data is
  labelled with confidence and origin; no pretending a scraped price is a quote.
- **No secrets in this feature.** Deal discovery needs no provider tokens; alerts
  use the existing sealed-secrets store for webhook URLs.
- **Capability-first.** New `deals.*` capabilities on the loopback API, with the
  UI as a client (consistent with `market.*` and `provider.*`).

## Suggested sequencing

1. E3 normalization model + E2 snapshot storage (foundation; everything depends on it).
2. E1 with two or three structured sources first (GTHost, OVH Eco, Leaseweb Outlet).
3. Alerts + restock watch (the feature that makes it worth opening daily).
4. E5 value score and quality signals.
5. E4 learn content (can proceed in parallel; mostly writing).
6. LowEndTalk extraction.
7. E6 yield calculator.

## Open questions

- Which sources expose a stable API or feed, and which only allow link-out?
- Where does polling run: only while the app is open, or a background `serve`
  daemon (which already exists)?
- Affiliate links: allowed, disclosed, or off by default?
- Which benchmark dataset can be bundled legally for CPU scoring?
- Should ratings ever sync between users, or stay strictly local?

## Out of scope for this backlog entry

- Any implementation, schema, or API design (each epic gets its own spec).
- Automated purchasing from auction sources.
- Hardware procurement or logistics for E6 beyond the calculator.
