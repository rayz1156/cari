//! Builds synthetic MFT records for tests.
#![allow(dead_code)]

enum Attr {
    Resident {
        ty: u32,
        name: String,
        value: Vec<u8>,
    },
    NonResident {
        ty: u32,
        lowest_vcn: u64,
        real_size: u64,
        runlist: Vec<u8>,
    },
}

pub struct RecordBuilder {
    rec_no: u64,
    seq: u16,
    flags: u16,
    base: u64,
    attrs: Vec<Attr>,
}

impl RecordBuilder {
    pub fn new(rec_no: u64, seq: u16) -> Self {
        Self {
            rec_no,
            seq,
            flags: 0x0001,
            base: 0,
            attrs: Vec::new(),
        }
    }

    pub fn dir(mut self, dir: bool) -> Self {
        self.flags = (self.flags & !0x0002) | if dir { 0x0002 } else { 0 };
        self
    }

    pub fn deleted(mut self) -> Self {
        self.flags &= !0x0001;
        self
    }

    pub fn base(mut self, frn: u64) -> Self {
        self.base = frn;
        self
    }

    fn resident(mut self, ty: u32, name: &str, value: Vec<u8>) -> Self {
        self.attrs.push(Attr::Resident {
            ty,
            name: name.to_string(),
            value,
        });
        self
    }

    pub fn std(self, ctime: i64, mtime: i64, attrs: u32) -> Self {
        let mut v = vec![0u8; 0x48];
        v[0x00..0x08].copy_from_slice(&ctime.to_le_bytes());
        v[0x08..0x10].copy_from_slice(&mtime.to_le_bytes());
        v[0x20..0x24].copy_from_slice(&attrs.to_le_bytes());
        self.resident(0x10, "", v)
    }

    pub fn attr_list(self) -> Self {
        self.resident(0x20, "", vec![0u8; 0x20])
    }

    pub fn name(self, parent_frn: u64, namespace: u8, name: &str) -> Self {
        let units: Vec<u16> = name.encode_utf16().collect();
        self.name_utf16(parent_frn, namespace, &units)
    }

    pub fn name_utf16(self, parent_frn: u64, namespace: u8, units: &[u16]) -> Self {
        let mut v = vec![0u8; 0x42];
        v[0x00..0x08].copy_from_slice(&parent_frn.to_le_bytes());
        v[0x40] = units.len() as u8;
        v[0x41] = namespace;
        v.extend(units.iter().flat_map(|u| u.to_le_bytes()));
        self.resident(0x30, "", v)
    }

    pub fn data_resident(self, len: usize) -> Self {
        self.resident(0x80, "", vec![0xAB; len])
    }

    pub fn data_stream(self, stream: &str, len: usize) -> Self {
        self.resident(0x80, stream, vec![0xAB; len])
    }

    pub fn data_nonresident(self, real_size: u64, runlist: &[u8]) -> Self {
        self.data_extent(0, real_size, runlist)
    }

    pub fn data_extent(mut self, lowest_vcn: u64, real_size: u64, runlist: &[u8]) -> Self {
        self.attrs.push(Attr::NonResident {
            ty: 0x80,
            lowest_vcn,
            real_size,
            runlist: runlist.to_vec(),
        });
        self
    }

    /// Writes the record with the update sequence array applied.
    pub fn build(self, record_size: usize, bytes_per_sector: usize) -> Vec<u8> {
        const USA_OFF: usize = 0x30;
        let sectors = record_size / bytes_per_sector;
        let mut r = vec![0u8; record_size];
        r[0..4].copy_from_slice(b"FILE");
        put16(&mut r, 0x04, USA_OFF as u16);
        put16(&mut r, 0x06, sectors as u16 + 1);
        put16(&mut r, 0x10, self.seq);
        let first_attr = align8(USA_OFF + 2 * (sectors + 1));
        put16(&mut r, 0x14, first_attr as u16);
        put16(&mut r, 0x16, self.flags);
        r[0x20..0x28].copy_from_slice(&self.base.to_le_bytes());
        r[0x2C..0x30].copy_from_slice(&(self.rec_no as u32).to_le_bytes());

        let mut off = first_attr;
        for attr in self.attrs {
            let bytes = encode(attr);
            r[off..off + bytes.len()].copy_from_slice(&bytes);
            off += bytes.len();
        }
        r[off..off + 4].copy_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
        put16(&mut r, 0x18, (off + 8) as u16);

        let usn = [0x07u8, 0x00];
        r[USA_OFF..USA_OFF + 2].copy_from_slice(&usn);
        for i in 0..sectors {
            let tail = (i + 1) * bytes_per_sector - 2;
            let saved = USA_OFF + 2 * (i + 1);
            r.copy_within(tail..tail + 2, saved);
            r[tail..tail + 2].copy_from_slice(&usn);
        }
        r
    }
}

fn encode(attr: Attr) -> Vec<u8> {
    let mut a;
    match attr {
        Attr::Resident { ty, name, value } => {
            let units: Vec<u16> = name.encode_utf16().collect();
            let value_off = align8(0x18 + 2 * units.len());
            a = vec![0u8; align8(value_off + value.len())];
            a[0..4].copy_from_slice(&ty.to_le_bytes());
            a[9] = units.len() as u8;
            put16(&mut a, 0x0A, 0x18);
            a[0x10..0x14].copy_from_slice(&(value.len() as u32).to_le_bytes());
            put16(&mut a, 0x14, value_off as u16);
            for (i, u) in units.iter().enumerate() {
                put16(&mut a, 0x18 + 2 * i, *u);
            }
            a[value_off..value_off + value.len()].copy_from_slice(&value);
        }
        Attr::NonResident {
            ty,
            lowest_vcn,
            real_size,
            runlist,
        } => {
            a = vec![0u8; align8(0x40 + runlist.len())];
            a[0..4].copy_from_slice(&ty.to_le_bytes());
            a[8] = 1;
            a[0x10..0x18].copy_from_slice(&lowest_vcn.to_le_bytes());
            put16(&mut a, 0x20, 0x40);
            a[0x30..0x38].copy_from_slice(&real_size.to_le_bytes());
            a[0x40..0x40 + runlist.len()].copy_from_slice(&runlist);
        }
    }
    let len = a.len() as u32;
    a[4..8].copy_from_slice(&len.to_le_bytes());
    a
}

fn put16(b: &mut [u8], off: usize, v: u16) {
    b[off..off + 2].copy_from_slice(&v.to_le_bytes());
}

fn align8(n: usize) -> usize {
    n.div_ceil(8) * 8
}

/// Builds a `FSCTL_READ_USN_JOURNAL` style output buffer.
pub struct UsnBufBuilder {
    buf: Vec<u8>,
}

/// Fields of one synthetic USN record.
#[derive(Clone)]
pub struct Usn {
    pub frn: u64,
    pub parent: u64,
    pub usn: i64,
    pub timestamp: i64,
    pub reason: u32,
    pub attrs: u32,
    pub name: String,
}

impl UsnBufBuilder {
    pub fn new(next_usn: i64) -> Self {
        Self {
            buf: next_usn.to_le_bytes().to_vec(),
        }
    }

    pub fn v2(mut self, r: &Usn) -> Self {
        let name = utf16le(&r.name);
        let len = align8(60 + name.len());
        let mut b = vec![0u8; len];
        b[0..4].copy_from_slice(&(len as u32).to_le_bytes());
        put16(&mut b, 4, 2);
        b[8..16].copy_from_slice(&r.frn.to_le_bytes());
        b[16..24].copy_from_slice(&r.parent.to_le_bytes());
        b[24..32].copy_from_slice(&r.usn.to_le_bytes());
        b[32..40].copy_from_slice(&r.timestamp.to_le_bytes());
        b[40..44].copy_from_slice(&r.reason.to_le_bytes());
        b[52..56].copy_from_slice(&r.attrs.to_le_bytes());
        put16(&mut b, 56, name.len() as u16);
        put16(&mut b, 58, 60);
        b[60..60 + name.len()].copy_from_slice(&name);
        self.buf.extend(b);
        self
    }

    /// `frn_hi` / `parent_hi` are the high halves of the 128-bit ids.
    pub fn v3(mut self, r: &Usn, frn_hi: u64, parent_hi: u64) -> Self {
        let name = utf16le(&r.name);
        let len = align8(76 + name.len());
        let mut b = vec![0u8; len];
        b[0..4].copy_from_slice(&(len as u32).to_le_bytes());
        put16(&mut b, 4, 3);
        b[8..16].copy_from_slice(&r.frn.to_le_bytes());
        b[16..24].copy_from_slice(&frn_hi.to_le_bytes());
        b[24..32].copy_from_slice(&r.parent.to_le_bytes());
        b[32..40].copy_from_slice(&parent_hi.to_le_bytes());
        b[40..48].copy_from_slice(&r.usn.to_le_bytes());
        b[48..56].copy_from_slice(&r.timestamp.to_le_bytes());
        b[56..60].copy_from_slice(&r.reason.to_le_bytes());
        b[68..72].copy_from_slice(&r.attrs.to_le_bytes());
        put16(&mut b, 72, name.len() as u16);
        put16(&mut b, 74, 76);
        b[76..76 + name.len()].copy_from_slice(&name);
        self.buf.extend(b);
        self
    }

    /// A record of an arbitrary major version, `len` bytes long.
    pub fn other(mut self, major: u16, len: usize) -> Self {
        let mut b = vec![0xEE; len];
        b[0..4].copy_from_slice(&(len as u32).to_le_bytes());
        put16(&mut b, 4, major);
        self.buf.extend(b);
        self
    }

    pub fn build(self) -> Vec<u8> {
        self.buf
    }
}

fn utf16le(s: &str) -> Vec<u8> {
    s.encode_utf16().flat_map(|u| u.to_le_bytes()).collect()
}
