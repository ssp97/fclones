//! In-place ReFS block cloning; the Windows FSCTL copies data, it does NOT compare it.
//! All decisions that can affect file contents use the same two handles as the FSCTL.

use std::collections::{BTreeMap, HashMap};
use std::collections::hash_map::DefaultHasher;
use std::fs::{File, OpenOptions};
use std::hash::{Hash, Hasher};
use std::io::{self, Read, Seek, SeekFrom};
use std::mem::{size_of, size_of_val, zeroed};
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::os::windows::io::AsRawHandle;
use std::ptr::{null, null_mut};

use windows_sys::Win32::Foundation::{
    ERROR_ACCESS_DENIED, ERROR_INVALID_FUNCTION, ERROR_MORE_DATA, ERROR_NOT_SUPPORTED, FILETIME,
};
use windows_sys::Win32::Storage::FileSystem::{
    FileIdInfo, GetFileInformationByHandleEx, GetFinalPathNameByHandleW, GetVolumeInformationByHandleW,
    SetFileTime, FILE_NAME_OPENED, VOLUME_NAME_GUID,
    FILE_ATTRIBUTE_REPARSE_POINT, FILE_ATTRIBUTE_SPARSE_FILE, FILE_FLAG_OPEN_REPARSE_POINT,
    FILE_ID_INFO, FILE_SHARE_READ,
};
use windows_sys::Win32::System::Ioctl::{
    DUPLICATE_EXTENTS_DATA, FSCTL_DUPLICATE_EXTENTS_TO_FILE, FSCTL_GET_INTEGRITY_INFORMATION,
    FSCTL_GET_INTEGRITY_INFORMATION_BUFFER, FSCTL_GET_RETRIEVAL_POINTERS_AND_REFCOUNT,
    RETRIEVAL_POINTERS_AND_REFCOUNT_BUFFER,
};
use windows_sys::Win32::System::SystemServices::FILE_SUPPORTS_BLOCK_REFCOUNTING;
use windows_sys::Win32::System::IO::DeviceIoControl;

use crate::{FileGroup, FileId, FileInfo, FileLen, Path, PathAndMetadata};

const MAX_REQUEST: u64 = 1 << 30; // Well below ReFS's strict <4 GiB limit.

fn invalid(msg: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg)
}

fn unsupported(msg: &str) -> io::Error {
    io::Error::new(io::ErrorKind::Unsupported, msg)
}

fn checked_handle(path: &Path, expected_id: FileId, expected_len: u64, writable: bool) -> io::Result<(File, FileId, u64)> {
    let f = OpenOptions::new()
        .read(true)
        .write(writable)
        .share_mode(FILE_SHARE_READ)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path.to_path_buf())?;
    let m = f.metadata()?;
    if !m.is_file()
        || m.file_attributes() & (FILE_ATTRIBUTE_REPARSE_POINT | FILE_ATTRIBUTE_SPARSE_FILE) != 0
    {
        return Err(unsupported("only ordinary non-sparse files are supported"));
    }
    // The 64-bit FileIndex fallback used for discovery isn't unique on ReFS.
    // Require the full volume serial and 128-bit ID before modifying anything.
    let mut info: FILE_ID_INFO = unsafe { zeroed() };
    if unsafe {
        GetFileInformationByHandleEx(
            f.as_raw_handle(),
            FileIdInfo,
            (&mut info as *mut FILE_ID_INFO).cast(),
            size_of_val(&info) as u32,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    let id = FileId {
        device: info.VolumeSerialNumber,
        inode: u128::from_be_bytes(info.FileId.Identifier),
    };
    if id != expected_id || m.len() != expected_len {
        return Err(invalid("file identity or length changed before execution"));
    }
    Ok((f, id, m.len()))
}

fn checked_file(path: &PathAndMetadata) -> io::Result<(File, FileId, u64)> {
    checked_handle(&path.path, path.metadata.file_id(), path.metadata.len().0, true)
}

fn check_volume(f: &File) -> io::Result<()> {
    let mut flags = 0;
    let mut name = [0u16; 32];
    if unsafe {
        GetVolumeInformationByHandleW(
            f.as_raw_handle(),
            null_mut(),
            0,
            null_mut(),
            null_mut(),
            &mut flags,
            name.as_mut_ptr(),
            name.len() as u32,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    let end = name.iter().position(|v| *v == 0).unwrap_or(name.len());
    if !String::from_utf16_lossy(&name[..end]).eq_ignore_ascii_case("ReFS")
        || flags & FILE_SUPPORTS_BLOCK_REFCOUNTING == 0
    {
        return Err(unsupported("requires a ReFS volume with block cloning"));
    }
    Ok(())
}

fn integrity(f: &File) -> io::Result<(u16, u32, u32, u64)> {
    let mut info: FSCTL_GET_INTEGRITY_INFORMATION_BUFFER = unsafe { zeroed() };
    let mut used = 0;
    if unsafe {
        DeviceIoControl(
            f.as_raw_handle(),
            FSCTL_GET_INTEGRITY_INFORMATION,
            null(),
            0,
            (&mut info as *mut FSCTL_GET_INTEGRITY_INFORMATION_BUFFER).cast(),
            size_of_val(&info) as u32,
            &mut used,
            null_mut(),
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    if used as usize != size_of_val(&info) {
        return Err(invalid("truncated integrity information"));
    }
    Ok((
        info.ChecksumAlgorithm,
        info.Flags,
        info.ChecksumChunkSizeInBytes,
        info.ClusterSizeInBytes as u64,
    ))
}

fn compare(mut a: &File, mut b: &File, mut len: u64) -> io::Result<()> {
    let mut x = vec![0; 256 * 1024];
    let mut y = vec![0; x.len()];
    while len > 0 {
        let n = len.min(x.len() as u64) as usize;
        a.read_exact(&mut x[..n])?;
        b.read_exact(&mut y[..n])?;
        if x[..n] != y[..n] {
            return Err(invalid("files differ; no ranges cloned"));
        }
        len -= n as u64;
    }
    Ok(())
}

#[derive(Clone, Copy)]
struct Extent {
    start: u64,
    end: u64,
    lcn: i64,
    refs: u32,
}

impl Extent {
    fn shared_lcn_at(self, vcn: u64) -> Option<u64> {
        if self.refs < 2 || self.lcn <= 0 {
            None
        } else {
            (self.lcn as u64).checked_add(vcn.checked_sub(self.start)?)
        }
    }
}

// Single-record output also works on fragmented files: ERROR_MORE_DATA returns the
// first valid record and we resume at NextVcn. No unbounded extent allocation.
fn extent_at(f: &File, vcn: u64) -> io::Result<Option<Extent>> {
    let input = vcn as i64;
    let mut out: RETRIEVAL_POINTERS_AND_REFCOUNT_BUFFER = unsafe { zeroed() };
    let mut used = 0;
    let ok = unsafe {
        DeviceIoControl(
            f.as_raw_handle(),
            FSCTL_GET_RETRIEVAL_POINTERS_AND_REFCOUNT,
            (&input as *const i64).cast(),
            size_of::<i64>() as u32,
            (&mut out as *mut RETRIEVAL_POINTERS_AND_REFCOUNT_BUFFER).cast(),
            size_of_val(&out) as u32,
            &mut used,
            null_mut(),
        )
    };
    if ok == 0 {
        let e = io::Error::last_os_error();
        match e.raw_os_error().map(|n| n as u32) {
            Some(ERROR_MORE_DATA) => (),
            // Optional optimization: old volumes/limited privilege can still clone.
            Some(ERROR_INVALID_FUNCTION | ERROR_NOT_SUPPORTED | ERROR_ACCESS_DENIED) => {
                return Ok(None)
            }
            _ => return Err(e),
        }
    }
    let entry = out.Extents[0];
    if (used as usize) < size_of_val(&out) - 4
        || out.ExtentCount != 1
        || out.StartingVcn < 0
        || out.StartingVcn > input
        || entry.NextVcn <= input
    {
        return Err(invalid("invalid extent map"));
    }
    Ok(Some(Extent {
        start: out.StartingVcn as u64,
        end: entry.NextVcn as u64,
        lcn: entry.Lcn,
        refs: entry.ReferenceCount,
    }))
}

fn clone_range(src: &File, dst: &File, pos: u64, bytes: u64) -> io::Result<()> {
    let range = DUPLICATE_EXTENTS_DATA {
        FileHandle: src.as_raw_handle(),
        SourceFileOffset: pos as i64,
        TargetFileOffset: pos as i64,
        ByteCount: bytes as i64,
    };
    let mut used = 0;
    if unsafe {
        DeviceIoControl(
            dst.as_raw_handle(),
            FSCTL_DUPLICATE_EXTENTS_TO_FILE,
            (&range as *const DUPLICATE_EXTENTS_DATA).cast(),
            size_of_val(&range) as u32,
            null_mut(),
            0,
            &mut used,
            null_mut(),
        )
    } == 0
    {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

pub(crate) fn reflink(src: &PathAndMetadata, dst: &PathAndMetadata) -> io::Result<FileLen> {
    let (a, aid, len) = checked_file(src)?;
    let (b, bid, blen) = checked_file(dst)?;
    if aid == bid || aid.device != bid.device || len != blen || len > i64::MAX as u64 {
        return Err(invalid(
            "requires distinct, equally sized files on the same volume",
        ));
    }
    check_volume(&a)?;
    check_volume(&b)?;
    let settings = integrity(&a)?;
    if settings != integrity(&b)? {
        return Err(unsupported("incompatible ReFS integrity settings"));
    }
    let cluster = settings.3;
    if !cluster.is_power_of_two() || cluster > MAX_REQUEST {
        return Err(invalid("invalid cluster size"));
    }
    let total = len / cluster;
    if total == 0 {
        return Ok(FileLen(0)); // Nothing to change.
    }
    // Suppress automatic access/write timestamp updates caused by this destination
    // handle. File identity, ACLs, ADS, creation time, attributes and EOF are untouched.
    let keep = FILETIME {
        dwLowDateTime: u32::MAX,
        dwHighDateTime: u32::MAX,
    };
    if unsafe { SetFileTime(b.as_raw_handle(), null(), &keep, &keep) } == 0 {
        return Err(io::Error::last_os_error());
    }
    // ReFS clone is a disk mapping operation. Do not clone a cached, not-yet-durable
    // source (see git-lfs/git-lfs#6312). Both protected handles remain open from
    // these barriers through comparison and every FSCTL. No read-only fallback.
    a.sync_all()
        .map_err(|e| io::Error::new(e.kind(), format!("could not flush the source: {e}")))?;
    b.sync_all()
        .map_err(|e| io::Error::new(e.kind(), format!("could not flush the destination: {e}")))?;
    compare(&a, &b, len)?; // Includes the non-cloned tail, under deny-write/delete sharing.

    let mut done = 0;
    let result: io::Result<()> = (|| {
        let mut pos = 0;
        let mut maps = true;
        while pos < total {
            let mut end = total.min(pos + MAX_REQUEST / cluster);
            let mut skip = false;
            if maps {
                match (extent_at(&a, pos)?, extent_at(&b, pos)?) {
                    (Some(src), Some(dst)) => {
                        end = end.min(src.end).min(dst.end);
                        let lcn = src.shared_lcn_at(pos);
                        skip = lcn.is_some() && lcn == dst.shared_lcn_at(pos);
                    }
                    _ => maps = false,
                }
            }
            if !skip {
                let bytes = (end - pos) * cluster;
                clone_range(&a, &b, pos * cluster, bytes)?;
                done += bytes;
            }
            pos = end;
        }
        Ok(())
    })();
    result.map_err(|e| {
        io::Error::new(
            e.kind(),
            format!("{e} (already cloned {done} logical bytes)"),
        )
    })?;
    Ok(FileLen(done))
}

// A refcount of 2 proves *someone* shares the cluster, not which file.
// Coordinates are comparable only in the same mounted volume. File IDs use a
// volume serial, which can be duplicated by imaging a disk; require its GUID too.
fn volume_guid(f: &File) -> Option<uuid::Uuid> {
    let mut buf = vec![0u16; 384];
    loop {
        let n = unsafe {
            GetFinalPathNameByHandleW(f.as_raw_handle(), buf.as_mut_ptr(), buf.len() as u32,
                                      VOLUME_NAME_GUID | FILE_NAME_OPENED)
        } as usize;
        if n == 0 || n > 32768 { return None; }
        if n >= buf.len() {
            if n == buf.len() { return None; }
            buf.resize(n, 0);
            continue;
        }
        let name = String::from_utf16_lossy(&buf[..n]);
        let (guid, _) = name.strip_prefix(r"\\?\Volume{")?.split_once("}\\")?;
        return uuid::Uuid::parse_str(guid).ok();
    }
}

// Never rehash across confirmed distinct physical volumes in this mode. In
// particular, two cloned disks can have identical serial numbers AND FileIds.
// If a GUID is unknown for any member of a size/serial group, keep all its
// candidates together in the ordinary (no layout suppression) fallback.
pub(crate) fn volume_buckets(
    groups: Vec<FileGroup<FileInfo>>,
) -> Vec<(bool, Vec<FileGroup<FileInfo>>)> {
    let mut batches: BTreeMap<(u64, Option<uuid::Uuid>), Vec<FileGroup<FileInfo>>> = BTreeMap::new();
    for g in groups {
        for g in g.partition_by_key(|f| f.id.device) {
            if g.files.len() < 2 { continue; }
            let serial = g.files[0].id.device;
            let guids: Option<Vec<_>> = g.files.iter().map(|f| {
                let (handle, _, _) = checked_handle(&f.path, f.id, f.len.0, false).ok()?;
                volume_guid(&handle)
            }).collect();
            if let Some(guids) = guids {
                let mut by_guid: BTreeMap<uuid::Uuid, Vec<FileInfo>> = BTreeMap::new();
                for (guid, f) in guids.into_iter().zip(g.files) {
                    by_guid.entry(guid).or_default().push(f);
                }
                for (guid, files) in by_guid {
                    if files.len() >= 2 {
                        batches.entry((serial, Some(guid))).or_default().push(FileGroup {
                            file_len: g.file_len, file_hash: g.file_hash.clone(), files
                        });
                    }
                }
            } else {
                batches.entry((serial, None)).or_default().push(g);
            }
        }
    }
    batches.into_iter().map(|((_, guid), groups)| (guid.is_some(), groups)).collect()
}

#[derive(PartialEq, Eq, Hash)]
struct Layout {
    volume: uuid::Uuid,
    serial: u64,
    integrity: (u16, u32, u32, u64),
    // Ordered (LCN, count) pairs. VCN starts at zero and is implicit, with no gaps.
    runs: Vec<(u64, u64)>,
    tail: Vec<u8>,
}

fn layout(f: &mut File, info: &FileInfo) -> Option<Layout> {
    check_volume(f).ok()?;
    // Cheap negative path: ordinary independently allocated files usually stop here.
    extent_at(f, 0).ok()??.shared_lcn_at(0)?;
    let integrity = integrity(f).ok()?;
    let cluster = integrity.3;
    // Limit the possible tail allocation; unknown cluster sizes use normal hashing.
    if !matches!(cluster, 4096 | 65536) { return None; }
    let len = info.len.0;
    let total = len / cluster;
    if total == 0 || len > i64::MAX as u64 { return None; }
    let volume = volume_guid(f)?;
    let mut pos = 0;
    let mut runs = Vec::new();
    // Bound memory and FSCTL calls per file on pathological fragmentation.
    for _ in 0..4096 {
        let e = extent_at(f, pos).ok()??;
        let lcn = e.shared_lcn_at(pos)?;
        let end = total.min(e.end);
        crate::shared_runs::append(&mut runs, lcn, end.checked_sub(pos)?)?;
        pos = end;
        if pos == total { break; }
    }
    if pos != total { return None; }
    let mut tail = vec![0; (len % cluster) as usize];
    if !tail.is_empty() {
        f.seek(SeekFrom::Start(total * cluster)).ok()?;
        f.read_exact(&mut tail).ok()?;
    }
    Some(Layout { volume, serial: info.id.device, integrity, runs, tail })
}

fn candidate_key(info: &FileInfo) -> Option<u64> {
    let (mut f, _, _) = checked_handle(&info.path, info.id, info.len.0, false).ok()?;
    let layout = layout(&mut f, info)?;
    let mut hasher = DefaultHasher::new();
    layout.hash(&mut hasher);
    Some(hasher.finish())
}

// The cheap signature is ONLY a lookup hint. Pin both distinct files against
// concurrent writes/deletes, flush potential pending COW writes, then compare
// the complete normalized maps and actual tail bytes again. No stored LCN,
// fingerprint, timestamp or probabilistic hash authorizes suppressing a path.
fn same_shared_data(a: &FileInfo, b: &FileInfo) -> bool {
    fn check(a: &FileInfo, b: &FileInfo) -> Option<bool> {
        if a.id == b.id || a.id.device != b.id.device || a.len != b.len { return None; }
        let (mut fa, _, _) = checked_handle(&a.path, a.id, a.len.0, true).ok()?;
        let (mut fb, _, _) = checked_handle(&b.path, b.id, b.len.0, true).ok()?;
        fa.sync_all().ok()?;
        fb.sync_all().ok()?;
        Some(layout(&mut fa, a)? == layout(&mut fb, b)?)
    }
    check(a, b) == Some(true)
}

#[derive(Default)]
pub(crate) struct SharedAliases {
    by_representative: HashMap<Path, Vec<FileInfo>>,
}

impl SharedAliases {
    pub(crate) fn fold(&mut self, groups: &mut [FileGroup<FileInfo>]) -> usize {
        let mut folded = 0;
        for g in groups {
            let mut index: HashMap<u64, usize> = HashMap::new();
            let mut representatives = Vec::new();
            g.files.sort_by(|a, b| a.path.cmp(&b.path));
            for f in g.files.drain(..) {
                if let Some(key) = candidate_key(&f) {
                    if let Some(&i) = index.get(&key) {
                        let rep: &FileInfo = &representatives[i];
                        if same_shared_data(rep, &f) {
                            self.by_representative.entry(rep.path.clone()).or_default().push(f);
                            folded += 1;
                            continue;
                        }
                    }
                    // A false match, failed verification or stale representative never
                    // drops a path. Replace the hint and let ordinary hashing decide.
                    index.insert(key, representatives.len());
                }
                representatives.push(f);
            }
            g.files = representatives;
        }
        folded
    }

    // This mode produces *work lists*, not an inventory of duplicate filenames.
    // For each volume keep the largest known shared class as the source, even
    // if an independent target sorts first alphabetically. Omit its aliases;
    // restore EVERY member of any other target class so one dedupe pass merges
    // both A/B and C/D, rather than moving C while leaving D stranded.
    pub(crate) fn finish(&mut self, groups: &mut Vec<FileGroup<FileInfo>>) {
        let mut output = Vec::new();
        for g in groups.drain(..) {
            let mut by_device: BTreeMap<u64, Vec<FileInfo>> = BTreeMap::new();
            for f in g.files {
                by_device.entry(f.id.device).or_default().push(f);
            }
            for (_, mut files) in by_device {
                if files.len() < 2 { continue; }
                // Stable tie-breaking uses the normal path order.
                files.sort_by_key(|f| std::cmp::Reverse(
                    self.by_representative.get(&f.path).map_or(0, Vec::len)
                ));
                let mut result = Vec::new();
                for (i, f) in files.into_iter().enumerate() {
                    let siblings = self.by_representative.remove(&f.path);
                    result.push(f);
                    if i != 0 {
                        if let Some(siblings) = siblings { result.extend(siblings); }
                    }
                }
                let out = FileGroup { file_hash: g.file_hash.clone(), file_len: g.file_len, files: result };
                // A pair of hard-linked names isn't a separate copy.
                if out.files.iter().any(|f| f.id != out.files[0].id) {
                    output.push(out);
                }
            }
        }
        *groups = output;
    }
}
