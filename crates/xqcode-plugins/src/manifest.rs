use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use xqcode_proto::{FailurePolicy, OverlayHookPoint, PluginManifest, PluginRuntimeKind};

/// A discovered overlay plugin paired with its root directory on disk.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LoadedPlugin {
    pub manifest: PluginManifest,
    pub root_dir: PathBuf,
}

impl LoadedPlugin {
    /// Resolve the plugin's `entrypoint` relative to `root_dir` if it is a relative path.
    pub fn entrypoint_path(&self) -> PathBuf {
        let entry = Path::new(&self.manifest.entrypoint);
        if entry.is_absolute() {
            entry.to_path_buf()
        } else {
            self.root_dir.join(entry)
        }
    }
}

/// Discover xQcode plugins by scanning `dir` for immediate `*/xqcode-plugin.json` manifests.
///
/// Returns an empty list if `dir` does not exist.
pub fn discover_plugins(dir: &Path) -> Result<Vec<LoadedPlugin>> {
    if !dir.exists() {
        return Ok(Vec::new());
    }

    let entries = std::fs::read_dir(dir)
        .with_context(|| format!("failed to read plugin directory {}", dir.display()))?;

    let mut plugins = Vec::new();
    for entry in entries {
        let entry = entry.with_context(|| {
            format!("failed to read entry in plugin directory {}", dir.display())
        })?;
        let plugin_dir = entry.path();
        if !plugin_dir.is_dir() {
            continue;
        }
        let manifest_path = plugin_dir.join("xqcode-plugin.json");
        if !manifest_path.is_file() {
            continue;
        }
        let raw = std::fs::read_to_string(&manifest_path).with_context(|| {
            format!("failed to read plugin manifest {}", manifest_path.display())
        })?;
        let manifest: PluginManifest = serde_json::from_str(&raw).with_context(|| {
            format!(
                "failed to parse plugin manifest {}",
                manifest_path.display()
            )
        })?;
        plugins.push(LoadedPlugin {
            manifest,
            root_dir: plugin_dir,
        });
    }

    plugins.sort_by(|a, b| {
        (a.manifest.priority, &a.manifest.id, &a.root_dir).cmp(&(
            b.manifest.priority,
            &b.manifest.id,
            &b.root_dir,
        ))
    });

    Ok(plugins)
}

/// Map an Antigravity `hooks.json` event key to xQcode's typed `OverlayHookPoint`.
pub fn map_antigravity_hook_event(name: &str) -> Option<OverlayHookPoint> {
    match name.trim().to_ascii_lowercase().as_str() {
        "stop" | "session_before_stop" => Some(OverlayHookPoint::SessionBeforeStop),
        "pretooluse" | "pre_tool_use" | "tool_before_execute" => {
            Some(OverlayHookPoint::ToolBeforeExecute)
        }
        "posttooluse" | "post_tool_use" | "tool_after_execute" => {
            Some(OverlayHookPoint::ToolAfterExecute)
        }
        "preinvocation"
        | "pre_invocation"
        | "userpromptsubmit"
        | "user_prompt_submit"
        | "prompt_before_dispatch" => Some(OverlayHookPoint::PromptBeforeDispatch),
        "sessionstart" | "session_start" | "session_after_create" => {
            Some(OverlayHookPoint::SessionAfterCreate)
        }
        _ => None,
    }
}

#[derive(Debug, Deserialize)]
struct RawHookEntry {
    #[serde(rename = "type", default)]
    kind: Option<String>,
    #[serde(default)]
    command: Option<String>,
    #[serde(default)]
    enabled: Option<bool>,
    #[serde(default)]
    priority: Option<i32>,
    #[serde(default)]
    failure_policy: Option<FailurePolicy>,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    hooks: Vec<RawHookEntry>,
}

struct PendingHookPlugin {
    event_key: String,
    hook_point: OverlayHookPoint,
    command: String,
    enabled: bool,
    priority: i32,
    failure_policy: FailurePolicy,
    description: String,
}

#[allow(clippy::too_many_arguments)]
fn collect_command_entries(
    raw_entries: &[serde_json::Value],
    event_key: &str,
    hook_point: OverlayHookPoint,
    group_enabled: bool,
    group_priority: i32,
    group_policy: FailurePolicy,
    group_description: &str,
    out: &mut Vec<PendingHookPlugin>,
) -> Result<()> {
    for val in raw_entries {
        let entry: RawHookEntry = serde_json::from_value(val.clone())
            .with_context(|| format!("invalid Antigravity hook entry under `{event_key}`"))?;

        if !entry.hooks.is_empty() {
            let nested_vals: Vec<serde_json::Value> = val
                .get("hooks")
                .and_then(|v| v.as_array())
                .cloned()
                .unwrap_or_default();
            let block_enabled = group_enabled && entry.enabled.unwrap_or(true);
            let block_priority = entry.priority.unwrap_or(group_priority);
            let block_policy = entry.failure_policy.unwrap_or(group_policy);
            collect_command_entries(
                &nested_vals,
                event_key,
                hook_point,
                block_enabled,
                block_priority,
                block_policy,
                group_description,
                out,
            )?;
        }

        let is_command = entry
            .kind
            .as_deref()
            .map(|k| k.eq_ignore_ascii_case("command"))
            .unwrap_or(entry.command.is_some());
        if !is_command {
            continue;
        }
        let Some(command) = entry
            .command
            .map(|c| c.trim().to_string())
            .filter(|c| !c.is_empty())
        else {
            continue;
        };

        out.push(PendingHookPlugin {
            event_key: event_key.to_string(),
            hook_point,
            command,
            enabled: group_enabled && entry.enabled.unwrap_or(true),
            priority: entry.priority.unwrap_or(group_priority),
            failure_policy: entry.failure_policy.unwrap_or(group_policy),
            description: entry
                .description
                .unwrap_or_else(|| group_description.to_string()),
        });
    }
    Ok(())
}

/// Discover Antigravity hooks from `<agents_dir>/hooks.json` and translate `Stop`,
/// `PreToolUse`, `PostToolUse`, `PreInvocation`, and `SessionStart` command entries
/// into native xQcode `LoadedPlugin` definitions with `PluginRuntimeKind::CommandHook`.
///
/// Returns an empty list if `<agents_dir>/hooks.json` does not exist.
pub fn discover_antigravity_hooks(agents_dir: &Path) -> Result<Vec<LoadedPlugin>> {
    let hooks_path = agents_dir.join("hooks.json");
    if !hooks_path.is_file() {
        return Ok(Vec::new());
    }

    let raw = std::fs::read_to_string(&hooks_path)
        .with_context(|| format!("failed to read {}", hooks_path.display()))?;
    let root: serde_json::Value = serde_json::from_str(&raw)
        .with_context(|| format!("failed to parse {}", hooks_path.display()))?;

    let root_obj = root
        .as_object()
        .with_context(|| format!("expected JSON object in {}", hooks_path.display()))?;

    // Unwrap optional `"hooks": { ... }` container while preserving top-level groups too.
    let mut normalized_groups: BTreeMap<String, serde_json::Map<String, serde_json::Value>> =
        BTreeMap::new();
    let mut direct_events: BTreeMap<String, Vec<serde_json::Value>> = BTreeMap::new();

    for (key, value) in root_obj {
        if key == "hooks"
            && let Some(inner) = value.as_object()
        {
            for (inner_key, inner_val) in inner {
                if map_antigravity_hook_event(inner_key).is_some() {
                    if let Some(arr) = inner_val.as_array() {
                        direct_events.insert(inner_key.clone(), arr.clone());
                    }
                } else if let Some(obj) = inner_val.as_object() {
                    normalized_groups.insert(inner_key.clone(), obj.clone());
                }
            }
            continue;
        }

        if map_antigravity_hook_event(key).is_some() {
            if let Some(arr) = value.as_array() {
                direct_events.insert(key.clone(), arr.clone());
            }
        } else if let Some(obj) = value.as_object() {
            normalized_groups.insert(key.clone(), obj.clone());
        }
    }

    let mut plugins = Vec::new();

    for (group_id, group_obj) in normalized_groups {
        let group_enabled = group_obj
            .get("enabled")
            .and_then(|v| v.as_bool())
            .unwrap_or(true);
        let group_priority = group_obj
            .get("priority")
            .and_then(|v| v.as_i64())
            .and_then(|p| i32::try_from(p).ok())
            .unwrap_or(100);
        let group_policy = group_obj
            .get("failure_policy")
            .and_then(|v| serde_json::from_value::<FailurePolicy>(v.clone()).ok())
            .unwrap_or(FailurePolicy::FailOpen);
        let group_description = group_obj
            .get("description")
            .and_then(|v| v.as_str())
            .map(ToString::to_string)
            .unwrap_or_else(|| format!("Antigravity hook `{group_id}` from hooks.json"));

        let mut pending = Vec::new();
        for (field, val) in &group_obj {
            let Some(hook_point) = map_antigravity_hook_event(field) else {
                continue;
            };
            let Some(arr) = val.as_array() else {
                continue;
            };
            collect_command_entries(
                arr,
                field,
                hook_point,
                group_enabled,
                group_priority,
                group_policy,
                &group_description,
                &mut pending,
            )?;
        }

        let total = pending.len();
        for (idx, item) in pending.into_iter().enumerate() {
            let id = if total == 1 {
                group_id.clone()
            } else {
                format!("{group_id}:{}:{idx}", item.event_key.to_ascii_lowercase())
            };
            plugins.push(LoadedPlugin {
                manifest: PluginManifest {
                    id,
                    name: group_id.clone(),
                    version: "0.1.0".to_string(),
                    description: item.description,
                    runtime: PluginRuntimeKind::CommandHook,
                    entrypoint: item.command,
                    hooks: vec![item.hook_point],
                    priority: item.priority,
                    failure_policy: item.failure_policy,
                    ui_contributions: Vec::new(),
                    enabled: item.enabled,
                },
                root_dir: agents_dir.to_path_buf(),
            });
        }
    }

    for (event_key, arr) in direct_events {
        let Some(hook_point) = map_antigravity_hook_event(&event_key) else {
            continue;
        };
        let mut pending = Vec::new();
        let default_desc = format!("Antigravity `{event_key}` hook from hooks.json");
        collect_command_entries(
            &arr,
            &event_key,
            hook_point,
            true,
            100,
            FailurePolicy::FailOpen,
            &default_desc,
            &mut pending,
        )?;
        for (idx, item) in pending.into_iter().enumerate() {
            let slug = item.event_key.to_ascii_lowercase();
            plugins.push(LoadedPlugin {
                manifest: PluginManifest {
                    id: format!("antigravity:{slug}:{idx}"),
                    name: format!("antigravity-{slug}"),
                    version: "0.1.0".to_string(),
                    description: item.description,
                    runtime: PluginRuntimeKind::CommandHook,
                    entrypoint: item.command,
                    hooks: vec![item.hook_point],
                    priority: item.priority,
                    failure_policy: item.failure_policy,
                    ui_contributions: Vec::new(),
                    enabled: item.enabled,
                },
                root_dir: agents_dir.to_path_buf(),
            });
        }
    }

    plugins.sort_by(|a, b| {
        (a.manifest.priority, &a.manifest.id).cmp(&(b.manifest.priority, &b.manifest.id))
    });

    Ok(plugins)
}
