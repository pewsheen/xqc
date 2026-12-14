use parking_lot::Mutex;
use std::io::Read;
use std::net::IpAddr;
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::time::{Duration, Instant};
use xqcode_adapters::discovery::{find_binary_in_path, resolve_enriched_path};
use xqcode_proto::{RemoteHostConfig, RemoteTransport};

const TAILSCALE_PROBE_TIMEOUT: Duration = Duration::from_millis(400);
const TAILSCALE_CACHE_TTL: Duration = Duration::from_secs(30);

type TailscaleCacheEntry = (Instant, Vec<RemoteHostConfig>);

static TAILSCALE_CACHE: OnceLock<Mutex<Option<TailscaleCacheEntry>>> = OnceLock::new();

fn tailscale_cache() -> &'static Mutex<Option<TailscaleCacheEntry>> {
    TAILSCALE_CACHE.get_or_init(|| Mutex::new(None))
}

/// Validate an SSH destination (`user@host`, `host`, IPv4, or bracketed/plain IPv6)
/// to prevent OpenSSH option injection (e.g. `-oProxyCommand=...` or `user@-evil`).
pub fn validate_ssh_target(target: &str) -> Result<(), String> {
    if target.is_empty() {
        return Err("SSH target cannot be empty".to_string());
    }
    if target.starts_with('-') {
        return Err("SSH target cannot start with '-'".to_string());
    }
    for ch in target.chars() {
        if ch.is_whitespace() || ch.is_control() {
            return Err("SSH target cannot contain whitespace or control characters".to_string());
        }
        if !(ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '@' | ':' | '[' | ']' | '-')) {
            return Err(format!("SSH target contains disallowed character `{ch}`"));
        }
    }
    if let Some((user, host)) = target.split_once('@') {
        if user.is_empty() {
            return Err("SSH target username before '@' cannot be empty".to_string());
        }
        if host.is_empty() {
            return Err("SSH target host after '@' cannot be empty".to_string());
        }
        if host.contains('@') {
            return Err("SSH target cannot contain multiple '@' characters".to_string());
        }
        if host.starts_with('-') {
            return Err("SSH target host after '@' cannot start with '-'".to_string());
        }
    }
    Ok(())
}

/// Build SSH command arguments to proxy `xqcd` NDJSON RPC over stdio (`ssh -T -- <target> xqcd serve-stdio`).
pub fn build_ssh_stdio_args(target: &str) -> Result<Vec<String>, String> {
    validate_ssh_target(target)?;
    Ok(vec![
        "ssh".to_string(),
        "-T".to_string(),
        "--".to_string(),
        target.to_string(),
        "xqcd".to_string(),
        "serve-stdio".to_string(),
    ])
}

/// Discover online/offline Tailscale peers via `tailscale status --json` if `tailscale` is on PATH.
/// Uses an enriched PATH lookup, a strict 400ms timeout, and a 30-second cache so status/remote
/// RPCs never stall interactive PTY traffic or UI startup.
/// Gracefully returns an empty `Vec` if the CLI is missing, fails, or times out.
pub fn discover_tailscale_peers() -> Vec<RemoteHostConfig> {
    {
        let cache = tailscale_cache().lock();
        if let Some((captured_at, peers)) = cache.as_ref()
            && captured_at.elapsed() < TAILSCALE_CACHE_TTL
        {
            return peers.clone();
        }
    }

    let peers = probe_tailscale_peers_uncached();
    *tailscale_cache().lock() = Some((Instant::now(), peers.clone()));
    peers
}

fn probe_tailscale_peers_uncached() -> Vec<RemoteHostConfig> {
    run_tailscale_status_json()
        .map(|raw| parse_tailscale_status_json(&raw))
        .unwrap_or_default()
}

/// Runs `tailscale status --json` with a strict 400ms deadline, returning raw stdout on success.
fn run_tailscale_status_json() -> Option<String> {
    let bin_path = find_binary_in_path("tailscale")?;

    let mut child = Command::new(bin_path)
        .args(["status", "--json"])
        .env("PATH", resolve_enriched_path())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;

    let stdout_thread = child.stdout.take().map(|mut out| {
        std::thread::spawn(move || {
            let mut buf = String::new();
            let _ = out.read_to_string(&mut buf);
            buf
        })
    });

    let deadline = Instant::now() + TAILSCALE_PROBE_TIMEOUT;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                if !status.success() {
                    let _ = stdout_thread.map(|h| h.join());
                    return None;
                }
                break;
            }
            Ok(None) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(10));
            }
            Ok(None) | Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = stdout_thread.map(|h| h.join());
                return None;
            }
        }
    }

    stdout_thread.and_then(|h| h.join().ok())
}

/// How this daemon should advertise itself to paired mobile/fleet companions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalAdvertHost {
    /// Human-readable host name shown in pairing UIs.
    pub host_name: String,
    /// Host component to place in HTTP endpoint URLs (DNS name, IPv4, or bracketed IPv6).
    pub url_host: String,
    /// The local Tailscale IP to bind the tailnet listener on, if Tailscale is up.
    pub tailscale_ip: Option<IpAddr>,
}

impl LocalAdvertHost {
    pub fn is_tailscale(&self) -> bool {
        self.tailscale_ip.is_some()
    }
}

/// Discover the local machine's own Tailscale identity via `tailscale status --json`
/// (`Self.DNSName` / `Self.TailscaleIPs[0]`) with a strict 400ms timeout.
///
/// Falls back to `fallback_host_name` + `127.0.0.1` when Tailscale is missing, stopped,
/// slow, or returns malformed output. Blocking: call from `spawn_blocking` in async code.
pub fn discover_tailscale_local_host(fallback_host_name: &str) -> LocalAdvertHost {
    run_tailscale_status_json()
        .and_then(|raw| parse_tailscale_self_json(&raw))
        .unwrap_or_else(|| loopback_advert_host(fallback_host_name))
}

/// Loopback-only advertisement used when Tailscale is unavailable.
pub fn loopback_advert_host(fallback_host_name: &str) -> LocalAdvertHost {
    let host_name = fallback_host_name.trim();
    LocalAdvertHost {
        host_name: if host_name.is_empty() {
            "localhost".to_string()
        } else {
            host_name.to_string()
        },
        url_host: "127.0.0.1".to_string(),
        tailscale_ip: None,
    }
}

/// Parse the `Self` node of `tailscale status --json` into a [`LocalAdvertHost`].
/// Returns `None` if Tailscale is not running or reports no usable IP.
pub fn parse_tailscale_self_json(raw: &str) -> Option<LocalAdvertHost> {
    let val = serde_json::from_str::<serde_json::Value>(raw).ok()?;
    if let Some(state) = val.get("BackendState").and_then(|v| v.as_str())
        && state != "Running"
    {
        return None;
    }
    let me = val.get("Self")?;

    // Prefer IPv4 (100.x) so endpoints work on clients without IPv6 tailnet routes.
    let ips: Vec<IpAddr> = me
        .get("TailscaleIPs")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|ip| ip.as_str()?.trim().parse::<IpAddr>().ok())
                .collect()
        })
        .unwrap_or_default();
    let ip = ips
        .iter()
        .copied()
        .find(IpAddr::is_ipv4)
        .or_else(|| ips.first().copied())?;

    let dns_name = me
        .get("DNSName")
        .and_then(|v| v.as_str())
        .map(|s| s.trim().trim_end_matches('.').to_string())
        .filter(|s| is_safe_dns_name(s));

    let host_name = me
        .get("HostName")
        .and_then(|v| v.as_str())
        .map(|s| s.trim().to_string())
        .filter(|s| is_safe_dns_name(s))
        .or_else(|| {
            dns_name
                .as_deref()
                .and_then(|d| d.split('.').next())
                .map(ToString::to_string)
        })
        .unwrap_or_else(|| ip.to_string());

    let url_host = match (&dns_name, ip) {
        (Some(dns), _) => dns.clone(),
        (None, IpAddr::V4(v4)) => v4.to_string(),
        (None, IpAddr::V6(v6)) => format!("[{v6}]"),
    };

    Some(LocalAdvertHost {
        host_name,
        url_host,
        tailscale_ip: Some(ip),
    })
}

fn is_safe_dns_name(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 253
        && !s.starts_with('-')
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_'))
}

/// Parse `tailscale status --json` output into `RemoteHostConfig` entries.
pub fn parse_tailscale_status_json(raw: &str) -> Vec<RemoteHostConfig> {
    let Ok(val) = serde_json::from_str::<serde_json::Value>(raw) else {
        return Vec::new();
    };
    let Some(peers) = val.get("Peer").and_then(|p| p.as_object()) else {
        return Vec::new();
    };

    let mut out = Vec::new();
    for peer in peers.values() {
        let dns_name = peer
            .get("DNSName")
            .and_then(|v| v.as_str())
            .map(|s| s.trim().trim_end_matches('.').to_string())
            .filter(|s| !s.is_empty());

        let first_ip = peer
            .get("TailscaleIPs")
            .and_then(|v| v.as_array())
            .and_then(|arr| arr.iter().find_map(|ip| ip.as_str()))
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());

        let host_name = peer
            .get("HostName")
            .and_then(|v| v.as_str())
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());

        let name = host_name
            .or_else(|| {
                dns_name
                    .as_deref()
                    .and_then(|d| d.split('.').next())
                    .map(ToString::to_string)
            })
            .or_else(|| first_ip.clone())
            .unwrap_or_else(|| "tailscale-peer".to_string());

        let target = dns_name.or(first_ip).unwrap_or_else(|| name.clone());
        if validate_ssh_target(&target).is_err() {
            tracing::warn!(target = %target, "skipping Tailscale peer with invalid SSH target");
            continue;
        }

        let online = peer
            .get("Online")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);

        out.push(RemoteHostConfig {
            name,
            transport: RemoteTransport::Tailscale,
            target,
            online,
        });
    }

    out.sort_by(|a, b| a.name.cmp(&b.name).then_with(|| a.target.cmp(&b.target)));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ssh_stdio_args_match_expected_format() {
        assert_eq!(
            build_ssh_stdio_args("dev@gpu-box").unwrap(),
            vec!["ssh", "-T", "--", "dev@gpu-box", "xqcd", "serve-stdio"]
        );
    }

    #[test]
    fn ssh_target_validation_rejects_option_injection_and_malformed_targets() {
        for valid in [
            "dev@gpu-box",
            "alpha-gpu.tailnet.ts.net",
            "100.64.0.10",
            "user_1@[fd7a:115c:a1e0::1]",
            "fd7a:115c:a1e0::1",
        ] {
            assert!(
                validate_ssh_target(valid).is_ok(),
                "expected valid SSH target `{valid}`"
            );
        }

        for invalid in [
            "",
            "-oProxyCommand=id",
            "-Jjump",
            "user@-evil",
            "@host",
            "user@",
            "a@b@c",
            "host name",
            "host\n-oProxyCommand=id",
            "host;id",
            "host`id`",
            "host$(id)",
        ] {
            assert!(
                validate_ssh_target(invalid).is_err(),
                "expected invalid SSH target `{invalid}` to be rejected"
            );
            assert!(
                build_ssh_stdio_args(invalid).is_err(),
                "expected build_ssh_stdio_args to reject `{invalid}`"
            );
        }
    }

    #[test]
    fn parse_tailscale_status_json_skips_invalid_ssh_targets() {
        let json = r#"{
            "Peer": {
                "nodekey:evil1": {
                    "HostName": "evil-flag",
                    "DNSName": "-oProxyCommand=id.",
                    "TailscaleIPs": ["100.64.0.99"],
                    "Online": true
                },
                "nodekey:evil2": {
                    "HostName": "evil-space",
                    "DNSName": "bad host;id",
                    "Online": true
                },
                "nodekey:good": {
                    "HostName": "good-node",
                    "DNSName": "good-node.tailnet.ts.net.",
                    "TailscaleIPs": ["100.64.0.10"],
                    "Online": true
                }
            }
        }"#;
        let peers = parse_tailscale_status_json(json);
        assert_eq!(peers.len(), 1);
        assert_eq!(peers[0].name, "good-node");
        assert_eq!(peers[0].target, "good-node.tailnet.ts.net");
    }

    #[test]
    fn parses_tailscale_status_json_peers() {
        let json = r#"{
            "Self": { "HostName": "laptop", "Online": true },
            "Peer": {
                "nodekey:b": {
                    "HostName": "build-linux",
                    "DNSName": "build-linux.tailnet.ts.net.",
                    "TailscaleIPs": ["100.64.0.20"],
                    "Online": false
                },
                "nodekey:a": {
                    "HostName": "alpha-gpu",
                    "DNSName": "alpha-gpu.tailnet.ts.net.",
                    "TailscaleIPs": ["100.64.0.10"],
                    "Online": true
                }
            }
        }"#;
        let peers = parse_tailscale_status_json(json);
        assert_eq!(peers.len(), 2);
        assert_eq!(peers[0].name, "alpha-gpu");
        assert_eq!(peers[0].transport, RemoteTransport::Tailscale);
        assert_eq!(peers[0].target, "alpha-gpu.tailnet.ts.net");
        assert!(peers[0].online);
        assert_eq!(peers[1].name, "build-linux");
        assert!(!peers[1].online);
    }

    #[test]
    fn parses_tailscale_self_prefers_dns_name_and_ipv4() {
        let json = r#"{
            "BackendState": "Running",
            "Self": {
                "HostName": "studio",
                "DNSName": "studio.tailnet.ts.net.",
                "TailscaleIPs": ["fd7a:115c:a1e0::5", "100.64.0.5"]
            },
            "Peer": {}
        }"#;
        let host = parse_tailscale_self_json(json).expect("tailscale self");
        assert_eq!(host.host_name, "studio");
        assert_eq!(host.url_host, "studio.tailnet.ts.net");
        assert_eq!(host.tailscale_ip, Some("100.64.0.5".parse().unwrap()));
        assert!(host.is_tailscale());
    }

    #[test]
    fn parses_tailscale_self_ip_fallback_and_rejects_stopped_or_malformed() {
        let ip_only = r#"{"Self": {"DNSName": "bad host;id.", "TailscaleIPs": ["100.64.0.7"]}}"#;
        let host = parse_tailscale_self_json(ip_only).expect("ip-only self");
        assert_eq!(host.url_host, "100.64.0.7");
        assert_eq!(host.host_name, "100.64.0.7");

        let v6_only = r#"{"Self": {"TailscaleIPs": ["fd7a:115c:a1e0::9"]}}"#;
        assert_eq!(
            parse_tailscale_self_json(v6_only).unwrap().url_host,
            "[fd7a:115c:a1e0::9]"
        );

        let stopped = r#"{"BackendState": "Stopped", "Self": {"TailscaleIPs": ["100.64.0.7"]}}"#;
        assert!(parse_tailscale_self_json(stopped).is_none());
        assert!(parse_tailscale_self_json(r#"{"Self": {"TailscaleIPs": []}}"#).is_none());
        assert!(parse_tailscale_self_json("not json").is_none());

        let fallback = loopback_advert_host("  ");
        assert_eq!(fallback.host_name, "localhost");
        assert_eq!(fallback.url_host, "127.0.0.1");
        assert!(!fallback.is_tailscale());
    }
}
