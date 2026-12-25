//! minisign verification, bound to the version being installed.

use minisign_verify::{PublicKey, Signature};

use crate::{UpdateError, Version};

/// The build target named in every release signature.
pub const TARGET: &str = "x86_64-pc-windows-gnu";

/// The signed comment a release of `v` must carry.
pub fn trusted_comment(v: Version) -> String {
    format!("cari {v} {TARGET}")
}

/// Checks that `sig` (the text of a `.minisig`) signs `exe` under
/// `public_key` (a `.pub` file's text, or its bare base64 line) and was made
/// for `expected`, so an older signed build cannot pass as a newer one.
pub fn verify_release(
    exe: &[u8],
    sig: &str,
    public_key: &str,
    expected: Version,
) -> Result<(), UpdateError> {
    let key = decode_key(public_key)?;
    let bad = |e: minisign_verify::Error| UpdateError::BadSignature(e.to_string());
    let signature = Signature::decode(sig).map_err(bad)?;
    // `false`: no legacy (not prehashed) signatures. This also verifies the
    // trusted comment, so it is only read afterwards.
    key.verify(exe, &signature, false).map_err(bad)?;
    let expected = trusted_comment(expected);
    let got = signature.trusted_comment();
    if got != expected {
        return Err(UpdateError::WrongComment {
            expected,
            got: got.to_owned(),
        });
    }
    Ok(())
}

pub(crate) fn decode_key(public_key: &str) -> Result<PublicKey, UpdateError> {
    let text = public_key.trim();
    let key = if text.contains('\n') {
        PublicKey::decode(text)
    } else {
        PublicKey::from_base64(text)
    };
    key.map_err(|_| UpdateError::BadKey)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{PAYLOAD, SIG_1_2_0, TEST_PUB};

    const SIG_0_0_9: &str = include_str!("../tests/data/payload-0.0.9.minisig");
    const SIG_OTHER_KEY: &str = include_str!("../tests/data/payload-other-key.minisig");
    const SIG_LEGACY: &str = include_str!("../tests/data/payload-legacy.minisig");

    fn v(s: &str) -> Version {
        Version::parse(s).unwrap()
    }

    fn check(exe: &[u8], sig: &str, key: &str) -> Result<(), UpdateError> {
        verify_release(exe, sig, key, v("1.2.0"))
    }

    #[test]
    fn valid_signature_for_the_expected_version_passes() {
        check(PAYLOAD, SIG_1_2_0, TEST_PUB).unwrap();
        let bare = TEST_PUB.lines().nth(1).unwrap();
        check(PAYLOAD, SIG_1_2_0, bare).unwrap();
        check(PAYLOAD, SIG_1_2_0, &format!("{bare}\r\n")).unwrap();
    }

    #[test]
    fn signature_for_another_version_is_rejected() {
        let got = check(PAYLOAD, SIG_0_0_9, TEST_PUB);
        match got {
            Err(UpdateError::WrongComment { expected, got }) => {
                assert_eq!(expected, "cari 1.2.0 x86_64-pc-windows-gnu");
                assert_eq!(got, "cari 0.0.9 x86_64-pc-windows-gnu");
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn rewritten_trusted_comment_is_rejected() {
        let forged = SIG_0_0_9.replace("cari 0.0.9", "cari 1.2.0");
        let got = check(PAYLOAD, &forged, TEST_PUB);
        assert!(matches!(got, Err(UpdateError::BadSignature(_))), "{got:?}");
    }

    #[test]
    fn tampered_payload_is_rejected() {
        let mut exe = PAYLOAD.to_vec();
        exe[100] ^= 1;
        let got = check(&exe, SIG_1_2_0, TEST_PUB);
        assert!(matches!(got, Err(UpdateError::BadSignature(_))), "{got:?}");
    }

    #[test]
    fn signature_from_another_key_is_rejected() {
        let got = check(PAYLOAD, SIG_OTHER_KEY, TEST_PUB);
        assert!(matches!(got, Err(UpdateError::BadSignature(_))), "{got:?}");
    }

    #[test]
    fn legacy_signature_is_rejected() {
        let got = check(PAYLOAD, SIG_LEGACY, TEST_PUB);
        assert!(matches!(got, Err(UpdateError::BadSignature(_))), "{got:?}");
    }

    #[test]
    fn placeholder_key_is_bad_key() {
        for key in [
            "untrusted comment: placeholder\nNOT-A-KEY",
            "PLACEHOLDER",
            "",
        ] {
            let got = check(PAYLOAD, SIG_1_2_0, key);
            assert!(matches!(got, Err(UpdateError::BadKey)), "{key:?}: {got:?}");
        }
    }
}
