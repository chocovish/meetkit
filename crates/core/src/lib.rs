//! The MeetKit media server engine.
//!
//! [`Node`] owns the network sockets and a few worker threads. Each room lives on one worker, so
//! forwarding media needs no locks. Signalling is transport-agnostic: hand [`Node::join`] a
//! channel for outgoing messages and pass incoming ones to [`Session::send`].

mod allocate;
mod clock;
mod forward;
mod net;
mod node;
mod peer;
mod red;
mod room;
mod shard;
mod social;
mod speakers;
pub mod tap;

pub use forward::{Codec, is_keyframe_start};
pub use meetkit_protocol as protocol;
pub use net::NetConfig;
pub use node::{
    IceServers, JoinOptions, Node, NodeConfig, NodeError, NodeStats, RoomRef, Session, SignalOut,
};
pub use tap::Recorder;

pub(crate) type FxHashMap<K, V> = rustc_hash::FxHashMap<K, V>;
pub(crate) type FxHashSet<K> = rustc_hash::FxHashSet<K>;

/// Short random id with a type prefix, like `TR_k3v9…`.
pub fn new_id(prefix: &str) -> String {
    use rand::Rng;
    const CHARS: &[u8] = b"abcdefghijkmnpqrstuvwxyz23456789";
    let mut rng = rand::rng();
    let mut s = String::with_capacity(prefix.len() + 15);
    s.push_str(prefix);
    s.push('_');
    for _ in 0..14 {
        s.push(CHARS[rng.random_range(0..CHARS.len())] as char);
    }
    s
}
