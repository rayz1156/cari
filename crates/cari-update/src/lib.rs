//! Cari's self-update: versions, GitHub release JSON and minisign
//! verification bound to the offered version, and the rate-limited check
//! that puts them together. Only [`swap`] and [`UpdateState`] write to the
//! disk, and the network is reached only through [`Fetch`].

#[cfg(windows)]
mod http;
mod release;
mod state;
#[cfg(windows)]
pub mod swap;
#[cfg(windows)]
mod updater;
mod verify;
mod version;

#[cfg(any(test, feature = "testing"))]
pub mod testing;

#[cfg(windows)]
pub use http::{USER_AGENT, WinHttp, read_capped, split_https_url};
pub use release::{MAX_EXE, Release, parse_latest};
pub use state::{CHECK_EVERY_S, RETRY_AFTER_FAIL_S, STATE_FILE, UpdateState};
#[cfg(windows)]
pub use updater::{
    API_BASE, EVERY, FIRST_AFTER, MAX_JSON, MAX_SIG, Outcome, SKIPPED_NOT_WRITABLE, Severity,
    SkipReason, UpdateConfig, UpdateThread, embedded_config, outcome_line, run_check,
    run_check_above, spawn_loop,
};
pub use verify::{TARGET, trusted_comment, verify_release};
pub use version::Version;

/// The only way the update code reaches the network.
pub trait Fetch: Send + Sync {
    /// The body at `url`; more than `max_bytes` is an error.
    fn get(&self, url: &str, max_bytes: usize) -> Result<Vec<u8>, UpdateError>;
}

/// Why a check or an update failed. The text is English and is only logged.
#[derive(Debug, thiserror::Error)]
pub enum UpdateError {
    #[error("network error: {0}")]
    Network(String),
    #[error("server answered HTTP {0}")]
    Http(u16),
    #[error("download is larger than allowed")]
    TooLarge,
    #[error("unreadable release information: {0}")]
    BadJson(String),
    #[error("release has no asset named {0}")]
    NoAsset(&'static str),
    #[error("refused URL: {0}")]
    BadUrl(String),
    #[error("the built-in public key is not a minisign key")]
    BadKey,
    #[error("bad signature: {0}")]
    BadSignature(String),
    #[error("signature is for \"{got}\", expected \"{expected}\"")]
    WrongComment { expected: String, got: String },
    #[error("offered version {offered} is older than {have}")]
    Downgrade { offered: Version, have: Version },
    #[error("file error: {0}")]
    Io(String),
    #[error("another update is in progress")]
    Busy,
}
