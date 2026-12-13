use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;
use tokio::process::Command;
use xqcode_proto::{AgentKind, ProviderStatus};

const VERSION_PROBE_TIMEOUT: Duration = Duration::from_secs(2);

/// Returns all `PATH` directories from the current process environment.
pub fn path_dirs() -> Vec<PathBuf> {
    std::env::var_os("PATH")
        .map(|raw| {
            std::env::split_paths(&raw)
                .filter(|p| !p.as_os_str().is_empty())
                .collect()
        })
        .unwrap_or_default()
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
            }
        })
        .collect()
}

/// Probes `<binary_path> --version` with a strict 2-second timeout.
pub async fn probe_binary_version(binary_path: &str) -> Option<String> {
    let mut cmd = Command::new(binary_path);
    cmd.arg("--version")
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

/// Discovers installed coding providers and concurrently reads `--version` (2s timeout per binary).
pub async fn discover_providers_with_versions() -> Vec<ProviderStatus> {
    let statuses = discover_providers_fast();
    let futures = statuses.into_iter().map(|mut status| async move {
        if status.installed
            && let Some(path) = status.binary_path.as_deref()
        {
            status.version = probe_binary_version(path).await;
        }
        status
    });
    futures::future::join_all(futures).await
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
}
