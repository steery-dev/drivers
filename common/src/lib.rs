//! What Steery's drivers share, each keeping only what its own harness writes:
//! finding and asking the harness's executable ([`program`]), reading a transcript's
//! lines within bounds ([`lines`]), following a file the harness only appends to
//! ([`follow`]), what the kernel says of other processes ([`kernel`]), a transcript that
//! is a tree of records, read along its path in batches ([`tree`]), a delivery's receipt
//! in a transcript ([`receipt`]), an answer, such as
//! a read that said nothing, given again while the files it stood on stand as they did
//! ([`quiet`]), the MCP servers a harness's JSON configuration names ([`mcp`]), an
//! Anthropic API key as a way to give a harness a sign-in ([`anthropic`]), the check of a
//! company gateway's address and the one request that tries its key ([`gateway`]), a harness's
//! own sign-in run on a terminal of the driver's, given back what its browser returned to
//! ([`login`]), Claude Code's own sign-in and a gateway in its variables, for every harness
//! that signs in to Claude as Claude Code does ([`claude`]), the last answer of a sign-in
//! probe, kept for a plan while the probe
//! gives none ([`signed`]), when a harness last wrote its login's credentials
//! ([`credentials`]), what a harness's account has left, from its own command or its last
//! refusal for quota ([`quota`]), whose road an address a harness sends turns to is
//! ([`access`]), whether a harness reaches the endpoints its configuration names ([`reach`]),
//! what a driver keeps from one line of a run to the next ([`runs`]), and
//! protocol 26's `capacity` ([`capacity`]) and typed outcomes, with the one classifier of a
//! harness's failure line ([`outcome`]).

pub mod access;
pub mod anthropic;
pub mod bundle_login;
pub mod bundle_probe;
pub mod calls;
pub mod capacity;
pub mod claude;
pub mod confine;
pub mod credentials;
pub mod door;
pub mod follow;
pub mod fs;
pub mod gateway;
pub mod isolation;
pub mod kernel;
pub mod lines;
pub mod live;
pub mod live_call;
pub mod login;
pub mod mcp;
pub mod outcome;
pub mod program;
pub mod quiet;
pub mod quota;
pub mod reach;
pub mod receipt;
pub mod runs;
pub mod signed;
pub mod time;
pub mod tree;
pub mod wire;
