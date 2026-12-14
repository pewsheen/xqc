pub mod artifacts;
pub mod error;
pub mod git;
pub mod governor;
pub mod hub;
pub mod ledger;
#[cfg(test)]
mod model_check;
pub mod pairing;
pub mod quota;
pub mod spellcaster;
pub mod voice;
pub mod worktree;

pub use artifacts::{ArtifactServer, render_dark_markdown_html};
pub use error::{CoreError, CoreResult};
pub use git::{get_git_diff, inspect_git_status};
pub use governor::{GovernorConfig, GovernorDecision, HostTelemetry, SwarmGovernor};
pub use hub::{
    CustomizationHub, HubSyncReport, PROVIDER_DIRS, ProviderAssets, SkillEntry,
    TARGET_SYNC_PROVIDERS, discover_skills, sync_workspace_hub,
};
pub use ledger::{Ledger, QuotaRetryRecord};
pub use pairing::{
    DEFAULT_TICKET_TTL_SECS, MAX_ACTIVE_TICKETS, MAX_TICKET_TTL_SECS, MIN_TICKET_TTL_SECS,
    PairingTicketStore, ParsedPairingUri, base64url_encode_no_pad, build_pairing_uri, ct_eq,
    encode_qr_matrix, generate_secret_token, parse_pairing_uri, random_bytes, render_qr_ascii,
    sha256, sha256_hex,
};
pub use quota::{
    QuotaConfig, QuotaEngine, RetryDecision, evaluate_failure, is_usage_limit_error,
    parse_retry_after_seconds,
};
pub use spellcaster::{NormalizedPrompt, normalize_prompt};
pub use voice::{
    AudioRecorder, MockAudioRecorder, MockSttProvider, SttProvider, SystemAudioRecorder,
    VoicePipeline, WhisperCliStt, cleanup_recording_path,
};
pub use worktree::{WorktreeHandle, WorktreeManager};
