//! Loopback ports for a test daemon to bind itself.
//!
//! Binding port 0 and letting it go leaves a window before the daemon binds
//! it, and the system may hand that port to anyone in between: another
//! test's port 0, or the local end of an outgoing connection. Both come
//! from the system's ephemeral range. These ports come from below it
//! (Linux's starts at 32,768, Windows' and macOS's at 49,152), each handed
//! out once per process, so only a port some other program is listening on
//! can collide, and the bind check skips those.

use std::net::{Ipv4Addr, SocketAddr, TcpListener};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU32, Ordering};

const FIRST: u32 = 20_000;
const COUNT: u32 = 12_000;

/// A loopback port nothing is listening on, never handed out before in
/// this process.
pub fn free_port() -> SocketAddr {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    static START: OnceLock<u32> = OnceLock::new();
    // Test processes run at the same time start in different places.
    let start = *START.get_or_init(|| std::process::id().wrapping_mul(2_654_435_761) % COUNT);
    for _ in 0..COUNT {
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let port = u16::try_from(FIRST + (start + n) % COUNT).unwrap();
        let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
        if TcpListener::bind(addr).is_ok() {
            return addr;
        }
    }
    panic!("no free loopback port from {FIRST} to {}", FIRST + COUNT - 1);
}
