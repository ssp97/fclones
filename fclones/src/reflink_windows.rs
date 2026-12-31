//! In-place ReFS block cloning; the Windows FSCTL copies data, it does NOT compare it.
//! All decisions that can affect file contents use the same two handles as the FSCTL.

use std::fs::{File, OpenOptions};
use std::io::{self, Read};
use std::mem::{size_of, size_of_val, zeroed};
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::os::windows::io::AsRawHandle;
use std::ptr::{null, null_mut};

use windows_sys::Win32::Foundation::{
    ERROR_ACCESS_DENIED, ERROR_INVALID_FUNCTION, ERROR_MORE_DATA, ERROR_NOT_SUPPORTED, FILETIME,
};
use windows_sys::Win32::Storage::FileSystem::{
    FileIdInfo, GetFileInformationByHandleEx, GetVolumeInformationByHandleW, SetFileTime,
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

use crate::{FileId, FileLen, PathAndMetadata};

const MAX_REQUEST: u64 = 1 << 30; // Well below ReFS's strict <4 GiB limit.

fn invalid(msg: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg)
}

fn unsupported(msg: &str) -> io::Error {
    io::Error::new(io::ErrorKind::Unsupported, msg)
}

fn checked_file(path: &PathAndMetadata) -> io::Result<(File, FileId, u64)> {
    let f = OpenOptions::new()
        .read(true)
        .write(true) // FlushFileBuffers requires write access, including on the source.
        .share_mode(FILE_SHARE_READ)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path.path.to_path_buf())?;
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
    if id != path.metadata.file_id() || m.len() != path.metadata.len().0 {
        return Err(invalid("file identity or length changed before execution"));
    }
    Ok((f, id, m.len()))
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
