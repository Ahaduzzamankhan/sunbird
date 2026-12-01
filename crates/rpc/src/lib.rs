//! Discord RPC's local IPC protocol for Desktop Phoenix.
//!
//! Applications built against Discord's RPC libraries look for
//! `discord-ipc-{0..9}`: a named pipe on Windows, a Unix domain socket under
//! `XDG_RUNTIME_DIR`, `TMPDIR`, `TMP`, `TEMP` or `/tmp` elsewhere. They
//! handshake with their application id and send `SET_ACTIVITY`. This crate
//! serves that endpoint and hands each validated activity to a [`Sink`], which
//! publishes it through Phoenix.
//!
//! Served: the handshake and `READY`, `SET_ACTIVITY` and clearing it, `PING`
//! and `PONG`, and `CLOSE`. Discord's other RPC commands (`SUBSCRIBE`,
//! `GET_GUILD`, voice, and the rest) are answered with its `4002` invalid
//! command error, not pretended. An endpoint another Discord client owns is
//! skipped, so a running Discord is never disturbed. The desktop runtime
//! reserves the lowest free endpoint before Phoenix starts its own RPC server,
//! because applications stop at the first endpoint that accepts them.
//!
//! The desktop runtime starts the server. Mobile builds compile this crate but
//! do not serve it.

pub mod activity;
pub mod client;
pub mod frame;
pub mod protocol;
pub mod server;
pub mod transport;

pub use activity::{
   Activity,
   Assets,
   Button,
   Invalid,
   Party,
   Secrets,
   Timestamps,
};
pub use frame::{
   Frame,
   MAX_FRAME_LEN,
   Opcode,
};
pub use protocol::Close;
pub use server::{
   Config,
   ReadyUser,
   Server,
   Sink,
};
pub use transport::{
   prebind,
   release_prebound,
};
