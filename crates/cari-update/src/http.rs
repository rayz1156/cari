//! The WinHTTP fetcher: the only network code in the binary. A request is one
//! HTTPS GET carrying a fixed User-Agent and an `Accept` header, with no
//! cookies, no authentication and no certificate error ignored.

use std::ffi::c_void;
use std::io::{self, Read};
use std::ptr;
use std::time::{Duration, Instant};

use windows::Win32::Networking::WinHttp::{
    WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY, WINHTTP_DISABLE_AUTHENTICATION, WINHTTP_DISABLE_COOKIES,
    WINHTTP_FLAG_SECURE, WINHTTP_FLAG_SECURE_PROTOCOL_TLS1_2, WINHTTP_FLAG_SECURE_PROTOCOL_TLS1_3,
    WINHTTP_OPTION_DISABLE_FEATURE, WINHTTP_OPTION_REDIRECT_POLICY,
    WINHTTP_OPTION_REDIRECT_POLICY_DISALLOW_HTTPS_TO_HTTP, WINHTTP_OPTION_SECURE_PROTOCOLS,
    WINHTTP_QUERY_CONTENT_LENGTH, WINHTTP_QUERY_FLAG_NUMBER, WINHTTP_QUERY_STATUS_CODE,
    WinHttpCloseHandle, WinHttpConnect, WinHttpOpen, WinHttpOpenRequest, WinHttpQueryHeaders,
    WinHttpReadData, WinHttpReceiveResponse, WinHttpSendRequest, WinHttpSetOption,
    WinHttpSetTimeouts,
};
use windows::core::{HSTRING, PCWSTR, w};

use crate::{Fetch, UpdateError};

/// Sent with every request; no version, nothing about the machine.
pub const USER_AGENT: &str = "cari-update";

/// The host that serves JSON; every other URL is a release asset.
const API_HOST: &str = "api.github.com";
const RESOLVE_AND_CONNECT_MS: i32 = 10_000;
const SEND_AND_RECEIVE_MS: i32 = 30_000;
/// The longest one request may take, body included. The timeouts above
/// bound each wait, not a body that trickles in a byte at a time; past
/// this the body is not read any further (one wait may still run out).
pub const DOWNLOAD_DEADLINE: Duration = Duration::from_secs(120);

/// Splits an `https` URL into its lowercased host and its path with query.
/// Userinfo, any port but 443 and anything but printable ASCII are refused.
pub fn split_https_url(url: &str) -> Result<(String, String), UpdateError> {
    let bad = || UpdateError::BadUrl(url.to_owned());
    if !url.bytes().all(|b| b.is_ascii_graphic()) {
        return Err(bad());
    }
    let rest = url.strip_prefix("https://").ok_or_else(bad)?;
    let (authority, path) = rest.split_at(rest.find(['/', '?', '#']).unwrap_or(rest.len()));
    // Userinfo, IPv6 literals and backslashes all fail the host's charset.
    let host = authority.strip_suffix(":443").unwrap_or(authority);
    let is_host = |b: u8| b.is_ascii_alphanumeric() || b == b'.' || b == b'-';
    if host.is_empty() || !host.bytes().all(is_host) {
        return Err(bad());
    }
    // The fragment is never sent.
    let path = path.split('#').next().unwrap_or_default();
    let slash = if path.starts_with('/') { "" } else { "/" };
    Ok((host.to_ascii_lowercase(), format!("{slash}{path}")))
}

/// Reads at most `max` bytes; a body of one byte more is `TooLarge`.
pub fn read_capped(r: &mut dyn Read, max: usize) -> Result<Vec<u8>, UpdateError> {
    let mut body = Vec::new();
    r.take((max as u64).saturating_add(1))
        .read_to_end(&mut body)
        .map_err(|e| UpdateError::Network(e.to_string()))?;
    if body.len() > max {
        return Err(UpdateError::TooLarge);
    }
    Ok(body)
}

/// A reader that fails with [`io::ErrorKind::TimedOut`] once `until` has
/// passed, checked before each read.
pub struct Deadline<R> {
    inner: R,
    until: Instant,
    /// The time allowed, for the error text.
    allowed: Duration,
}

impl<R> Deadline<R> {
    /// `inner`, read until `allowed` after `started`.
    pub fn new(inner: R, started: Instant, allowed: Duration) -> Deadline<R> {
        Deadline {
            inner,
            until: started + allowed,
            allowed,
        }
    }
}

impl<R: Read> Read for Deadline<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if Instant::now() >= self.until {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                format!("the download took longer than {:?}", self.allowed),
            ));
        }
        self.inner.read(buf)
    }
}

/// [`Fetch`] over WinHTTP.
pub struct WinHttp;

impl Fetch for WinHttp {
    fn get(&self, url: &str, max_bytes: usize) -> Result<Vec<u8>, UpdateError> {
        let started = Instant::now();
        let (host, path) = split_https_url(url)?;
        let accept = if host == API_HOST {
            w!("Accept: application/vnd.github+json")
        } else {
            w!("Accept: application/octet-stream")
        };

        // Declared in this order so that they close request first.
        // SAFETY: the strings are NUL-terminated and live through each call,
        // and each parent handle is open while its child is made.
        let session = Handle::new(unsafe {
            WinHttpOpen(
                &HSTRING::from(USER_AGENT),
                WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
                PCWSTR::null(),
                PCWSTR::null(),
                0,
            )
        })?;
        // SAFETY: `session` is open.
        unsafe {
            WinHttpSetTimeouts(
                session.0,
                RESOLVE_AND_CONNECT_MS,
                RESOLVE_AND_CONNECT_MS,
                SEND_AND_RECEIVE_MS,
                SEND_AND_RECEIVE_MS,
            )
        }
        .map_err(network)?;
        // Windows 10 refuses the TLS 1.3 flag; TLS 1.2 alone is then asked for.
        let tls12 = WINHTTP_FLAG_SECURE_PROTOCOL_TLS1_2;
        session
            .set(
                WINHTTP_OPTION_SECURE_PROTOCOLS,
                tls12 | WINHTTP_FLAG_SECURE_PROTOCOL_TLS1_3,
            )
            .or_else(|_| session.set(WINHTTP_OPTION_SECURE_PROTOCOLS, tls12))?;
        // SAFETY: as above.
        let connection = Handle::new(unsafe {
            WinHttpConnect(session.0, &HSTRING::from(host.as_str()), 443, 0)
        })?;
        // SAFETY: as above; no referrer and no accept-types list.
        let request = Handle::new(unsafe {
            WinHttpOpenRequest(
                connection.0,
                w!("GET"),
                &HSTRING::from(path.as_str()),
                PCWSTR::null(),
                PCWSTR::null(),
                ptr::null(),
                WINHTTP_FLAG_SECURE,
            )
        })?;
        request.set(
            WINHTTP_OPTION_REDIRECT_POLICY,
            WINHTTP_OPTION_REDIRECT_POLICY_DISALLOW_HTTPS_TO_HTTP,
        )?;
        request.set(
            WINHTTP_OPTION_DISABLE_FEATURE,
            WINHTTP_DISABLE_COOKIES | WINHTTP_DISABLE_AUTHENTICATION,
        )?;

        // SAFETY: `accept` is a static string; there is no body.
        unsafe {
            // The binding passes the slice's length, so no NUL in it.
            WinHttpSendRequest(request.0, Some(accept.as_wide()), None, 0, 0, 0)
                .and_then(|()| WinHttpReceiveResponse(request.0, ptr::null_mut()))
        }
        .map_err(network)?;

        let status = request
            .number(WINHTTP_QUERY_STATUS_CODE)
            .ok_or_else(|| UpdateError::Network("response has no status".into()))?;
        if status != 200 {
            return Err(UpdateError::Http(status as u16));
        }
        // Refused before the body is read. A missing or unreadable header
        // leaves the cap to `read_capped`.
        if request
            .number(WINHTTP_QUERY_CONTENT_LENGTH)
            .is_some_and(|len| len as usize > max_bytes)
        {
            return Err(UpdateError::TooLarge);
        }
        read_capped(
            &mut Deadline::new(Body(&request), started, DOWNLOAD_DEADLINE),
            max_bytes,
        )
    }
}

fn network(e: windows::core::Error) -> UpdateError {
    UpdateError::Network(e.to_string())
}

/// A WinHTTP session, connection or request, closed on drop.
struct Handle(*mut c_void);

impl Handle {
    /// Takes the result of a call that returns null on failure.
    fn new(raw: *mut c_void) -> Result<Handle, UpdateError> {
        if raw.is_null() {
            return Err(network(windows::core::Error::from_thread()));
        }
        Ok(Handle(raw))
    }

    /// Sets a `u32` option.
    fn set(&self, option: u32, value: u32) -> Result<(), UpdateError> {
        // SAFETY: the handle is open and the option takes a DWORD.
        unsafe { WinHttpSetOption(Some(self.0), option, Some(&value.to_ne_bytes())) }
            .map_err(network)
    }

    /// A numeric response header of a request; `None` when it cannot be had.
    fn number(&self, header: u32) -> Option<u32> {
        let mut value = 0u32;
        let mut size = size_of::<u32>() as u32;
        // SAFETY: the buffer is a DWORD and `size` says so.
        unsafe {
            WinHttpQueryHeaders(
                self.0,
                header | WINHTTP_QUERY_FLAG_NUMBER,
                PCWSTR::null(),
                Some((&raw mut value).cast()),
                &mut size,
                ptr::null_mut(),
            )
        }
        .ok()
        .map(|()| value)
    }
}

impl Drop for Handle {
    fn drop(&mut self) {
        // SAFETY: the handle is open and closed only here.
        let _ = unsafe { WinHttpCloseHandle(self.0) };
    }
}

/// The response body of a request.
struct Body<'a>(&'a Handle);

impl Read for Body<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let len = u32::try_from(buf.len()).unwrap_or(u32::MAX);
        let mut read = 0;
        // SAFETY: `buf` holds at least `len` bytes.
        unsafe { WinHttpReadData(self.0.0, buf.as_mut_ptr().cast(), len, &mut read) }
            .map_err(io::Error::other)?;
        Ok(read as usize)
    }
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use super::*;
    use crate::{MAX_JSON, parse_latest};

    fn assert_bad_url(url: &str) {
        let got = split_https_url(url);
        assert!(matches!(got, Err(UpdateError::BadUrl(_))), "{url}: {got:?}");
    }

    #[test]
    fn http_url_is_refused() {
        for url in [
            "http://api.github.com/x",
            "ftp://api.github.com/x",
            "api.github.com/x",
        ] {
            assert_bad_url(url);
        }
        // Refused before any request is made.
        let got = WinHttp.get("http://api.github.com/x", 10);
        assert!(matches!(got, Err(UpdateError::BadUrl(_))), "{got:?}");
    }

    #[test]
    fn url_with_userinfo_or_port_is_refused() {
        for url in [
            "https://a@b/x",
            "https://a:b@github.com/x",
            "https://h:8443/x",
            "https://h:/x",
            "https:///x",
            "https://",
            "https://[::1]/x",
            "https://g\u{131}thub.com/x",
            "https://github.com\\@evil/x",
            "https://github.com/a b",
            "https://github.com/a\0b",
            "https://github.com/a\r\nX: y",
        ] {
            assert_bad_url(url);
        }
    }

    #[test]
    fn split_keeps_path_and_query() {
        for (url, host, path) in [
            (
                "https://API.GitHub.com/repos/o/n?per_page=1&x=%20",
                "api.github.com",
                "/repos/o/n?per_page=1&x=%20",
            ),
            ("https://github.com:443/a/b", "github.com", "/a/b"),
            ("https://github.com", "github.com", "/"),
            ("https://github.com?q=a@b:1", "github.com", "/?q=a@b:1"),
            ("https://github.com/a#frag", "github.com", "/a"),
        ] {
            let got = split_https_url(url).unwrap();
            assert_eq!(got, (host.to_owned(), path.to_owned()), "{url}");
        }
    }

    #[test]
    fn read_capped_refuses_oversize() {
        let read = |len: usize, max| read_capped(&mut Cursor::new(vec![7; len]), max);
        assert!(matches!(read(11, 10), Err(UpdateError::TooLarge)));
        assert_eq!(read(10, 10).unwrap(), [7; 10]);
        assert!(read(0, 0).unwrap().is_empty());
    }

    /// A body that gives one byte per read, `pause` apart.
    struct Trickle {
        left: usize,
        pause: Duration,
    }

    impl Read for Trickle {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            if self.left == 0 || buf.is_empty() {
                return Ok(0);
            }
            std::thread::sleep(self.pause);
            self.left -= 1;
            buf[0] = 7;
            Ok(1)
        }
    }

    #[test]
    fn a_body_past_the_deadline_is_not_read_on() {
        let soon = |ms| Duration::from_millis(ms);
        // In time.
        let fast = Trickle {
            left: 3,
            pause: Duration::ZERO,
        };
        assert_eq!(
            read_capped(&mut Deadline::new(fast, Instant::now(), soon(10_000)), 10).unwrap(),
            [7; 3]
        );
        // A trickle that would take about 10 s stops at the deadline.
        let slow = Trickle {
            left: 500,
            pause: Duration::from_millis(20),
        };
        let started = Instant::now();
        let got = read_capped(&mut Deadline::new(slow, started, soon(200)), 1000);
        assert!(
            matches!(&got, Err(UpdateError::Network(e)) if e.contains("longer than 200ms")),
            "{got:?}"
        );
        assert!(started.elapsed() < Duration::from_secs(5));
        // Already past: nothing is read.
        let none = Trickle {
            left: 1,
            pause: Duration::ZERO,
        };
        let mut late = Deadline::new(none, Instant::now(), Duration::ZERO);
        assert_eq!(
            late.read(&mut [0; 4]).unwrap_err().kind(),
            io::ErrorKind::TimedOut
        );
        assert_eq!(DOWNLOAD_DEADLINE, Duration::from_secs(120));
    }

    const LATEST: &str = "https://api.github.com/repos/BurntSushi/ripgrep/releases/latest";

    #[test]
    #[ignore = "network: asks api.github.com"]
    fn live_fetch_github_latest() {
        // TLS, the User-Agent GitHub insists on, and a JSON body.
        let json = WinHttp.get(LATEST, MAX_JSON).unwrap();
        let got = parse_latest(&json, "BurntSushi/ripgrep");
        assert!(
            matches!(got, Err(UpdateError::NoAsset("cari.exe"))),
            "{got:?}"
        );
    }

    #[test]
    #[ignore = "network: asks api.github.com and github.com"]
    fn live_fetch_enforces_the_cap_status_and_redirects() {
        let got = WinHttp.get(LATEST, 10);
        assert!(matches!(got, Err(UpdateError::TooLarge)), "{got:?}");

        let got = WinHttp.get(&format!("{LATEST}-no-such"), MAX_JSON);
        assert!(matches!(got, Err(UpdateError::Http(404))), "{got:?}");

        // A release asset answers 302 to another host, which is followed.
        let got = WinHttp
            .get(
                "https://github.com/BurntSushi/ripgrep/releases/download/14.1.1/\
                 ripgrep-14.1.1-x86_64-pc-windows-msvc.zip.sha256",
                4096,
            )
            .unwrap();
        assert!(got.len() >= 64, "{got:?}");
    }
}
