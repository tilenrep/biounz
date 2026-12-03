#![forbid(unsafe_code)]

//! Wire types, framing, Noise transport, identity keys and configuration
//! shared by the `pilot` client and the `pilotd` server.
//!
//! One protocol runs over any byte stream: newline-delimited JSON envelopes.
//! A transport only moves bytes (OpenSSH stdio or Noise over TCP).

pub mod config;
pub mod conn;
pub mod crypto;
pub mod framing;
pub mod identity;
pub mod message;
pub mod transport;

pub use conn::{Connection, RemoteError, Welcome};
pub use crypto::{handshake_initiator, handshake_responder, NoiseStream};
pub use identity::Identity;
pub use transport::{boxed, AsyncStream, BoxStream};

/// Protocol version carried in `Hello`/`Welcome` and every envelope.
pub const PROTOCOL_VERSION: u32 = 1;
/// Maximum size of one JSON frame (16 MiB).
pub const MAX_FRAME: usize = 16 * 1024 * 1024;
/// Maximum bytes returned by a single `FsRead` request (8 MiB).
pub const MAX_FILE_READ: u64 = 8 * 1024 * 1024;
/// Handshake timeout for both transports.
pub const HANDSHAKE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);
/// Default direct-transport port.
pub const DEFAULT_DIRECT_PORT: u16 = 7777;
pub const CLIENT_NAME: &str = "pilot";
