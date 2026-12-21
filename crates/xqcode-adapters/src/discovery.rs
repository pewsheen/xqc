use chrono::{DateTime, Utc};
use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};
use tokio::process::Command;
use xqcode_proto::{
    AgentKind, ProviderModelInfo, ProviderStatus, ProviderUsageLimit, ProviderUsageSnapshot,
    ProviderUsageWindow,
};

const VERSION_PROBE_TIMEOUT: Duration = Duration::from_secs(2);
const MODELS_PROBE_TIMEOUT: Duration = Duration::from_secs(4);
const MODELS_CACHE_TTL: Duration = Duration::from_secs(300);
const USAGE_PROBE_TIMEOUT: Duration = Duration::from_secs(3);
const USAGE_CACHE_TTL: Duration = Duration::from_secs(45);

type AgyModelsCache = OnceLock<Mutex<Option<(Instant, Vec<ProviderModelInfo>)>>>;
type ProviderUsageCache = OnceLock<Mutex<HashMap<AgentKind, (Instant, ProviderUsageSnapshot)>>>;

static AGY_MODELS_CACHE: AgyModelsCache = OnceLock::new();
static PROVIDER_USAGE_CACHE: ProviderUsageCache = OnceLock::new();

static ENRICHED_PATH: OnceLock<Vec<PathBuf>> = OnceLock::new();

/// Resolves an enriched list of executable search directories suitable for GUI/daemon processes
/// launched outside a login shell (e.g. macOS `.app` bundles where `PATH` is stripped).
/// Prepends the directory containing the currently running executable (so bundled `xqc` / `xqc-mcp`
/// are immediately discoverable by spawned agents), then combines the current process `PATH`,
/// the user's login-shell `PATH` (best-effort), and common developer binary directories
/// (`~/.local/bin`, `/opt/homebrew/bin`, `~/.cargo/bin`, nvm, bun).
pub fn enriched_path_dirs() -> &'static [PathBuf] {
    ENRICHED_PATH.get_or_init(compute_enriched_path_dirs)
}

/// Returns the joined `PATH` environment string from `enriched_path_dirs()`.
pub fn resolve_enriched_path() -> OsString {
    std::env::join_paths(enriched_path_dirs()).unwrap_or_else(|_| {
        std::env::var_os("PATH").unwrap_or_else(|| OsString::from("/usr/bin:/bin:/usr/sbin:/sbin"))
    })
}

const PATH_PROBE_START_SENTINEL: &str = "__XQC_PATH_START__";
const PATH_PROBE_END_SENTINEL: &str = "__XQC_PATH_END__";

#[cfg(unix)]
const ALLOWED_LOGIN_SHELLS: &[&str] = &[
    "/bin/zsh",
    "/bin/bash",
    "/bin/sh",
    "/usr/bin/zsh",
    "/usr/bin/bash",
    "/opt/homebrew/bin/zsh",
    "/opt/homebrew/bin/bash",
    "/usr/local/bin/zsh",
    "/usr/local/bin/bash",
];

fn push_absolute_path_entries(
    raw: &std::ffi::OsStr,
    seen: &mut HashSet<PathBuf>,
    dirs: &mut Vec<PathBuf>,
) {
    for p in std::env::split_paths(raw) {
        if !p.as_os_str().is_empty() && p.is_absolute() && seen.insert(p.clone()) {
            dirs.push(p);
        }
    }
}

fn compute_enriched_path_dirs() -> Vec<PathBuf> {
    let mut seen: HashSet<PathBuf> = HashSet::new();
    let mut dirs: Vec<PathBuf> = Vec::new();

    // 0. Directory containing the currently running binary (e.g. `xQcode.app/Contents/MacOS` or
    //    `target/debug`) so every spawned agent can directly invoke bundled `xqc` and `xqc-mcp`.
    if let Some(exe_dir) = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.to_path_buf()))
        .filter(|d| !d.as_os_str().is_empty() && d.is_absolute())
        && seen.insert(exe_dir.clone())
    {
        dirs.push(exe_dir);
    }

    // 1. Current process PATH next (preserves explicit user/test overrides, excluding relative paths).
    if let Some(raw) = std::env::var_os("PATH") {
        push_absolute_path_entries(&raw, &mut seen, &mut dirs);
    }

    // 2. Best-effort login-shell PATH probe (only when PATH looks stripped, e.g. macOS .app).
    #[cfg(unix)]
    {
        if let Some(shell_path) = probe_login_shell_path() {
            push_absolute_path_entries(&shell_path, &mut seen, &mut dirs);
        }
    }

    let mut push = |p: PathBuf| {
        if !p.as_os_str().is_empty() && p.is_absolute() && seen.insert(p.clone()) {
            dirs.push(p);
        }
    };

    // 3. Common user & package-manager binary locations.
    if let Some(home) = std::env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|h| h.is_absolute())
    {
        push(home.join(".local/bin"));
        push(home.join(".cargo/bin"));
        push(home.join(".bun/bin"));
        push(home.join(".volta/bin"));
        push(home.join(".asdf/shims"));
        push(home.join(".mise/shims"));
        push(home.join("Library/pnpm"));
        push(home.join("go/bin"));
        // Include newest nvm node bin directory if present.
        let nvm_dir = home.join(".nvm/versions/node");
        if let Ok(read_dir) = std::fs::read_dir(&nvm_dir) {
            let mut versions: Vec<PathBuf> = read_dir
                .flatten()
                .map(|e| e.path().join("bin"))
                .filter(|p| p.is_dir())
                .collect();
            versions.sort();
            for v in versions.into_iter().rev() {
                push(v);
            }
        }
    }

    for sys in [
        "/opt/homebrew/bin",
        "/opt/homebrew/sbin",
        "/usr/local/bin",
        "/usr/bin",
        "/bin",
        "/usr/sbin",
        "/sbin",
    ] {
        push(PathBuf::from(sys));
    }

    dirs
}

#[cfg(unix)]
fn is_allowed_login_shell(shell: &str) -> bool {
    let trimmed = shell.trim();
    if trimmed.is_empty() || !Path::new(trimmed).is_absolute() {
        return false;
    }
    if ALLOWED_LOGIN_SHELLS.contains(&trimmed) {
        return true;
    }
    if let Ok(etc_shells) = std::fs::read_to_string("/etc/shells") {
        for line in etc_shells.lines() {
            let entry = line.trim();
            if entry.is_empty() || entry.starts_with('#') {
                continue;
            }
            if entry == trimmed && Path::new(entry).is_absolute() {
                return true;
            }
        }
    }
    false
}

fn extract_sentinel_path(stdout: &str) -> Option<OsString> {
    let start = stdout.rfind(PATH_PROBE_START_SENTINEL)?;
    let after_start = &stdout[start + PATH_PROBE_START_SENTINEL.len()..];
    let end = after_start.find(PATH_PROBE_END_SENTINEL)?;
    let extracted = after_start[..end].trim();
    (!extracted.is_empty()).then(|| OsString::from(extracted))
}

#[cfg(unix)]
fn probe_login_shell_path() -> Option<OsString> {
    let shell = std::env::var("SHELL").unwrap_or_else(|_| "/bin/zsh".to_string());
    if !is_allowed_login_shell(&shell) || !Path::new(&shell).is_file() {
        return None;
    }
    let mut child = std::process::Command::new(&shell)
        .args([
            "-lc",
            "printf '__XQC_PATH_START__%s__XQC_PATH_END__' \"$PATH\"",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let deadline = std::time::Instant::now() + Duration::from_millis(1200);
    loop {
        if let Ok(Some(status)) = child.try_wait() {
            if !status.success() {
                return None;
            }
            let out = child.wait_with_output().ok()?;
            let text = String::from_utf8_lossy(&out.stdout);
            return extract_sentinel_path(&text);
        }
        if std::time::Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return None;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Returns all `PATH` directories (including enriched login-shell and standard macOS/Unix dirs).
pub fn path_dirs() -> Vec<PathBuf> {
    enriched_path_dirs().to_vec()
}

/// Checks whether `path` refers to an existing executable regular file (following symlinks).
fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        (meta.permissions().mode() & 0o111) != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

/// Searches `dirs` in order for an executable matching `binary_name`.
pub fn find_binary_in_dirs(binary_name: &str, dirs: &[PathBuf]) -> Option<PathBuf> {
    if binary_name.is_empty() {
        return None;
    }
    let direct = Path::new(binary_name);
    if direct.components().count() > 1 {
        return is_executable_file(direct).then(|| direct.to_path_buf());
    }

    for dir in dirs {
        if dir.as_os_str().is_empty() {
            continue;
        }
        let candidate = dir.join(binary_name);
        if is_executable_file(&candidate) {
            return Some(candidate);
        }
    }
    None
}

/// Searches the current process `PATH` for `binary_name` in pure Rust without spawning a shell.
pub fn find_binary_in_path(binary_name: &str) -> Option<PathBuf> {
    let dirs = path_dirs();
    find_binary_in_dirs(binary_name, &dirs)
}

/// Non-blocking, pure-Rust `PATH` probe for all 5 first-class coding harnesses:
/// `agy`, `claude`, `codex`, `pi`, and `opencode`.
pub fn discover_providers_fast() -> Vec<ProviderStatus> {
    let dirs = path_dirs();
    discover_providers_in_dirs(&dirs)
}

/// Pure-Rust provider probe against an explicit list of `PATH` directories.
pub fn discover_providers_in_dirs(dirs: &[PathBuf]) -> Vec<ProviderStatus> {
    AgentKind::all_coding_agents()
        .iter()
        .map(|&agent| {
            let binary_name = agent.as_str();
            let found = find_binary_in_dirs(binary_name, dirs);
            ProviderStatus {
                agent,
                binary_name: binary_name.to_string(),
                installed: found.is_some(),
                binary_path: found.map(|p| p.display().to_string()),
                version: None,
                models: Vec::new(),
            }
        })
        .collect()
}

/// Probes `<binary_path> --version` with a strict 2-second timeout.
pub async fn probe_binary_version(binary_path: &str) -> Option<String> {
    let mut cmd = Command::new(binary_path);
    cmd.arg("--version")
        .env("PATH", resolve_enriched_path())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    let output = tokio::time::timeout(VERSION_PROBE_TIMEOUT, cmd.output())
        .await
        .ok()?
        .ok()?;

    let stdout_str = String::from_utf8_lossy(&output.stdout);
    if let Some(line) = first_non_empty_line(&stdout_str) {
        return Some(line);
    }
    let stderr_str = String::from_utf8_lossy(&output.stderr);
    first_non_empty_line(&stderr_str)
}

fn first_non_empty_line(text: &str) -> Option<String> {
    text.lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .map(ToString::to_string)
}

fn effort_sort_rank(slug: &str) -> u8 {
    match slug {
        "low" => 0,
        "medium" => 1,
        "high" => 2,
        "xhigh" => 3,
        "max" => 4,
        _ => 255,
    }
}

fn push_effort_level(levels: &mut Vec<String>, slug: &str) {
    if !levels.iter().any(|l| l == slug) {
        levels.push(slug.to_string());
        levels.sort_by_key(|l| effort_sort_rank(l));
    }
}

/// Parses the tab-separated output of `agy models` into deduplicated base models.
/// Effort-suffixed variants (`-low`, `-medium`, `-high`, `-xhigh`, `-max`) are collapsed into
/// one base model with `supports_effort = true` and exact sorted `effort_levels`.
pub fn parse_agy_models_output(raw: &str) -> Vec<ProviderModelInfo> {
    let mut out: Vec<ProviderModelInfo> = Vec::new();
    let mut index_by_id: HashMap<String, usize> = HashMap::new();

    for line in raw.lines() {
        let trimmed = line.trim();
        let Some((raw_id, raw_label)) = trimmed.split_once('\t') else {
            continue;
        };
        let raw_id = raw_id.trim();
        let raw_label = raw_label.trim();
        if raw_id.is_empty() || raw_label.is_empty() || raw_id.contains(' ') {
            continue;
        }

        let mut base_id = raw_id.to_string();
        let mut base_label = raw_label.to_string();
        let mut effort_slug: Option<&'static str> = None;

        for (id_suffix, label_suffix, slug) in [
            ("-xhigh", " (XHigh)", "xhigh"),
            ("-medium", " (Medium)", "medium"),
            ("-high", " (High)", "high"),
            ("-low", " (Low)", "low"),
            ("-max", " (Max)", "max"),
        ] {
            if let Some(stripped_id) = raw_id.strip_suffix(id_suffix) {
                base_id = stripped_id.to_string();
                base_label = raw_label
                    .strip_suffix(label_suffix)
                    .unwrap_or(raw_label)
                    .trim()
                    .to_string();
                effort_slug = Some(slug);
                break;
            }
        }

        if let Some(&idx) = index_by_id.get(&base_id) {
            let existing = &mut out[idx];
            if let Some(slug) = effort_slug {
                existing.supports_effort = true;
                push_effort_level(&mut existing.effort_levels, slug);
            }
        } else {
            let mut effort_levels = Vec::new();
            if let Some(slug) = effort_slug {
                effort_levels.push(slug.to_string());
            }
            let supports_effort = !effort_levels.is_empty();
            index_by_id.insert(base_id.clone(), out.len());
            out.push(ProviderModelInfo {
                id: base_id,
                label: base_label,
                supports_effort,
                effort_levels,
            });
        }
    }

    out
}

/// Probes `agy models` live (4s timeout) with an in-memory 5-minute TTL cache.
pub async fn probe_agy_models_cached(binary_path: &str) -> Vec<ProviderModelInfo> {
    let cache = AGY_MODELS_CACHE.get_or_init(|| Mutex::new(None));
    if let Ok(guard) = cache.lock()
        && let Some((ts, ref cached)) = *guard
        && ts.elapsed() < MODELS_CACHE_TTL
    {
        return cached.clone();
    }

    let mut cmd = Command::new(binary_path);
    cmd.arg("models")
        .env("PATH", resolve_enriched_path())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    let parsed = match tokio::time::timeout(MODELS_PROBE_TIMEOUT, cmd.output()).await {
        Ok(Ok(output)) if output.status.success() => {
            let stdout_str = String::from_utf8_lossy(&output.stdout);
            parse_agy_models_output(&stdout_str)
        }
        _ => Vec::new(),
    };

    if !parsed.is_empty()
        && let Ok(mut guard) = cache.lock()
    {
        *guard = Some((Instant::now(), parsed.clone()));
    }
    parsed
}

/// Discovers installed coding providers and enriches `agy` with live models from `agy models`.
pub async fn discover_providers_live() -> Vec<ProviderStatus> {
    let mut statuses = tokio::task::spawn_blocking(discover_providers_fast)
        .await
        .unwrap_or_default();
    for status in &mut statuses {
        if status.installed
            && status.agent == AgentKind::Agy
            && let Some(path) = status.binary_path.as_deref()
        {
            status.models = probe_agy_models_cached(path).await;
        }
    }
    statuses
}

/// Discovers installed coding providers and concurrently reads `--version` (2s timeout per binary).
pub async fn discover_providers_with_versions() -> Vec<ProviderStatus> {
    let statuses = tokio::task::spawn_blocking(discover_providers_fast)
        .await
        .unwrap_or_default();
    let futures = statuses.into_iter().map(|mut status| async move {
        if status.installed
            && let Some(path) = status.binary_path.as_deref()
        {
            status.version = probe_binary_version(path).await;
            if status.agent == AgentKind::Agy {
                status.models = probe_agy_models_cached(path).await;
            }
        }
        status
    });
    futures::future::join_all(futures).await
}

/// Parse live `agy usage --json` output into normalized quota windows (`5h`, `weekly`, etc.).
pub fn parse_agy_usage_json(raw: &str) -> Vec<ProviderUsageWindow> {
    let Ok(val) = serde_json::from_str::<serde_json::Value>(raw) else {
        return Vec::new();
    };
    let groups = val
        .get("command")
        .and_then(|c| c.get("data"))
        .and_then(|d| d.get("groups"))
        .or_else(|| val.get("data").and_then(|d| d.get("groups")))
        .or_else(|| val.get("groups"))
        .and_then(|g| g.as_array());
    let Some(groups) = groups else {
        return Vec::new();
    };

    let mut out = Vec::new();
    for group in groups {
        let group_name = group
            .get("name")
            .and_then(|v| v.as_str())
            .unwrap_or("Account")
            .trim()
            .to_string();
        let Some(buckets) = group.get("buckets").and_then(|b| b.as_array()) else {
            continue;
        };
        for bucket in buckets {
            let id = bucket
                .get("id")
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .trim()
                .to_string();
            let window = bucket
                .get("window")
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .trim()
                .to_ascii_lowercase();
            let Some(frac) = bucket.get("remaining_fraction").and_then(|v| v.as_f64()) else {
                continue;
            };
            if window.is_empty() || !frac.is_finite() {
                continue;
            }
            let remaining_pct = (frac * 100.0).clamp(0.0, 100.0) as f32;
            let reset_at = bucket
                .get("reset_time")
                .and_then(|v| v.as_str())
                .filter(|s| !s.trim().is_empty())
                .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
                .map(|dt| dt.with_timezone(&Utc));
            out.push(ProviderUsageWindow {
                id: if id.is_empty() {
                    format!("{group_name}:{window}")
                } else {
                    id
                },
                group: group_name.clone(),
                window,
                remaining_pct,
                reset_at,
            });
        }
    }
    out
}

/// Probe live remaining usage for a provider (cached for 45s, 3s hard timeout).
/// Must be invoked on a blocking thread (`spawn_blocking`) when called from async contexts.
pub fn probe_provider_usage(agent: AgentKind, force_refresh: bool) -> ProviderUsageSnapshot {
    let cache = PROVIDER_USAGE_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if !force_refresh
        && let Ok(guard) = cache.lock()
        && let Some((at, snap)) = guard.get(&agent)
        && at.elapsed() < USAGE_CACHE_TTL
    {
        return snap.clone();
    }

    let now = Utc::now();
    let snap = match agent {
        AgentKind::Agy => {
            if let Some(bin_path) = find_binary_in_path("agy") {
                match run_blocking_capture_with_timeout(
                    &bin_path,
                    &["usage", "--json"],
                    USAGE_PROBE_TIMEOUT,
                ) {
                    Some(raw) => {
                        let windows = parse_agy_usage_json(&raw);
                        ProviderUsageSnapshot {
                            agent,
                            windows,
                            source: "agy usage --json".to_string(),
                            checked_at: now,
                            blocked_reason: None,
                        }
                    }
                    None => ProviderUsageSnapshot {
                        agent,
                        windows: Vec::new(),
                        source: "agy usage unavailable".to_string(),
                        checked_at: now,
                        blocked_reason: None,
                    },
                }
            } else {
                ProviderUsageSnapshot {
                    agent,
                    windows: Vec::new(),
                    source: "agy not installed".to_string(),
                    checked_at: now,
                    blocked_reason: None,
                }
            }
        }
        _ => ProviderUsageSnapshot {
            agent,
            windows: Vec::new(),
            source: "provider-telemetry".to_string(),
            checked_at: now,
            blocked_reason: None,
        },
    };

    if let Ok(mut guard) = cache.lock() {
        guard.insert(agent, (Instant::now(), snap.clone()));
    }
    snap
}

fn run_blocking_capture_with_timeout(
    bin: &Path,
    args: &[&str],
    timeout: Duration,
) -> Option<String> {
    use std::io::Read;
    let mut child = std::process::Command::new(bin)
        .args(args)
        .env("PATH", resolve_enriched_path())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let stdout_handle = child.stdout.take().map(|mut out| {
        std::thread::spawn(move || {
            let mut buf = String::new();
            let _ = out.read_to_string(&mut buf);
            buf
        })
    });
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                let raw = stdout_handle
                    .and_then(|h| h.join().ok())
                    .unwrap_or_default();
                return status.success().then_some(raw);
            }
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    let _ = stdout_handle.map(|h| h.join());
                    return None;
                }
                std::thread::sleep(Duration::from_millis(15));
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = stdout_handle.map(|h| h.join());
                return None;
            }
        }
    }
}

/// Evaluate whether a provider's live remaining usage breaches the user's configured reserve floor.
/// Returns `Some(stop_reason)` if execution must stop, or `None` if allowed.
pub fn evaluate_usage_limit(
    agent: AgentKind,
    limit: &ProviderUsageLimit,
    windows: &[ProviderUsageWindow],
    model_hint: Option<&str>,
) -> Option<String> {
    if !limit.enabled || windows.is_empty() {
        return None;
    }
    let limit = limit.sanitized();
    let hint_lower = model_hint
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_ascii_lowercase);

    let matching_group: Vec<&ProviderUsageWindow> = if let Some(ref hint) = hint_lower {
        let filtered: Vec<&ProviderUsageWindow> = windows
            .iter()
            .filter(|w| {
                let g = w.group.to_ascii_lowercase();
                let id = w.id.to_ascii_lowercase();
                if hint.contains("claude")
                    || hint.contains("gpt")
                    || hint.contains("sonnet")
                    || hint.contains("opus")
                {
                    g.contains("claude") || g.contains("gpt") || id.starts_with("3p")
                } else if hint.contains("gemini") || hint.contains("orchestrator") {
                    g.contains("gemini") || id.starts_with("gemini")
                } else {
                    true
                }
            })
            .collect();
        if filtered.is_empty() {
            windows.iter().collect()
        } else {
            filtered
        }
    } else {
        windows.iter().collect()
    };

    let checks: [(&str, Option<u8>); 2] = [
        ("5h", limit.min_remaining_5h_pct),
        ("weekly", limit.min_remaining_weekly_pct),
    ];

    for (window_key, floor_opt) in checks {
        let Some(floor) = floor_opt else {
            continue;
        };
        if floor == 0 {
            continue;
        }
        let worst = matching_group
            .iter()
            .copied()
            .filter(|w| w.window.eq_ignore_ascii_case(window_key))
            .min_by(|a, b| a.remaining_pct.total_cmp(&b.remaining_pct));
        if let Some(bucket) = worst
            && bucket.remaining_pct < f32::from(floor)
        {
            let reset_note = bucket
                .reset_at
                .map(|dt| format!(" (resets at {})", dt.to_rfc3339()))
                .unwrap_or_default();
            return Some(format!(
                "Usage limit reached for {} ({}): {} remaining {:.1}% is below configured {}% floor{}",
                agent.display_name(),
                bucket.group,
                bucket.window,
                bucket.remaining_pct,
                floor,
                reset_note
            ));
        }
    }

    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;

    fn make_fake_bin(dir: &Path, name: &str, executable: bool) -> PathBuf {
        let path = dir.join(name);
        fs::write(&path, "#!/bin/sh\necho \"${0##*/} 1.2.3\"\n").unwrap();
        #[cfg(unix)]
        {
            let mode = if executable { 0o755 } else { 0o644 };
            fs::set_permissions(&path, fs::Permissions::from_mode(mode)).unwrap();
        }
        path
    }

    #[test]
    fn discover_providers_fast_returns_all_five_coding_harnesses() {
        let statuses = discover_providers_fast();
        assert_eq!(statuses.len(), 5);
        let kinds: Vec<AgentKind> = statuses.iter().map(|s| s.agent).collect();
        assert_eq!(
            kinds,
            vec![
                AgentKind::Agy,
                AgentKind::Claude,
                AgentKind::Codex,
                AgentKind::Pi,
                AgentKind::OpenCode,
            ]
        );
        for s in &statuses {
            assert_eq!(s.binary_name, s.agent.as_str());
            assert!(
                s.version.is_none(),
                "fast discovery must not spawn --version"
            );
        }
    }

    #[test]
    fn discover_providers_in_dirs_respects_executable_bit_and_order() {
        let dir1 = tempfile::tempdir().unwrap();
        let dir2 = tempfile::tempdir().unwrap();

        let claude_path = make_fake_bin(dir1.path(), "claude", true);
        let agy_path = make_fake_bin(dir2.path(), "agy", true);
        // Non-executable codex should be ignored on unix.
        let _non_exec_codex = make_fake_bin(dir1.path(), "codex", false);
        let codex_exec_path = make_fake_bin(dir2.path(), "codex", true);

        let statuses =
            discover_providers_in_dirs(&[dir1.path().to_path_buf(), dir2.path().to_path_buf()]);
        assert_eq!(statuses.len(), 5);

        let agy = statuses.iter().find(|s| s.agent == AgentKind::Agy).unwrap();
        assert!(agy.installed);
        assert_eq!(agy.binary_path.as_deref(), Some(agy_path.to_str().unwrap()));

        let claude = statuses
            .iter()
            .find(|s| s.agent == AgentKind::Claude)
            .unwrap();
        assert!(claude.installed);
        assert_eq!(
            claude.binary_path.as_deref(),
            Some(claude_path.to_str().unwrap())
        );

        let codex = statuses
            .iter()
            .find(|s| s.agent == AgentKind::Codex)
            .unwrap();
        assert!(codex.installed);
        assert_eq!(
            codex.binary_path.as_deref(),
            Some(codex_exec_path.to_str().unwrap())
        );

        let pi = statuses.iter().find(|s| s.agent == AgentKind::Pi).unwrap();
        assert!(!pi.installed);
        assert!(pi.binary_path.is_none());

        let opencode = statuses
            .iter()
            .find(|s| s.agent == AgentKind::OpenCode)
            .unwrap();
        assert!(!opencode.installed);
    }

    #[tokio::test]
    async fn probe_binary_version_reads_first_line() {
        let dir = tempfile::tempdir().unwrap();
        let bin = make_fake_bin(dir.path(), "agy", true);
        let version = probe_binary_version(bin.to_str().unwrap()).await;
        assert_eq!(version.as_deref(), Some("agy 1.2.3"));
    }

    #[test]
    fn enriched_path_excludes_relative_and_dot_directories() {
        let mut seen = HashSet::new();
        let mut dirs = Vec::new();
        push_absolute_path_entries(
            std::ffi::OsStr::new(".:./bin:relative/dir:/usr/local/bin::/usr/bin"),
            &mut seen,
            &mut dirs,
        );
        assert_eq!(
            dirs,
            vec![PathBuf::from("/usr/local/bin"), PathBuf::from("/usr/bin")]
        );
        assert!(
            enriched_path_dirs().iter().all(|p| p.is_absolute()),
            "all enriched PATH directories must be absolute"
        );
    }

    #[test]
    fn enriched_path_dirs_prepends_current_exe_parent_dir() {
        let exe_dir = std::env::current_exe()
            .expect("current_exe should resolve")
            .parent()
            .expect("current_exe should have parent directory")
            .to_path_buf();
        let dirs = enriched_path_dirs();
        assert!(
            dirs.contains(&exe_dir),
            "enriched_path_dirs() must include current_exe parent dir {}",
            exe_dir.display()
        );
        assert_eq!(
            dirs.first(),
            Some(&exe_dir),
            "current_exe parent dir must be prepended first in enriched_path_dirs()"
        );
        let joined = resolve_enriched_path();
        let parsed: Vec<PathBuf> = std::env::split_paths(&joined).collect();
        assert_eq!(parsed.first(), Some(&exe_dir));
    }

    #[test]
    fn sentinel_path_extraction_ignores_shell_banner_noise() {
        let noisy = "Welcome to zsh!\nMOTD: update available\n__XQC_PATH_START__/opt/homebrew/bin:/usr/bin__XQC_PATH_END__\nbye\n";
        assert_eq!(
            extract_sentinel_path(noisy),
            Some(OsString::from("/opt/homebrew/bin:/usr/bin"))
        );
        assert_eq!(extract_sentinel_path("no sentinels here"), None);
    }

    #[cfg(unix)]
    #[test]
    fn login_shell_allowlist_rejects_untrusted_shell_paths() {
        assert!(is_allowed_login_shell("/bin/zsh"));
        assert!(is_allowed_login_shell("/bin/sh"));
        assert!(!is_allowed_login_shell(""));
        assert!(!is_allowed_login_shell("zsh"));
        assert!(!is_allowed_login_shell("./evil-shell"));
        assert!(!is_allowed_login_shell("/tmp/evil-shell"));
    }

    #[test]
    fn parses_live_agy_models_tsv_and_collapses_effort_suffixes() {
        let sample = "\
Fetching available models...
gemini-4-neon-high\tGemini Neon (High)
gemini-4-neon-xhigh\tGemini Neon (XHigh)
gemini-4-neon-low\tGemini Neon (Low)
gemini-helium-high\tGemini Helium (High)
gemini-helium-xhigh\tGemini Helium (XHigh)
gemini-helium-medium\tGemini Helium (Medium)
gemini-helium-low\tGemini Helium (Low)
gemini-pro-orchestrator-neon\tOrchestrator (Neon)
claude-opus-5-5-medium\tClaude Opus 5.5 (Medium)
claude-opus-5-5-high\tClaude Opus 5.5 (High)
claude-opus-5-5-low\tClaude Opus 5.5 (Low)
future-max-model-max\tFuture Max Model (Max)
future-max-model-low\tFuture Max Model (Low)
future-max-model-max\tFuture Max Model (Max)
";
        let parsed = parse_agy_models_output(sample);
        assert_eq!(parsed.len(), 5);

        assert_eq!(parsed[0].id, "gemini-4-neon");
        assert_eq!(parsed[0].label, "Gemini Neon");
        assert!(parsed[0].supports_effort);
        assert_eq!(parsed[0].effort_levels, vec!["low", "high", "xhigh"]);

        assert_eq!(parsed[1].id, "gemini-helium");
        assert_eq!(parsed[1].label, "Gemini Helium");
        assert!(parsed[1].supports_effort);
        assert_eq!(
            parsed[1].effort_levels,
            vec!["low", "medium", "high", "xhigh"]
        );

        assert_eq!(parsed[2].id, "gemini-pro-orchestrator-neon");
        assert_eq!(parsed[2].label, "Orchestrator (Neon)");
        assert!(!parsed[2].supports_effort);
        assert!(parsed[2].effort_levels.is_empty());

        assert_eq!(parsed[3].id, "claude-opus-5-5");
        assert_eq!(parsed[3].label, "Claude Opus 5.5");
        assert!(parsed[3].supports_effort);
        assert_eq!(parsed[3].effort_levels, vec!["low", "medium", "high"]);

        assert_eq!(parsed[4].id, "future-max-model");
        assert_eq!(parsed[4].label, "Future Max Model");
        assert!(parsed[4].supports_effort);
        assert_eq!(parsed[4].effort_levels, vec!["low", "max"]);
    }

    #[test]
    fn provider_model_info_deserializes_without_effort_levels_field() {
        let legacy_json =
            r#"{"id":"gemini-helium","label":"Gemini Helium","supports_effort":true}"#;
        let info: ProviderModelInfo = serde_json::from_str(legacy_json).unwrap();
        assert_eq!(info.id, "gemini-helium");
        assert!(info.supports_effort);
        assert!(info.effort_levels.is_empty());
        let reencoded = serde_json::to_string(&info).unwrap();
        assert!(!reencoded.contains("effort_levels"));
    }

    #[test]
    fn parses_live_agy_usage_json_and_enforces_reserve_floor_by_group() {
        let sample = r#"{
            "status": "SUCCESS",
            "command": {
                "name": "usage",
                "data": {
                    "groups": [
                        {
                            "name": "Gemini Models",
                            "buckets": [
                                {"id": "gemini-weekly", "window": "weekly", "remaining_fraction": 0.0148, "reset_time": "2026-12-20T06:59:07Z"},
                                {"id": "gemini-5h", "window": "5h", "remaining_fraction": 0.452, "reset_time": "2026-12-14T16:08:49Z"}
                            ]
                        },
                        {
                            "name": "Claude and GPT models",
                            "buckets": [
                                {"id": "3p-weekly", "window": "weekly", "remaining_fraction": 0.14, "reset_time": "2026-12-20T06:19:07Z"},
                                {"id": "3p-5h", "window": "5h", "remaining_fraction": 1.0}
                            ]
                        }
                    ]
                }
            }
        }"#;
        let windows = parse_agy_usage_json(sample);
        assert_eq!(windows.len(), 4);

        let limit = ProviderUsageLimit {
            enabled: true,
            min_remaining_5h_pct: Some(50),
            min_remaining_weekly_pct: None,
        };
        // Gemini 5h is 45.2% < 50% -> must STOP.
        let blocked = evaluate_usage_limit(AgentKind::Agy, &limit, &windows, Some("gemini-4-neon"));
        assert!(blocked.as_deref().unwrap_or("").contains("45.2%"));
        assert!(blocked.as_deref().unwrap_or("").contains("50%"));

        // Claude/GPT 3p group 5h is 100% >= 50% -> allowed when explicitly targeting Claude model.
        let allowed_3p =
            evaluate_usage_limit(AgentKind::Agy, &limit, &windows, Some("claude-opus-5-5"));
        assert!(allowed_3p.is_none());

        // Disabled guard allows regardless of remaining quota.
        let disabled = ProviderUsageLimit {
            enabled: false,
            min_remaining_5h_pct: Some(90),
            min_remaining_weekly_pct: Some(90),
        };
        assert!(
            evaluate_usage_limit(AgentKind::Agy, &disabled, &windows, Some("gemini-4-neon"))
                .is_none()
        );
    }
}
