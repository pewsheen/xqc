use chrono::{DateTime, TimeDelta, Utc};
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::sync::OnceLock;
use xqcode_proto::{AgentKind, QuotaPolicy};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct QuotaConfig {
    pub max_attempts: u32,
    pub base_backoff_secs: f64,
    pub max_backoff_secs: f64,
    pub max_wait_secs: f64,
    pub jitter_ratio: f64,
}

impl Default for QuotaConfig {
    fn default() -> Self {
        Self {
            max_attempts: 5,
            base_backoff_secs: 15.0,
            max_backoff_secs: 180.0,
            max_wait_secs: 300.0,
            jitter_ratio: 0.15,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "decision", rename_all = "snake_case")]
pub enum RetryDecision {
    RetryAfter {
        wait_secs: f64,
        attempt: u32,
        resume_at: DateTime<Utc>,
    },
    Failover {
        target: AgentKind,
        reason: String,
    },
    Deferred {
        resume_at: DateTime<Utc>,
        reason: String,
    },
    Stop {
        reason: String,
    },
}

#[derive(Debug, Clone, Default)]
pub struct QuotaEngine {
    config: QuotaConfig,
}

impl QuotaEngine {
    pub fn new(config: QuotaConfig) -> Self {
        Self { config }
    }

    pub fn config(&self) -> &QuotaConfig {
        &self.config
    }

    pub fn evaluate(
        &self,
        policy: &QuotaPolicy,
        error: &str,
        prev_attempts: u32,
        now: DateTime<Utc>,
    ) -> RetryDecision {
        evaluate_failure(policy, error, prev_attempts, now, &self.config)
    }
}

fn permanent_error_patterns() -> &'static [Regex] {
    static PATTERNS: OnceLock<Vec<Regex>> = OnceLock::new();
    PATTERNS.get_or_init(|| {
        [
            r"(?i)\b401\b|\bunauthorized\b|\binvalid[_\s-]?api[_\s-]?key\b",
            r"(?i)\b403\b|\bforbidden\b|\bpermission[_\s-]?denied\b",
            r"(?i)\baccount\s+(?:suspended|banned|disabled)\b|\bsuspended\s+account\b",
            r"(?i)\bbilling\s+(?:not\s+enabled|disabled|inactive)\b|\bdisabled\s+billing\b",
            r"(?i)\btoken\s+(?:expired|revoked)\b|\b(?:expired|revoked)[_\s-]?token\b|\bnot\s+logged\s+in\b|\binvalid[_\s-]?credentials\b|\bauthentication\s+failed\b",
        ]
        .into_iter()
        .map(|p| Regex::new(p).expect("valid permanent error regex"))
        .collect()
    })
}

fn usage_limit_patterns() -> &'static [Regex] {
    static PATTERNS: OnceLock<Vec<Regex>> = OnceLock::new();
    PATTERNS.get_or_init(|| {
        [
            r"(?i)\b429\b|\b529\b",
            r"(?i)\bresource[_\s-]?exhausted\b",
            r"(?i)\btoo\s+many\s+requests\b",
            r"(?i)\b(?:usage|rate|quota|spend|request|token|rolling|weekly|hourly)s?[_\s-]?limit(?:ed|s)?\b",
            r"(?i)\b5[-\s]?hour\s+limit\b",
            r"(?i)\bratelimit(?:ed)?\b",
            r"(?i)\bquota\s+(?:exceeded|exhausted|reached|depleted)\b",
            r"(?i)\bexceeded\s+(?:your\s+)?(?:current\s+)?(?:quota|usage|rate)\b",
            r"(?i)\b(?:hit|reached)\s+(?:your\s+)?(?:usage|rate|plan|weekly|hourly|5-hour)\s+limit\b",
            r"(?i)\bout\s+of\s+(?:quota|capacity|credits)\b",
            r"(?i)\b(?:overloaded[_\s-]?error|temporarily\s+overloaded|capacity\s+exhausted|model\s+is\s+overloaded|overloaded)\b",
            r"(?i)\b(?:requests|tokens)\s+per\s+(?:minute|hour|day)\b",
        ]
        .into_iter()
        .map(|p| Regex::new(p).expect("valid usage limit regex"))
        .collect()
    })
}

pub fn is_usage_limit_error(error: &str) -> bool {
    if error.trim().is_empty() {
        return false;
    }
    if permanent_error_patterns()
        .iter()
        .any(|re| re.is_match(error))
    {
        return false;
    }
    usage_limit_patterns().iter().any(|re| re.is_match(error))
}

fn duration_token_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?i)(\d+(?:\.\d+)?)\s*(milliseconds?|msecs?|msec|ms|hours?|hrs?|hr|h|minutes?|mins?|min|m|seconds?|secs?|sec|s)",
        )
        .expect("valid duration token regex")
    })
}

fn retry_after_prefix_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)\bretry[_\s-]?after\s*[:=]\s*").expect("valid regex"))
}

fn cue_prefix_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)\b(?:try\s+again|retry|resets?|available|wait)\s+(?:in|after)\s+")
            .expect("valid regex")
    })
}

fn unitless_number_start_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^\s*(\d+(?:\.\d+)?)").expect("valid regex"))
}

fn iso_cue_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?i)\b(?:resets?|try\s+again|retry|available|until)\s+(?:at|after)\s+(\d{4}-\d{2}-\d{2}[T ]\d{2}:\d{2}:\d{2}(?:\.\d+)?(?:Z|[+-]\d{2}:?\d{2}))",
        )
        .expect("valid regex")
    })
}

fn bare_iso_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(\d{4}-\d{2}-\d{2}[T ]\d{2}:\d{2}:\d{2}(?:\.\d+)?(?:Z|[+-]\d{2}:?\d{2}))")
            .expect("valid regex")
    })
}

fn tz_compact_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"([+-]\d{2})(\d{2})$").expect("valid regex"))
}

fn unit_to_seconds(val: f64, unit: &str) -> Option<f64> {
    if !val.is_finite() || val < 0.0 {
        return None;
    }
    // Check millisecond forms explicitly before minute forms so "ms" can never be misparsed as minutes.
    match unit.to_ascii_lowercase().as_str() {
        "ms" | "msec" | "msecs" | "millisecond" | "milliseconds" => Some(val / 1000.0),
        "s" | "sec" | "secs" | "second" | "seconds" => Some(val),
        "m" | "min" | "mins" | "minute" | "minutes" => Some(val * 60.0),
        "h" | "hr" | "hrs" | "hour" | "hours" => Some(val * 3600.0),
        _ => None,
    }
}

fn extract_compound_duration(text: &str, anchored_at_start: bool) -> Option<f64> {
    let bytes = text.as_bytes();
    let mut active_total: Option<f64> = None;
    let mut prev_end: usize = 0;

    for cap in duration_token_re().captures_iter(text) {
        let m = cap.get(0)?;
        let start = m.start();
        let end = m.end();

        // Reject partial word matches like "500msfoo" or "10meters".
        if bytes.get(end).is_some_and(|b| b.is_ascii_alphabetic()) {
            if active_total.is_some() {
                break;
            }
            continue;
        }

        let continues = active_total.is_some()
            && text[prev_end..start]
                .bytes()
                .all(|b| b.is_ascii_whitespace());

        if !continues {
            if active_total.is_some() {
                return active_total;
            }
            if anchored_at_start {
                if !text[..start].bytes().all(|b| b.is_ascii_whitespace()) {
                    return None;
                }
            } else if start > 0 && bytes[start - 1].is_ascii_alphanumeric() {
                continue;
            }
        }

        let val: f64 = cap.get(1)?.as_str().parse().ok()?;
        let unit = cap.get(2)?.as_str();
        let Some(secs) = unit_to_seconds(val, unit) else {
            continue;
        };
        active_total = Some(active_total.unwrap_or(0.0) + secs);
        prev_end = end;
    }

    active_total
}

fn parse_iso_delta_seconds(raw_ts: &str, now: DateTime<Utc>) -> Option<f64> {
    let mut normalized = raw_ts.trim().replace(' ', "T");
    if normalized.ends_with('z') {
        normalized.pop();
        normalized.push('Z');
    }
    if tz_compact_re().is_match(&normalized) {
        normalized = tz_compact_re().replace(&normalized, "$1:$2").into_owned();
    }
    let parsed = DateTime::parse_from_rfc3339(&normalized).ok()?;
    let target = parsed.with_timezone(&Utc);
    let delta_ms = (target - now).num_milliseconds();
    Some((delta_ms as f64 / 1000.0).max(0.0))
}

pub fn parse_retry_after_seconds(text: &str, now: DateTime<Utc>) -> Option<f64> {
    if text.trim().is_empty() {
        return None;
    }

    // 1. Explicit Retry-After header / field.
    if let Some(m) = retry_after_prefix_re().find(text) {
        let rest = &text[m.end()..];
        if let Some(secs) = extract_compound_duration(rest, true) {
            return Some(secs);
        }
        if let Some(iso_m) = bare_iso_re().find(rest)
            && rest[..iso_m.start()].trim().is_empty()
            && let Some(secs) = parse_iso_delta_seconds(iso_m.as_str(), now)
        {
            return Some(secs);
        }
        if let Some(cap) = unitless_number_start_re().captures(rest) {
            let full = cap.get(0)?;
            let next_is_alpha = rest
                .as_bytes()
                .get(full.end())
                .is_some_and(|b| b.is_ascii_alphabetic());
            if !next_is_alpha
                && let Ok(secs) = cap.get(1)?.as_str().parse::<f64>()
                && secs.is_finite()
                && secs >= 0.0
            {
                return Some(secs);
            }
        }
    }

    // 2. Relative duration cue ("try again in 1m 30s", "wait 500ms", etc.).
    for m in cue_prefix_re().find_iter(text) {
        let rest = &text[m.end()..];
        if let Some(secs) = extract_compound_duration(rest, true) {
            return Some(secs);
        }
    }

    // 3. Timestamp cue ("resets at 2026-...").
    if let Some(cap) = iso_cue_re().captures(text)
        && let Some(ts) = cap.get(1)
        && let Some(secs) = parse_iso_delta_seconds(ts.as_str(), now)
    {
        return Some(secs);
    }

    // 4. Standalone / embedded compound durations ("500ms", "2m", "1m 30s", "2h15m").
    if let Some(secs) = extract_compound_duration(text, false) {
        return Some(secs);
    }

    // 5. Bare ISO-8601 timestamp.
    if let Some(cap) = bare_iso_re().captures(text)
        && let Some(ts) = cap.get(1)
        && let Some(secs) = parse_iso_delta_seconds(ts.as_str(), now)
    {
        return Some(secs);
    }

    None
}

fn add_seconds_clamped(now: DateTime<Utc>, secs: f64) -> DateTime<Utc> {
    let clamped_secs = if secs.is_finite() {
        secs.clamp(0.0, 365.0 * 86_400.0 * 10.0)
    } else {
        0.0
    };
    let millis = (clamped_secs * 1000.0).round() as i64;
    let delta = TimeDelta::milliseconds(millis);
    now.checked_add_signed(delta)
        .unwrap_or(DateTime::<Utc>::MAX_UTC)
}

pub fn evaluate_failure(
    policy: &QuotaPolicy,
    error: &str,
    prev_attempts: u32,
    now: DateTime<Utc>,
    config: &QuotaConfig,
) -> RetryDecision {
    if !is_usage_limit_error(error) {
        return RetryDecision::Stop {
            reason: "error is not a retryable usage/rate limit".to_string(),
        };
    }

    match policy {
        QuotaPolicy::FailoverModel { fallback } => RetryDecision::Failover {
            target: *fallback,
            reason: format!("usage limit hit; failing over to {}", fallback.as_str()),
        },
        QuotaPolicy::CheckpointAndPause => {
            let wait_secs = parse_retry_after_seconds(error, now)
                .unwrap_or_else(|| config.max_wait_secs.max(config.base_backoff_secs));
            let resume_at = add_seconds_clamped(now, wait_secs);
            RetryDecision::Deferred {
                resume_at,
                reason: "usage limit hit under checkpoint_and_pause policy".to_string(),
            }
        }
        QuotaPolicy::WaitAndRetry => {
            if prev_attempts >= config.max_attempts {
                return RetryDecision::Stop {
                    reason: format!(
                        "exhausted max retry attempts ({}/{})",
                        prev_attempts, config.max_attempts
                    ),
                };
            }

            let next_attempt = prev_attempts + 1;
            let wait_secs = match parse_retry_after_seconds(error, now) {
                Some(parsed) => parsed.max(0.0),
                None => {
                    let exp = config.base_backoff_secs
                        * 2.0_f64.powi(i32::try_from(prev_attempts.min(30)).unwrap_or(30));
                    exp.min(config.max_backoff_secs).max(0.0)
                }
            };

            let resume_at = add_seconds_clamped(now, wait_secs);
            if wait_secs > config.max_wait_secs {
                return RetryDecision::Deferred {
                    resume_at,
                    reason: format!(
                        "provider reset ({wait_secs:.1}s) exceeds max_wait_secs ({:.1}s)",
                        config.max_wait_secs
                    ),
                };
            }

            RetryDecision::RetryAfter {
                wait_secs,
                attempt: next_attempt,
                resume_at,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;
    use proptest::prelude::*;

    #[test]
    fn usage_limit_detection_and_permanent_rejection() {
        assert!(is_usage_limit_error("HTTP 429 Too Many Requests"));
        assert!(is_usage_limit_error("529 overloaded_error"));
        assert!(is_usage_limit_error("gRPC RESOURCE_EXHAUSTED"));
        assert!(is_usage_limit_error("You hit the 5-hour limit"));
        assert!(is_usage_limit_error("Model is temporarily overloaded"));
        assert!(is_usage_limit_error("rate_limit exceeded"));

        assert!(!is_usage_limit_error(""));
        assert!(!is_usage_limit_error("HTTP 401 Unauthorized"));
        assert!(!is_usage_limit_error("403 Forbidden"));
        assert!(!is_usage_limit_error("invalid_api_key"));
        assert!(!is_usage_limit_error("token expired"));
        assert!(!is_usage_limit_error("account suspended"));
        assert!(!is_usage_limit_error("billing disabled"));
        // Even if phrasing overlaps with 429/quota, permanent auth/billing errors are rejected
        assert!(!is_usage_limit_error(
            "429 quota check failed: invalid_api_key (401)"
        ));
        assert!(!is_usage_limit_error(
            "rate limit check aborted: billing disabled (403)"
        ));
    }

    #[test]
    fn retry_after_parsing_examples() {
        let now = Utc.with_ymd_and_hms(2026, 12, 13, 5, 0, 0).unwrap();

        assert_eq!(
            parse_retry_after_seconds("Retry-After: 45", now),
            Some(45.0)
        );
        assert_eq!(
            parse_retry_after_seconds("Retry-After: 500ms", now),
            Some(0.5)
        );
        assert_eq!(parse_retry_after_seconds("500ms", now), Some(0.5));
        assert_eq!(parse_retry_after_seconds("2m", now), Some(120.0));
        assert_eq!(parse_retry_after_seconds("1m 30s", now), Some(90.0));
        assert_eq!(parse_retry_after_seconds("2h15m", now), Some(8100.0));
        assert_eq!(
            parse_retry_after_seconds("resets at 2026-12-13T05:02:30Z", now),
            Some(150.0)
        );
        assert_eq!(
            parse_retry_after_seconds("2026-12-13T05:01:00+0000", now),
            Some(60.0)
        );
        assert_eq!(
            parse_retry_after_seconds("429 too many requests, try again in 1m 30s", now),
            Some(90.0)
        );
        assert_eq!(parse_retry_after_seconds("500msfoo", now), None);
    }

    #[test]
    fn evaluate_failure_policies() {
        let now = Utc.with_ymd_and_hms(2026, 12, 13, 5, 0, 0).unwrap();
        let cfg = QuotaConfig::default();

        match evaluate_failure(
            &QuotaPolicy::WaitAndRetry,
            "429 Retry-After: 500ms",
            0,
            now,
            &cfg,
        ) {
            RetryDecision::RetryAfter {
                wait_secs, attempt, ..
            } => {
                assert!((wait_secs - 0.5).abs() < 1e-6);
                assert_eq!(attempt, 1);
            }
            other => panic!("unexpected decision: {other:?}"),
        }

        match evaluate_failure(
            &QuotaPolicy::WaitAndRetry,
            "429 resets in 2h15m",
            0,
            now,
            &cfg,
        ) {
            RetryDecision::Deferred { .. } => {}
            other => panic!("expected Deferred, got {other:?}"),
        }

        match evaluate_failure(
            &QuotaPolicy::FailoverModel {
                fallback: AgentKind::Codex,
            },
            "RESOURCE_EXHAUSTED",
            0,
            now,
            &cfg,
        ) {
            RetryDecision::Failover { target, .. } => assert_eq!(target, AgentKind::Codex),
            other => panic!("expected Failover, got {other:?}"),
        }

        match evaluate_failure(
            &QuotaPolicy::WaitAndRetry,
            "429 rate limit",
            cfg.max_attempts,
            now,
            &cfg,
        ) {
            RetryDecision::Stop { .. } => {}
            other => panic!("expected Stop, got {other:?}"),
        }
    }

    proptest! {
        #[test]
        fn bounded_attempts_invariant(
            prev_attempts in 0u32..25u32,
            max_attempts in 0u32..10u32,
            use_explicit_wait in any::<bool>(),
            wait_s in 1u32..600u32,
        ) {
            let now = Utc.with_ymd_and_hms(2026, 12, 13, 5, 0, 0).unwrap();
            let cfg = QuotaConfig {
                max_attempts,
                ..QuotaConfig::default()
            };
            let err = if use_explicit_wait {
                format!("429 Retry-After: {wait_s}s")
            } else {
                "429 Too Many Requests".to_string()
            };
            let decision = evaluate_failure(&QuotaPolicy::WaitAndRetry, &err, prev_attempts, now, &cfg);
            if prev_attempts >= max_attempts {
                prop_assert!(
                    matches!(decision, RetryDecision::Stop { .. }),
                    "expected Stop, got {:?}",
                    decision
                );
            } else if let RetryDecision::RetryAfter { attempt, wait_secs, .. } = decision {
                prop_assert!(attempt >= 1 && attempt <= max_attempts);
                prop_assert!(wait_secs <= cfg.max_wait_secs);
            }
        }

        #[test]
        fn strict_permanent_error_rejection(
            perm in prop::sample::select(vec![
                "401 Unauthorized",
                "403 Forbidden",
                "invalid_api_key",
                "token expired",
                "token revoked",
                "account suspended",
                "billing disabled",
                "billing not enabled",
            ]),
            noise in prop::sample::select(vec![
                "",
                "429",
                "RESOURCE_EXHAUSTED",
                "quota exceeded",
                "rate limit",
                "overloaded",
            ]),
            prev_attempts in 0u32..5u32,
        ) {
            let now = Utc.with_ymd_and_hms(2026, 12, 13, 5, 0, 0).unwrap();
            let cfg = QuotaConfig::default();
            let msg = format!("{noise} {perm}");
            prop_assert!(!is_usage_limit_error(&msg));
            let d1 = evaluate_failure(&QuotaPolicy::WaitAndRetry, &msg, prev_attempts, now, &cfg);
            let d2 = evaluate_failure(&QuotaPolicy::FailoverModel { fallback: AgentKind::Codex }, &msg, prev_attempts, now, &cfg);
            let d3 = evaluate_failure(&QuotaPolicy::CheckpointAndPause, &msg, prev_attempts, now, &cfg);
            prop_assert!(matches!(d1, RetryDecision::Stop { .. }), "d1={:?}", d1);
            prop_assert!(matches!(d2, RetryDecision::Stop { .. }), "d2={:?}", d2);
            prop_assert!(matches!(d3, RetryDecision::Stop { .. }), "d3={:?}", d3);
        }

        #[test]
        fn ms_vs_m_accuracy_property(n in 1u32..10_000u32) {
            let now = Utc.with_ymd_and_hms(2026, 12, 13, 5, 0, 0).unwrap();
            let ms_text = format!("Retry-After: {n}ms");
            let m_text = format!("Retry-After: {n}m");
            let ms_secs = parse_retry_after_seconds(&ms_text, now).unwrap();
            let m_secs = parse_retry_after_seconds(&m_text, now).unwrap();

            prop_assert!((ms_secs - (f64::from(n) / 1000.0)).abs() < 1e-6);
            prop_assert!((m_secs - (f64::from(n) * 60.0)).abs() < 1e-6);
            prop_assert!(ms_secs < f64::from(n));
            prop_assert!(m_secs >= 60.0 * f64::from(n));

            let bare_ms = parse_retry_after_seconds(&format!("{n}ms"), now).unwrap();
            let bare_m = parse_retry_after_seconds(&format!("{n}m"), now).unwrap();
            prop_assert!((bare_ms - (f64::from(n) / 1000.0)).abs() < 1e-6);
            prop_assert!((bare_m - (f64::from(n) * 60.0)).abs() < 1e-6);
        }
    }
}
