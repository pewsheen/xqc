use crate::session::{AgentKind, SessionId};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

pub type SwarmId = Uuid;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(tag = "pattern", rename_all = "snake_case")]
pub enum SwarmPattern {
    #[default]
    ParallelFanOut,
    TournamentBestOfN {
        versions: usize,
    },
    AdversarialRatFuzz {
        seeds: usize,
    },
    CrossModelRedTeam,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkerState {
    Queued,
    Running,
    Verified,
    Failed,
    Canceled,
    Winner,
    Discarded,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkerSpec {
    pub id: Uuid,
    pub role: String,
    pub agent: AgentKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    pub prompt: String,
    #[serde(default)]
    pub owned_paths: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    pub state: WorkerState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<SessionId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub score: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SwarmRun {
    pub id: SwarmId,
    pub mission: String,
    pub workspace_path: String,
    pub base_commit: String,
    pub pattern: SwarmPattern,
    pub workers: Vec<WorkerSpec>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// Lossless cross-model handoff packet when firing/demoting a stalled harness or switching models.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HandoffPacket {
    pub from_agent: AgentKind,
    pub to_agent: AgentKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_model: Option<String>,
    pub mission: String,
    #[serde(default)]
    pub constraints_and_walkbacks: Vec<String>,
    #[serde(default)]
    pub verified_progress: Vec<String>,
    #[serde(default)]
    pub touched_files: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_failure_repro: Option<String>,
    pub next_concrete_step: String,
}

impl HandoffPacket {
    pub fn render_markdown(&self) -> String {
        let mut out = String::new();
        out.push_str("## Handoff Packet\n");
        out.push_str(&format!(
            "- **Transfer**: `{}` -> `{}`{}\n",
            self.from_agent.as_str(),
            self.to_agent.as_str(),
            self.target_model
                .as_deref()
                .map(|m| format!(" (`{m}`)"))
                .unwrap_or_default()
        ));
        out.push_str(&format!("- **Mission**: {}\n", self.mission));
        if !self.constraints_and_walkbacks.is_empty() {
            out.push_str(&format!(
                "- **Walkbacks / Constraints**: {}\n",
                self.constraints_and_walkbacks.join("; ")
            ));
        }
        if !self.verified_progress.is_empty() {
            out.push_str(&format!(
                "- **Completed & Verified**: {}\n",
                self.verified_progress.join("; ")
            ));
        }
        if !self.touched_files.is_empty() {
            out.push_str(&format!(
                "- **Touched Files**: {}\n",
                self.touched_files.join(", ")
            ));
        }
        if let Some(repro) = &self.current_failure_repro {
            out.push_str(&format!("- **Current Failure / Repro**: `{repro}`\n"));
        }
        out.push_str(&format!(
            "- **Next Concrete Step**: {}\n",
            self.next_concrete_step
        ));
        out
    }
}

/// Deterministic failure/crash seed saved by adversarial rat/fuzz swarms.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReplaySeed {
    pub id: Uuid,
    pub name: String,
    pub seed: u64,
    pub category: String,
    pub repro_command: String,
    pub failure_summary: String,
    pub resolved: bool,
    pub created_at: DateTime<Utc>,
}

/// High-velocity Rage Engineering spellcaster shorthand extracted from text or voice prompts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "directive", rename_all = "snake_case")]
pub enum SpellcasterDirective {
    Cook,
    MegaCook,
    Swarm,
    SwarmHarder,
    SwarmLess,
    Tournament { versions: usize },
    EffortMax,
    BootIt,
    DeleteHalf,
    Overcooked,
    RouteModel { target: String },
    FireAndRecruit { fire: String, recruit: String },
}
