//! Marshalling across the guest/host boundary.
//!
//! Every payload crosses as packed `(ptr, len)` JSON bytes living in the
//! guest's exported `memory`. Buffers handed to the guest are allocated
//! through its `remotease_alloc` export and (for replies the guest owns)
//! released through `remotease_dealloc` — buffers the host allocates and
//! the guest frees must come from the guest allocator or the guest-side
//! `Vec::from_raw_parts` free is UB.

use wasmtime::error::Context as _;
use wasmtime::{AsContext, AsContextMut, Caller, Error, Memory, Result, TypedFunc};

use remotease_plugin_abi::pack;

use crate::host::InvocationState;

/// Read the `len` bytes at `ptr` out of `memory`, bounds-checked.
pub fn read_slice(
    memory: &Memory,
    store: impl AsContext<Data = InvocationState>,
    packed: u64,
) -> Result<Vec<u8>> {
    let (ptr, len) = remotease_plugin_abi::unpack(packed);
    let data = memory.data(store.as_context());
    let end = u64::from(ptr) + u64::from(len);
    if end > data.len() as u64 {
        return Err(Error::msg(format!(
            "guest buffer out of bounds (ptr={ptr:#x}, len={len:#x})"
        )));
    }
    Ok(data[ptr as usize..end as usize].to_vec())
}

/// Allocate `bytes.len()` inside the guest via its `remotease_alloc`
/// export, copy `bytes` in, and return the packed pointer.
///
/// Reentrancy: this calls back into the guest while the guest is
/// suspended inside a host-function call — wasmtime's async support runs
/// the host future off the guest fiber, so `call_async` here is legal.
pub async fn write_slice(
    mut store: impl AsContextMut<Data = InvocationState>,
    alloc: &TypedFunc<u32, u32>,
    memory: &Memory,
    bytes: &[u8],
) -> Result<u64> {
    let len: u32 =
        u32::try_from(bytes.len()).map_err(|_| Error::msg("payload too large for guest memory"))?;
    let ptr = alloc
        .call_async(&mut store, len)
        .await
        .context("remotease_alloc trapped")?;
    {
        let data = memory.data_mut(store.as_context_mut());
        let end = ptr as usize + bytes.len();
        if end > data.len() {
            return Err(Error::msg(
                "remotease_alloc returned a pointer outside guest memory",
            ));
        }
        data[ptr as usize..end].copy_from_slice(bytes);
    }
    Ok(pack(ptr, len))
}

/// Free a guest buffer the host allocated via `remotease_alloc` (a reply
/// buffer it has finished reading).
pub async fn free_slice(
    store: impl AsContextMut<Data = InvocationState>,
    dealloc: &TypedFunc<(u32, u32), ()>,
    packed: u64,
) -> Result<()> {
    let (ptr, len) = remotease_plugin_abi::unpack(packed);
    if ptr == 0 {
        return Ok(());
    }
    dealloc
        .call_async(store, (ptr, len))
        .await
        .context("remotease_dealloc trapped")
}

/// Projections a host function needs out of the store: the guest's
/// exported `memory` and its allocator exports.
pub struct GuestExports {
    pub memory: Memory,
    /// Reply buffers are guest-owned once written: the guest frees them
    /// with its own `remotease_dealloc`, so host fns never need it.
    pub alloc: TypedFunc<u32, u32>,
}

impl GuestExports {
    /// Look the exports up through the caller a host function was invoked
    /// on. A plugin missing any of these fails at load, so absence here is
    /// a trap, not a panic.
    pub fn from_caller(caller: &mut Caller<'_, InvocationState>) -> Result<Self> {
        let memory = caller
            .get_export("memory")
            .and_then(|e| e.into_memory())
            .ok_or_else(|| Error::msg("guest does not export \"memory\""))?;
        let alloc = caller
            .get_export(remotease_plugin_abi::EXPORT_ALLOC)
            .and_then(|e| e.into_func())
            .ok_or_else(|| Error::msg("missing remotease_alloc"))?
            .typed::<u32, u32>(&*caller)
            .context("remotease_alloc has wrong signature")?;
        Ok(GuestExports { memory, alloc })
    }
}
