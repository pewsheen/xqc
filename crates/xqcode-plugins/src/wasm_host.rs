use crate::hook_sidecar::apply_failure_policy;
#[cfg(feature = "wasm")]
use crate::hook_sidecar::parse_hook_verdict;
use anyhow::Result;
#[cfg(feature = "wasm")]
use anyhow::{Context, bail};
#[cfg(feature = "wasm")]
use std::collections::HashMap;
use std::fmt;
use std::path::Path;
#[cfg(feature = "wasm")]
use std::sync::{Arc, RwLock};
use xqcode_proto::{FailurePolicy, OverlayContext, OverlayHookPoint, OverlayVerdict};

/// Default per-invocation instruction fuel budget for sandboxed Wasmtime overlays.
pub const DEFAULT_WASM_FUEL: u64 = 1_000_000;

/// Maximum `.wasm` / `.wat` overlay file size allowed to be loaded from disk (8 MiB).
pub const MAX_WASM_FILE_BYTES: u64 = 8 * 1024 * 1024;

#[cfg(feature = "wasm")]
const MAX_WASM_MEMORY_BYTES: usize = 16 * 1024 * 1024;

#[cfg(feature = "wasm")]
const MAX_WASM_TABLE_ELEMENTS: usize = 10_000;

#[cfg(feature = "wasm")]
const MAX_WASM_RESULT_BYTES: usize = 16 * 1024 * 1024;

#[cfg(feature = "wasm")]
const MAX_CACHED_MODULES: usize = 128;

/// Deterministic integer hook-point code passed to fast-path `check_overlay(code: i32) -> i32`.
pub fn hook_point_code(hook_point: OverlayHookPoint) -> i32 {
    match hook_point {
        OverlayHookPoint::SessionBeforeCreate => 0,
        OverlayHookPoint::SessionAfterCreate => 1,
        OverlayHookPoint::PromptBeforeDispatch => 2,
        OverlayHookPoint::ModelBeforeRoute => 3,
        OverlayHookPoint::ToolBeforeExecute => 4,
        OverlayHookPoint::ToolAfterExecute => 5,
        OverlayHookPoint::SwarmBeforeSpawn => 6,
        OverlayHookPoint::SwarmBeforeMerge => 7,
        OverlayHookPoint::PtyOnOutput => 8,
        OverlayHookPoint::OscOnStatus => 9,
        OverlayHookPoint::SessionBeforeStop => 10,
        OverlayHookPoint::ArtifactBeforeRender => 11,
    }
}

/// Sandboxed in-process WebAssembly overlay runtime backed by Wasmtime (v51) with
/// deterministic instruction fuel metering.
#[derive(Clone)]
pub struct WasmOverlayRuntime {
    #[cfg(feature = "wasm")]
    engine: wasmtime::Engine,
    default_fuel: u64,
    #[cfg(feature = "wasm")]
    module_cache: Arc<RwLock<HashMap<Vec<u8>, wasmtime::Module>>>,
}

impl fmt::Debug for WasmOverlayRuntime {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WasmOverlayRuntime")
            .field("enabled", &self.is_supported())
            .field("default_fuel", &self.default_fuel)
            .finish()
    }
}

impl WasmOverlayRuntime {
    /// Construct a new Wasmtime overlay runtime with `consume_fuel(true)` enabled.
    pub fn new() -> Result<Self> {
        #[cfg(feature = "wasm")]
        {
            let mut config = wasmtime::Config::new();
            config.consume_fuel(true);
            let engine = wasmtime::Engine::new(&config).map_err(anyhow::Error::from)?;
            Ok(Self {
                engine,
                default_fuel: DEFAULT_WASM_FUEL,
                module_cache: Arc::new(RwLock::new(HashMap::new())),
            })
        }

        #[cfg(not(feature = "wasm"))]
        {
            Ok(Self {
                default_fuel: DEFAULT_WASM_FUEL,
            })
        }
    }

    /// Override the default instruction fuel budget per overlay invocation.
    pub fn with_default_fuel(mut self, fuel: u64) -> Self {
        self.default_fuel = fuel;
        self
    }

    /// Return the configured default fuel budget per invocation.
    pub fn default_fuel(&self) -> u64 {
        self.default_fuel
    }

    /// Returns `true` when compiled with the `wasm` Cargo feature.
    pub fn is_supported(&self) -> bool {
        cfg!(feature = "wasm")
    }

    #[cfg(feature = "wasm")]
    fn compile_module(&self, bytes: &[u8]) -> Result<wasmtime::Module> {
        if let Ok(cache) = self.module_cache.read()
            && let Some(module) = cache.get(bytes)
        {
            return Ok(module.clone());
        }

        let module = wasmtime::Module::new(&self.engine, bytes).map_err(anyhow::Error::from)?;

        if let Ok(mut cache) = self.module_cache.write() {
            if cache.len() >= MAX_CACHED_MODULES {
                cache.clear();
            }
            cache.insert(bytes.to_vec(), module.clone());
        }

        Ok(module)
    }

    #[cfg(feature = "wasm")]
    fn execute_module(
        &self,
        module: &wasmtime::Module,
        ctx: &OverlayContext,
        fuel_limit: u64,
    ) -> Result<OverlayVerdict> {
        let limits = wasmtime::StoreLimitsBuilder::new()
            .memory_size(MAX_WASM_MEMORY_BYTES)
            .table_elements(MAX_WASM_TABLE_ELEMENTS)
            .instances(1)
            .memories(1)
            .tables(1)
            .build();
        let mut store = wasmtime::Store::new(&self.engine, limits);
        store.limiter(|limits| limits);
        store.set_fuel(fuel_limit).map_err(anyhow::Error::from)?;

        let instance =
            wasmtime::Instance::new(&mut store, module, &[]).map_err(anyhow::Error::from)?;

        if instance.get_func(&mut store, "on_overlay").is_some() {
            let memory = instance.get_memory(&mut store, "memory").ok_or_else(|| {
                anyhow::anyhow!("wasm plugin exports `on_overlay` but is missing `memory` export")
            })?;
            let alloc = instance
                .get_typed_func::<i32, i32>(&mut store, "alloc")
                .map_err(anyhow::Error::from)?;
            let on_overlay = instance
                .get_typed_func::<(i32, i32), i64>(&mut store, "on_overlay")
                .map_err(anyhow::Error::from)?;

            let input_bytes = serde_json::to_vec(ctx)?;
            let input_len = i32::try_from(input_bytes.len())
                .context("serialized overlay context exceeds i32 length")?;

            let input_ptr = alloc
                .call(&mut store, input_len)
                .map_err(format_wasm_trap)?;
            let input_ptr_usize = u32::try_from(input_ptr)
                .map_err(|_| anyhow::anyhow!("wasm `alloc` returned invalid pointer {input_ptr}"))?
                as usize;

            memory.write(&mut store, input_ptr_usize, &input_bytes)?;

            let packed = on_overlay
                .call(&mut store, (input_ptr, input_len))
                .map_err(format_wasm_trap)?;

            if packed == 0 {
                return Ok(OverlayVerdict::Continue);
            }

            let packed_u64 = packed as u64;
            let res_ptr = ((packed_u64 >> 32) & 0xFFFF_FFFF) as u32 as usize;
            let res_len = (packed_u64 & 0xFFFF_FFFF) as u32 as usize;
            if res_len == 0 {
                return Ok(OverlayVerdict::Continue);
            }
            if res_len > MAX_WASM_RESULT_BYTES {
                bail!(
                    "wasm plugin result length {res_len} exceeds max allowed ({MAX_WASM_RESULT_BYTES} bytes)"
                );
            }

            let mem_size = memory.data_size(&store);
            let end = res_ptr
                .checked_add(res_len)
                .ok_or_else(|| anyhow::anyhow!("wasm plugin result pointer overflow"))?;
            if end > mem_size {
                bail!(
                    "wasm plugin result [{res_ptr}..{end}) out of linear memory bounds ({mem_size} bytes)"
                );
            }

            let mut out_bytes = vec![0u8; res_len];
            memory.read(&store, res_ptr, &mut out_bytes)?;
            let out_str = std::str::from_utf8(&out_bytes)
                .context("wasm plugin result bytes are not valid UTF-8")?;
            return parse_hook_verdict(out_str);
        }

        if instance.get_func(&mut store, "check_overlay").is_some() {
            let check_overlay = instance
                .get_typed_func::<i32, i32>(&mut store, "check_overlay")
                .map_err(anyhow::Error::from)?;
            let code = hook_point_code(ctx.hook_point);
            let verdict_code = check_overlay
                .call(&mut store, code)
                .map_err(format_wasm_trap)?;
            return match verdict_code {
                0 => Ok(OverlayVerdict::Continue),
                1 => Ok(OverlayVerdict::Deny {
                    reason: "denied by wasm check_overlay".to_string(),
                }),
                2 => Ok(OverlayVerdict::ShortCircuit {
                    result: serde_json::Value::Null,
                }),
                other => bail!("wasm `check_overlay` returned invalid verdict code {other}"),
            };
        }

        bail!(
            "wasm overlay module must export `on_overlay` (with `memory` and `alloc`) or `check_overlay`"
        )
    }

    /// Execute a `.wasm` or `.wat` payload directly without applying a failure policy
    /// (exposing compilation, trap, fuel exhaustion, and JSON parsing errors).
    pub fn execute_bytes_raw(
        &self,
        bytes: &[u8],
        ctx: &OverlayContext,
        fuel_limit: Option<u64>,
    ) -> Result<OverlayVerdict> {
        #[cfg(feature = "wasm")]
        {
            let module = self.compile_module(bytes)?;
            self.execute_module(&module, ctx, fuel_limit.unwrap_or(self.default_fuel))
        }

        #[cfg(not(feature = "wasm"))]
        {
            let _ = (bytes, ctx, fuel_limit);
            anyhow::bail!("wasm overlay runtime is disabled (built without `wasm` feature)")
        }
    }

    /// Execute a `.wasm` or `.wat` payload and enforce `FailurePolicy` on any trap,
    /// fuel exhaustion, compilation failure, or malformed response.
    pub fn execute_bytes(
        &self,
        bytes: &[u8],
        ctx: &OverlayContext,
        fuel_limit: Option<u64>,
        policy: FailurePolicy,
    ) -> Result<OverlayVerdict> {
        match self.execute_bytes_raw(bytes, ctx, fuel_limit) {
            Ok(verdict) => Ok(verdict),
            Err(err) => {
                tracing::warn!(?policy, "wasm overlay failed: {err}");
                Ok(apply_failure_policy(
                    policy,
                    format!("wasm overlay failed: {err}"),
                ))
            }
        }
    }

    /// Load and execute a `.wasm` or `.wat` file on disk without swallowing errors.
    pub fn execute_file_raw(
        &self,
        path: &Path,
        ctx: &OverlayContext,
        fuel_limit: Option<u64>,
    ) -> Result<OverlayVerdict> {
        #[cfg(feature = "wasm")]
        {
            use std::io::Read;

            let file = std::fs::File::open(path)
                .with_context(|| format!("failed to open wasm overlay file {}", path.display()))?;
            let meta = file
                .metadata()
                .with_context(|| format!("failed to stat wasm overlay file {}", path.display()))?;
            if !meta.is_file() {
                bail!("wasm overlay path {} is not a regular file", path.display());
            }
            if meta.len() > MAX_WASM_FILE_BYTES {
                bail!(
                    "wasm overlay file {} ({} bytes) exceeds maximum allowed size ({MAX_WASM_FILE_BYTES} bytes)",
                    path.display(),
                    meta.len()
                );
            }
            let mut bytes = Vec::with_capacity(meta.len() as usize);
            file.take(MAX_WASM_FILE_BYTES + 1)
                .read_to_end(&mut bytes)
                .with_context(|| format!("failed to read wasm overlay file {}", path.display()))?;
            if bytes.len() as u64 > MAX_WASM_FILE_BYTES {
                bail!(
                    "wasm overlay file {} exceeds maximum allowed size ({MAX_WASM_FILE_BYTES} bytes)",
                    path.display()
                );
            }
            self.execute_bytes_raw(&bytes, ctx, fuel_limit)
        }

        #[cfg(not(feature = "wasm"))]
        {
            let _ = (path, ctx, fuel_limit);
            anyhow::bail!("wasm overlay runtime is disabled (built without `wasm` feature)")
        }
    }

    /// Load and execute a `.wasm` or `.wat` file on disk, enforcing `FailurePolicy`.
    pub fn execute_file(
        &self,
        path: &Path,
        ctx: &OverlayContext,
        fuel_limit: Option<u64>,
        policy: FailurePolicy,
    ) -> Result<OverlayVerdict> {
        match self.execute_file_raw(path, ctx, fuel_limit) {
            Ok(verdict) => Ok(verdict),
            Err(err) => {
                tracing::warn!(?policy, path = %path.display(), "wasm overlay failed: {err}");
                Ok(apply_failure_policy(
                    policy,
                    format!("wasm overlay `{}` failed: {err}", path.display()),
                ))
            }
        }
    }
}

#[cfg(feature = "wasm")]
fn format_wasm_trap(err: wasmtime::Error) -> anyhow::Error {
    if matches!(
        err.downcast_ref::<wasmtime::Trap>(),
        Some(wasmtime::Trap::OutOfFuel)
    ) {
        anyhow::anyhow!("wasm overlay exhausted fuel budget: {err:#}")
    } else {
        anyhow::anyhow!("{err:#}")
    }
}

#[cfg(all(test, feature = "wasm"))]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn sample_ctx() -> OverlayContext {
        OverlayContext {
            hook_point: OverlayHookPoint::PromptBeforeDispatch,
            session_id: None,
            workspace_path: None,
            payload: serde_json::json!({"prompt": "test"}),
        }
    }

    #[test]
    fn wasm_store_limits_rejects_oversized_initial_memory() {
        let rt = WasmOverlayRuntime::new().unwrap();
        // 512 pages * 64 KiB = 32 MiB > 16 MiB StoreLimits cap.
        let oversized_wat = r#"(module
  (memory 512)
  (func (export "check_overlay") (param i32) (result i32)
    (i32.const 0)
  )
)"#;
        let err = rt
            .execute_bytes_raw(oversized_wat.as_bytes(), &sample_ctx(), None)
            .unwrap_err();
        let msg = err.to_string().to_ascii_lowercase();
        assert!(
            msg.contains("memory") || msg.contains("limit") || msg.contains("minimum"),
            "expected memory limit failure, got: {err}"
        );
    }

    #[test]
    fn wasm_store_limits_blocks_memory_grow_past_16_mib() {
        let rt = WasmOverlayRuntime::new().unwrap();
        // Starts at 1 page (64 KiB), tries to grow by 512 pages (32 MiB).
        // Wasmtime's StoreLimits denies the growth, causing memory.grow to return -1.
        // The module returns 0 if growth failed (-1) or 99 (invalid verdict) if growth succeeded.
        let grow_wat = r#"(module
  (memory 1)
  (func (export "check_overlay") (param i32) (result i32)
    (if (i32.eq (memory.grow (i32.const 512)) (i32.const -1))
      (then (return (i32.const 1)))
    )
    (i32.const 99)
  )
)"#;
        let verdict = rt
            .execute_bytes_raw(grow_wat.as_bytes(), &sample_ctx(), None)
            .unwrap();
        assert_eq!(
            verdict,
            OverlayVerdict::Deny {
                reason: "denied by wasm check_overlay".to_string()
            },
            "memory.grow past 16 MiB must return -1 instead of allocating unbounded memory"
        );
    }

    #[test]
    fn execute_file_raw_rejects_oversized_wasm_files() {
        let rt = WasmOverlayRuntime::new().unwrap();
        let dir = TempDir::new().unwrap();
        let huge_file = dir.path().join("huge.wasm");
        let file = std::fs::File::create(&huge_file).unwrap();
        file.set_len(MAX_WASM_FILE_BYTES + 1).unwrap();

        let err = rt
            .execute_file_raw(&huge_file, &sample_ctx(), None)
            .unwrap_err();
        assert!(
            err.to_string().contains("exceeds maximum allowed size"),
            "expected file size limit error, got: {err}"
        );
    }
}
