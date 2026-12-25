//! How the UI and the CLI talk to the indexer: the messages and their
//! framing ([`proto`]) and the named-pipe transport ([`pipe`]).

#[cfg(windows)]
pub mod pipe;
pub mod proto;
