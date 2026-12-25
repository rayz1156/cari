//! Win32 access to mounted volumes: listing them, scanning the `$MFT` of an
//! NTFS volume, enumerating it through the USN interface, and reading one
//! file's metadata by reference number.
//!
//! Every unsafe call sits in a small safe function returning `io::Result`
//! (or `Option`); handles and buffers are freed by RAII.

use std::alloc::{Layout, alloc_zeroed, dealloc};
use std::ffi::c_void;
use std::io;
use std::ptr::{NonNull, null, null_mut};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;

use cari_core::model::{FsKind, Meta, RawEntry, VolumeInfo};
use windows_sys::Wdk::Foundation::OBJECT_ATTRIBUTES;
use windows_sys::Wdk::Storage::FileSystem::{
    FILE_OPEN_FOR_BACKUP_INTENT, FILE_OPEN_REPARSE_POINT, FILE_SYNCHRONOUS_IO_NONALERT, NtOpenFile,
};
use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_FILE_NOT_FOUND, ERROR_HANDLE_EOF, ERROR_INVALID_PARAMETER, ERROR_MORE_DATA,
    ERROR_NO_MORE_FILES, ERROR_NOT_FOUND, GENERIC_READ, HANDLE, INVALID_HANDLE_VALUE,
    RtlNtStatusToDosError, UNICODE_STRING,
};
use windows_sys::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION, CreateFileW, FILE_BASIC_INFO, FILE_FLAG_BACKUP_SEMANTICS,
    FILE_FLAG_OPEN_REPARSE_POINT, FILE_ID_DESCRIPTOR, FILE_ID_DESCRIPTOR_0, FILE_READ_ATTRIBUTES,
    FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, FILE_STANDARD_INFO, FILE_TRAVERSE,
    FileBasicInfo, FileIdType, FileStandardInfo, FindFirstVolumeW, FindNextVolumeW,
    FindVolumeClose, GetDriveTypeW, GetFileInformationByHandle, GetFileInformationByHandleEx,
    GetVolumeInformationW, GetVolumePathNamesForVolumeNameW, OPEN_EXISTING, OpenFileById, ReadFile,
    SYNCHRONIZE,
};
use windows_sys::Win32::System::IO::{CancelIoEx, DeviceIoControl, IO_STATUS_BLOCK, OVERLAPPED};
use windows_sys::Win32::System::Ioctl::{
    FSCTL_ENUM_USN_DATA, FSCTL_GET_NTFS_VOLUME_DATA, MFT_ENUM_DATA_V0, NTFS_VOLUME_DATA_BUFFER,
};

use crate::assemble::assemble;
use crate::mft_map::{Block, Geometry, LayoutError, MftMap, Segment, mapped_bytes, plan_blocks};
use crate::record::{FIXUP_STRIDE, MftRecord, ROOT_REC_NO, RecordError, apply_fixup, parse_record};
use crate::runlist::Run;
use crate::scan::{ScanStats, parse_block, take_mft_extents};
use crate::usn::{UsnEnumError, UsnEnumeration};

/// What a scan does with one block: its first record number and record
/// count, and the bytes of its whole records.
type BlockFn<'a> = dyn FnMut(&Block, &mut [u8]) -> Result<(), ScanError> + 'a;

/// Reads a pass of blocks of the given buffer size and parses each in
/// order: [`NtfsVolume::read_pass`], or the sequential one in tests.
type ReadPass =
    fn(&NtfsVolume, &[Block], usize, &AtomicBool, &mut BlockFn<'_>) -> Result<(), ScanError>;

/// The reader thread ended without sending a block: it panicked.
fn reader_gone() -> io::Error {
    io::Error::other("the $MFT reader thread stopped")
}

/// Largest single read of the `$MFT`.
const MAX_BLOCK: u64 = 8 << 20;
/// Buffer alignment for raw volume reads; a page satisfies any sector size.
const BUF_ALIGN: usize = 4096;
const ENUM_BUF_LEN: usize = 1 << 20;

const DRIVE_REMOVABLE: u32 = 2;
const DRIVE_CDROM: u32 = 5;

#[derive(thiserror::Error, Debug)]
pub enum ScanError {
    #[error("reading the volume failed: {0}")]
    Io(#[from] io::Error),
    #[error("$MFT record 0 is damaged: {0}")]
    Record(#[from] RecordError),
    #[error("{0}")]
    Layout(#[from] LayoutError),
    /// Given up on request ([`NtfsVolume::scan_mft_cancellable`]).
    #[error("cancelled")]
    Cancelled,
}

/// A mounted volume, as listed by [`list_volumes`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VolumeDesc {
    /// `\\?\Volume{…}\`.
    pub guid_path: String,
    /// Drive roots and folder mount points, each ending in `\`.
    pub mount_points: Vec<String>,
    pub serial: u32,
    pub fs_name: String,
    pub removable: bool,
}

// ---------------------------------------------------------------- handles

/// An owned Win32 handle, closed on drop.
pub(crate) struct Handle(HANDLE);

// SAFETY: a kernel handle may be used from any thread. Handles here are
// opened for synchronous I/O, so the kernel serialises the calls made on one
// handle, and every read passes its file offset explicitly: concurrent use
// (parallel `stat_by_frn`) shares no hidden state. One consequence: a
// blocking `journal::read(.., wait = true)` holds the volume handle and
// stalls every other call on it until a record arrives, so a waiting reader
// (Plan 2's indexer) must use a handle of its own.
unsafe impl Send for Handle {}
// SAFETY: as above; `&Handle` only hands out the raw value to Win32 calls.
unsafe impl Sync for Handle {}

impl Drop for Handle {
    fn drop(&mut self) {
        // SAFETY: the handle is valid (checked on creation) and closed once.
        unsafe { CloseHandle(self.0) };
    }
}

/// A `FindFirstVolumeW` search, closed on drop.
struct VolumeSearch(HANDLE);

impl Drop for VolumeSearch {
    fn drop(&mut self) {
        // SAFETY: the handle came from a successful FindFirstVolumeW.
        unsafe { FindVolumeClose(self.0) };
    }
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain([0]).collect()
}

fn from_wide(buf: &[u16]) -> String {
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..end])
}

fn checked_handle(h: HANDLE) -> io::Result<Handle> {
    if h == INVALID_HANDLE_VALUE || h.is_null() {
        Err(io::Error::last_os_error())
    } else {
        Ok(Handle(h))
    }
}

pub(crate) fn open_path(path: &str, access: u32, share: u32, flags: u32) -> io::Result<Handle> {
    let path = wide(path);
    // SAFETY: `path` is NUL-terminated and outlives the call; no security
    // attributes or template.
    let h = unsafe {
        CreateFileW(
            path.as_ptr(),
            access,
            share,
            null(),
            OPEN_EXISTING,
            flags,
            null_mut(),
        )
    };
    checked_handle(h)
}

/// A zeroed, page-aligned byte buffer for raw volume reads.
pub(crate) struct AlignedBuf {
    ptr: NonNull<u8>,
    layout: Layout,
}

impl AlignedBuf {
    pub(crate) fn new(len: usize) -> io::Result<Self> {
        let layout = Layout::from_size_align(len.max(1), BUF_ALIGN)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
        // SAFETY: the layout has a non-zero size.
        let ptr = NonNull::new(unsafe { alloc_zeroed(layout) })
            .ok_or_else(|| io::Error::from(io::ErrorKind::OutOfMemory))?;
        Ok(Self { ptr, layout })
    }

    pub(crate) fn as_mut_slice(&mut self) -> &mut [u8] {
        // SAFETY: the allocation is `layout.size()` initialised bytes owned
        // by `self`, borrowed mutably through `&mut self`.
        unsafe { std::slice::from_raw_parts_mut(self.ptr.as_ptr(), self.layout.size()) }
    }
}

// SAFETY: the buffer owns its allocation outright and hands out access only
// through `&mut self`, so moving it to another thread shares nothing.
unsafe impl Send for AlignedBuf {}

impl Drop for AlignedBuf {
    fn drop(&mut self) {
        // SAFETY: allocated in `new` with this layout.
        unsafe { dealloc(self.ptr.as_ptr(), self.layout) };
    }
}

/// Reads exactly `buf.len()` bytes at `offset`, looping over short reads.
fn read_exact_at(h: &Handle, mut offset: u64, mut buf: &mut [u8]) -> io::Result<()> {
    while !buf.is_empty() {
        let want = u32::try_from(buf.len()).unwrap_or(u32::MAX);
        let mut ov = OVERLAPPED {
            Internal: 0,
            InternalHigh: 0,
            Anonymous: windows_sys::Win32::System::IO::OVERLAPPED_0 {
                Anonymous: windows_sys::Win32::System::IO::OVERLAPPED_0_0 {
                    Offset: offset as u32,
                    OffsetHigh: (offset >> 32) as u32,
                },
            },
            hEvent: null_mut(),
        };
        let mut got = 0u32;
        // SAFETY: `buf` is valid for `want` bytes; the handle is synchronous,
        // so OVERLAPPED only carries the offset and the call completes here.
        let ok = unsafe { ReadFile(h.0, buf.as_mut_ptr(), want, &mut got, &mut ov) };
        if ok == 0 {
            let err = io::Error::last_os_error();
            if err.raw_os_error() == Some(ERROR_HANDLE_EOF as i32) {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
            return Err(err);
        }
        if got == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        offset = offset
            .checked_add(u64::from(got))
            .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))?;
        buf = &mut buf[got as usize..];
    }
    Ok(())
}

/// `DeviceIoControl` with raw buffers; returns the bytes written to `out`.
///
/// # Safety
/// `inp` must be readable for `inp_len` bytes (or null with 0) and `out`
/// writable for `out_len` bytes, for the whole call.
unsafe fn device_io(
    h: &Handle,
    code: u32,
    inp: *const c_void,
    inp_len: usize,
    out: *mut c_void,
    out_len: usize,
) -> io::Result<usize> {
    let too_big = || io::Error::from(io::ErrorKind::InvalidInput);
    let inp_len = u32::try_from(inp_len).map_err(|_| too_big())?;
    let out_len = u32::try_from(out_len).map_err(|_| too_big())?;
    let mut returned = 0u32;
    // SAFETY: guaranteed by the caller; synchronous handle, no OVERLAPPED.
    let ok = unsafe {
        DeviceIoControl(
            h.0,
            code,
            inp,
            inp_len,
            out,
            out_len,
            &mut returned,
            null_mut(),
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(returned as usize)
}

/// A control code whose output is one plain C struct.
pub(crate) fn ioctl_out<O: Copy>(h: &Handle, code: u32, out: &mut O) -> io::Result<()> {
    // SAFETY: no input; `out` is a live `O`, written as raw bytes, and every
    // bit pattern is valid for the plain-data structs used here.
    let n = unsafe { device_io(h, code, null(), 0, (out as *mut O).cast(), size_of::<O>())? };
    if n < size_of::<O>() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "short ioctl output",
        ));
    }
    Ok(())
}

/// A control code with one plain C struct in and a byte buffer out.
pub(crate) fn ioctl_in_buf<I: Copy>(
    h: &Handle,
    code: u32,
    inp: &I,
    out: &mut [u8],
) -> io::Result<usize> {
    // SAFETY: `inp` is a live `I`; `out` is valid for its length.
    unsafe {
        device_io(
            h,
            code,
            (inp as *const I).cast(),
            size_of::<I>(),
            out.as_mut_ptr().cast(),
            out.len(),
        )
    }
}

/// The 64-bit file reference number of an open file.
fn file_reference(h: &Handle) -> io::Result<u64> {
    // SAFETY: BY_HANDLE_FILE_INFORMATION is plain data; all zero is valid.
    let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
    // SAFETY: `info` is a valid out pointer for the call.
    if unsafe { GetFileInformationByHandle(h.0, &mut info) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(u64::from(info.nFileIndexHigh) << 32 | u64::from(info.nFileIndexLow))
}

/// One `GetFileInformationByHandleEx` class into a plain C struct.
fn file_info<T: Copy>(h: &Handle, class: i32) -> Option<T> {
    let mut out = std::mem::MaybeUninit::<T>::zeroed();
    // SAFETY: `out` is writable for size_of::<T>() bytes; T is the struct
    // matching `class`.
    let ok = unsafe {
        GetFileInformationByHandleEx(h.0, class, out.as_mut_ptr().cast(), size_of::<T>() as u32)
    };
    // SAFETY: zero-initialised and then filled by the call; T is plain data.
    (ok != 0).then(|| unsafe { out.assume_init() })
}

// ---------------------------------------------------------------- listing

/// Serial number and file system name of the volume at `root` (ending in `\`).
fn volume_information(root: &str) -> io::Result<(u32, String)> {
    let root = wide(root);
    let mut serial = 0u32;
    let mut fs = [0u16; 64];
    // SAFETY: `root` is NUL-terminated; the name buffer is not requested; the
    // out pointers are valid and `fs` holds the length passed.
    let ok = unsafe {
        GetVolumeInformationW(
            root.as_ptr(),
            null_mut(),
            0,
            &mut serial,
            null_mut(),
            null_mut(),
            fs.as_mut_ptr(),
            fs.len() as u32,
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok((serial, from_wide(&fs)))
}

/// Every path the volume is mounted at.
fn volume_path_names(guid_path: &str) -> io::Result<Vec<String>> {
    let name = wide(guid_path);
    let mut buf = vec![0u16; 512];
    loop {
        let mut needed = 0u32;
        // SAFETY: `name` is NUL-terminated; `buf` holds the length passed.
        let ok = unsafe {
            GetVolumePathNamesForVolumeNameW(
                name.as_ptr(),
                buf.as_mut_ptr(),
                buf.len() as u32,
                &mut needed,
            )
        };
        if ok != 0 {
            break;
        }
        let err = io::Error::last_os_error();
        if err.raw_os_error() != Some(ERROR_MORE_DATA as i32) || needed as usize <= buf.len() {
            return Err(err);
        }
        buf.resize(needed as usize, 0);
    }
    // A list of NUL-terminated strings ending with an empty one.
    Ok(buf
        .split(|&c| c == 0)
        .take_while(|s| !s.is_empty())
        .map(String::from_utf16_lossy)
        .collect())
}

fn drive_type(root: &str) -> u32 {
    let root = wide(root);
    // SAFETY: `root` is NUL-terminated.
    unsafe { GetDriveTypeW(root.as_ptr()) }
}

/// Mounted volumes, minus CD/DVD drives and volumes with no mount point.
/// A volume whose details cannot be read (an empty card reader) is left out.
pub fn list_volumes() -> io::Result<Vec<VolumeDesc>> {
    let mut name = [0u16; 260];
    // SAFETY: `name` holds the length passed.
    let h = unsafe { FindFirstVolumeW(name.as_mut_ptr(), name.len() as u32) };
    if h == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    let search = VolumeSearch(h);

    let mut out = Vec::new();
    loop {
        if let Some(desc) = describe_volume(&from_wide(&name)) {
            out.push(desc);
        }
        // SAFETY: `search` is open; `name` holds the length passed.
        if unsafe { FindNextVolumeW(search.0, name.as_mut_ptr(), name.len() as u32) } == 0 {
            let err = io::Error::last_os_error();
            if err.raw_os_error() == Some(ERROR_NO_MORE_FILES as i32) {
                return Ok(out);
            }
            return Err(err);
        }
    }
}

fn describe_volume(guid_path: &str) -> Option<VolumeDesc> {
    let mount_points = volume_path_names(guid_path).ok()?;
    if mount_points.is_empty() {
        return None;
    }
    let kind = drive_type(guid_path);
    if kind == DRIVE_CDROM {
        return None;
    }
    let (serial, fs_name) = volume_information(guid_path).ok()?;
    Some(VolumeDesc {
        guid_path: guid_path.to_string(),
        mount_points,
        serial,
        fs_name,
        removable: kind == DRIVE_REMOVABLE,
    })
}

/// The file reference (64 bits, with the sequence number) of what `path`
/// names now. A final symbolic link or junction is not followed. Fails with
/// `NotFound` when nothing has that path.
pub fn file_id_of_path(path: &str) -> io::Result<u64> {
    // Extended-length form, so long paths open too.
    let long = if path.starts_with(r"\\") {
        path.to_string()
    } else {
        format!(r"\\?\{path}")
    };
    let h = open_path(
        &long,
        FILE_READ_ATTRIBUTES,
        FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
        FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
    )?;
    file_reference(&h)
}

/// `OBJ_CASE_INSENSITIVE`: names match as Win32 opens do.
const OBJ_CASE_INSENSITIVE: u32 = 0x40;

/// `name` (one component) inside the open folder `dir`, opened to read its
/// attributes without following a final reparse point.
fn open_relative(dir: &Handle, name: &str) -> io::Result<Handle> {
    if name.is_empty() || name.contains(['\\', '/']) {
        return Err(io::Error::new(io::ErrorKind::NotFound, "not a single name"));
    }
    let mut wide_name: Vec<u16> = name.encode_utf16().collect();
    let bytes = u16::try_from(wide_name.len() * 2)
        .map_err(|_| io::Error::new(io::ErrorKind::NotFound, "name too long"))?;
    let unicode = UNICODE_STRING {
        Length: bytes,
        MaximumLength: bytes,
        Buffer: wide_name.as_mut_ptr(),
    };
    let attrs = OBJECT_ATTRIBUTES {
        Length: size_of::<OBJECT_ATTRIBUTES>() as u32,
        RootDirectory: dir.0,
        ObjectName: &unicode,
        Attributes: OBJ_CASE_INSENSITIVE,
        SecurityDescriptor: null(),
        SecurityQualityOfService: null(),
    };
    // SAFETY: IO_STATUS_BLOCK is plain data; all zero is valid.
    let mut status_block: IO_STATUS_BLOCK = unsafe { std::mem::zeroed() };
    let mut h: HANDLE = null_mut();
    // SAFETY: every pointer is valid for the call; `unicode` and its buffer
    // outlive it.
    let status = unsafe {
        NtOpenFile(
            &mut h,
            FILE_READ_ATTRIBUTES | SYNCHRONIZE,
            &attrs,
            &mut status_block,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            FILE_OPEN_REPARSE_POINT | FILE_OPEN_FOR_BACKUP_INTENT | FILE_SYNCHRONOUS_IO_NONALERT,
        )
    };
    if status < 0 {
        // SAFETY: plain conversion of a status code.
        let code = unsafe { RtlNtStatusToDosError(status) };
        return Err(io::Error::from_raw_os_error(code as i32));
    }
    checked_handle(h)
}

// ---------------------------------------------------------------- NtfsVolume

/// An NTFS volume opened for raw reading. Needs an elevated process.
pub struct NtfsVolume {
    volume: Handle,
    /// The root directory: hint handle for `OpenFileById`.
    root_dir: Handle,
    /// `\\.\C:` or the GUID path without its trailing backslash.
    device: String,
    info: VolumeInfo,
    geo: Geometry,
    mft_start_lcn: u64,
}

/// What record 0 says about the `$MFT` itself.
struct MftHeader {
    seq: u16,
    /// Real size of its data, in bytes.
    size: u64,
    /// The extent starting at VCN 0.
    runs: Vec<Run>,
}

/// `("C:\", r"\\.\C:")` for a drive root, or the GUID path with and without
/// its trailing backslash.
fn parse_root(root: &str) -> io::Result<(String, String)> {
    let trimmed = root.trim_end_matches(['\\', '/']);
    let b = trimmed.as_bytes();
    if b.len() == 2 && b[0].is_ascii_alphabetic() && b[1] == b':' {
        let letter = char::from(b[0].to_ascii_uppercase());
        return Ok((format!("{letter}:\\"), format!(r"\\.\{letter}:")));
    }
    let is_guid = trimmed
        .get(..11)
        .is_some_and(|p| p.eq_ignore_ascii_case(r"\\?\Volume{"))
        && trimmed.ends_with('}');
    if is_guid {
        return Ok((format!("{trimmed}\\"), trimmed.to_string()));
    }
    Err(io::Error::new(
        io::ErrorKind::InvalidInput,
        format!("not a drive root or volume GUID path: {root:?}"),
    ))
}

impl NtfsVolume {
    /// Opens the volume mounted at `root` (`"C:\\"`, `"C:"` or a
    /// `\\?\Volume{…}\` path). Fails with `PermissionDenied` when the process
    /// is not elevated and `Unsupported` when the volume is not NTFS.
    pub fn open(root: &str) -> io::Result<NtfsVolume> {
        let (root, device) = parse_root(root)?;
        let (serial, fs) = volume_information(&root)?;
        if !fs.eq_ignore_ascii_case("NTFS") {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                format!("{root} is {fs}, not NTFS"),
            ));
        }
        let share_all = FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE;
        let root_dir = open_path(
            &root,
            FILE_READ_ATTRIBUTES,
            share_all,
            FILE_FLAG_BACKUP_SEMANTICS,
        )?;
        let volume = open_path(&device, GENERIC_READ, FILE_SHARE_READ | FILE_SHARE_WRITE, 0)?;

        // SAFETY: plain data; all zero is valid.
        let mut data: NTFS_VOLUME_DATA_BUFFER = unsafe { std::mem::zeroed() };
        ioctl_out(&volume, FSCTL_GET_NTFS_VOLUME_DATA, &mut data)?;
        let bad = |what: &str| io::Error::new(io::ErrorKind::InvalidData, what.to_string());
        let geo = Geometry::new(
            u64::from(data.BytesPerSector),
            u64::from(data.BytesPerCluster),
            u64::from(data.BytesPerFileRecordSegment),
        )
        .map_err(|e| bad(&e.to_string()))?;
        let mft_start_lcn =
            u64::try_from(data.MftStartLcn).map_err(|_| bad("negative MftStartLcn"))?;

        let mut vol = NtfsVolume {
            volume,
            root_dir,
            device: device.clone(),
            info: VolumeInfo {
                serial,
                root,
                fs: FsKind::Ntfs,
                root_frn: 0,
            },
            geo,
            mft_start_lcn,
        };
        // Record 5 carries the sequence number the index must match. The
        // root's file id is the same 64-bit reference read another way; a
        // mismatch would mean a wrong $MFT read (see `root_file_id`).
        vol.info.root_frn = match vol.root_record() {
            Ok(frn) => frn,
            Err(_) => vol.root_file_id()?,
        };
        Ok(vol)
    }

    pub fn info(&self) -> VolumeInfo {
        self.info.clone()
    }

    /// The raw volume handle, for the journal control codes.
    pub(crate) fn handle(&self) -> &Handle {
        &self.volume
    }

    /// The volume handle as a number, to register for device notifications
    /// (an open handle keeps a removable drive from being ejected). Valid
    /// while the volume lives.
    pub fn raw_handle(&self) -> isize {
        self.volume.0 as isize
    }

    /// Cancels I/O pending on the volume handle from any thread, such as a
    /// `journal::read(.., wait = true)` blocked until a change: that read
    /// then fails with `ERROR_OPERATION_ABORTED`. A read that starts after
    /// this call is not affected, so a stopper repeats it until the reader
    /// has seen its stop flag. `Ok` also when nothing was pending.
    pub fn cancel_io(&self) -> io::Result<()> {
        // SAFETY: the handle is open; a null OVERLAPPED cancels every
        // request this process has pending on it.
        if unsafe { CancelIoEx(self.volume.0, null()) } == 0 {
            let e = io::Error::last_os_error();
            if e.raw_os_error() != Some(ERROR_NOT_FOUND as i32) {
                return Err(e);
            }
        }
        Ok(())
    }

    /// The device path the volume handle was opened on.
    pub(crate) fn device(&self) -> &str {
        &self.device
    }

    /// The root directory's file reference as the file system reports it.
    /// It should equal `info().root_frn`, which is read from `$MFT` record 5.
    pub fn root_file_id(&self) -> io::Result<u64> {
        file_reference(&self.root_dir)
    }

    /// Reads every `$MFT` record and joins them into entries. Damaged records
    /// are skipped; see [`NtfsVolume::scan_mft_with_stats`] for how many.
    pub fn scan_mft(&self, progress: &dyn Fn(u64, u64)) -> Result<Vec<RawEntry>, ScanError> {
        self.scan_mft_with_stats(progress)
            .map(|(entries, _)| entries)
    }

    /// [`NtfsVolume::scan_mft`], also returning what was skipped.
    ///
    /// `progress(records_done, total_records)` is called after each block.
    /// Reads are pipelined: a reader thread fills the next block while this
    /// one parses the current one (see [`NtfsVolume::read_pass`]).
    pub fn scan_mft_with_stats(
        &self,
        progress: &dyn Fn(u64, u64),
    ) -> Result<(Vec<RawEntry>, ScanStats), ScanError> {
        self.scan_mft_cancellable(progress, &AtomicBool::new(false))
    }

    /// [`NtfsVolume::scan_mft_with_stats`], failing with
    /// [`ScanError::Cancelled`] once `cancel` is set. It is looked at before
    /// each block is read, so at most the reads under way are finished.
    pub fn scan_mft_cancellable(
        &self,
        progress: &dyn Fn(u64, u64),
        cancel: &AtomicBool,
    ) -> Result<(Vec<RawEntry>, ScanStats), ScanError> {
        self.scan_with(progress, MAX_BLOCK, NtfsVolume::read_pass, cancel)
    }

    /// The scan, in blocks of at most `max_block` bytes read by `read`.
    fn scan_with(
        &self,
        progress: &dyn Fn(u64, u64),
        max_block: u64,
        read: ReadPass,
        cancel: &AtomicBool,
    ) -> Result<(Vec<RawEntry>, ScanStats), ScanError> {
        let header = self.read_mft_header()?;
        let rl = self.geo.record();
        let total = header.size / rl;
        let mut map = MftMap::default();
        map.add(0, header.runs)?;

        let buf_len = self.block_buf_len(max_block);
        let mut records: Vec<MftRecord> = Vec::new();
        // At most one record each; a bogus total just fails to reserve.
        let _ = records.try_reserve_exact(usize::try_from(total).unwrap_or(usize::MAX));
        let mut stats = ScanStats::default();
        let mut next = 0;
        progress(0, total);
        while next < total {
            let segments = map.segments(self.geo.cluster())?;
            let end = total.min(mapped_bytes(&segments) / rl);
            if end <= next {
                // The rest of the $MFT lives in extents not found so far.
                return Err(LayoutError::Incomplete.into());
            }
            // The blocks of one pass are fixed: extents found while parsing
            // it only widen the mapping for the next pass.
            let blocks = plan_blocks(&segments, &self.geo, next, end, max_block)?;
            read(self, &blocks, buf_len, cancel, &mut |block, bytes| {
                let mut recs = parse_block(bytes, block.first_record, rl as usize, &mut stats);
                for (vcn, runs) in take_mft_extents(&mut recs, header.seq) {
                    map.add(vcn, runs)?;
                }
                records.append(&mut recs);
                progress(block.first_record + block.records, total);
                Ok(())
            })?;
            next = end;
        }
        // Cancelled during the last block: joining the records takes a while.
        if cancel.load(Ordering::Relaxed) {
            return Err(ScanError::Cancelled);
        }
        // Records arrive in block order, so ascending record numbers.
        Ok((assemble(records), stats))
    }

    /// Reads `blocks` in order and hands each one's records to `parse`, in
    /// order. A reader thread reads the next block into the second of two
    /// buffers (`buf_len` bytes each) while `parse` runs on this thread;
    /// they meet through a channel of capacity 1. Stops at the first error,
    /// from either side, or before the next block once `cancel` is set.
    fn read_pass(
        &self,
        blocks: &[Block],
        buf_len: usize,
        cancel: &AtomicBool,
        parse: &mut BlockFn<'_>,
    ) -> Result<(), ScanError> {
        if blocks.is_empty() {
            return Ok(());
        }
        let (free_tx, free_rx) = mpsc::channel::<AlignedBuf>();
        for _ in 0..2 {
            // Cannot fail: the receiver is alive.
            let _ = free_tx.send(AlignedBuf::new(buf_len)?);
        }
        let (full_tx, full_rx) = mpsc::sync_channel::<io::Result<AlignedBuf>>(1);
        std::thread::scope(|s| {
            s.spawn(move || {
                for block in blocks {
                    // Either channel closing means this thread stopped
                    // consuming: stop reading.
                    let Ok(mut buf) = free_rx.recv() else { return };
                    if cancel.load(Ordering::Relaxed) {
                        return;
                    }
                    let read = self.fill_block(block, &mut buf).map(|()| buf);
                    let failed = read.is_err();
                    if full_tx.send(read).is_err() || failed {
                        return;
                    }
                }
            });
            // Owns both ends this side holds, so returning (also early, on
            // an error) closes them and the reader stops; the scope then
            // joins it.
            let mut consume = move || -> Result<(), ScanError> {
                for block in blocks {
                    if cancel.load(Ordering::Relaxed) {
                        return Err(ScanError::Cancelled);
                    }
                    // A reader that saw the cancel first sends nothing more.
                    let mut buf = full_rx.recv().map_err(|_| {
                        if cancel.load(Ordering::Relaxed) {
                            ScanError::Cancelled
                        } else {
                            reader_gone().into()
                        }
                    })??;
                    parse(block, self.block_records(block, &mut buf)?)?;
                    // The reader may have finished: nothing more to fill.
                    let _ = free_tx.send(buf);
                }
                Ok(())
            };
            consume()
        })
    }

    /// [`NtfsVolume::read_pass`] without the reader thread, to check that
    /// pipelining changes nothing.
    #[cfg(test)]
    fn read_pass_sequential(
        &self,
        blocks: &[Block],
        buf_len: usize,
        cancel: &AtomicBool,
        parse: &mut BlockFn<'_>,
    ) -> Result<(), ScanError> {
        let mut buf = AlignedBuf::new(buf_len)?;
        for block in blocks {
            if cancel.load(Ordering::Relaxed) {
                return Err(ScanError::Cancelled);
            }
            self.fill_block(block, &mut buf)?;
            parse(block, self.block_records(block, &mut buf)?)?;
        }
        Ok(())
    }

    /// Every file and directory through `FSCTL_ENUM_USN_DATA`: names and
    /// parents only, sizes and times 0. Slower than the `$MFT` scan but
    /// independent of its layout. See [`UsnEnumeration`] for the root.
    ///
    /// The API reports one entry per file reference, so a hard-linked file
    /// keeps only one of its paths; nothing here can recover the others.
    ///
    /// The USN range is the whole journal (0 to `i64::MAX`): bounding it by
    /// the journal's next USN would skip every file changed during the
    /// enumeration, and a directory skipped that way would orphan its tree.
    pub fn enum_usn_data(&self) -> io::Result<Vec<RawEntry>> {
        let mut enumeration = UsnEnumeration::new(self.info.root_frn);
        // 8-byte aligned (page aligned in fact), as USN records expect.
        let mut buf = AlignedBuf::new(ENUM_BUF_LEN)?;
        loop {
            let input = MFT_ENUM_DATA_V0 {
                StartFileReferenceNumber: enumeration.start(),
                LowUsn: 0,
                HighUsn: i64::MAX,
            };
            let out = buf.as_mut_slice();
            let n = match ioctl_in_buf(&self.volume, FSCTL_ENUM_USN_DATA, &input, out) {
                Ok(n) => n,
                Err(e) if e.raw_os_error() == Some(ERROR_HANDLE_EOF as i32) => break,
                Err(e) => return Err(e),
            };
            let batch = out.get(..n).ok_or(io::ErrorKind::InvalidData)?;
            enumeration
                .add_buffer(batch)
                .map_err(|e: UsnEnumError| io::Error::new(io::ErrorKind::InvalidData, e))?;
        }
        Ok(enumeration.finish())
    }

    /// The file with reference `frn`, opened for `access`.
    fn open_by_frn(&self, frn: u64, access: u32) -> io::Result<Handle> {
        let id = FILE_ID_DESCRIPTOR {
            dwSize: size_of::<FILE_ID_DESCRIPTOR>() as u32,
            Type: FileIdType,
            Anonymous: FILE_ID_DESCRIPTOR_0 { FileId: frn as i64 },
        };
        // SAFETY: `id` is a valid descriptor; the hint is an open handle on
        // the same volume; no security attributes.
        let h = unsafe {
            OpenFileById(
                self.root_dir.0,
                &id,
                access,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                null(),
                FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
            )
        };
        checked_handle(h)
    }

    /// The file reference of what the name `name` inside the folder
    /// `parent_frn` is now, looked up through a handle on that folder, so a
    /// rename of the folder or of anything above it does not matter. Fails
    /// with `NotFound` when the folder is gone (another incarnation, or no
    /// such record) or holds no such name. A final symbolic link or
    /// junction is not followed.
    pub fn link_id(&self, parent_frn: u64, name: &str) -> io::Result<u64> {
        let dir = self
            .open_by_frn(parent_frn, FILE_TRAVERSE | FILE_READ_ATTRIBUTES)
            .map_err(|e| {
                // OpenFileById reports a missing or reused record this way.
                match e.raw_os_error().map(|c| c as u32) {
                    Some(ERROR_INVALID_PARAMETER | ERROR_FILE_NOT_FOUND) => {
                        io::Error::new(io::ErrorKind::NotFound, e)
                    }
                    _ => e,
                }
            })?;
        open_relative(&dir, name).and_then(|h| file_reference(&h))
    }

    /// Size, times and attributes of the file with reference `frn`; `None`
    /// on any error (typically: the file is gone).
    pub fn stat_by_frn(&self, frn: u64) -> Option<Meta> {
        let h = self.open_by_frn(frn, FILE_READ_ATTRIBUTES).ok()?;
        let basic: FILE_BASIC_INFO = file_info(&h, FileBasicInfo)?;
        let standard: FILE_STANDARD_INFO = file_info(&h, FileStandardInfo)?;
        Some(Meta {
            size: u64::try_from(standard.EndOfFile).ok()?,
            mtime: basic.LastWriteTime,
            ctime: basic.CreationTime,
            attrs: basic.FileAttributes,
            is_dir: standard.Directory != 0,
        })
    }

    // ------------------------------------------------------------ internals

    /// Room for one block of [`plan_blocks`] of at most `max_block` bytes,
    /// plus a sector on each side.
    fn block_buf_len(&self, max_block: u64) -> usize {
        // At most 8 MiB + 128 KiB in production: fits any usize.
        usize::try_from(max_block + 2 * self.geo.sector()).unwrap_or(usize::MAX)
    }

    /// The span of `buf` a block's reads fill, and that of its whole
    /// records, checked against the buffer.
    fn block_spans(
        &self,
        block: &Block,
        buf: &AlignedBuf,
    ) -> io::Result<(usize, std::ops::Range<usize>)> {
        let len = usize::try_from(block.buf_len()).unwrap_or(usize::MAX);
        let skip = block.skip as usize;
        let records = (block.records * self.geo.record()) as usize;
        if len > buf.layout.size() || skip + records > len {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "MFT block too large",
            ));
        }
        Ok((len, skip..skip + records))
    }

    /// Reads one block into `buf`.
    fn fill_block(&self, block: &Block, buf: &mut AlignedBuf) -> io::Result<()> {
        self.block_spans(block, buf)?;
        let buf = buf.as_mut_slice();
        let mut pos = 0;
        for piece in &block.pieces {
            let n = piece.len as usize;
            read_exact_at(&self.volume, piece.pbyte, &mut buf[pos..pos + n])?;
            pos += n;
        }
        Ok(())
    }

    /// The whole records of a block [`NtfsVolume::fill_block`] read.
    fn block_records<'b>(
        &self,
        block: &Block,
        buf: &'b mut AlignedBuf,
    ) -> io::Result<&'b mut [u8]> {
        let (_, records) = self.block_spans(block, buf)?;
        Ok(&mut buf.as_mut_slice()[records])
    }

    /// Reads one block and returns its whole records.
    fn read_block<'b>(&self, block: &Block, buf: &'b mut AlignedBuf) -> io::Result<&'b mut [u8]> {
        self.fill_block(block, buf)?;
        self.block_records(block, buf)
    }

    /// Reads and parses one record through `segments`.
    fn read_record(
        &self,
        segments: &[Segment],
        rec_no: u64,
    ) -> Result<Option<MftRecord>, ScanError> {
        let blocks = plan_blocks(segments, &self.geo, rec_no, rec_no + 1, self.geo.record())?;
        let block = blocks.first().ok_or(LayoutError::Incomplete)?;
        let len = usize::try_from(block.buf_len()).map_err(|_| LayoutError::Overflow)?;
        let mut buf = AlignedBuf::new(len)?;
        let rec = self.read_block(block, &mut buf)?;
        apply_fixup(rec, FIXUP_STRIDE)?;
        Ok(parse_record(rec, rec_no)?)
    }

    /// Record 0, read where the boot sector says the `$MFT` starts.
    fn read_mft_header(&self) -> Result<MftHeader, ScanError> {
        let start = self
            .mft_start_lcn
            .checked_mul(self.geo.cluster())
            .ok_or(LayoutError::Overflow)?;
        let first = Segment {
            vbyte: 0,
            pbyte: start,
            len: self.geo.record().next_multiple_of(self.geo.cluster()),
        };
        let rec = self
            .read_record(&[first], 0)?
            .ok_or(LayoutError::MissingRuns)?;
        match (rec.base, rec.data_lowest_vcn, rec.data_runs, rec.data_size) {
            (None, Some(0), Some(runs), Some(size)) if !runs.is_empty() => Ok(MftHeader {
                seq: rec.seq,
                size,
                runs,
            }),
            _ => Err(LayoutError::MissingRuns.into()),
        }
    }

    /// The full reference of record 5, the root directory.
    fn root_record(&self) -> Result<u64, ScanError> {
        let header = self.read_mft_header()?;
        let mut map = MftMap::default();
        map.add(0, header.runs)?;
        let segments = map.segments(self.geo.cluster())?;
        match self.read_record(&segments, ROOT_REC_NO)? {
            Some(rec) if rec.is_dir && rec.base.is_none() => Ok(rec.frn()),
            _ => Err(LayoutError::MissingRuns.into()),
        }
    }
}

#[cfg(test)]
#[path = "../tests/support/mod.rs"]
mod test_support;

/// The scan run over a synthetic `$MFT` in an ordinary file, so it needs no
/// elevation: same reads, same block planning, same parsing.
#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::test_support::RecordBuilder;
    use super::*;

    const SECTOR: u64 = 512;
    const CLUSTER: u64 = 4096;
    const RL: usize = 1024;
    const MFT_SEQ: u16 = 1;
    const ROOT: u64 = 5 | 5 << 48;

    /// A scratch directory removed on drop.
    struct Scratch(PathBuf);

    impl Scratch {
        fn new(name: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("cari-ntfs-{}-{name}", std::process::id()));
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// Writes `records` (by record number) into an image whose `$MFT`
    /// clusters are `extents` (VCN order), and opens it as a volume.
    fn image(
        scratch: &Scratch,
        clusters: u64,
        mft_vcn_to_lcn: &[u64],
        records: Vec<(u64, Vec<u8>)>,
    ) -> NtfsVolume {
        let mut img = vec![0u8; (clusters * CLUSTER) as usize];
        for (rec_no, bytes) in records {
            let vbyte = rec_no * RL as u64;
            let lcn = mft_vcn_to_lcn[(vbyte / CLUSTER) as usize];
            let at = (lcn * CLUSTER + vbyte % CLUSTER) as usize;
            img[at..at + bytes.len()].copy_from_slice(&bytes);
        }
        let path = scratch.0.join("volume.img");
        std::fs::write(&path, img).unwrap();
        let share = FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE;
        let dir = scratch.0.to_str().unwrap();
        NtfsVolume {
            volume: open_path(path.to_str().unwrap(), GENERIC_READ, share, 0).unwrap(),
            root_dir: open_path(dir, FILE_READ_ATTRIBUTES, share, FILE_FLAG_BACKUP_SEMANTICS)
                .unwrap(),
            device: path.to_str().unwrap().to_string(),
            info: VolumeInfo {
                serial: 0,
                root: "X:\\".into(),
                fs: FsKind::Ntfs,
                root_frn: ROOT,
            },
            geo: Geometry::new(SECTOR, CLUSTER, RL as u64).unwrap(),
            mft_start_lcn: mft_vcn_to_lcn[0],
        }
    }

    fn file(rec_no: u64, name: &str, size: u64) -> (u64, Vec<u8>) {
        let r = RecordBuilder::new(rec_no, 1)
            .std(1, 2, 0x20)
            .name(ROOT, 1, name)
            .data_nonresident(size, &[0x11, 0x01, 0x63, 0x00]);
        (rec_no, r.build(RL, SECTOR as usize))
    }

    fn root_dir() -> (u64, Vec<u8>) {
        let r = RecordBuilder::new(5, 5)
            .dir(true)
            .std(1, 2, 0x16)
            .name(ROOT, 3, ".");
        (5, r.build(RL, SECTOR as usize))
    }

    fn mft_record(real_size: u64, runlist: &[u8]) -> (u64, Vec<u8>) {
        let r = RecordBuilder::new(0, MFT_SEQ)
            .attr_list()
            .name(ROOT, 3, "$MFT")
            .data_nonresident(real_size, runlist);
        (0, r.build(RL, SECTOR as usize))
    }

    /// A 48-record $MFT in three fragments, VCNs 0-3 at LCN 10, 4-7 at
    /// LCN 30 and 8-11 at LCN 20. Record 0 maps only the first two; the
    /// third is in extension record 3.
    fn fragmented(scratch: &Scratch, with_extension: bool) -> NtfsVolume {
        let lcns = [10, 11, 12, 13, 30, 31, 32, 33, 20, 21, 22, 23];
        // Runs: (len 4, LCN 10), (len 4, LCN +20).
        let mut recs = vec![
            mft_record(48 * RL as u64, &[0x11, 0x04, 0x0A, 0x11, 0x04, 0x14, 0x00]),
            root_dir(),
            file(16, "second-fragment.txt", 100),
            file(33, "third-fragment.txt", 200),
            file(47, "last.txt", 300),
        ];
        if with_extension {
            let ext = RecordBuilder::new(3, 1)
                .base(u64::from(MFT_SEQ) << 48)
                .data_extent(8, 0, &[0x11, 0x04, 0x14, 0x00]);
            recs.push((3, ext.build(RL, SECTOR as usize)));
        }
        let mut baad = file(34, "x", 1).1;
        baad[..4].copy_from_slice(b"BAAD");
        recs.push((34, baad));
        let mut torn = file(20, "torn.txt", 1).1;
        torn[1023] ^= 0xFF;
        recs.push((20, torn));
        image(scratch, 34, &lcns, recs)
    }

    #[test]
    fn scans_a_fragmented_mft_through_its_extension_record() {
        let scratch = Scratch::new("fragmented");
        let vol = fragmented(&scratch, true);
        let calls = std::cell::RefCell::new(Vec::new());
        let (entries, stats) = vol
            .scan_mft_with_stats(&|done, total| calls.borrow_mut().push((done, total)))
            .unwrap();

        let names: Vec<(&str, u64)> = entries.iter().map(|e| (e.name.as_str(), e.size)).collect();
        assert_eq!(
            names,
            [
                ("$MFT", 48 * RL as u64),
                (".", 0),
                ("second-fragment.txt", 100),
                ("third-fragment.txt", 200),
                ("last.txt", 300),
            ]
        );
        let root = entries.iter().find(|e| e.name == ".").unwrap();
        assert_eq!((root.frn, root.parent_frn, root.is_dir), (ROOT, ROOT, true));

        assert_eq!(stats.records, 48);
        assert_eq!(stats.in_use, 6); // $MFT, extension, root, three files
        assert_eq!((stats.baad, stats.fixup_failed), (1, 1));
        assert_eq!(stats.zeroed, 40);
        assert_eq!(stats.skipped(), 42);

        let calls = calls.into_inner();
        assert_eq!(calls.first(), Some(&(0, 48)));
        assert_eq!(calls.last(), Some(&(48, 48)));
        assert!(calls.windows(2).all(|w| w[0].0 <= w[1].0));
    }

    /// A 256-record `$MFT` in three fragments: VCNs 0-31 at LCN 100, 32-47
    /// at LCN 200 and 48-63 at LCN 150, the last mapped only by extension
    /// record 3. Most records hold a file; some are damaged or zero.
    fn many_records(scratch: &Scratch) -> NtfsVolume {
        let lcns: Vec<u64> = (100..132).chain(200..216).chain(150..166).collect();
        let ext = RecordBuilder::new(3, 1)
            .base(u64::from(MFT_SEQ) << 48)
            .data_extent(48, 0, &[0x21, 0x10, 0x96, 0x00]);
        let mut recs = vec![
            // Runs: (len 32, LCN 100), (len 16, LCN +100).
            mft_record(256 * RL as u64, &[0x11, 0x20, 0x64, 0x11, 0x10, 0x64, 0x00]),
            root_dir(),
            (3, ext.build(RL, SECTOR as usize)),
        ];
        for rec_no in 16..256 {
            let mut f = file(rec_no, &format!("f{rec_no}.txt"), rec_no);
            match rec_no % 17 {
                0 => f.1[..4].copy_from_slice(b"BAAD"),
                1 => f.1[1023] ^= 0xFF,
                2 => continue,
                _ => {}
            }
            recs.push(f);
        }
        image(scratch, 216, &lcns, recs)
    }

    #[test]
    fn pipelined_scan_equals_sequential() {
        let scratch = Scratch::new("pipelined");
        let vol = many_records(&scratch);
        let run = |max_block: u64, read: ReadPass| {
            let calls = std::cell::RefCell::new(Vec::new());
            let (entries, stats) = vol
                .scan_with(
                    &|done, total| calls.borrow_mut().push((done, total)),
                    max_block,
                    read,
                    &AtomicBool::new(false),
                )
                .unwrap();
            (entries, stats, calls.into_inner())
        };
        // Blocks of three records: many blocks in each pass, and a second
        // pass for the fragment the extension record maps.
        let small = 3 * RL as u64;
        let piped = run(small, NtfsVolume::read_pass);
        let sequential = run(small, NtfsVolume::read_pass_sequential);
        assert_eq!(piped, sequential);
        let names: Vec<&str> = piped.0.iter().map(|e| e.name.as_str()).collect();
        assert!(names.contains(&"f254.txt"), "last fragment not read");
        let files = (16..256).filter(|r| r % 17 > 2).count();
        assert_eq!(names.len(), files + 2); // and $MFT and the root
        assert_eq!(piped.1.records, 256);
        assert_eq!(piped.2.last(), Some(&(256, 256)));

        // One block per pass gives the same records too.
        let whole = run(MAX_BLOCK, NtfsVolume::read_pass);
        assert_eq!((&whole.0, &whole.1), (&piped.0, &piped.1));
    }

    #[test]
    fn a_read_error_mid_pipeline_stops_the_scan() {
        let scratch = Scratch::new("pipeline-eof");
        // 64 records mapped at LCN 10.., but the image ends after 16
        // clusters: blocks after the first few fail to read.
        let lcns: Vec<u64> = (10..26).collect();
        let vol = image(
            &scratch,
            16,
            &lcns,
            vec![
                mft_record(64 * RL as u64, &[0x11, 0x10, 0x0A, 0x00]),
                root_dir(),
            ],
        );
        let err = vol
            .scan_with(
                &|_, _| {},
                2 * RL as u64,
                NtfsVolume::read_pass,
                &AtomicBool::new(false),
            )
            .unwrap_err();
        match err {
            ScanError::Io(e) => assert_eq!(e.kind(), io::ErrorKind::UnexpectedEof),
            other => panic!("{other}"),
        }
    }

    /// [`NtfsVolume::read_pass`] whose parse step fails on the fourth block.
    fn failing_parse_pass(
        vol: &NtfsVolume,
        blocks: &[Block],
        buf_len: usize,
        cancel: &AtomicBool,
        parse: &mut BlockFn<'_>,
    ) -> Result<(), ScanError> {
        assert!(blocks.len() > 8, "{} blocks", blocks.len());
        let mut seen = 0;
        let result = vol.read_pass(blocks, buf_len, cancel, &mut |block, bytes| {
            seen += 1;
            if seen == 4 {
                return Err(LayoutError::Incomplete.into());
            }
            parse(block, bytes)
        });
        assert_eq!(seen, 4, "parsing went on after the error");
        result
    }

    #[test]
    fn a_parse_error_mid_pipeline_stops_the_scan() {
        let scratch = Scratch::new("pipeline-parse");
        let vol = many_records(&scratch);
        // On another thread, so a hang fails the test instead of blocking it.
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let cancel = AtomicBool::new(false);
            let r = vol.scan_with(&|_, _| {}, 2 * RL as u64, failing_parse_pass, &cancel);
            let _ = tx.send(r.map(|_| ()).map_err(|e| e.to_string()));
        });
        let r = rx
            .recv_timeout(std::time::Duration::from_secs(20))
            .expect("the scan hung after a parse error");
        let err = r.unwrap_err();
        assert_eq!(err, ScanError::from(LayoutError::Incomplete).to_string());
    }

    #[test]
    fn mft_scan_cancelled_before_a_block_is_read() {
        let scratch = Scratch::new("pipeline-cancel");
        let vol = many_records(&scratch);
        // On another thread, so a reader left running fails the test
        // instead of blocking it.
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let cancel = AtomicBool::new(false);
            let blocks = std::cell::Cell::new(0);
            let r = vol.scan_with(
                &|done, _| {
                    // The first call, `(0, total)`, comes before any block.
                    if done > 0 {
                        blocks.set(blocks.get() + 1);
                        cancel.store(true, Ordering::Relaxed);
                    }
                },
                3 * RL as u64,
                NtfsVolume::read_pass,
                &cancel,
            );
            let _ = tx.send((matches!(r, Err(ScanError::Cancelled)), blocks.get()));
        });
        let got = rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("the scan hung after a cancel");
        assert_eq!(got, (true, 1), "(cancelled, blocks parsed)");
    }

    #[test]
    fn root_frn_comes_from_record_5() {
        let scratch = Scratch::new("root");
        let vol = fragmented(&scratch, true);
        assert_eq!(vol.root_record().unwrap(), ROOT);
    }

    #[test]
    fn a_missing_extent_is_a_layout_error() {
        let scratch = Scratch::new("missing");
        let vol = fragmented(&scratch, false);
        let err = vol.scan_mft(&|_, _| {}).unwrap_err();
        assert!(
            matches!(err, ScanError::Layout(LayoutError::Incomplete)),
            "{err}"
        );
    }

    #[test]
    fn runs_past_the_end_of_the_device_are_an_io_error() {
        let scratch = Scratch::new("short");
        // 64 records claimed and mapped (VCN 0..16 at LCN 10), but the image
        // ends after 16 clusters.
        let lcns: Vec<u64> = (10..16).collect();
        let vol = image(
            &scratch,
            16,
            &lcns,
            vec![
                mft_record(64 * RL as u64, &[0x11, 0x10, 0x0A, 0x00]),
                root_dir(),
            ],
        );
        let err = vol.scan_mft(&|_, _| {}).unwrap_err();
        match err {
            ScanError::Io(e) => assert_eq!(e.kind(), io::ErrorKind::UnexpectedEof),
            other => panic!("{other}"),
        }
    }

    #[test]
    fn a_damaged_record_0_is_an_error_not_a_panic() {
        let scratch = Scratch::new("rec0");
        let mut rec0 = mft_record(48 * RL as u64, &[0x11, 0x04, 0x0A, 0x00]).1;
        rec0[511] ^= 0xFF;
        let vol = image(&scratch, 16, &[10, 11, 12, 13], vec![(0, rec0)]);
        assert!(matches!(
            vol.scan_mft(&|_, _| {}),
            Err(ScanError::Record(RecordError::FixupMismatch))
        ));
        // No runs at all: a resident $DATA.
        let rec0 = RecordBuilder::new(0, 1).data_resident(10).build(RL, 512);
        let vol = image(&scratch, 16, &[10, 11, 12, 13], vec![(0, rec0)]);
        assert!(matches!(
            vol.scan_mft(&|_, _| {}),
            Err(ScanError::Layout(LayoutError::MissingRuns))
        ));
    }

    #[test]
    fn stat_by_frn_reads_a_real_file_and_misses_cleanly() {
        let scratch = Scratch::new("stat");
        let vol = fragmented(&scratch, true);
        let path = scratch.0.join("hello.txt");
        std::fs::write(&path, b"hello, world").unwrap();
        let share = FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE;
        let h = open_path(path.to_str().unwrap(), FILE_READ_ATTRIBUTES, share, 0).unwrap();
        let frn = file_reference(&h).unwrap();
        drop(h);

        let meta = vol.stat_by_frn(frn).unwrap();
        assert_eq!(meta.size, 12);
        assert!(!meta.is_dir);
        assert!(meta.mtime > 0 && meta.ctime > 0);

        let dir = open_path(
            scratch.0.to_str().unwrap(),
            FILE_READ_ATTRIBUTES,
            share,
            FILE_FLAG_BACKUP_SEMANTICS,
        )
        .unwrap();
        let dir_frn = file_reference(&dir).unwrap();
        assert!(vol.stat_by_frn(dir_frn).unwrap().is_dir);

        // Same record, another incarnation: the sequence number differs.
        let stale = frn.wrapping_add(1 << 48);
        assert_eq!(vol.stat_by_frn(stale), None);
        // A record number far past any real $MFT.
        assert_eq!(vol.stat_by_frn(0x0001_0000_FFFF_FFF0), None);
    }

    #[test]
    fn link_id_looks_names_up_in_the_parent_wherever_it_moved() {
        let scratch = Scratch::new("link-id");
        let vol = fragmented(&scratch, true);
        let old = scratch.0.join("lama");
        std::fs::create_dir(&old).unwrap();
        std::fs::write(old.join("a.txt"), b"x").unwrap();
        std::fs::hard_link(old.join("a.txt"), old.join("b.txt")).unwrap();
        let file = file_id_of_path(old.join("a.txt").to_str().unwrap()).unwrap();
        let parent = file_id_of_path(old.to_str().unwrap()).unwrap();
        // The folder is renamed: the lookup goes through its id, not a path.
        let new = scratch.0.join("baru");
        std::fs::rename(&old, &new).unwrap();
        assert_eq!(vol.link_id(parent, "a.txt").unwrap(), file);
        assert_eq!(vol.link_id(parent, "B.TXT").unwrap(), file);
        std::fs::remove_file(new.join("b.txt")).unwrap();
        assert_eq!(
            vol.link_id(parent, "b.txt").unwrap_err().kind(),
            io::ErrorKind::NotFound
        );
        assert_eq!(
            vol.link_id(parent, r"..\x").unwrap_err().kind(),
            io::ErrorKind::NotFound
        );
        // The folder itself gone: another incarnation, or no such record.
        let stale = parent.wrapping_add(1 << 48);
        assert_eq!(
            vol.link_id(stale, "a.txt").unwrap_err().kind(),
            io::ErrorKind::NotFound
        );
        std::fs::remove_dir_all(&new).unwrap();
        assert_eq!(
            vol.link_id(parent, "a.txt").unwrap_err().kind(),
            io::ErrorKind::NotFound
        );
    }

    #[test]
    fn file_id_of_path_names_hard_links_alike_and_misses_cleanly() {
        let scratch = Scratch::new("file-id");
        let a = scratch.0.join("a.txt");
        std::fs::write(&a, b"x").unwrap();
        let b = scratch.0.join("b.txt");
        std::fs::hard_link(&a, &b).unwrap();
        let id = |p: &std::path::Path| file_id_of_path(p.to_str().unwrap());
        let first = id(&a).unwrap();
        assert_ne!(first, 0);
        assert_eq!(id(&b).unwrap(), first);
        std::fs::remove_file(&b).unwrap();
        assert_eq!(id(&b).unwrap_err().kind(), io::ErrorKind::NotFound);
        let in_missing_dir = scratch.0.join("tiada").join("c.txt");
        assert_eq!(
            id(&in_missing_dir).unwrap_err().kind(),
            io::ErrorKind::NotFound
        );
        // Past MAX_PATH.
        let deep = scratch.0.join("d".repeat(200)).join("e".repeat(200));
        std::fs::create_dir_all(format!(r"\\?\{}", deep.display())).unwrap();
        let long = deep.join("f.txt");
        std::fs::write(format!(r"\\?\{}", long.display()), b"y").unwrap();
        assert_ne!(id(&long).unwrap(), first);
        let _ = std::fs::remove_dir_all(format!(r"\\?\{}", scratch.0.display()));
    }

    #[test]
    fn parse_root_accepts_drives_and_guid_paths() {
        assert_eq!(parse_root("c:").unwrap(), ("C:\\".into(), r"\\.\C:".into()));
        assert_eq!(
            parse_root("D:\\").unwrap(),
            ("D:\\".into(), r"\\.\D:".into())
        );
        assert_eq!(
            parse_root("e:/").unwrap(),
            ("E:\\".into(), r"\\.\E:".into())
        );
        let guid = r"\\?\Volume{056d3376-3fd5-4076-b528-5bbf27ef0953}";
        assert_eq!(
            parse_root(&format!("{guid}\\")).unwrap(),
            (format!("{guid}\\"), guid.into())
        );
        for bad in ["", "C", "1:", "CC:", r"\\?\Volume{x", r"C:\Windows"] {
            assert!(parse_root(bad).is_err(), "{bad:?}");
        }
    }
}
