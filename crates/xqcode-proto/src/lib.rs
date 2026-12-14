pub mod acp;
pub mod osc;
pub mod overlay;
pub mod pairing;
pub mod rpc;
pub mod session;
pub mod swarm;

pub use acp::*;
pub use osc::*;
pub use overlay::*;
pub use pairing::*;
pub use rpc::*;
pub use session::*;
pub use swarm::*;

#[derive(Debug, thiserror::Error)]
pub enum ProtoError {
    #[error("serialization error: {0}")]
    Serde(#[from] serde_json::Error),
    #[error("invalid protocol message: {0}")]
    Invalid(String),
}
