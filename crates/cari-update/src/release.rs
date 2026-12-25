//! The GitHub "latest release" response.

use serde::Deserialize;

use crate::{UpdateError, Version};

/// The largest `cari.exe` an update will download.
pub const MAX_EXE: usize = 16 << 20;

const EXE: &str = "cari.exe";
const SIG: &str = "cari.exe.minisig";

/// A release that carries both the exe and its signature.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Release {
    pub version: Version,
    pub tag: String,
    pub exe_url: String,
    pub sig_url: String,
}

#[derive(Deserialize)]
struct Latest {
    tag_name: String,
    draft: bool,
    prerelease: bool,
    assets: Vec<Asset>,
}

#[derive(Deserialize)]
struct Asset {
    name: String,
    size: u64,
    browser_download_url: String,
}

/// Reads the response for `repo` ("owner/name"). Both download URLs must be
/// this repo's own assets for this tag.
pub fn parse_latest(json: &[u8], repo: &str) -> Result<Release, UpdateError> {
    let latest: Latest =
        serde_json::from_slice(json).map_err(|e| UpdateError::BadJson(e.to_string()))?;
    if latest.draft || latest.prerelease {
        return Err(UpdateError::BadJson("draft or pre-release".into()));
    }
    let tag = latest.tag_name;
    let version = Version::parse(&tag)
        .ok_or_else(|| UpdateError::BadJson(format!("tag {tag:?} is not a version")))?;
    let asset = |name: &'static str| {
        latest
            .assets
            .iter()
            .find(|a| a.name == name)
            .ok_or(UpdateError::NoAsset(name))
    };
    let (exe, sig) = (asset(EXE)?, asset(SIG)?);
    for a in [exe, sig] {
        if !is_asset_url(&a.browser_download_url, repo, &tag, &a.name) {
            return Err(UpdateError::BadUrl(a.browser_download_url.clone()));
        }
    }
    if exe.size > MAX_EXE as u64 {
        return Err(UpdateError::TooLarge);
    }
    Ok(Release {
        version,
        exe_url: exe.browser_download_url.clone(),
        sig_url: sig.browser_download_url.clone(),
        tag,
    })
}

/// Exactly `https://github.com/{repo}/releases/download/{tag}/{name}`, the
/// repo in any letter case. Nothing may follow the name, so no `..` can
/// lead the request elsewhere.
fn is_asset_url(url: &str, repo: &str, tag: &str, name: &str) -> bool {
    url.strip_prefix("https://github.com/")
        .and_then(|rest| rest.split_at_checked(repo.len()))
        .is_some_and(|(owner_repo, rest)| {
            owner_repo.eq_ignore_ascii_case(repo)
                && rest
                    .strip_prefix("/releases/download/")
                    .and_then(|r| r.strip_prefix(tag))
                    .and_then(|r| r.strip_prefix('/'))
                    == Some(name)
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{CAPTIVE_HTML, EXE_URL, LATEST_JSON, REPO, SIG_URL};

    fn parse_edited(from: &str, to: &str) -> Result<Release, UpdateError> {
        let json = std::str::from_utf8(LATEST_JSON).unwrap();
        assert!(json.contains(from), "fixture has no {from:?}");
        parse_latest(json.replace(from, to).as_bytes(), REPO)
    }

    #[test]
    fn latest_json_parses() {
        let release = parse_latest(LATEST_JSON, REPO).unwrap();
        assert_eq!(
            release,
            Release {
                version: Version::parse("1.2.0").unwrap(),
                tag: "v1.2.0".into(),
                exe_url: EXE_URL.into(),
                sig_url: SIG_URL.into(),
            }
        );
        // GitHub names are case-insensitive.
        assert!(parse_latest(LATEST_JSON, "Cari-Test/CARI").is_ok());
    }

    #[test]
    fn html_body_is_bad_json() {
        let got = parse_latest(CAPTIVE_HTML, REPO);
        assert!(matches!(got, Err(UpdateError::BadJson(_))), "{got:?}");
    }

    #[test]
    fn draft_or_prerelease_is_refused() {
        for flag in ["draft", "prerelease"] {
            let got = parse_edited(&format!("\"{flag}\": false"), &format!("\"{flag}\": true"));
            assert!(matches!(got, Err(UpdateError::BadJson(_))), "{got:?}");
        }
    }

    #[test]
    fn tag_that_is_not_a_version_is_refused() {
        let got = parse_edited("\"tag_name\": \"v1.2.0\"", "\"tag_name\": \"nightly\"");
        assert!(matches!(got, Err(UpdateError::BadJson(_))), "{got:?}");
    }

    #[test]
    fn missing_signature_asset_is_no_asset() {
        let got = parse_edited("\"name\": \"cari.exe.minisig\"", "\"name\": \"notes.txt\"");
        assert!(
            matches!(got, Err(UpdateError::NoAsset("cari.exe.minisig"))),
            "{got:?}"
        );
        let got = parse_edited("\"name\": \"cari.exe\",", "\"name\": \"Cari.exe\",");
        assert!(
            matches!(got, Err(UpdateError::NoAsset("cari.exe"))),
            "{got:?}"
        );
    }

    #[test]
    fn asset_on_another_host_is_refused() {
        for url in [
            "https://evil.example/cari.exe",
            "http://github.com/cari-test/cari/releases/download/v1.2.0/cari.exe",
            "https://github.com/cari-test/cari-evil/releases/download/v1.2.0/cari.exe",
            "https://github.com/cari-test/cari/releases/download/v1.2.0/../../x/cari.exe",
        ] {
            // Quoted, so only the exe's URL changes, not the signature's.
            let got = parse_edited(&format!("\"{EXE_URL}\""), &format!("\"{url}\""));
            assert!(matches!(got, Err(UpdateError::BadUrl(_))), "{url}: {got:?}");
        }
    }

    #[test]
    fn asset_of_another_tag_is_refused() {
        let got = parse_edited("/download/v1.2.0/", "/download/v1.1.0/");
        assert!(matches!(got, Err(UpdateError::BadUrl(_))), "{got:?}");
    }

    #[test]
    fn oversized_exe_is_refused() {
        assert!(parse_edited("\"size\": 4096", "\"size\": 16777216").is_ok());
        let got = parse_edited("\"size\": 4096", "\"size\": 16777217");
        assert!(matches!(got, Err(UpdateError::TooLarge)), "{got:?}");
    }
}
