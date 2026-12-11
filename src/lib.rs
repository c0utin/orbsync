//! Real-time two-way directory sync between two machines over one byte stream.

pub mod agents;
pub mod engine;
pub mod lock;
pub mod mcp;
pub mod proto;
pub mod state;
pub mod tunnel;
pub mod ws;

pub use engine::{Conn, run_session};
pub use proto::PeerId;
