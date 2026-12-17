//! Interleaved framing for the engine's single connection to the macOS app.
//!
//! The socket carries newline-delimited JSON. Written whole, a 75 MB board
//! owns it for as long as the app takes to read 75 MB, and every small reply
//! queued behind it waits. A queue that only reorders *between* frames cannot
//! help once such a write has started, so on a session that negotiated
//! [`CAPABILITY`] the engine cuts large frames into fragments and writes small
//! interactive frames between them.
//!
//! - [`wire`] is the framing: how a unit on the wire says which lane it
//!   belongs to, plus the app's flow-control lines.
//! - [`policy`] decides which replies may overtake.
//!
//! Frames that may not overtake ("ordered" frames) keep their exact relative
//! order, whole or fragmented, and only one of them is ever in fragments.

pub mod policy;
pub mod wire;

pub use policy::{MAX_OVERTAKING_BYTES, OvertakingGate, fits_whole, may_overtake};
pub use wire::{BulkFlow, CAPABILITY, Fragments, Lane, MAX_FRAGMENT_BYTES, Reassembler, encode_overtaking};
