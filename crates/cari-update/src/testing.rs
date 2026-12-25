//! Signed fixtures and a fake network, for this crate's tests and (with the
//! `testing` feature) the tests of the crates that run updates.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};

use crate::{Fetch, UpdateError};

/// The repository the fixtures belong to.
pub const REPO: &str = "cari-test/cari";
/// Public half of the test key. Not the release key.
pub const TEST_PUB: &str = include_str!("../tests/data/test.pub");
/// Stands for a release's `cari.exe`.
pub const PAYLOAD: &[u8] = include_bytes!("../tests/data/payload.bin");
/// Signature of [`PAYLOAD`] as version 1.2.0.
pub const SIG_1_2_0: &str = include_str!("../tests/data/payload-1.2.0.minisig");
/// The "latest release" response: tag v1.2.0.
pub const LATEST_JSON: &[u8] = include_bytes!("../tests/data/latest.json");
/// A captive-portal page served instead of the JSON.
pub const CAPTIVE_HTML: &[u8] = include_bytes!("../tests/data/captive.html");

pub const LATEST_URL: &str = "https://api.github.com/repos/cari-test/cari/releases/latest";
pub const EXE_URL: &str = "https://github.com/cari-test/cari/releases/download/v1.2.0/cari.exe";
pub const SIG_URL: &str =
    "https://github.com/cari-test/cari/releases/download/v1.2.0/cari.exe.minisig";

/// Serves fixed bodies by URL and counts the requests. An unknown URL is a
/// 404.
#[derive(Default)]
pub struct FakeFetch {
    pub bodies: BTreeMap<String, Vec<u8>>,
    calls: AtomicUsize,
}

impl FakeFetch {
    /// The signed 1.2.0 release of [`REPO`].
    pub fn release_1_2_0() -> FakeFetch {
        let bodies = [
            (LATEST_URL, LATEST_JSON),
            (SIG_URL, SIG_1_2_0.as_bytes()),
            (EXE_URL, PAYLOAD),
        ];
        FakeFetch {
            bodies: bodies
                .map(|(url, body)| (url.to_owned(), body.to_vec()))
                .into(),
            calls: AtomicUsize::new(0),
        }
    }

    /// Requests made so far.
    pub fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

impl Fetch for FakeFetch {
    fn get(&self, url: &str, max_bytes: usize) -> Result<Vec<u8>, UpdateError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let body = self.bodies.get(url).ok_or(UpdateError::Http(404))?;
        if body.len() > max_bytes {
            return Err(UpdateError::TooLarge);
        }
        Ok(body.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fake_fetch_serves_the_release_and_counts() {
        let fetch = FakeFetch::release_1_2_0();
        let release = crate::parse_latest(&fetch.get(LATEST_URL, 1 << 20).unwrap(), REPO).unwrap();
        let exe = fetch.get(&release.exe_url, crate::MAX_EXE).unwrap();
        let sig = String::from_utf8(fetch.get(&release.sig_url, 4096).unwrap()).unwrap();
        crate::verify_release(&exe, &sig, TEST_PUB, release.version).unwrap();
        assert!(matches!(fetch.get(EXE_URL, 10), Err(UpdateError::TooLarge)));
        assert!(matches!(
            fetch.get("https://github.com/x", 10),
            Err(UpdateError::Http(404))
        ));
        assert_eq!(fetch.calls(), 5);
    }
}
