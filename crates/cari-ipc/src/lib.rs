//! How the UI and the CLI talk to the indexer: the messages and their
//! framing ([`proto`]), the named-pipe transport ([`pipe`]) and a client's
//! handshake and timeouts ([`client`]).

#[cfg(windows)]
pub mod client;
#[cfg(windows)]
pub mod pipe;
pub mod proto;
