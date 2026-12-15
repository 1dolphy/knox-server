//! knox-loadclient: many fake Project Zomboid 42.22.2 players from one process.
//!
//! Layers, bottom up: [`wire`] (byte order helpers), [`raknet`] (clean-room RakNet 4
//! client), [`pz`] (Project Zomboid packet bodies), [`player`] (one fake player's state
//! machine), [`runner`] (many players on a few threads), [`link`] (loss and round trips
//! summed over players), [`witness`] (chunk hashes as
//! received, for the rewind session's checks). It talks only to servers on this machine
//! ([`local`]).

pub mod alloc;
pub mod link;
pub mod layout;
pub mod local;
pub mod player;
pub mod pz;
pub mod raknet;
pub mod replay;
pub mod runner;
pub mod sys;
pub mod voice_capture;
pub mod wire;
pub mod witness;

/// Unit tests run under the counting allocator and its 1 GiB heap limit, so a runaway test
/// aborts instead of exhausting the machine's memory (notes/INCIDENT-2026-11-28-oom.md).
#[cfg(test)]
#[global_allocator]
static TEST_ALLOC: alloc::Counting = alloc::Counting;
