//! [`PluginHost`] — the wasmtime side of the plugin boundary.
//!
//! One `Engine` (async, fuel-instrumented, epoch-ticking) serves every
//! loaded plugin; each [`PluginHost::invoke`] builds a fresh [`Store`] so
//! no state — guest memory, handles, fuel — leaks across calls. The
//! `remotease.*` imports are bound as `func_wrap_async` functions so a
//! host call that suspends (an approval-parked `job_checkpoint`) yields
//! the executor instead of blocking a thread — `Handle::block_on` inside
//! the runtime is never used.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use remotease_plugin_abi::{
    self as abi, HostCallRequest, HostError, HostReply, InvokeRequest, JobCheckpointRequest,
    JobSubmitRequest, KvDeleteRequest, KvGetReply, KvGetRequest, KvSetRequest, LogRequest,
    PluginManifest,
};
use remotease_registry::CapabilityError;
use serde_json::Value;
use tokio::sync::Mutex;
use wasmtime::error::Context as _;
use wasmtime::{
    AsContextMut, Caller, Config, Engine, Error as WasmtimeError, InstancePre, Linker, Module,
    Store, StoreLimits, StoreLimitsBuilder, Trap,
};
use wasmtime_wasi::WasiCtxBuilder;
use wasmtime_wasi::p1::{self, WasiP1Ctx};

use crate::error::PluginError;
use crate::guest::{self, GuestExports};

/// Fuel budget for one `remotease_invoke` (or manifest evaluation).
/// Roughly 100M wasm instructions — generous for real work, fatal for
/// `loop {}`.
const FUEL_PER_INVOKE: u64 = 100_000_000;
/// Linear-memory ceiling per invocation.
const MEMORY_CAP_BYTES: usize = 256 * 1024 * 1024;
/// Epoch watchdog cadence.
const EPOCH_TICK_INTERVAL: Duration = Duration::from_millis(100);
/// An invocation traps if its wasm is still running after this many
/// ticks (~1 hour). Fuel bounds guest compute long before this; the epoch
/// watchdog exists so no build flag can leave an invoke hanging forever.
/// The deadline is refreshed after every `remotease.*` host call, so it
/// bounds wasm *execution* between host calls — wall time parked inside a
/// host function (an approval-waiting `job_checkpoint`) never consumes it.
const EPOCH_DEADLINE_TICKS: u64 = 36_000;
/// Bytes of a guest `log` line that reach `GuestServices`. Anything
/// longer is cut at the host boundary so a plugin cannot spray unbounded
/// text into tracing and durable job logs.
const LOG_LINE_MAX_BYTES: usize = 4 * 1024;

/// Per-invocation state stored in `Store<InvocationState>` and reached by
/// the `remotease.*` host functions through `Caller`.
pub(crate) struct InvocationState {
    services: Arc<dyn GuestServices>,
    plugin_id: String,
    in_job: bool,
    wasi: WasiP1Ctx,
    limits: StoreLimits,
}

/// The host-side counterpart of the guest's `PluginCtx`: what the
/// `remotease.*` host functions do when a plugin calls them. The platform
/// implementation (`PlatformServices`) routes these to the registry,
/// inventory, and jobs — this trait is the seam tests stub.
#[async_trait]
pub trait GuestServices: Send + Sync {
    /// Invoke a capability on the plugin's behalf. The implementation
    /// enforces the plugin's `required_caps` allowlist and carries the
    /// *caller's* actor — a plugin is never an actor.
    async fn cap_call(
        &self,
        plugin_id: &str,
        req: HostCallRequest,
    ) -> Result<Value, CapabilityError>;

    /// Read a key from the plugin's own kv namespace (`Ok(None)` = absent).
    async fn kv_get(&self, plugin_id: &str, key: &str) -> Result<Option<Value>, CapabilityError>;

    /// Write a key in the plugin's own kv namespace.
    async fn kv_set(&self, plugin_id: &str, key: &str, value: Value)
    -> Result<(), CapabilityError>;

    /// Delete a key from the plugin's own kv namespace.
    async fn kv_delete(&self, plugin_id: &str, key: &str) -> Result<(), CapabilityError>;

    /// Emit a log line (routed to tracing and, inside a job, the job log).
    async fn log(&self, plugin_id: &str, line: &str);

    /// Pause at a named checkpoint inside a durable job. The host itself
    /// rejects calls made outside a job context before this is reached.
    async fn job_checkpoint(&self, plugin_id: &str, step: &str) -> Result<(), CapabilityError>;

    /// Submit `capability` as a durable job; returns the new job id.
    async fn job_submit(
        &self,
        plugin_id: &str,
        capability: &str,
        input: Value,
        requires_approval: bool,
    ) -> Result<i64, CapabilityError>;
}

/// Per-invocation context for [`PluginHost::invoke`]: which platform
/// services the plugin may reach, and whether the call runs inside a
/// durable job (which legitimizes `job_checkpoint` host calls).
pub struct GuestCtx {
    pub services: Arc<dyn GuestServices>,
    pub in_job: bool,
}

/// A plugin loaded into a [`PluginHost`].
#[derive(Debug, Clone)]
pub struct PluginHandle {
    pub id: String,
    pub manifest: PluginManifest,
}

struct LoadedPlugin {
    manifest: PluginManifest,
    pre: InstancePre<InvocationState>,
}

/// `GuestServices` impl used while evaluating `remotease_manifest` at
/// load: the manifest is metadata — a guest that calls host functions
/// during it gets `internal` errors back.
struct RejectingServices;

#[async_trait]
impl GuestServices for RejectingServices {
    async fn cap_call(&self, _: &str, _: HostCallRequest) -> Result<Value, CapabilityError> {
        Err(CapabilityError::Internal(
            "host functions unavailable during manifest evaluation".to_string(),
        ))
    }
    async fn kv_get(&self, _: &str, _: &str) -> Result<Option<Value>, CapabilityError> {
        Err(CapabilityError::Internal(
            "host functions unavailable during manifest evaluation".to_string(),
        ))
    }
    async fn kv_set(&self, _: &str, _: &str, _: Value) -> Result<(), CapabilityError> {
        Err(CapabilityError::Internal(
            "host functions unavailable during manifest evaluation".to_string(),
        ))
    }
    async fn kv_delete(&self, _: &str, _: &str) -> Result<(), CapabilityError> {
        Err(CapabilityError::Internal(
            "host functions unavailable during manifest evaluation".to_string(),
        ))
    }
    async fn log(&self, _: &str, _: &str) {}
    async fn job_checkpoint(&self, _: &str, _: &str) -> Result<(), CapabilityError> {
        Err(CapabilityError::Internal(
            "host functions unavailable during manifest evaluation".to_string(),
        ))
    }
    async fn job_submit(
        &self,
        _: &str,
        _: &str,
        _: Value,
        _: bool,
    ) -> Result<i64, CapabilityError> {
        Err(CapabilityError::Internal(
            "host functions unavailable during manifest evaluation".to_string(),
        ))
    }
}

/// Loader + invoker for `wasm32-wasip1` plugins.
pub struct PluginHost {
    engine: Engine,
    linker: Linker<InvocationState>,
    plugins: Mutex<HashMap<String, LoadedPlugin>>,
    /// Capability names already claimed by a loaded plugin — a second
    /// plugin may not shadow them.
    capabilities: Mutex<HashSet<String>>,
    _epoch_ticker: Option<tokio::task::JoinHandle<()>>,
}

impl PluginHost {
    /// A host with a fuel-capped, memory-limited, epoch-watched engine.
    /// When called outside a tokio runtime the epoch watchdog is simply
    /// absent — fuel still caps guest compute.
    pub fn new() -> Result<Self, PluginError> {
        let mut config = Config::new();
        config.consume_fuel(true).epoch_interruption(true);
        let engine = Engine::new(&config).map_err(|e| PluginError::Load(e.to_string()))?;

        let mut linker = Linker::new(&engine);
        // A deny-everything WASI view: no preopens, env, args, or stdio —
        // bound only because rustc's runtime links wasi symbols (panic
        // printing, proc_exit). The plugin's real outward door is
        // `remotease.*`.
        p1::add_to_linker_async(&mut linker, |s: &mut InvocationState| &mut s.wasi)
            .map_err(|e| PluginError::Load(format!("wasi link failed: {e}")))?;
        bind_remotease_imports(&mut linker)
            .map_err(|e| PluginError::Load(format!("remotease link failed: {e}")))?;

        let ticker = tokio::runtime::Handle::try_current().ok().map(|_| {
            let engine = engine.clone();
            tokio::spawn(async move {
                loop {
                    tokio::time::sleep(EPOCH_TICK_INTERVAL).await;
                    engine.increment_epoch();
                }
            })
        });

        Ok(PluginHost {
            engine,
            linker,
            plugins: Mutex::new(HashMap::new()),
            capabilities: Mutex::new(HashSet::new()),
            _epoch_ticker: ticker,
        })
    }

    /// A fresh store for one guest call: fuel capped, memory limited,
    /// epoch-watched, WASI view empty.
    fn new_store(
        &self,
        services: Arc<dyn GuestServices>,
        plugin_id: String,
        in_job: bool,
    ) -> Store<InvocationState> {
        let state = InvocationState {
            services,
            plugin_id,
            in_job,
            wasi: WasiCtxBuilder::new().build_p1(),
            limits: StoreLimitsBuilder::new()
                .memory_size(MEMORY_CAP_BYTES)
                .build(),
        };
        let mut store = Store::new(&self.engine, state);
        store.limiter(|s| &mut s.limits);
        store
            .set_fuel(FUEL_PER_INVOKE)
            .expect("engine configured with consume_fuel");
        store.set_epoch_deadline(EPOCH_DEADLINE_TICKS);
        store
    }

    /// Compile `wasm_path` and evaluate `remotease_manifest` under the
    /// same caps as an invoke — fuel-capped, memory-limited, and with the
    /// `remotease.*` host functions stubbed to fail, so manifest
    /// evaluation is the ONLY guest execution an unconsented plugin ever
    /// gets. Returns the validated manifest and the instantiated module
    /// ready for invokes, without registering the plugin anywhere.
    async fn prepare(
        &self,
        wasm_path: &Path,
    ) -> Result<(PluginManifest, InstancePre<InvocationState>), PluginError> {
        // Compilation is synchronous CPU work — off the async executor.
        let engine = self.engine.clone();
        let path = wasm_path.to_path_buf();
        let module = tokio::task::spawn_blocking(move || Module::from_file(&engine, &path))
            .await
            .map_err(|e| PluginError::Load(format!("compile panicked: {e}")))?
            .map_err(|e| PluginError::Load(format!("{wasm_path:?}: {e}")))?;
        let pre = self
            .linker
            .instantiate_pre(&module)
            .map_err(|e| PluginError::Load(format!("link failed: {e}")))?;

        // Evaluate the manifest under a fuel cap with host functions
        // stubbed to fail — a plugin's manifest is pure data.
        let mut store = self.new_store(
            Arc::new(RejectingServices),
            "<manifest-eval>".to_string(),
            false,
        );
        let instance = pre
            .instantiate_async(&mut store)
            .await
            .map_err(|e| PluginError::Load(format!("instantiate failed: {e}")))?;

        for name in [
            abi::EXPORT_MANIFEST,
            abi::EXPORT_INVOKE,
            abi::EXPORT_ALLOC,
            abi::EXPORT_DEALLOC,
        ] {
            if instance.get_func(&mut store, name).is_none() {
                return Err(PluginError::Load(format!("missing export: {name}")));
            }
        }
        let memory = instance
            .get_memory(&mut store, "memory")
            .ok_or_else(|| PluginError::Load("missing export: memory".to_string()))?;

        let manifest_fn = instance
            .get_typed_func::<(), u64>(&mut store, abi::EXPORT_MANIFEST)
            .map_err(|e| PluginError::Load(format!("remotease_manifest: {e}")))?;
        let packed = manifest_fn
            .call_async(&mut store, ())
            .await
            .map_err(|e| PluginError::Load(format!("remotease_manifest trapped: {e:#}")))?;
        let bytes = guest::read_slice(&memory, &store, packed)
            .map_err(|e| PluginError::Load(format!("manifest reply unreadable: {e}")))?;
        if let Ok(dealloc) =
            instance.get_typed_func::<(u32, u32), ()>(&mut store, abi::EXPORT_DEALLOC)
        {
            let _ = guest::free_slice(&mut store, &dealloc, packed).await;
        }
        let manifest: PluginManifest = serde_json::from_slice(&bytes)
            .map_err(|e| PluginError::Manifest(format!("not a PluginManifest: {e}")))?;

        if manifest.abi != abi::ABI_VERSION {
            return Err(PluginError::BadAbi(manifest.abi));
        }
        if manifest.id.is_empty() {
            return Err(PluginError::Manifest("empty plugin id".to_string()));
        }
        // Duplicate capability names inside one manifest are nonsense.
        let mut seen = HashSet::new();
        for cap in &manifest.capabilities {
            if !seen.insert(cap.name.as_str()) {
                return Err(PluginError::Manifest(format!(
                    "duplicate capability declaration: {}",
                    cap.name
                )));
            }
        }
        Ok((manifest, pre))
    }

    /// The validated manifest of `wasm_path`, without registering the
    /// plugin — the read-only half of `load` for callers that decide
    /// between activation and holding the plugin back (consent gating).
    /// Errors are the same validation errors `load` would surface.
    pub async fn manifest(&self, wasm_path: &Path) -> Result<PluginManifest, PluginError> {
        Ok(self.prepare(wasm_path).await?.0)
    }

    /// Compile `wasm_path`, evaluate `remotease_manifest` under the same
    /// caps as an invoke, validate it, and register the plugin.
    ///
    /// Errors are non-poisoning — a bad module never stops the host from
    /// serving the plugins already loaded.
    pub async fn load(&self, wasm_path: &Path) -> Result<PluginHandle, PluginError> {
        let (manifest, pre) = self.prepare(wasm_path).await?;

        let mut caps = self.capabilities.lock().await;
        let mut plugins = self.plugins.lock().await;
        if plugins.contains_key(&manifest.id) {
            return Err(PluginError::Load(format!(
                "plugin id {} already loaded",
                manifest.id
            )));
        }
        for cap in &manifest.capabilities {
            if caps.contains(&cap.name) {
                return Err(PluginError::Load(format!(
                    "capability {} already provided by another plugin",
                    cap.name
                )));
            }
        }
        for cap in &manifest.capabilities {
            caps.insert(cap.name.clone());
        }
        plugins.insert(
            manifest.id.clone(),
            LoadedPlugin {
                manifest: manifest.clone(),
                pre,
            },
        );
        Ok(PluginHandle {
            id: manifest.id.clone(),
            manifest,
        })
    }

    /// Drop `plugin_id`'s loaded module and release its claimed capability
    /// names — the without-restart half of revoke. `false` when the plugin
    /// was not loaded. In-flight invokes finishing on their own store are
    /// unaffected; no new invoke can start afterward.
    pub async fn unload(&self, plugin_id: &str) -> bool {
        let mut caps = self.capabilities.lock().await;
        let mut plugins = self.plugins.lock().await;
        match plugins.remove(plugin_id) {
            Some(loaded) => {
                for cap in &loaded.manifest.capabilities {
                    caps.remove(&cap.name);
                }
                true
            }
            None => false,
        }
    }

    /// Invoke `capability` on plugin `plugin_id` with a JSON `input`.
    ///
    /// Guest traps — panics, fuel exhaustion, OOB memory — map to
    /// [`CapabilityError::Internal`]; the capability's own errors come
    /// back with their guest-provided codes.
    pub async fn invoke(
        &self,
        plugin_id: &str,
        capability: &str,
        input: Value,
        ctx: GuestCtx,
    ) -> Result<Value, CapabilityError> {
        let (pre, manifest) = {
            let plugins = self.plugins.lock().await;
            plugins
                .get(plugin_id)
                .map(|p| (p.pre.clone(), p.manifest.clone()))
                .ok_or_else(|| CapabilityError::NotFound(format!("plugin {plugin_id}")))?
        };
        if !manifest.capabilities.iter().any(|c| c.name == capability) {
            return Err(CapabilityError::NotFound(format!(
                "{plugin_id} has no capability {capability}"
            )));
        }

        let mut store = self.new_store(ctx.services, plugin_id.to_string(), ctx.in_job);
        let instance = pre
            .instantiate_async(&mut store)
            .await
            .map_err(|e| CapabilityError::Internal(format!("instantiate failed: {e:#}")))?;
        let memory = instance
            .get_memory(&mut store, "memory")
            .ok_or_else(|| CapabilityError::Internal("missing export: memory".to_string()))?;
        let alloc = instance
            .get_typed_func::<u32, u32>(&mut store, abi::EXPORT_ALLOC)
            .map_err(|e| CapabilityError::Internal(format!("remotease_alloc: {e}")))?;
        let dealloc = instance
            .get_typed_func::<(u32, u32), ()>(&mut store, abi::EXPORT_DEALLOC)
            .map_err(|e| CapabilityError::Internal(format!("remotease_dealloc: {e}")))?;
        let invoke = instance
            .get_typed_func::<u64, u64>(&mut store, abi::EXPORT_INVOKE)
            .map_err(|e| CapabilityError::Internal(format!("remotease_invoke: {e}")))?;

        let request = InvokeRequest {
            capability: capability.to_string(),
            input,
            in_job: ctx.in_job,
        };
        let req_bytes = serde_json::to_vec(&request)
            .map_err(|e| CapabilityError::Internal(format!("invoke request: {e}")))?;
        let req_packed = guest::write_slice(&mut store, &alloc, &memory, &req_bytes)
            .await
            .map_err(|e| CapabilityError::Internal(format!("marshal request: {e:#}")))?;

        let reply_packed = invoke
            .call_async(&mut store, req_packed)
            .await
            .map_err(invoke_trap)?;
        let reply_bytes = guest::read_slice(&memory, &store, reply_packed)
            .map_err(|e| CapabilityError::Internal(format!("invoke reply unreadable: {e}")))?;
        // The reply buffer was guest-allocated for the host; hand it back.
        let _ = guest::free_slice(&mut store, &dealloc, reply_packed).await;

        let reply: HostReply = serde_json::from_slice(&reply_bytes)
            .map_err(|e| CapabilityError::Internal(format!("bad invoke reply: {e}")))?;
        match (reply.ok, reply.err) {
            (Some(value), None) => Ok(value),
            (_, Some(err)) => Err(host_error(err)),
            (None, None) => Err(CapabilityError::Internal(
                "empty reply from plugin".to_string(),
            )),
        }
    }
}

/// Map a guest trap to `CapabilityError::Internal`. Fuel exhaustion gets
/// the stable message callers match on; other traps keep wasmtime's own
/// description.
fn invoke_trap(err: WasmtimeError) -> CapabilityError {
    if matches!(err.downcast_ref::<Trap>(), Some(Trap::OutOfFuel)) {
        return CapabilityError::Internal("plugin exhausted fuel".to_string());
    }
    CapabilityError::Internal(format!("plugin trapped: {err:#}"))
}

/// Wire a guest-side `HostError` code back to the matching
/// `CapabilityError` variant. Unknown codes degrade to `Internal` so the
/// message is never lost.
fn host_error(err: HostError) -> CapabilityError {
    match err.code.as_str() {
        "not_found" => CapabilityError::NotFound(err.message),
        "permission_denied" => CapabilityError::PermissionDenied(err.message),
        "invalid_input" => CapabilityError::InvalidInput(err.message),
        _ => CapabilityError::Internal(err.message),
    }
}

/// Success/failure → `HostReply` (`ok` wins on success, `err` carries the
/// capability's stable code — never raw internals beyond its message).
fn reply_of(result: Result<Value, CapabilityError>) -> HostReply {
    match result {
        Ok(value) => HostReply {
            ok: Some(value),
            err: None,
        },
        Err(e) => HostReply {
            ok: None,
            err: Some(HostError {
                code: e.code().to_string(),
                message: e.to_string(),
            }),
        },
    }
}

/// A successful reply whose value is `null` would round-trip as
/// `HostReply { ok: None, err: None }` — the guest reads that as an
/// empty reply — so void host calls report `ok: true` instead.
const VOID_OK_VALUE: Value = Value::Bool(true);

fn void_ok(_: ()) -> Value {
    VOID_OK_VALUE
}

fn reply_invalid(message: impl Into<String>) -> HostReply {
    HostReply {
        ok: None,
        err: Some(HostError {
            code: "invalid_input".to_string(),
            message: message.into(),
        }),
    }
}

fn reply_internal(message: impl Into<String>) -> HostReply {
    HostReply {
        ok: None,
        err: Some(HostError {
            code: "internal".to_string(),
            message: message.into(),
        }),
    }
}

/// The prefix of `line` that fits in [`LOG_LINE_MAX_BYTES`], cut on a
/// char boundary. Short lines pass through untouched.
fn clamp_log_line(line: &str) -> &str {
    &line[..line.floor_char_boundary(LOG_LINE_MAX_BYTES)]
}

/// The `remotease.*` surface, one enum variant per import so the binding
/// table and dispatcher stay in sync.
#[derive(Clone, Copy)]
enum HostFn {
    CapCall,
    KvGet,
    KvSet,
    KvDelete,
    Log,
    JobCheckpoint,
    JobSubmit,
}

impl HostFn {
    fn name(self) -> &'static str {
        match self {
            HostFn::CapCall => "cap_call",
            HostFn::KvGet => "kv_get",
            HostFn::KvSet => "kv_set",
            HostFn::KvDelete => "kv_delete",
            HostFn::Log => "log",
            HostFn::JobCheckpoint => "job_checkpoint",
            HostFn::JobSubmit => "job_submit",
        }
    }
}

const HOST_FNS: &[HostFn] = &[
    HostFn::CapCall,
    HostFn::KvGet,
    HostFn::KvSet,
    HostFn::KvDelete,
    HostFn::Log,
    HostFn::JobCheckpoint,
    HostFn::JobSubmit,
];

/// Bind every `remotease.*` import as an async host function. Each reads
/// a packed JSON request from guest memory, dispatches to the invocation's
/// [`GuestServices`], and writes a packed [`HostReply`] back through the
/// guest's own allocator.
fn bind_remotease_imports(linker: &mut Linker<InvocationState>) -> wasmtime::Result<()> {
    for &kind in HOST_FNS {
        linker.func_wrap_async(
            abi::IMPORT_MODULE,
            kind.name(),
            move |mut caller: Caller<'_, InvocationState>, (packed,): (u64,)| {
                Box::new(async move { host_call(&mut caller, kind, packed).await })
            },
        )?;
    }
    Ok(())
}

/// One `remotease.*` call: unmarshal → dispatch → marshal the reply into
/// a fresh guest buffer. Errors *reading the request* are traps (the
/// guest gave us a bad pointer — that is a bug, not a reply); errors the
/// service returns become `HostReply.err` so the guest can handle them.
async fn host_call(
    caller: &mut Caller<'_, InvocationState>,
    kind: HostFn,
    packed: u64,
) -> wasmtime::Result<u64> {
    let exports = GuestExports::from_caller(caller)?;
    let req_bytes = guest::read_slice(&exports.memory, &mut *caller, packed)?;
    let reply = dispatch(caller, kind, &req_bytes).await;
    // A host call that suspended (an approval-parked `job_checkpoint`, a
    // slow `cap_call`) consumed wall-clock time the guest never executed
    // through — hand the wasm a fresh epoch window rather than letting
    // parked time trap it on resume.
    caller
        .as_context_mut()
        .set_epoch_deadline(EPOCH_DEADLINE_TICKS);
    let reply_bytes = serde_json::to_vec(&reply).context("could not serialize host reply")?;
    guest::write_slice(&mut *caller, &exports.alloc, &exports.memory, &reply_bytes).await
}

/// Route one decoded host call to the invocation's services.
async fn dispatch(caller: &mut Caller<'_, InvocationState>, kind: HostFn, req: &[u8]) -> HostReply {
    let (services, plugin_id, in_job) = {
        let data = caller.data();
        (data.services.clone(), data.plugin_id.clone(), data.in_job)
    };

    match kind {
        HostFn::CapCall => match serde_json::from_slice::<HostCallRequest>(req) {
            Ok(r) => reply_of(services.cap_call(&plugin_id, r).await),
            Err(e) => reply_invalid(format!("bad cap_call request: {e}")),
        },
        HostFn::KvGet => match serde_json::from_slice::<KvGetRequest>(req) {
            Ok(r) => match services.kv_get(&plugin_id, &r.key).await {
                Ok(value) => reply_of(
                    serde_json::to_value(KvGetReply {
                        found: value.is_some(),
                        value: value.unwrap_or(Value::Null),
                    })
                    .map_err(|e| CapabilityError::Internal(e.to_string())),
                ),
                Err(e) => reply_of(Err(e)),
            },
            Err(e) => reply_invalid(format!("bad kv_get request: {e}")),
        },
        HostFn::KvSet => match serde_json::from_slice::<KvSetRequest>(req) {
            Ok(r) => reply_of(
                services
                    .kv_set(&plugin_id, &r.key, r.value)
                    .await
                    .map(void_ok),
            ),
            Err(e) => reply_invalid(format!("bad kv_set request: {e}")),
        },
        HostFn::KvDelete => match serde_json::from_slice::<KvDeleteRequest>(req) {
            Ok(r) => reply_of(services.kv_delete(&plugin_id, &r.key).await.map(void_ok)),
            Err(e) => reply_invalid(format!("bad kv_delete request: {e}")),
        },
        HostFn::Log => match serde_json::from_slice::<LogRequest>(req) {
            Ok(r) => {
                services.log(&plugin_id, clamp_log_line(&r.line)).await;
                HostReply {
                    ok: Some(VOID_OK_VALUE),
                    err: None,
                }
            }
            Err(e) => reply_invalid(format!("bad log request: {e}")),
        },
        HostFn::JobCheckpoint => {
            // `job_checkpoint` outside a durable job is an error, never a
            // panic — and the guard lives host-side too because a
            // hand-built guest can skip the SDK's own check.
            if !in_job {
                return reply_internal("not in a job");
            }
            match serde_json::from_slice::<JobCheckpointRequest>(req) {
                Ok(r) => reply_of(
                    services
                        .job_checkpoint(&plugin_id, &r.step)
                        .await
                        .map(void_ok),
                ),
                Err(e) => reply_invalid(format!("bad job_checkpoint request: {e}")),
            }
        }
        HostFn::JobSubmit => match serde_json::from_slice::<JobSubmitRequest>(req) {
            Ok(r) => reply_of(
                services
                    .job_submit(&plugin_id, &r.capability, r.input, r.requires_approval)
                    .await
                    .map(Value::from),
            ),
            Err(e) => reply_invalid(format!("bad job_submit request: {e}")),
        },
    }
}
