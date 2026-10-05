# Remotease
Easily manage and setup remote VPS

## Marketplace

Search VPS provider catalogs (DigitalOcean, Hetzner, Vultr), link your own
provider API token, and provision a box as a durable approval-gated job —
find the cheapest plan that fits, approve the order, and it lands in
inventory key-only, ready to harden. Works offline against a bundled curated
catalog; `provider.sync` merges live prices once a token is linked.

See [docs/marketplace.md](docs/marketplace.md) for the link → search →
provision → cleanup flow and the cost/gating semantics.

## Plugins

Remotease can load external sub-apps as `wasm32-wasip1` plugins. A plugin
provides capabilities on the same registry spine as the UI and agent —
sandboxed (no filesystem, no network, fuel- and memory-capped) with the
`remotease.*` host functions as its only outward door.

```bash
remotease plugins install <path>.wasm   # validate + install into <data-dir>/plugins
remotease plugins list                  # show installed plugins
```

See [docs/plugins.md](docs/plugins.md) for the authoring guide and
[crates/remotease-plugins/examples/hello-guest](crates/remotease-plugins/examples/hello-guest)
for a working example.
