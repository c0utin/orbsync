//! Real-time two-way directory sync between two machines over one TCP stream.

pub mod engine;
pub mod proto;
pub mod ws;

pub use engine::run_session;
