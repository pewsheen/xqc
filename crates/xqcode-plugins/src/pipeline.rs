use crate::hook_sidecar::{apply_failure_policy, run_command_overlay, run_jsonrpc_overlay};
use crate::manifest::LoadedPlugin;
use crate::wasm_host::WasmOverlayRuntime;
use anyhow::Result;
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use xqcode_proto::{
    FailurePolicy, OverlayContext, OverlayHookPoint, OverlayVerdict, PluginRuntimeKind,
    UiContribution,
};

/// Default timeout in seconds for out-of-process command/sidecar hooks executed by `OverlayPipeline`.
pub const DEFAULT_COMMAND_TIMEOUT_SECS: u64 = 30;

/// In-process Rust overlay interceptor for built-in or test pipeline hooks.
#[async_trait]
pub trait OverlayHandler: Send + Sync {
    fn id(&self) -> &str;

    fn hooks(&self) -> &[OverlayHookPoint];

    fn priority(&self) -> i32 {
        100
    }

    fn failure_policy(&self) -> FailurePolicy {
        FailurePolicy::FailOpen
    }

    async fn handle(&self, ctx: &OverlayContext) -> Result<OverlayVerdict>;
}

/// Final outcome returned after evaluating all matching overlays in priority order.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OverlayPipelineOutcome {
    pub verdict: OverlayVerdict,
    pub effective_payload: serde_json::Value,
    pub executed_plugins: Vec<String>,
}

#[derive(Clone)]
enum PipelineEntry {
    Plugin(LoadedPlugin),
    Handler(Arc<dyn OverlayHandler>),
}

impl PipelineEntry {
    fn id(&self) -> &str {
        match self {
            Self::Plugin(p) => &p.manifest.id,
            Self::Handler(h) => h.id(),
        }
    }

    fn priority(&self) -> i32 {
        match self {
            Self::Plugin(p) => p.manifest.priority,
            Self::Handler(h) => h.priority(),
        }
    }

    fn is_enabled(&self) -> bool {
        match self {
            Self::Plugin(p) => p.manifest.enabled,
            Self::Handler(_) => true,
        }
    }

    fn matches(&self, hook_point: OverlayHookPoint) -> bool {
        match self {
            Self::Plugin(p) => p.manifest.hooks.contains(&hook_point),
            Self::Handler(h) => h.hooks().contains(&hook_point),
        }
    }
}

/// Priority-ordered 3-tier overlay execution pipeline (in-process Rust handlers,
/// sandboxed Wasmtime modules, and out-of-process command / JSON-RPC sidecars).
#[derive(Clone)]
pub struct OverlayPipeline {
    entries: Vec<PipelineEntry>,
    plugins: Vec<LoadedPlugin>,
    wasm_runtime: Option<WasmOverlayRuntime>,
    wasm_init_error: Option<String>,
    command_timeout_secs: u64,
    wasm_fuel_limit: Option<u64>,
}

impl Default for OverlayPipeline {
    fn default() -> Self {
        Self::new()
    }
}

impl OverlayPipeline {
    /// Create a new `OverlayPipeline`, initializing the Wasmtime runtime if available.
    pub fn new() -> Self {
        match WasmOverlayRuntime::new() {
            Ok(rt) => Self {
                entries: Vec::new(),
                plugins: Vec::new(),
                wasm_runtime: Some(rt),
                wasm_init_error: None,
                command_timeout_secs: DEFAULT_COMMAND_TIMEOUT_SECS,
                wasm_fuel_limit: None,
            },
            Err(err) => {
                tracing::warn!("failed to initialize WasmOverlayRuntime: {err}");
                Self {
                    entries: Vec::new(),
                    plugins: Vec::new(),
                    wasm_runtime: None,
                    wasm_init_error: Some(err.to_string()),
                    command_timeout_secs: DEFAULT_COMMAND_TIMEOUT_SECS,
                    wasm_fuel_limit: None,
                }
            }
        }
    }

    /// Create a new `OverlayPipeline`, returning an error if Wasmtime initialization fails.
    pub fn try_new() -> Result<Self> {
        let rt = WasmOverlayRuntime::new()?;
        Ok(Self {
            entries: Vec::new(),
            plugins: Vec::new(),
            wasm_runtime: Some(rt),
            wasm_init_error: None,
            command_timeout_secs: DEFAULT_COMMAND_TIMEOUT_SECS,
            wasm_fuel_limit: None,
        })
    }

    /// Construct a pipeline using a pre-configured `WasmOverlayRuntime`.
    pub fn with_wasm_runtime(runtime: WasmOverlayRuntime) -> Self {
        Self {
            entries: Vec::new(),
            plugins: Vec::new(),
            wasm_runtime: Some(runtime),
            wasm_init_error: None,
            command_timeout_secs: DEFAULT_COMMAND_TIMEOUT_SECS,
            wasm_fuel_limit: None,
        }
    }

    /// Configure the command/sidecar timeout in seconds (default: `DEFAULT_COMMAND_TIMEOUT_SECS`).
    pub fn with_command_timeout_secs(mut self, timeout_secs: u64) -> Self {
        self.command_timeout_secs = timeout_secs;
        self
    }

    /// Override the per-invocation Wasm fuel limit for Wasm plugins in this pipeline.
    pub fn with_wasm_fuel_limit(mut self, fuel: u64) -> Self {
        self.wasm_fuel_limit = Some(fuel);
        self
    }

    /// Register a discovered `LoadedPlugin` and re-sort overlays by ascending `priority`.
    pub fn register_plugin(&mut self, plugin: LoadedPlugin) {
        self.plugins.push(plugin.clone());
        self.entries.push(PipelineEntry::Plugin(plugin));
        self.sort_entries();
    }

    /// Register multiple `LoadedPlugin` entries and re-sort overlays by ascending `priority`.
    pub fn register_plugins(&mut self, plugins: impl IntoIterator<Item = LoadedPlugin>) {
        for plugin in plugins {
            self.plugins.push(plugin.clone());
            self.entries.push(PipelineEntry::Plugin(plugin));
        }
        self.sort_entries();
    }

    /// Register an in-memory Rust `OverlayHandler` and re-sort overlays by ascending `priority`.
    pub fn register_handler(&mut self, handler: Arc<dyn OverlayHandler>) {
        self.entries.push(PipelineEntry::Handler(handler));
        self.sort_entries();
    }

    fn sort_entries(&mut self) {
        self.entries.sort_by_key(PipelineEntry::priority);
    }

    /// Return all registered `LoadedPlugin` manifests (including UI-only or disabled plugins).
    pub fn plugins(&self) -> &[LoadedPlugin] {
        &self.plugins
    }

    /// Return total number of registered entries (plugins + in-process Rust handlers).
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Returns `true` if no plugins or handlers are registered.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Return all declarative Tier C UI contributions across enabled plugins.
    pub fn ui_contributions(&self) -> Vec<(&str, &UiContribution)> {
        self.plugins
            .iter()
            .filter(|p| p.manifest.enabled)
            .flat_map(|p| {
                p.manifest
                    .ui_contributions
                    .iter()
                    .map(move |ui| (p.manifest.id.as_str(), ui))
            })
            .collect()
    }

    /// Execute all enabled, hook-matching overlays in ascending `priority` order.
    ///
    /// - `Continue`: proceeds to the next overlay.
    /// - `Modify { payload }`: replaces `ctx.payload` and continues to the next overlay.
    /// - `Deny` / `ShortCircuit` / `AskUser` / `ForceContinue`: halts immediately and
    ///   returns that verdict alongside the latest `effective_payload` and `executed_plugins`.
    pub async fn execute(&self, ctx: OverlayContext) -> OverlayPipelineOutcome {
        let mut current = ctx;
        let mut executed_plugins = Vec::new();

        for entry in &self.entries {
            if !entry.is_enabled() || !entry.matches(current.hook_point) {
                continue;
            }

            executed_plugins.push(entry.id().to_string());
            let verdict = self.invoke_entry(entry, &current).await;

            match verdict {
                OverlayVerdict::Continue => {}
                OverlayVerdict::Modify { payload } => {
                    current.payload = payload;
                }
                halting @ (OverlayVerdict::Deny { .. }
                | OverlayVerdict::ShortCircuit { .. }
                | OverlayVerdict::AskUser { .. }
                | OverlayVerdict::ForceContinue { .. }) => {
                    return OverlayPipelineOutcome {
                        verdict: halting,
                        effective_payload: current.payload,
                        executed_plugins,
                    };
                }
            }
        }

        OverlayPipelineOutcome {
            verdict: OverlayVerdict::Continue,
            effective_payload: current.payload,
            executed_plugins,
        }
    }

    async fn invoke_entry(
        &self,
        entry: &PipelineEntry,
        current: &OverlayContext,
    ) -> OverlayVerdict {
        match entry {
            PipelineEntry::Handler(handler) => match handler.handle(current).await {
                Ok(verdict) => verdict,
                Err(err) => {
                    tracing::warn!(plugin = %handler.id(), "overlay handler failed: {err}");
                    apply_failure_policy(
                        handler.failure_policy(),
                        format!("overlay handler `{}` failed: {err}", handler.id()),
                    )
                }
            },
            PipelineEntry::Plugin(plugin) => match plugin.manifest.runtime {
                PluginRuntimeKind::CommandHook => {
                    match run_command_overlay(
                        &plugin.manifest.entrypoint,
                        &plugin.root_dir,
                        current,
                        self.command_timeout_secs,
                        plugin.manifest.failure_policy,
                    )
                    .await
                    {
                        Ok(verdict) => verdict,
                        Err(err) => {
                            tracing::warn!(
                                plugin = %plugin.manifest.id,
                                "command hook failed: {err}"
                            );
                            apply_failure_policy(
                                plugin.manifest.failure_policy,
                                format!("command hook `{}` failed: {err}", plugin.manifest.id),
                            )
                        }
                    }
                }
                PluginRuntimeKind::JsonRpcSidecar => {
                    match run_jsonrpc_overlay(
                        &plugin.manifest.entrypoint,
                        &plugin.root_dir,
                        current,
                        self.command_timeout_secs,
                        plugin.manifest.failure_policy,
                    )
                    .await
                    {
                        Ok(verdict) => verdict,
                        Err(err) => {
                            tracing::warn!(
                                plugin = %plugin.manifest.id,
                                "JSON-RPC sidecar failed: {err}"
                            );
                            apply_failure_policy(
                                plugin.manifest.failure_policy,
                                format!("JSON-RPC sidecar `{}` failed: {err}", plugin.manifest.id),
                            )
                        }
                    }
                }
                PluginRuntimeKind::Wasm => {
                    let Some(wasm) = self.wasm_runtime.clone() else {
                        let msg = self
                            .wasm_init_error
                            .as_deref()
                            .unwrap_or("wasm runtime unavailable");
                        return apply_failure_policy(plugin.manifest.failure_policy, msg);
                    };
                    let wasm_path = plugin.entrypoint_path();
                    let ctx_cloned = current.clone();
                    let fuel = self.wasm_fuel_limit;
                    let policy = plugin.manifest.failure_policy;
                    let id = plugin.manifest.id.clone();

                    match tokio::task::spawn_blocking(move || {
                        wasm.execute_file(&wasm_path, &ctx_cloned, fuel, policy)
                    })
                    .await
                    {
                        Ok(Ok(verdict)) => verdict,
                        Ok(Err(err)) => {
                            tracing::warn!(plugin = %id, "wasm plugin failed: {err}");
                            apply_failure_policy(
                                policy,
                                format!("wasm plugin `{id}` failed: {err}"),
                            )
                        }
                        Err(join_err) => {
                            tracing::warn!(plugin = %id, "wasm plugin task failed: {join_err}");
                            apply_failure_policy(
                                policy,
                                format!("wasm plugin `{id}` task failed: {join_err}"),
                            )
                        }
                    }
                }
            },
        }
    }
}
