//! Connectivity for calls: STUN messages, an ICE agent and TURN relay
//! allocation over tokio UDP sockets. No service knowledge; the caller
//! supplies credentials and candidates.

pub mod ice;
pub mod stun;
pub mod turn;
