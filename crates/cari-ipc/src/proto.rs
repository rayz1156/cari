//! The pipe protocol. Every message is one frame: a u32 little-endian
//! payload length followed by the postcard encoding of the message.
//! Requests are at most [`MAX_REQUEST`] bytes and responses at most
//! [`MAX_RESPONSE`]; a frame claiming more is refused before its body is
//! read.

use std::io::{self, Read, Write};

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

pub use cari_core::i18n::{Lang, LoadWarning};
pub use cari_core::search::SortKey;

/// Bumped whenever a message changes shape.
pub const PROTO_VERSION: u32 = 3;
/// Largest request payload, in bytes.
pub const MAX_REQUEST: usize = 1 << 20;
/// Largest response payload, in bytes.
pub const MAX_RESPONSE: usize = 64 << 20;

/// Bytes of the length prefix.
const HEADER: usize = 4;
/// Body buffer reserved up front; larger bodies grow as they are read.
const INITIAL_BODY: usize = 64 * 1024;

/// Client to indexer.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub enum Request {
    /// First message on a connection.
    Hello {
        version: u32,
    },
    Search(SearchReq),
    /// More rows of the results of search `seq`.
    Page {
        seq: u64,
        offset: u32,
        count: u32,
    },
    Status,
    Reindex,
    /// Stops the indexer (it saves first and answers [`Response::Ok`]).
    ///
    /// **Frozen.** Accepted as the first message of a connection, without a
    /// `Hello`, by this version of the indexer and every later one, so any
    /// Cari can stop an indexer of another version. Its encoding must never
    /// change: postcard variant tag [`SHUTDOWN_TAG`], the whole frame
    /// [`SHUTDOWN_FRAME`]. So no variant may be added before it or this
    /// one removed; new requests go after it.
    Shutdown,
}

/// The postcard tag of [`Request::Shutdown`]; frozen (see there).
pub const SHUTDOWN_TAG: u8 = 5;
/// The whole frame of [`Request::Shutdown`]: length 1, then its tag.
pub const SHUTDOWN_FRAME: [u8; 5] = [1, 0, 0, 0, SHUTDOWN_TAG];
/// The postcard tag of [`Response::Ok`], the answer to a `Shutdown`;
/// frozen like it: no variant may be added before `Ok`.
pub const OK_TAG: u8 = 4;

/// A search. `seq` grows with each search on a connection; a newer search
/// cancels an older one.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct SearchReq {
    pub seq: u64,
    pub query: String,
    /// Rows in the first page.
    pub page: u32,
    pub sort: SortKey,
    pub descending: bool,
    /// "Papar semua fail": no privacy filtering for this request.
    pub show_all: bool,
    pub show_system: bool,
    /// Language of error messages and suggestions.
    pub lang: Lang,
}

/// Indexer to client.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub enum Response {
    Hello {
        version: u32,
        elevated: bool,
        pid: u32,
    },
    /// Rows of search `seq` from position `offset` of its `total` hits.
    /// Positions whose row the client may not see are skipped, and a page
    /// may stop early at a size limit, so `rows.len()` says nothing about
    /// where the page ended: ask for the next page at `next_offset`.
    Results {
        seq: u64,
        offset: u32,
        /// Position after the last one this page covered.
        next_offset: u32,
        total: u64,
        rows: Vec<HitRow>,
        suggestions: Vec<String>,
        elapsed_ms: u32,
        /// Entries searched.
        indexed: u64,
        /// Some volume's index may be missing recent changes.
        stale: bool,
    },
    Status {
        volumes: Vec<VolumeStatus>,
    },
    /// Already in the request's language.
    Error {
        seq: u64,
        message: String,
    },
    /// **Frozen** tag [`OK_TAG`]: the answer to a `Shutdown` sent without a
    /// `Hello` (see [`Request::Shutdown`]).
    Ok,
}

/// One hit.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct HitRow {
    pub path: String,
    /// Byte offset of the name inside `path`.
    pub name_start: u32,
    pub size: u64,
    /// FILETIME (100 ns since 1601), as in the index.
    pub mtime: i64,
    pub ctime: i64,
    pub is_dir: bool,
    pub stale: bool,
}

/// One volume, for `Status`.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct VolumeStatus {
    pub root: String,
    pub fs: String,
    pub entries: u64,
    pub fast: bool,
    pub stale: bool,
    pub index_age_s: Option<u64>,
    pub live: bool,
    /// Typed, so each client shows them in its own language.
    pub warnings: Vec<LoadWarning>,
}

/// Writes `msg` as one frame. A payload longer than `max` gives
/// `InvalidInput` and nothing is written.
pub fn write_frame<W: Write, T: Serialize>(w: &mut W, msg: &T, max: usize) -> io::Result<()> {
    // The header is reserved first and filled in once the length is known,
    // so the frame goes out in one write.
    let mut buf = postcard::to_extend(msg, vec![0u8; HEADER])
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
    let len = buf.len() - HEADER;
    let len32 = u32::try_from(len)
        .ok()
        .filter(|_| len <= max)
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("message of {len} bytes is over the {max}-byte limit"),
            )
        })?;
    buf[..HEADER].copy_from_slice(&len32.to_le_bytes());
    w.write_all(&buf)
}

/// Reads one frame. A header claiming more than `max` bytes gives
/// `InvalidData` before any of the body is read; a short body gives
/// `UnexpectedEof`; a payload that does not decode as exactly one `T` gives
/// `InvalidData`.
///
/// After any `Err` the stream position is unknown (part of a frame may
/// have been consumed), so the caller must drop the connection rather
/// than read another frame from it.
pub fn read_frame<R: Read, T: DeserializeOwned>(r: &mut R, max: usize) -> io::Result<T> {
    let mut header = [0u8; HEADER];
    r.read_exact(&mut header)?;
    let len = u32::from_le_bytes(header) as usize;
    if len > max {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("frame of {len} bytes is over the {max}-byte limit"),
        ));
    }
    // Grown as bytes arrive, so a header that lies costs no memory.
    let mut body = Vec::with_capacity(len.min(INITIAL_BODY));
    r.take(len as u64).read_to_end(&mut body)?;
    if body.len() < len {
        return Err(io::ErrorKind::UnexpectedEof.into());
    }
    match postcard::take_from_bytes(&body) {
        Ok((msg, [])) => Ok(msg),
        Ok(_) => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "bytes left over after the message",
        )),
        Err(e) => Err(io::Error::new(io::ErrorKind::InvalidData, e)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Pins the frozen encodings: an indexer of any later version must
    /// read these bytes as `Shutdown`, and its `Ok` as these.
    #[test]
    fn shutdown_and_its_ok_keep_their_encoding() {
        let mut buf = Vec::new();
        write_frame(&mut buf, &Request::Shutdown, MAX_REQUEST).unwrap();
        assert_eq!(buf, SHUTDOWN_FRAME);
        assert_eq!(buf, [1, 0, 0, 0, 5]);
        let back: Request = read_frame(&mut &SHUTDOWN_FRAME[..], MAX_REQUEST).unwrap();
        assert_eq!(back, Request::Shutdown);

        let mut ok = Vec::new();
        write_frame(&mut ok, &Response::Ok, MAX_RESPONSE).unwrap();
        assert_eq!(ok, [1, 0, 0, 0, OK_TAG]);
        assert_eq!(OK_TAG, 4);
    }

    fn row(path: &str, name_start: u32) -> HitRow {
        HitRow {
            path: path.to_string(),
            name_start,
            size: 12_345,
            mtime: 133_000_000_000_000_000,
            ctime: -1,
            is_dir: false,
            stale: true,
        }
    }

    fn roundtrip<T>(msg: &T, max: usize)
    where
        T: Serialize + DeserializeOwned + PartialEq + std::fmt::Debug,
    {
        let mut buf = Vec::new();
        write_frame(&mut buf, msg, max).unwrap();
        let len = u32::from_le_bytes(buf[..4].try_into().unwrap()) as usize;
        assert_eq!(len, buf.len() - 4);
        let mut r = &buf[..];
        let back: T = read_frame(&mut r, max).unwrap();
        assert_eq!(&back, msg);
        assert!(r.is_empty(), "the frame was not read to its end");
    }

    #[test]
    fn every_message_roundtrips() {
        let requests = [
            Request::Hello {
                version: PROTO_VERSION,
            },
            Request::Search(SearchReq {
                seq: 7,
                query: "laporan ext:pdf 日本語 🙂".into(),
                page: 200,
                sort: SortKey::Modified,
                descending: true,
                show_all: true,
                show_system: false,
                lang: Lang::Ms,
            }),
            Request::Page {
                seq: 7,
                offset: 200,
                count: 500,
            },
            Request::Status,
            Request::Reindex,
            Request::Shutdown,
        ];
        for r in &requests {
            roundtrip(r, MAX_REQUEST);
        }
        for sort in [SortKey::Name, SortKey::Path, SortKey::Size] {
            roundtrip(
                &Request::Search(SearchReq {
                    seq: u64::MAX,
                    query: String::new(),
                    page: 0,
                    sort,
                    descending: false,
                    show_all: false,
                    show_system: true,
                    lang: Lang::En,
                }),
                MAX_REQUEST,
            );
        }

        let unicode = r"C:\Users\Siti\Dokumen\ラポール 文書 — 🙂.docx";
        let name_start = unicode.rfind('\\').unwrap() as u32 + 1;
        let responses = [
            Response::Hello {
                version: PROTO_VERSION,
                elevated: true,
                pid: 4242,
            },
            Response::Results {
                seq: 7,
                offset: 0,
                next_offset: 2,
                total: 2,
                rows: vec![row(unicode, name_start), row(r"D:\", 3)],
                suggestions: vec!["laporan".into(), "lapuran".into()],
                elapsed_ms: 12,
                indexed: 2_000_000,
                stale: false,
            },
            Response::Results {
                seq: 8,
                offset: 0,
                next_offset: 0,
                total: 0,
                rows: Vec::new(),
                suggestions: Vec::new(),
                elapsed_ms: 0,
                indexed: 0,
                stale: true,
            },
            Response::Status {
                volumes: vec![
                    VolumeStatus {
                        root: r"C:\".into(),
                        fs: "NTFS".into(),
                        entries: 1_500_000,
                        fast: true,
                        stale: false,
                        index_age_s: Some(30),
                        live: true,
                        warnings: Vec::new(),
                    },
                    VolumeStatus {
                        root: r"E:\".into(),
                        fs: "exFAT".into(),
                        entries: 10,
                        fast: false,
                        stale: true,
                        index_age_s: None,
                        live: false,
                        warnings: vec![
                            LoadWarning::JournalUnavailable {
                                detail: "文件".into(),
                            },
                            LoadWarning::PrivacyIncomplete,
                        ],
                    },
                ],
            },
            Response::Error {
                seq: 9,
                message: "Regex tidak sah pada kedudukan 3: ralat".into(),
            },
            Response::Ok,
        ];
        for r in &responses {
            roundtrip(r, MAX_RESPONSE);
        }
    }

    /// Yields a header, then panics if the body is read.
    struct HeaderOnly {
        header: [u8; 4],
        pos: usize,
    }

    impl Read for HeaderOnly {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            assert!(self.pos < 4, "read past the header");
            let n = buf.len().min(4 - self.pos);
            buf[..n].copy_from_slice(&self.header[self.pos..self.pos + n]);
            self.pos += n;
            Ok(n)
        }
    }

    #[test]
    fn oversize_frame_rejected_without_allocating() {
        let mut r = HeaderOnly {
            header: (MAX_REQUEST as u32 + 1).to_le_bytes(),
            pos: 0,
        };
        let e = read_frame::<_, Request>(&mut r, MAX_REQUEST).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::InvalidData);

        let mut r = HeaderOnly {
            header: u32::MAX.to_le_bytes(),
            pos: 0,
        };
        let e = read_frame::<_, Response>(&mut r, MAX_RESPONSE).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn truncated_frame_is_unexpected_eof() {
        let mut buf = Vec::new();
        write_frame(&mut buf, &Request::Status, MAX_REQUEST).unwrap();
        // Every proper prefix: empty, part of the header, part of the body.
        let search = Request::Search(SearchReq {
            seq: 1,
            query: "nota".into(),
            page: 100,
            sort: SortKey::Name,
            descending: false,
            show_all: false,
            show_system: false,
            lang: Lang::En,
        });
        let mut long = Vec::new();
        write_frame(&mut long, &search, MAX_REQUEST).unwrap();
        for frame in [&buf, &long] {
            for cut in 0..frame.len() {
                let mut r = &frame[..cut];
                let e = read_frame::<_, Request>(&mut r, MAX_REQUEST).unwrap_err();
                assert_eq!(e.kind(), io::ErrorKind::UnexpectedEof, "cut at {cut}");
            }
        }
        // A header promising far more than is sent.
        let mut lying = (1000u32).to_le_bytes().to_vec();
        lying.extend_from_slice(&[0; 10]);
        let e = read_frame::<_, Request>(&mut &lying[..], MAX_REQUEST).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::UnexpectedEof);
    }

    #[test]
    fn garbage_payload_is_invalid_data_not_panic() {
        // xorshift64*: deterministic, no extra dependency.
        let mut state: u64 = 0x9E37_79B9_7F4A_7C15;
        let mut next = move || {
            state ^= state >> 12;
            state ^= state << 25;
            state ^= state >> 27;
            state.wrapping_mul(0x2545_F491_4F6C_DD1D)
        };
        for i in 0..10_000 {
            let len = (next() % 300) as usize;
            let mut frame = (len as u32).to_le_bytes().to_vec();
            frame.extend((0..len).map(|_| next() as u8));
            for result in [
                read_frame::<_, Request>(&mut &frame[..], MAX_REQUEST).err(),
                read_frame::<_, Response>(&mut &frame[..], MAX_RESPONSE).err(),
            ]
            .into_iter()
            .flatten()
            {
                assert_eq!(result.kind(), io::ErrorKind::InvalidData, "payload {i}");
            }
        }
        // An empty payload and a valid message followed by junk are refused.
        let e = read_frame::<_, Request>(&mut &[0u8, 0, 0, 0][..], MAX_REQUEST).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::InvalidData);
        let mut ok = Vec::new();
        write_frame(&mut ok, &Request::Status, MAX_REQUEST).unwrap();
        let mut junk = ((ok.len() - 4 + 1) as u32).to_le_bytes().to_vec();
        junk.extend_from_slice(&ok[4..]);
        junk.push(0xAA);
        let e = read_frame::<_, Request>(&mut &junk[..], MAX_REQUEST).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn write_refuses_oversize() {
        let rows: Vec<HitRow> = (0..100)
            .map(|i| row(&format!(r"C:\folder\file-{i:04}.txt"), 10))
            .collect();
        let msg = Response::Results {
            seq: 1,
            offset: 0,
            next_offset: 100,
            total: 100,
            rows,
            suggestions: Vec::new(),
            elapsed_ms: 1,
            indexed: 100,
            stale: false,
        };
        let mut out = Vec::new();
        let e = write_frame(&mut out, &msg, 1024).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::InvalidInput);
        assert!(out.is_empty(), "something was written");
        // The same message fits the real limit.
        write_frame(&mut out, &msg, MAX_RESPONSE).unwrap();
        assert!(out.len() > 1024);
    }
}
