use std::fmt;

/// A release version, `MAJOR.MINOR.PATCH`. Ordered numerically.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Version {
    pub major: u32,
    pub minor: u32,
    pub patch: u32,
}

impl Version {
    /// "1.2.3" or "v1.2.3". Pre-release and build suffixes, and numbers
    /// with a leading zero ("1.02.3"), are refused.
    pub fn parse(s: &str) -> Option<Version> {
        let mut parts = s.strip_prefix('v').unwrap_or(s).split('.');
        let mut number = || {
            let part = parts.next()?;
            // u32::from_str alone would also take "+1"; a leading zero
            // would give one version two texts.
            if !part.bytes().all(|b| b.is_ascii_digit())
                || (part.len() > 1 && part.starts_with('0'))
            {
                return None;
            }
            part.parse::<u32>().ok()
        };
        let version = Version {
            major: number()?,
            minor: number()?,
            patch: number()?,
        };
        parts.next().is_none().then_some(version)
    }
}

impl fmt::Display for Version {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}.{}", self.major, self.minor, self.patch)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_parse_cases() {
        let v = Version {
            major: 1,
            minor: 2,
            patch: 3,
        };
        assert_eq!(Version::parse("1.2.3"), Some(v));
        assert_eq!(Version::parse("v1.2.3"), Some(v));
        assert_eq!(v.to_string(), "1.2.3");
        for bad in [
            "",
            "1.2",
            "1.2.3.4",
            "1.2.3-rc1",
            "1.2.3+x",
            "a.b.c",
            "1.2.99999999999",
            "1..3",
            "+1.2.3",
            "vv1.2.3",
            " 1.2.3",
            "01.2.3",
            "1.02.3",
            "1.2.03",
            "1.2.00",
        ] {
            assert_eq!(Version::parse(bad), None, "{bad:?}");
        }
        assert!(Version::parse("1.10.0") > Version::parse("1.9.9"));
        // A lone zero is a number, a leading zero is not (one text per
        // version, as the signed comment has it).
        assert_eq!(
            Version::parse("0.10.0"),
            Some(Version {
                major: 0,
                minor: 10,
                patch: 0
            })
        );
    }
}
