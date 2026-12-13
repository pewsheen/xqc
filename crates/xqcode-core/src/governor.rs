use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use sysinfo::{CpuRefreshKind, MemoryRefreshKind, RefreshKind, System};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GovernorConfig {
    pub max_local_parallel: usize,
    pub cpu_throttle_pct: f32,
    pub mem_throttle_pct: f32,
    pub mem_critical_pct: f32,
    pub max_hourly_burn_usd: f64,
    pub prefer_remote_offload: bool,
}

impl Default for GovernorConfig {
    fn default() -> Self {
        let cores = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(4);
        Self {
            max_local_parallel: (cores * 2).clamp(2, 16),
            cpu_throttle_pct: 85.0,
            mem_throttle_pct: 80.0,
            mem_critical_pct: 92.0,
            max_hourly_burn_usd: 25.0,
            prefer_remote_offload: true,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct HostTelemetry {
    pub cpu_usage_pct: f32,
    pub mem_used_bytes: u64,
    pub mem_total_bytes: u64,
    pub mem_used_pct: f32,
    pub cpu_cores: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "decision", rename_all = "snake_case")]
pub enum GovernorDecision {
    Proceed { max_parallel: usize },
    Throttle { max_parallel: usize, reason: String },
    OffloadRemote { reason: String },
    PauseBudget { reason: String },
}

pub struct SwarmGovernor {
    config: GovernorConfig,
    system: Mutex<System>,
}

impl Default for SwarmGovernor {
    fn default() -> Self {
        Self::new(GovernorConfig::default())
    }
}

impl SwarmGovernor {
    pub fn new(config: GovernorConfig) -> Self {
        let mut system = System::new_with_specifics(
            RefreshKind::nothing()
                .with_cpu(CpuRefreshKind::everything())
                .with_memory(MemoryRefreshKind::everything()),
        );
        system.refresh_cpu_usage();
        system.refresh_memory();
        Self {
            config,
            system: Mutex::new(system),
        }
    }

    pub fn config(&self) -> &GovernorConfig {
        &self.config
    }

    pub fn sample_telemetry(&self) -> HostTelemetry {
        let mut sys = self.system.lock();
        sys.refresh_cpu_usage();
        sys.refresh_memory();

        let total = sys.total_memory();
        let used = sys.used_memory();
        let mem_used_pct = if total == 0 {
            0.0
        } else {
            ((used as f64 / total as f64) * 100.0) as f32
        };

        HostTelemetry {
            cpu_usage_pct: sys.global_cpu_usage(),
            mem_used_bytes: used,
            mem_total_bytes: total,
            mem_used_pct,
            cpu_cores: sys.cpus().len(),
        }
    }

    pub fn evaluate(
        &self,
        requested_workers: usize,
        current_hourly_burn_usd: f64,
        has_online_remote: bool,
    ) -> GovernorDecision {
        let telemetry = self.sample_telemetry();
        self.evaluate_with_telemetry(
            telemetry,
            requested_workers,
            current_hourly_burn_usd,
            has_online_remote,
        )
    }

    pub fn evaluate_with_telemetry(
        &self,
        telemetry: HostTelemetry,
        requested_workers: usize,
        current_hourly_burn_usd: f64,
        has_online_remote: bool,
    ) -> GovernorDecision {
        let requested = requested_workers.max(1);
        let local_cap = self.config.max_local_parallel.max(1);

        if self.config.max_hourly_burn_usd > 0.0
            && current_hourly_burn_usd >= self.config.max_hourly_burn_usd
        {
            return GovernorDecision::PauseBudget {
                reason: format!(
                    "hourly burn ${current_hourly_burn_usd:.2}/hr reached ceiling ${:.2}/hr",
                    self.config.max_hourly_burn_usd
                ),
            };
        }

        if telemetry.mem_used_pct >= self.config.mem_critical_pct {
            if has_online_remote && self.config.prefer_remote_offload {
                return GovernorDecision::OffloadRemote {
                    reason: format!(
                        "host memory {:.1}% >= critical threshold {:.1}%",
                        telemetry.mem_used_pct, self.config.mem_critical_pct
                    ),
                };
            }
            return GovernorDecision::Throttle {
                max_parallel: 1,
                reason: format!(
                    "host memory {:.1}% >= critical threshold {:.1}%",
                    telemetry.mem_used_pct, self.config.mem_critical_pct
                ),
            };
        }

        if telemetry.cpu_usage_pct >= self.config.cpu_throttle_pct
            || telemetry.mem_used_pct >= self.config.mem_throttle_pct
        {
            if has_online_remote && self.config.prefer_remote_offload && requested > 1 {
                return GovernorDecision::OffloadRemote {
                    reason: format!(
                        "host load elevated (cpu {:.1}%, mem {:.1}%); offloading to remote daemon",
                        telemetry.cpu_usage_pct, telemetry.mem_used_pct
                    ),
                };
            }
            let throttled = (local_cap / 2).max(1).min(requested);
            return GovernorDecision::Throttle {
                max_parallel: throttled,
                reason: format!(
                    "host load elevated (cpu {:.1}%, mem {:.1}%)",
                    telemetry.cpu_usage_pct, telemetry.mem_used_pct
                ),
            };
        }

        if requested > local_cap {
            if has_online_remote && self.config.prefer_remote_offload {
                return GovernorDecision::OffloadRemote {
                    reason: format!("requested {requested} workers exceeds local cap {local_cap}"),
                };
            }
            return GovernorDecision::Throttle {
                max_parallel: local_cap,
                reason: format!("requested {requested} workers clamped to local cap {local_cap}"),
            };
        }

        GovernorDecision::Proceed {
            max_parallel: requested,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn calm_telemetry() -> HostTelemetry {
        HostTelemetry {
            cpu_usage_pct: 20.0,
            mem_used_bytes: 4 * 1024 * 1024 * 1024,
            mem_total_bytes: 16 * 1024 * 1024 * 1024,
            mem_used_pct: 25.0,
            cpu_cores: 8,
        }
    }

    #[test]
    fn governor_decision_matrix() {
        let gov = SwarmGovernor::new(GovernorConfig {
            max_local_parallel: 6,
            cpu_throttle_pct: 85.0,
            mem_throttle_pct: 80.0,
            mem_critical_pct: 92.0,
            max_hourly_burn_usd: 20.0,
            prefer_remote_offload: true,
        });

        assert_eq!(
            gov.evaluate_with_telemetry(calm_telemetry(), 4, 2.5, false),
            GovernorDecision::Proceed { max_parallel: 4 }
        );

        assert!(matches!(
            gov.evaluate_with_telemetry(calm_telemetry(), 4, 20.0, true),
            GovernorDecision::PauseBudget { .. }
        ));

        let hot = HostTelemetry {
            cpu_usage_pct: 91.0,
            ..calm_telemetry()
        };
        assert_eq!(
            gov.evaluate_with_telemetry(hot, 6, 1.0, false),
            GovernorDecision::Throttle {
                max_parallel: 3,
                reason: "host load elevated (cpu 91.0%, mem 25.0%)".to_string()
            }
        );

        assert!(matches!(
            gov.evaluate_with_telemetry(hot, 6, 1.0, true),
            GovernorDecision::OffloadRemote { .. }
        ));

        assert!(matches!(
            gov.evaluate_with_telemetry(calm_telemetry(), 12, 1.0, true),
            GovernorDecision::OffloadRemote { .. }
        ));
    }

    #[test]
    fn live_sysinfo_telemetry_samples_host() {
        let gov = SwarmGovernor::default();
        let t = gov.sample_telemetry();
        assert!(t.mem_total_bytes > 0);
        assert!(t.cpu_cores >= 1);
        assert!(t.mem_used_pct >= 0.0 && t.mem_used_pct <= 100.0);
    }
}
