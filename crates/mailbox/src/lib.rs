//! The BBS mailbox, independent of how the user is connected.
//!
//! - [`session`]: login and the command interpreter
//! - [`deliver`]: posting a message (routing, filing, forward queue, BID)
//! - [`terminal`]: the line connection a session runs over

pub mod access;
pub mod auth;
mod chat;
pub mod deliver;
pub mod gateway;
pub mod onward;
pub mod paging;
pub mod session;
pub mod terminal;
pub mod totp;
pub mod ttylink;
pub mod wp;

pub use deliver::{Filed, Post, PostError, PostRules, Posted, post, post_all};
pub use onward::{Onward, OnwardLink};
pub use session::{
    Context, Ended, HeardInfo, Identity, NodeInfo, PortInfo, SID, SID_B1, conference, run,
};
pub use terminal::Terminal;

/// The span every log line of one connection is in (for the web, one
/// request): `conn` is a number that's new for each since the daemon
/// started, with the `service` and the far end's address, so one
/// connection's lines can be picked out from the rest.
pub fn connection_span(service: &str, peer: &str) -> tracing::Span {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let conn = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    tracing::info_span!("conn", conn, service, peer)
}
