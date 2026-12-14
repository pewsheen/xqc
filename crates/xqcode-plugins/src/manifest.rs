use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};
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

    /// Resolve a file-based plugin `entrypoint` and verify that it stays strictly inside
    /// `canonical(root_dir)` (rejecting `..` traversal, escaping absolute paths, symlinks
    /// escaping `root_dir`, and non-regular files).
    pub fn entrypoint_path_checked(&self) -> Result<PathBuf> {
        let raw_entry = self.manifest.entrypoint.trim();
        if raw_entry.is_empty() || raw_entry.contains('\0') {
            bail!(
                "plugin `{}` has empty or invalid entrypoint",
                self.manifest.id
            );
        }

        let entry = Path::new(raw_entry);
        if entry
            .components()
            .any(|c| matches!(c, Component::ParentDir))
        {
            bail!(
                "plugin `{}` entrypoint `{}` contains disallowed parent directory traversal (`..`)",
                self.manifest.id,
                self.manifest.entrypoint
            );
        }

        let canonical_root = std::fs::canonicalize(&self.root_dir).with_context(|| {
            format!(
                "failed to canonicalize plugin root directory {}",
                self.root_dir.display()
            )
        })?;

        let candidate = if entry.is_absolute() {
            entry.to_path_buf()
        } else {
            canonical_root.join(entry)
        };

        let canonical_entry = match std::fs::canonicalize(&candidate) {
            Ok(path) => path,
            Err(err) => {
                if entry.is_absolute()
                    && !entry.starts_with(&self.root_dir)
                    && !entry.starts_with(&canonical_root)
                {
                    bail!(
                        "plugin `{}` absolute entrypoint `{}` escapes plugin root {}",
                        self.manifest.id,
                        self.manifest.entrypoint,
                        canonical_root.display()
                    );
                }
                return Err(err).with_context(|| {
                    format!(
                        "failed to resolve plugin `{}` entrypoint {}",
                        self.manifest.id,
                        candidate.display()
                    )
                });
            }
        };

        if !canonical_entry.starts_with(&canonical_root) {
            bail!(
                "plugin `{}` entrypoint `{}` escapes plugin root {}",
                self.manifest.id,
                self.manifest.entrypoint,
                canonical_root.display()
            );
        }

        if !canonical_entry.is_file() {
            bail!(
                "plugin `{}` entrypoint {} is not a regular file",
                self.manifest.id,
                canonical_entry.display()
            );
        }

        Ok(canonical_entry)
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

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn sample_plugin(root_dir: PathBuf, entrypoint: &str) -> LoadedPlugin {
        LoadedPlugin {
            manifest: PluginManifest {
                id: "test-wasm".to_string(),
                name: "Test Wasm".to_string(),
                version: "0.1.0".to_string(),
                description: "test".to_string(),
                runtime: PluginRuntimeKind::Wasm,
                entrypoint: entrypoint.to_string(),
                hooks: vec![OverlayHookPoint::PromptBeforeDispatch],
                priority: 100,
                failure_policy: FailurePolicy::FailClosed,
                ui_contributions: Vec::new(),
                enabled: true,
            },
            root_dir,
        }
    }

    #[test]
    fn entrypoint_path_checked_allows_contained_files_and_rejects_escapes() {
        let parent = TempDir::new().unwrap();
        let plugin_dir = parent.path().join("plugin-a");
        let sub_dir = plugin_dir.join("bin");
        std::fs::create_dir_all(&sub_dir).unwrap();

        let inside = sub_dir.join("guard.wasm");
        std::fs::write(&inside, b"wasm").unwrap();

        let outside = parent.path().join("outside.wasm");
        std::fs::write(&outside, b"evil").unwrap();

        // Valid relative path inside plugin root.
        let ok = sample_plugin(plugin_dir.clone(), "bin/guard.wasm")
            .entrypoint_path_checked()
            .unwrap();
        assert_eq!(ok, std::fs::canonicalize(&inside).unwrap());

        // Valid absolute path inside plugin root.
        let ok_abs = sample_plugin(plugin_dir.clone(), &inside.to_string_lossy())
            .entrypoint_path_checked()
            .unwrap();
        assert_eq!(ok_abs, std::fs::canonicalize(&inside).unwrap());

        // Reject relative `..` traversal escaping plugin root.
        let err_dotdot = sample_plugin(plugin_dir.clone(), "../outside.wasm")
            .entrypoint_path_checked()
            .unwrap_err();
        assert!(
            err_dotdot.to_string().contains("traversal"),
            "unexpected error: {err_dotdot}"
        );

        // Reject absolute path outside plugin root.
        let err_abs = sample_plugin(plugin_dir.clone(), &outside.to_string_lossy())
            .entrypoint_path_checked()
            .unwrap_err();
        assert!(
            err_abs.to_string().contains("escapes plugin root"),
            "unexpected error: {err_abs}"
        );

        // Reject directory as entrypoint.
        let err_dir = sample_plugin(plugin_dir.clone(), "bin")
            .entrypoint_path_checked()
            .unwrap_err();
        assert!(
            err_dir.to_string().contains("not a regular file"),
            "unexpected error: {err_dir}"
        );

        // Reject symlink escaping plugin root (Unix).
        #[cfg(unix)]
        {
            let link = plugin_dir.join("escape.wasm");
            std::os::unix::fs::symlink(&outside, &link).unwrap();
            let err_symlink = sample_plugin(plugin_dir.clone(), "escape.wasm")
                .entrypoint_path_checked()
                .unwrap_err();
            assert!(
                err_symlink.to_string().contains("escapes plugin root"),
                "unexpected error: {err_symlink}"
            );
        }
    }
}
