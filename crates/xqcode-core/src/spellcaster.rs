use regex::Regex;
use serde::{Deserialize, Serialize};
use std::sync::OnceLock;
use xqcode_proto::SpellcasterDirective;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NormalizedPrompt {
    pub original: String,
    pub normalized: String,
    pub directives: Vec<SpellcasterDirective>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_model: Option<String>,
}

struct DictationRule {
    re: Regex,
    replacement: &'static str,
}

fn dictation_rules() -> &'static [DictationRule] {
    static RULES: OnceLock<Vec<DictationRule>> = OnceLock::new();
    RULES.get_or_init(|| {
        vec![
            DictationRule {
                re: Regex::new(r"(?i)\bastrid\b").expect("valid astrid regex"),
                replacement: "Astra'd",
            },
            DictationRule {
                re: Regex::new(r"(?i)\baggy\b").expect("valid aggy regex"),
                replacement: "agy",
            },
            DictationRule {
                re: Regex::new(r"(?i)\bcloud\s+code\b").expect("valid cloud code regex"),
                replacement: "Claude Code",
            },
        ]
    })
}

fn tournament_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)\b(?:mega\s*cook|giga\s*cook)\s+(\d+)\s+versions?\b")
            .expect("valid tournament regex")
    })
}

fn mega_cook_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)\b(?:giga\s*cook|mega\s*cook)\b").expect("valid mega cook regex")
    })
}

fn cook_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)\bcook\b").expect("valid cook regex"))
}

fn swarm_harder_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?i)\bswarm\s+it\s+harder\b|\bkeep\s+swarming\b|\bzerg\s+it\s+harder\b|\bzerg\s+rush\b",
        )
        .expect("valid swarm harder regex")
    })
}

fn swarm_less_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)\bswarm\s+(?:a\s+little\s+bit\s+)?less\b").expect("valid swarm less regex")
    })
}

fn swarm_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)\bmass\s+swarm\b|\bswarm(?:\s+it)?\b|\bzerg(?:\s+it)?\b")
            .expect("valid swarm regex")
    })
}

fn effort_max_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)\beffort\s+max\b|\bmake\s+no\s+mistakes\b")
            .expect("valid effort max regex")
    })
}

fn boot_it_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)\bboot\s+it\b|\bshow\s+proof\b").expect("valid boot it regex")
    })
}

fn delete_half_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)\bdelete\s+half\b|\bclean\s+the\s+slop\b")
            .expect("valid delete half regex")
    })
}

fn overcooked_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)\bi\s+overcooked\b|\bovercooked\b|\bforget\s+about\s+that\b")
            .expect("valid overcooked regex")
    })
}

fn astra_route_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)\bastra'?d\b").expect("valid astra'd regex"))
}

fn explicit_use_model_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)\buse\s+(agy|claude(?:\s+code)?|codex|astra|pi|opencode)\b")
            .expect("valid explicit use model regex")
    })
}

fn fire_recruit_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?i)\bfire\s+([a-z0-9._'-]+(?:\s+[a-z0-9._'-]+)?)\s+and\s+recruit\s+([a-z0-9._'-]+(?:\s+[a-z0-9._'-]+)?)",
        )
        .expect("valid fire and recruit regex")
    })
}

fn overlaps(occupied: &[(usize, usize)], start: usize, end: usize) -> bool {
    occupied.iter().any(|&(s, e)| start < e && end > s)
}

fn strip_trailing_stop_word(raw: &str) -> String {
    let trimmed = raw.trim();
    let mut parts: Vec<&str> = trimmed.split_whitespace().collect();
    if parts.len() > 1 {
        let last = parts
            .last()
            .copied()
            .unwrap_or_default()
            .to_ascii_lowercase();
        if matches!(
            last.as_str(),
            "now"
                | "immediately"
                | "please"
                | "to"
                | "for"
                | "and"
                | "then"
                | "because"
                | "on"
                | "in"
                | "with"
        ) {
            parts.pop();
        }
    }
    parts.join(" ")
}

fn canonicalize_model_name(raw: &str) -> String {
    let lower = raw.trim().to_ascii_lowercase();
    match lower.as_str() {
        "claude code" => "claude".to_string(),
        _ => lower,
    }
}

pub fn normalize_prompt(input: &str) -> NormalizedPrompt {
    let original = input.to_string();
    let mut normalized = input.to_string();
    for rule in dictation_rules() {
        normalized = rule
            .re
            .replace_all(&normalized, rule.replacement)
            .into_owned();
    }

    let mut hits: Vec<(usize, SpellcasterDirective)> = Vec::new();
    let mut occupied: Vec<(usize, usize)> = Vec::new();
    let mut target_model: Option<String> = None;

    // 1. Compound / specific directives first so sub-phrases (like "cook" inside "mega cook")
    // do not produce duplicate lower-specificity directives.
    for cap in tournament_re().captures_iter(&normalized) {
        if let (Some(m), Some(num)) = (cap.get(0), cap.get(1))
            && let Ok(versions) = num.as_str().parse::<usize>()
        {
            occupied.push((m.start(), m.end()));
            hits.push((m.start(), SpellcasterDirective::Tournament { versions }));
        }
    }

    for m in mega_cook_re().find_iter(&normalized) {
        if !overlaps(&occupied, m.start(), m.end()) {
            occupied.push((m.start(), m.end()));
            hits.push((m.start(), SpellcasterDirective::MegaCook));
        }
    }

    for m in cook_re().find_iter(&normalized) {
        if !overlaps(&occupied, m.start(), m.end()) {
            occupied.push((m.start(), m.end()));
            hits.push((m.start(), SpellcasterDirective::Cook));
        }
    }

    for m in swarm_harder_re().find_iter(&normalized) {
        if !overlaps(&occupied, m.start(), m.end()) {
            occupied.push((m.start(), m.end()));
            hits.push((m.start(), SpellcasterDirective::SwarmHarder));
        }
    }

    for m in swarm_less_re().find_iter(&normalized) {
        if !overlaps(&occupied, m.start(), m.end()) {
            occupied.push((m.start(), m.end()));
            hits.push((m.start(), SpellcasterDirective::SwarmLess));
        }
    }

    for m in swarm_re().find_iter(&normalized) {
        if !overlaps(&occupied, m.start(), m.end()) {
            occupied.push((m.start(), m.end()));
            hits.push((m.start(), SpellcasterDirective::Swarm));
        }
    }

    for m in effort_max_re().find_iter(&normalized) {
        occupied.push((m.start(), m.end()));
        hits.push((m.start(), SpellcasterDirective::EffortMax));
    }

    for m in boot_it_re().find_iter(&normalized) {
        occupied.push((m.start(), m.end()));
        hits.push((m.start(), SpellcasterDirective::BootIt));
    }

    for m in delete_half_re().find_iter(&normalized) {
        occupied.push((m.start(), m.end()));
        hits.push((m.start(), SpellcasterDirective::DeleteHalf));
    }

    for m in overcooked_re().find_iter(&normalized) {
        occupied.push((m.start(), m.end()));
        hits.push((m.start(), SpellcasterDirective::Overcooked));
    }

    for cap in fire_recruit_re().captures_iter(&normalized) {
        if let (Some(m), Some(fire_m), Some(recruit_m)) = (cap.get(0), cap.get(1), cap.get(2)) {
            let fire = strip_trailing_stop_word(fire_m.as_str());
            let recruit = strip_trailing_stop_word(recruit_m.as_str());
            if target_model.is_none() && !recruit.is_empty() {
                target_model = Some(canonicalize_model_name(&recruit));
            }
            occupied.push((m.start(), m.end()));
            hits.push((
                m.start(),
                SpellcasterDirective::FireAndRecruit { fire, recruit },
            ));
        }
    }

    for m in astra_route_re().find_iter(&normalized) {
        let target = "astra".to_string();
        target_model = Some(target.clone());
        hits.push((m.start(), SpellcasterDirective::RouteModel { target }));
    }

    for cap in explicit_use_model_re().captures_iter(&normalized) {
        if let (Some(m), Some(model_m)) = (cap.get(0), cap.get(1))
            && !overlaps(&occupied, m.start(), m.end())
        {
            let target = canonicalize_model_name(model_m.as_str());
            if target_model.is_none() {
                target_model = Some(target.clone());
            }
            hits.push((m.start(), SpellcasterDirective::RouteModel { target }));
        }
    }

    hits.sort_by_key(|(pos, _)| *pos);

    let mut directives = Vec::with_capacity(hits.len());
    for (_, directive) in hits {
        if !directives.contains(&directive) {
            directives.push(directive);
        }
    }

    NormalizedPrompt {
        original,
        normalized,
        directives,
        target_model,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn voice_dictation_normalization_preserves_word_boundaries() {
        let res = normalize_prompt(
            "Astrid, fire cloud code and recruit aggy, astridology stays untouched",
        );
        assert_eq!(
            res.normalized,
            "Astra'd, fire Claude Code and recruit agy, astridology stays untouched"
        );
        assert_eq!(res.target_model.as_deref(), Some("astra"));
        assert!(res.directives.contains(&SpellcasterDirective::RouteModel {
            target: "astra".to_string()
        }));
        assert!(
            res.directives
                .contains(&SpellcasterDirective::FireAndRecruit {
                    fire: "Claude Code".to_string(),
                    recruit: "agy".to_string(),
                })
        );
    }

    #[test]
    fn extracts_all_spellcaster_directives_without_overlap_noise() {
        let res = normalize_prompt(
            "giga cook this, megacook 5 versions, swarm, swarm it harder, swarm a little bit less, cook, effort max, make no mistakes, boot it, delete half, I overcooked, forget about that",
        );
        assert_eq!(
            res.directives,
            vec![
                SpellcasterDirective::MegaCook,
                SpellcasterDirective::Tournament { versions: 5 },
                SpellcasterDirective::Swarm,
                SpellcasterDirective::SwarmHarder,
                SpellcasterDirective::SwarmLess,
                SpellcasterDirective::Cook,
                SpellcasterDirective::EffortMax,
                SpellcasterDirective::BootIt,
                SpellcasterDirective::DeleteHalf,
                SpellcasterDirective::Overcooked,
            ]
        );
    }

    #[test]
    fn tournament_does_not_double_emit_cook_or_megacook() {
        let res = normalize_prompt("megacook 4 versions");
        assert_eq!(
            res.directives,
            vec![SpellcasterDirective::Tournament { versions: 4 }]
        );
    }

    #[test]
    fn swarm_harder_does_not_double_emit_swarm() {
        let res = normalize_prompt("Astrid, swarm it harder, effort max");
        assert_eq!(
            res.directives,
            vec![
                SpellcasterDirective::RouteModel {
                    target: "astra".to_string()
                },
                SpellcasterDirective::SwarmHarder,
                SpellcasterDirective::EffortMax,
            ]
        );
        assert_eq!(res.target_model.as_deref(), Some("astra"));
    }

    #[test]
    fn zerg_triggers_swarm_and_zerg_rush_triggers_swarm_harder() {
        let z = normalize_prompt("zerg it across all modules");
        assert_eq!(z.directives, vec![SpellcasterDirective::Swarm]);

        let zr = normalize_prompt("zerg rush the bugfixes");
        assert_eq!(zr.directives, vec![SpellcasterDirective::SwarmHarder]);
    }
}
