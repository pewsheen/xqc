use crate::client::XqClient;
use crate::mcp::{DaemonBackend, DaemonTarget};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::time::Duration;
use xqcode_proto::{DaemonRequest, DaemonStatusInfo, OneForAllConfig, ProviderStatus};

const DAEMON_RPC_TIMEOUT: Duration = Duration::from_secs(3);
const WORKSPACE_CHECK_TIMEOUT: Duration = Duration::from_secs(2);

const CODING_AGENT_CLIS: [(&str, &str); 5] = [
    ("agy", "agy"),
    ("claude", "claude"),
    ("codex", "codex"),
    ("pi", "pi"),
    ("opencode", "opencode"),
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckStatus {
    Ok,
    Warn,
    Fail,
}

impl CheckStatus {
    pub fn badge(self) -> &'static str {
        match self {
            Self::Ok => "[OK]",
            Self::Warn => "[WARN]",
            Self::Fail => "[FAIL]",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DoctorCheck {
    pub name: String,
    pub status: CheckStatus,
    pub summary: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DaemonHealth {
    pub reachable: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub uptime_secs: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub socket_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub socket_mode: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub socket_permissions_ok: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub artifact_server_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProviderHealth {
    pub agent: String,
    pub binary: String,
    pub installed: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BinaryProbe {
    pub name: String,
    pub found: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    pub in_exe_dir: bool,
    pub on_path: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BinaryHealth {
    pub xqc: BinaryProbe,
    pub xqc_mcp: BinaryProbe,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkspaceHealth {
    pub path: String,
    pub readable: bool,
    pub status: CheckStatus,
    pub message: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DoctorReport {
    pub healthy: bool,
    pub checks: Vec<DoctorCheck>,
    pub daemon: DaemonHealth,
    pub providers: Vec<ProviderHealth>,
    pub binaries: BinaryHealth,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub one_for_all: Option<OneForAllConfig>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub projects_count: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub threads_count: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub memories_count: Option<usize>,
    pub workspace: WorkspaceHealth,
}

impl DoctorReport {
    pub fn render_human(&self) -> String {
        let mut out = String::new();
        out.push_str("xQcode Doctor\n");
        out.push_str("-------------\n");
        for check in &self.checks {
            out.push_str(&format!(
                "{:<6} {}: {}\n",
                check.status.badge(),
                check.name,
                check.summary
            ));
            if let Some(detail) = &check.detail {
                out.push_str(&format!("       {detail}\n"));
            }
        }

        let ok_count = self
            .checks
            .iter()
            .filter(|c| c.status == CheckStatus::Ok)
            .count();
        let warn_count = self
            .checks
            .iter()
            .filter(|c| c.status == CheckStatus::Warn)
            .count();
        let fail_count = self
            .checks
            .iter()
            .filter(|c| c.status == CheckStatus::Fail)
            .count();
        let overall = if self.healthy { "HEALTHY" } else { "UNHEALTHY" };
        out.push_str(&format!(
            "\nOverall: {overall} ({ok_count} ok, {warn_count} warn, {fail_count} fail)\n"
        ));
        out
    }
}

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
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

pub fn find_binary_on_path(binary_name: &str) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    let exe_name = if cfg!(windows) {
        format!("{binary_name}.exe")
    } else {
        binary_name.to_string()
    };
    for dir in std::env::split_paths(&path_var) {
        if dir.as_os_str().is_empty() {
            continue;
        }
        let candidate = dir.join(&exe_name);
        if is_executable_file(&candidate) {
            return Some(candidate);
        }
    }
    None
}

pub fn probe_companion_binary(name: &str) -> BinaryProbe {
    let exe_name = if cfg!(windows) {
        format!("{name}.exe")
    } else {
        name.to_string()
    };

    let sibling = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(|dir| dir.join(&exe_name)))
        .filter(|candidate| is_executable_file(candidate));

    let path_hit = find_binary_on_path(name);
    let in_exe_dir = sibling.is_some();
    let on_path = path_hit.is_some();
    let resolved = sibling.or(path_hit);

    BinaryProbe {
        name: name.to_string(),
        found: in_exe_dir || on_path,
        path: resolved.map(|p| p.display().to_string()),
        in_exe_dir,
        on_path,
    }
}

pub fn probe_binary_health() -> BinaryHealth {
    BinaryHealth {
        xqc: probe_companion_binary("xqc"),
        xqc_mcp: probe_companion_binary("xqc-mcp"),
    }
}

pub fn probe_coding_agent_clis(daemon_providers: Option<&[ProviderStatus]>) -> Vec<ProviderHealth> {
    CODING_AGENT_CLIS
        .iter()
        .map(|(agent_id, bin_name)| {
            if let Some(provider) = daemon_providers
                .and_then(|list| list.iter().find(|p| p.agent.as_str() == *agent_id))
                && provider.installed
            {
                return ProviderHealth {
                    agent: (*agent_id).to_string(),
                    binary: provider.binary_name.clone(),
                    installed: true,
                    path: provider.binary_path.clone(),
                    version: provider.version.clone(),
                };
            }

            let local_hit = find_binary_on_path(bin_name);
            ProviderHealth {
                agent: (*agent_id).to_string(),
                binary: (*bin_name).to_string(),
                installed: local_hit.is_some(),
                path: local_hit.map(|p| p.display().to_string()),
                version: None,
            }
        })
        .collect()
}

#[derive(Debug, Clone)]
struct SocketInspection {
    exists: bool,
    mode_octal: Option<String>,
    is_0600: Option<bool>,
    error: Option<String>,
}

fn inspect_socket_permissions(path: &Path) -> SocketInspection {
    match std::fs::symlink_metadata(path) {
        Ok(meta) => {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let mode = meta.permissions().mode() & 0o777;
                SocketInspection {
                    exists: true,
                    mode_octal: Some(format!("{mode:04o}")),
                    is_0600: Some(mode == 0o600),
                    error: None,
                }
            }
            #[cfg(not(unix))]
            {
                let _ = meta;
                SocketInspection {
                    exists: true,
                    mode_octal: None,
                    is_0600: Some(true),
                    error: None,
                }
            }
        }
        Err(err) if err.kind() == ErrorKind::NotFound => SocketInspection {
            exists: false,
            mode_octal: None,
            is_0600: None,
            error: Some("socket file does not exist".to_string()),
        },
        Err(err) => SocketInspection {
            exists: false,
            mode_octal: None,
            is_0600: None,
            error: Some(err.to_string()),
        },
    }
}

pub async fn check_workspace_readability(workspace: PathBuf) -> WorkspaceHealth {
    let display_path = workspace.display().to_string();
    let check_path = workspace.clone();

    let result = tokio::time::timeout(
        WORKSPACE_CHECK_TIMEOUT,
        tokio::task::spawn_blocking(move || -> (bool, CheckStatus, String) {
            let meta = match std::fs::metadata(&check_path) {
                Ok(m) => m,
                Err(err) if err.kind() == ErrorKind::NotFound => {
                    return (
                        false,
                        CheckStatus::Warn,
                        "workspace path does not exist".to_string(),
                    );
                }
                Err(err) if err.kind() == ErrorKind::PermissionDenied => {
                    return (
                        false,
                        CheckStatus::Warn,
                        "permission denied (macOS TCC or filesystem ACL may be blocking access)"
                            .to_string(),
                    );
                }
                Err(err) => {
                    return (
                        false,
                        CheckStatus::Warn,
                        format!("failed to inspect workspace: {err}"),
                    );
                }
            };

            if !meta.is_dir() {
                return (
                    false,
                    CheckStatus::Warn,
                    "workspace path is not a directory".to_string(),
                );
            }

            match std::fs::read_dir(&check_path) {
                Ok(mut iter) => match iter.next() {
                    Some(Err(err)) if err.kind() == ErrorKind::PermissionDenied => (
                        false,
                        CheckStatus::Warn,
                        "directory entries unreadable (permission denied / macOS TCC)".to_string(),
                    ),
                    Some(Err(err)) => (
                        false,
                        CheckStatus::Warn,
                        format!("error reading workspace directory: {err}"),
                    ),
                    _ => (true, CheckStatus::Ok, "readable".to_string()),
                },
                Err(err) if err.kind() == ErrorKind::PermissionDenied => (
                    false,
                    CheckStatus::Warn,
                    "directory unreadable (permission denied / macOS TCC)".to_string(),
                ),
                Err(err) => (
                    false,
                    CheckStatus::Warn,
                    format!("failed to read workspace directory: {err}"),
                ),
            }
        }),
    )
    .await;

    match result {
        Ok(Ok((readable, status, message))) => WorkspaceHealth {
            path: display_path,
            readable,
            status,
            message,
        },
        Ok(Err(err)) => WorkspaceHealth {
            path: display_path,
            readable: false,
            status: CheckStatus::Warn,
            message: format!("workspace readability probe failed: {err}"),
        },
        Err(_) => WorkspaceHealth {
            path: display_path,
            readable: false,
            status: CheckStatus::Warn,
            message: format!(
                "timed out after {}s (possible macOS TCC prompt or slow mount)",
                WORKSPACE_CHECK_TIMEOUT.as_secs()
            ),
        },
    }
}

fn count_list_items(data: &Value, key: &str) -> Option<usize> {
    if let Some(arr) = data.as_array() {
        return Some(arr.len());
    }
    data.get(key).and_then(Value::as_array).map(Vec::len)
}

fn decode_daemon_status(data: &Value) -> Option<DaemonStatusInfo> {
    serde_json::from_value::<DaemonStatusInfo>(data.clone())
        .ok()
        .or_else(|| {
            data.get("status")
                .and_then(|v| serde_json::from_value(v.clone()).ok())
        })
}

fn decode_one_for_all(data: &Value) -> Option<OneForAllConfig> {
    serde_json::from_value::<OneForAllConfig>(data.clone())
        .ok()
        .or_else(|| {
            data.get("config")
                .and_then(|v| serde_json::from_value(v.clone()).ok())
        })
}

fn format_binary_location(probe: &BinaryProbe) -> String {
    if !probe.found {
        return format!("{} (missing)", probe.name);
    }
    let where_found = match (probe.in_exe_dir, probe.on_path) {
        (true, true) => "exe dir + PATH",
        (true, false) => "exe dir",
        (false, true) => "PATH",
        (false, false) => "found",
    };
    format!("{} ({where_found})", probe.name)
}

struct CommonCheckInputs<'a> {
    providers: &'a [ProviderHealth],
    binaries: &'a BinaryHealth,
    one_for_all: &'a Option<OneForAllConfig>,
    projects_count: Option<usize>,
    threads_count: Option<usize>,
    memories_count: Option<usize>,
    daemon_reachable: bool,
    workspace: &'a WorkspaceHealth,
}

fn append_common_checks(checks: &mut Vec<DoctorCheck>, input: &CommonCheckInputs<'_>) {
    let providers = input.providers;
    let binaries = input.binaries;
    let one_for_all = input.one_for_all;
    let projects_count = input.projects_count;
    let threads_count = input.threads_count;
    let memories_count = input.memories_count;
    let daemon_reachable = input.daemon_reachable;
    let workspace = input.workspace;
    let installed: Vec<&str> = providers
        .iter()
        .filter(|p| p.installed)
        .map(|p| p.agent.as_str())
        .collect();
    let missing: Vec<&str> = providers
        .iter()
        .filter(|p| !p.installed)
        .map(|p| p.agent.as_str())
        .collect();
    let provider_status = if installed.is_empty() {
        CheckStatus::Warn
    } else {
        CheckStatus::Ok
    };
    let provider_summary = if missing.is_empty() {
        format!(
            "{}/{} installed ({})",
            installed.len(),
            providers.len(),
            installed.join(", ")
        )
    } else if installed.is_empty() {
        format!(
            "0/{} installed (missing: {})",
            providers.len(),
            missing.join(", ")
        )
    } else {
        format!(
            "{}/{} installed ({}; missing: {})",
            installed.len(),
            providers.len(),
            installed.join(", "),
            missing.join(", ")
        )
    };
    checks.push(DoctorCheck {
        name: "Coding agent CLIs".to_string(),
        status: provider_status,
        summary: provider_summary,
        detail: None,
    });

    let bin_status = if binaries.xqc.found && binaries.xqc_mcp.found {
        CheckStatus::Ok
    } else {
        CheckStatus::Warn
    };
    checks.push(DoctorCheck {
        name: "xQcode binaries".to_string(),
        status: bin_status,
        summary: format!(
            "{}, {}",
            format_binary_location(&binaries.xqc),
            format_binary_location(&binaries.xqc_mcp)
        ),
        detail: None,
    });

    if !daemon_reachable {
        checks.push(DoctorCheck {
            name: "One-for-All & state".to_string(),
            status: CheckStatus::Warn,
            summary: "unavailable (daemon offline)".to_string(),
            detail: None,
        });
    } else {
        let ofa_text = match one_for_all {
            Some(cfg) => format!(
                "{} (mcp={} skills={} memory={})",
                if cfg.enabled { "ON" } else { "OFF" },
                if cfg.share_mcp { "yes" } else { "no" },
                if cfg.share_skills { "yes" } else { "no" },
                if cfg.share_memory { "yes" } else { "no" },
            ),
            None => "unknown".to_string(),
        };
        let state_status = if one_for_all.is_some()
            && projects_count.is_some()
            && threads_count.is_some()
            && memories_count.is_some()
        {
            CheckStatus::Ok
        } else {
            CheckStatus::Warn
        };
        checks.push(DoctorCheck {
            name: "One-for-All & state".to_string(),
            status: state_status,
            summary: format!(
                "{ofa_text} | projects={} threads={} memories={}",
                projects_count
                    .map(|n| n.to_string())
                    .unwrap_or_else(|| "?".to_string()),
                threads_count
                    .map(|n| n.to_string())
                    .unwrap_or_else(|| "?".to_string()),
                memories_count
                    .map(|n| n.to_string())
                    .unwrap_or_else(|| "?".to_string()),
            ),
            detail: None,
        });
    }

    checks.push(DoctorCheck {
        name: "Workspace readability".to_string(),
        status: workspace.status,
        summary: format!("{} ({})", workspace.message, workspace.path),
        detail: None,
    });
}

fn append_socket_check(
    checks: &mut Vec<DoctorCheck>,
    daemon: &mut DaemonHealth,
    socket_path: Option<&Path>,
    is_remote_ssh: bool,
) {
    if is_remote_ssh {
        checks.push(DoctorCheck {
            name: "Socket permissions".to_string(),
            status: CheckStatus::Ok,
            summary: "remote SSH transport (local socket check skipped)".to_string(),
            detail: None,
        });
        return;
    }

    let Some(path) = socket_path else {
        return;
    };
    let path_str = path.display().to_string();
    daemon.socket_path.get_or_insert_with(|| path_str.clone());

    let inspection = inspect_socket_permissions(path);
    daemon.socket_mode = inspection.mode_octal.clone();
    daemon.socket_permissions_ok = inspection.is_0600;

    if !inspection.exists {
        let status = if daemon.reachable {
            CheckStatus::Warn
        } else {
            CheckStatus::Fail
        };
        let reason = inspection
            .error
            .unwrap_or_else(|| "socket not found".to_string());
        checks.push(DoctorCheck {
            name: "Socket permissions".to_string(),
            status,
            summary: format!("{reason} ({path_str})"),
            detail: None,
        });
        return;
    }

    match (inspection.is_0600, inspection.mode_octal) {
        (Some(true), Some(mode)) => checks.push(DoctorCheck {
            name: "Socket permissions".to_string(),
            status: CheckStatus::Ok,
            summary: format!("{mode} ({path_str})"),
            detail: None,
        }),
        (Some(false), Some(mode)) => checks.push(DoctorCheck {
            name: "Socket permissions".to_string(),
            status: CheckStatus::Warn,
            summary: format!("{mode} (expected 0600) at {path_str}"),
            detail: None,
        }),
        _ => checks.push(DoctorCheck {
            name: "Socket permissions".to_string(),
            status: CheckStatus::Ok,
            summary: format!("present ({path_str})"),
            detail: None,
        }),
    }
}

/// Runs the full diagnostic report against an already-available `DaemonBackend`
/// (used by both `xqc doctor` and the `xqcode_doctor` MCP tool).
pub async fn run_doctor_with_backend<B: DaemonBackend>(
    backend: &mut B,
    local_socket_hint: Option<&Path>,
    is_remote_ssh: bool,
    workspace: PathBuf,
) -> DoctorReport {
    let mut checks = Vec::new();
    let mut daemon = DaemonHealth {
        socket_path: local_socket_hint.map(|p| p.display().to_string()),
        ..Default::default()
    };

    let ping_res =
        tokio::time::timeout(DAEMON_RPC_TIMEOUT, backend.call(DaemonRequest::Ping)).await;
    let mut daemon_providers: Option<Vec<ProviderStatus>> = None;

    match ping_res {
        Ok(Ok(_)) => {
            let status_res = tokio::time::timeout(
                DAEMON_RPC_TIMEOUT,
                backend.call(DaemonRequest::DaemonStatus),
            )
            .await;
            match status_res {
                Ok(Ok(val)) => {
                    daemon.reachable = true;
                    if let Some(info) = decode_daemon_status(&val) {
                        daemon.version = Some(info.version.clone());
                        daemon.pid = Some(info.pid);
                        daemon.uptime_secs = Some(info.uptime_secs);
                        if !info.socket_path.trim().is_empty() {
                            daemon.socket_path = Some(info.socket_path.clone());
                        }
                        daemon.artifact_server_url = info.artifact_server_url.clone();
                        daemon_providers = Some(info.providers);
                        checks.push(DoctorCheck {
                            name: "Daemon connectivity".to_string(),
                            status: CheckStatus::Ok,
                            summary: format!(
                                "xqcd v{} (pid {}, uptime {}s)",
                                info.version, info.pid, info.uptime_secs
                            ),
                            detail: None,
                        });
                    } else {
                        checks.push(DoctorCheck {
                            name: "Daemon connectivity".to_string(),
                            status: CheckStatus::Ok,
                            summary: "connected (Ping + DaemonStatus responded)".to_string(),
                            detail: None,
                        });
                    }
                }
                Ok(Err(err)) => {
                    daemon.reachable = false;
                    daemon.error = Some(err.to_string());
                    checks.push(DoctorCheck {
                        name: "Daemon connectivity".to_string(),
                        status: CheckStatus::Fail,
                        summary: format!("Ping succeeded but DaemonStatus failed: {err}"),
                        detail: None,
                    });
                }
                Err(_) => {
                    daemon.reachable = false;
                    daemon.error = Some("DaemonStatus timed out".to_string());
                    checks.push(DoctorCheck {
                        name: "Daemon connectivity".to_string(),
                        status: CheckStatus::Fail,
                        summary: format!(
                            "DaemonStatus timed out after {}s",
                            DAEMON_RPC_TIMEOUT.as_secs()
                        ),
                        detail: None,
                    });
                }
            }
        }
        Ok(Err(err)) => {
            daemon.reachable = false;
            daemon.error = Some(err.to_string());
            checks.push(DoctorCheck {
                name: "Daemon connectivity".to_string(),
                status: CheckStatus::Fail,
                summary: format!("unreachable ({err})"),
                detail: Some("Run `xqc daemon start` to launch the local daemon.".to_string()),
            });
        }
        Err(_) => {
            daemon.reachable = false;
            daemon.error = Some("Ping timed out".to_string());
            checks.push(DoctorCheck {
                name: "Daemon connectivity".to_string(),
                status: CheckStatus::Fail,
                summary: format!("Ping timed out after {}s", DAEMON_RPC_TIMEOUT.as_secs()),
                detail: Some("Check if `xqcd` is wedged or restart it.".to_string()),
            });
        }
    }

    let resolved_socket: Option<PathBuf> = local_socket_hint
        .map(Path::to_path_buf)
        .or_else(|| daemon.socket_path.as_deref().map(PathBuf::from));
    append_socket_check(
        &mut checks,
        &mut daemon,
        resolved_socket.as_deref(),
        is_remote_ssh,
    );

    let mut one_for_all = None;
    let mut projects_count = None;
    let mut threads_count = None;
    let mut memories_count = None;

    if daemon.reachable {
        if let Ok(Ok(val)) = tokio::time::timeout(
            DAEMON_RPC_TIMEOUT,
            backend.call(DaemonRequest::GetOneForAllConfig),
        )
        .await
        {
            one_for_all = decode_one_for_all(&val);
        }

        if let Ok(Ok(val)) = tokio::time::timeout(
            DAEMON_RPC_TIMEOUT,
            backend.call(DaemonRequest::ListProjects),
        )
        .await
        {
            projects_count = count_list_items(&val, "projects");
        }

        if let Ok(Ok(val)) = tokio::time::timeout(
            DAEMON_RPC_TIMEOUT,
            backend.call(DaemonRequest::ListSessions),
        )
        .await
        {
            threads_count = count_list_items(&val, "sessions");
        }

        if let Ok(Ok(val)) = tokio::time::timeout(
            DAEMON_RPC_TIMEOUT,
            backend.call(DaemonRequest::ListMemories {
                query: None,
                workspace_path: None,
                limit: None,
            }),
        )
        .await
        {
            memories_count = count_list_items(&val, "memories");
        }
    }

    let providers = probe_coding_agent_clis(daemon_providers.as_deref());
    let binaries = probe_binary_health();
    let workspace_health = check_workspace_readability(workspace).await;

    append_common_checks(
        &mut checks,
        &CommonCheckInputs {
            providers: &providers,
            binaries: &binaries,
            one_for_all: &one_for_all,
            projects_count,
            threads_count,
            memories_count,
            daemon_reachable: daemon.reachable,
            workspace: &workspace_health,
        },
    );

    let healthy = checks.iter().all(|c| c.status != CheckStatus::Fail);

    DoctorReport {
        healthy,
        checks,
        daemon,
        providers,
        binaries,
        one_for_all,
        projects_count,
        threads_count,
        memories_count,
        workspace: workspace_health,
    }
}

/// Connects to a live `DaemonTarget` (or gracefully reports connection failure) and runs `xqc doctor`.
pub async fn run_doctor(target: &DaemonTarget, workspace: PathBuf) -> DoctorReport {
    let (local_socket, is_remote_ssh) = match target {
        DaemonTarget::Unix(path) => (Some(path.as_path()), false),
        DaemonTarget::Ssh(_) => (None, true),
    };

    let connect_res = match target {
        DaemonTarget::Unix(path) => {
            tokio::time::timeout(DAEMON_RPC_TIMEOUT, XqClient::connect_unix(path)).await
        }
        DaemonTarget::Ssh(ssh_target) => {
            tokio::time::timeout(DAEMON_RPC_TIMEOUT, XqClient::connect_ssh(ssh_target)).await
        }
    };

    match connect_res {
        Ok(Ok(mut client)) => {
            run_doctor_with_backend(&mut client, local_socket, is_remote_ssh, workspace).await
        }
        Ok(Err(err)) => {
            build_offline_report(local_socket, is_remote_ssh, err.to_string(), workspace).await
        }
        Err(_) => {
            build_offline_report(
                local_socket,
                is_remote_ssh,
                format!(
                    "connection timed out after {}s",
                    DAEMON_RPC_TIMEOUT.as_secs()
                ),
                workspace,
            )
            .await
        }
    }
}

async fn build_offline_report(
    local_socket: Option<&Path>,
    is_remote_ssh: bool,
    err_msg: String,
    workspace: PathBuf,
) -> DoctorReport {
    let mut checks = Vec::new();
    let mut daemon = DaemonHealth {
        reachable: false,
        socket_path: local_socket.map(|p| p.display().to_string()),
        error: Some(err_msg.clone()),
        ..Default::default()
    };

    checks.push(DoctorCheck {
        name: "Daemon connectivity".to_string(),
        status: CheckStatus::Fail,
        summary: format!("unreachable ({err_msg})"),
        detail: Some("Run `xqc daemon start` to launch the local daemon.".to_string()),
    });

    append_socket_check(&mut checks, &mut daemon, local_socket, is_remote_ssh);

    let providers = probe_coding_agent_clis(None);
    let binaries = probe_binary_health();
    let workspace_health = check_workspace_readability(workspace).await;

    append_common_checks(
        &mut checks,
        &CommonCheckInputs {
            providers: &providers,
            binaries: &binaries,
            one_for_all: &None,
            projects_count: None,
            threads_count: None,
            memories_count: None,
            daemon_reachable: false,
            workspace: &workspace_health,
        },
    );

    let healthy = checks.iter().all(|c| c.status != CheckStatus::Fail);

    DoctorReport {
        healthy,
        checks,
        daemon,
        providers,
        binaries,
        one_for_all: None,
        projects_count: None,
        threads_count: None,
        memories_count: None,
        workspace: workspace_health,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::Result;
    use serde_json::json;
    use std::future::Future;
    use std::pin::Pin;
    use uuid::Uuid;
    use xqcode_proto::AgentKind;

    struct FakeBackend {
        responses: Vec<Result<Value>>,
        recorded: Vec<DaemonRequest>,
    }

    impl FakeBackend {
        fn new(responses: Vec<Result<Value>>) -> Self {
            Self {
                responses,
                recorded: Vec::new(),
            }
        }
    }

    impl DaemonBackend for FakeBackend {
        fn call<'a>(
            &'a mut self,
            req: DaemonRequest,
        ) -> Pin<Box<dyn Future<Output = Result<Value>> + Send + 'a>> {
            self.recorded.push(req);
            let resp = if self.responses.is_empty() {
                Ok(json!({}))
            } else {
                self.responses.remove(0)
            };
            Box::pin(async move { resp })
        }
    }

    #[tokio::test]
    async fn doctor_reports_healthy_when_daemon_socket_and_workspace_are_ok() {
        let short = &Uuid::now_v7().to_string()[..8];
        let tmp_dir = std::env::temp_dir().join(format!("xqc_doc_ok_{short}"));
        std::fs::create_dir_all(&tmp_dir).unwrap();
        let sock_file = tmp_dir.join("xqcd.sock");
        std::fs::write(&sock_file, b"").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&sock_file, std::fs::Permissions::from_mode(0o600)).unwrap();
        }

        let status = DaemonStatusInfo {
            version: "0.1.0".to_string(),
            protocol_version: xqcode_proto::DAEMON_PROTOCOL_VERSION,
            pid: 4242,
            socket_path: sock_file.display().to_string(),
            artifact_server_url: Some("http://127.0.0.1:9999".to_string()),
            active_sessions: 2,
            active_swarms: 0,
            uptime_secs: 120,
            providers: vec![ProviderStatus {
                agent: AgentKind::Claude,
                installed: true,
                binary_name: "claude".to_string(),
                binary_path: Some("/usr/local/bin/claude".to_string()),
                version: Some("1.0.0".to_string()),
                models: Vec::new(),
            }],
            remotes: Vec::new(),
        };

        let mut backend = FakeBackend::new(vec![
            Ok(json!({ "pong": true })),
            Ok(serde_json::to_value(&status).unwrap()),
            Ok(serde_json::to_value(OneForAllConfig::default()).unwrap()),
            Ok(json!([{"path": "/tmp/a", "name": "a"}, {"path": "/tmp/b", "name": "b"}])),
            Ok(json!([{"id": Uuid::now_v7()}])),
            Ok(json!([{"id": Uuid::now_v7()}, {"id": Uuid::now_v7()}, {"id": Uuid::now_v7()}])),
        ]);

        let report =
            run_doctor_with_backend(&mut backend, Some(&sock_file), false, tmp_dir.clone()).await;

        assert!(report.healthy, "report should be healthy: {report:?}");
        assert!(report.daemon.reachable);
        assert_eq!(report.daemon.pid, Some(4242));
        assert_eq!(report.daemon.uptime_secs, Some(120));
        assert_eq!(report.daemon.socket_permissions_ok, Some(true));
        #[cfg(unix)]
        assert_eq!(report.daemon.socket_mode.as_deref(), Some("0600"));
        assert_eq!(report.projects_count, Some(2));
        assert_eq!(report.threads_count, Some(1));
        assert_eq!(report.memories_count, Some(3));
        assert!(report.one_for_all.as_ref().is_some_and(|c| c.enabled));
        assert!(report.workspace.readable);
        assert_eq!(report.workspace.status, CheckStatus::Ok);
        assert_eq!(report.providers.len(), 5);
        assert!(
            report
                .providers
                .iter()
                .any(|p| p.agent == "claude" && p.installed)
        );

        let human = report.render_human();
        assert!(human.contains("[OK]"));
        assert!(human.contains("Overall: HEALTHY"));
        assert!(human.contains("projects=2 threads=1 memories=3"));

        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[tokio::test]
    async fn doctor_reports_unhealthy_when_daemon_unreachable_and_warns_on_missing_workspace() {
        let short = &Uuid::now_v7().to_string()[..8];
        let missing_sock = std::env::temp_dir().join(format!("xqc_doc_missing_{short}.sock"));
        let missing_ws = std::env::temp_dir().join(format!("xqc_doc_missing_ws_{short}"));

        let report = run_doctor(&DaemonTarget::Unix(missing_sock), missing_ws).await;

        assert!(!report.healthy);
        assert!(!report.daemon.reachable);
        assert!(
            report
                .checks
                .iter()
                .any(|c| c.name == "Daemon connectivity" && c.status == CheckStatus::Fail)
        );
        assert!(!report.workspace.readable);
        assert_eq!(report.workspace.status, CheckStatus::Warn);

        let human = report.render_human();
        assert!(human.contains("[FAIL]"));
        assert!(human.contains("[WARN]"));
        assert!(human.contains("Overall: UNHEALTHY"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn doctor_warns_when_socket_permissions_are_too_broad() {
        use std::os::unix::fs::PermissionsExt;

        let short = &Uuid::now_v7().to_string()[..8];
        let tmp_dir = std::env::temp_dir().join(format!("xqc_doc_perm_{short}"));
        std::fs::create_dir_all(&tmp_dir).unwrap();
        let sock_file = tmp_dir.join("xqcd.sock");
        std::fs::write(&sock_file, b"").unwrap();
        std::fs::set_permissions(&sock_file, std::fs::Permissions::from_mode(0o644)).unwrap();

        let mut backend = FakeBackend::new(vec![
            Ok(json!({ "pong": true })),
            Ok(json!({
                "version": "0.1.0",
                "pid": 100,
                "socket_path": sock_file.display().to_string(),
                "active_sessions": 0,
                "active_swarms": 0,
                "uptime_secs": 5,
                "providers": [],
                "remotes": []
            })),
            Ok(serde_json::to_value(OneForAllConfig::default()).unwrap()),
            Ok(json!([])),
            Ok(json!([])),
            Ok(json!([])),
        ]);

        let report =
            run_doctor_with_backend(&mut backend, Some(&sock_file), false, tmp_dir.clone()).await;

        assert!(report.healthy, "socket perm warning should not be a FAIL");
        assert_eq!(report.daemon.socket_mode.as_deref(), Some("0644"));
        assert_eq!(report.daemon.socket_permissions_ok, Some(false));
        assert!(
            report
                .checks
                .iter()
                .any(|c| c.name == "Socket permissions" && c.status == CheckStatus::Warn)
        );

        let _ = std::fs::remove_dir_all(&tmp_dir);
    }
}
