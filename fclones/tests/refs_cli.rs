//! CLI integration tests. The positive tests intentionally require an explicit, disposable
//! ReFS test location. CI runs --ignored on a fresh VHD, never on the host system volume.
#![cfg(windows)]

use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::windows::io::AsRawHandle;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use tempfile::TempDir;
use windows_sys::Win32::Foundation::ERROR_MORE_DATA;
use windows_sys::Win32::System::Ioctl::{
    FSCTL_GET_RETRIEVAL_POINTERS_AND_REFCOUNT, RETRIEVAL_POINTERS_AND_REFCOUNT_BUFFER,
};
use windows_sys::Win32::System::IO::DeviceIoControl;

const BIN: &str = env!("CARGO_BIN_EXE_fclones");

fn logs(o: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&o.stdout),
        String::from_utf8_lossy(&o.stderr)
    )
}

fn refs_temp() -> TempDir {
    tempfile::tempdir_in(
        std::env::var_os("FCLONES_REFS_TEST_DIR").expect("supply a disposable ReFS directory"),
    )
    .unwrap()
}

fn old_mtime(p: &Path) {
    filetime::set_file_mtime(p, filetime::FileTime::from_unix_time(1_600_000_000, 0)).unwrap();
}

fn group(t: &TempDir, a: &Path, b: &Path) -> PathBuf {
    old_mtime(a);
    old_mtime(b);
    let report = t.path().join("groups.txt");
    let out = Command::new(BIN)
        .arg("group")
        .arg(a)
        .arg(b)
        .arg("-o")
        .arg(&report)
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", logs(&out));
    report
}

fn dedupe(report: &Path, args: &[&str]) -> Output {
    Command::new(BIN)
        .args(["dedupe", "--keep-name", "source.bin"])
        .args(args)
        .stdin(Stdio::from(File::open(report).unwrap()))
        .output()
        .unwrap()
}

// Independent physical check: matching bytes / decreasing free space alone aren't proof.
fn first_extent(p: &Path) -> (i64, u32) {
    let f = File::open(p).unwrap();
    let vcn = 0i64;
    let mut buf: RETRIEVAL_POINTERS_AND_REFCOUNT_BUFFER = unsafe { std::mem::zeroed() };
    let mut used = 0;
    let rc = unsafe {
        DeviceIoControl(
            f.as_raw_handle(),
            FSCTL_GET_RETRIEVAL_POINTERS_AND_REFCOUNT,
            (&vcn as *const i64).cast(),
            8,
            (&mut buf as *mut RETRIEVAL_POINTERS_AND_REFCOUNT_BUFFER).cast(),
            std::mem::size_of_val(&buf) as u32,
            &mut used,
            std::ptr::null_mut(),
        )
    };
    assert!(
        rc != 0 || std::io::Error::last_os_error().raw_os_error() == Some(ERROR_MORE_DATA as i32)
    );
    assert_eq!(buf.ExtentCount, 1);
    assert_eq!(buf.StartingVcn, 0);
    (buf.Extents[0].Lcn, buf.Extents[0].ReferenceCount)
}

#[test]
#[ignore = "requires a disposable ReFS volume in FCLONES_REFS_TEST_DIR"]
fn refs_cli_cow_identity_tail_repeat_and_stale_report() {
    let t = refs_temp();
    let a = t.path().join("source.bin");
    let b = t.path().join("target.bin");
    // Independently write both, don't use CopyFile (new Windows versions may pre-clone).
    let bytes: Vec<u8> = (0..2 * 1024 * 1024 + 17).map(|n| (n % 251) as u8).collect();
    fs::write(&a, &bytes).unwrap();
    fs::write(&b, &bytes).unwrap();
    let ads = b.with_file_name("target.bin:fclones_test_tag");
    fs::write(&ads, b"destination ADS").unwrap();
    let get_id = |p: &Path| fclones::FileId::new(&fclones::Path::from(p)).unwrap();
    let ids = (get_id(&a), get_id(&b));
    assert_ne!(ids.0, ids.1);
    let report = group(&t, &a, &b);
    let mtime = fs::metadata(&b).unwrap().modified().unwrap();
    let dry = dedupe(&report, &["--dry-run"]);
    assert!(
        dry.status.success() && logs(&dry).contains("ReFS in-place block clone"),
        "{}",
        logs(&dry)
    );
    assert_ne!(first_extent(&a).0, first_extent(&b).0);
    let run = dedupe(&report, &[]);
    assert!(
        run.status.success() && logs(&run).contains("submitted 2097152 logical bytes"),
        "{}",
        logs(&run)
    );
    assert_eq!(fs::read(&a).unwrap(), bytes);
    assert_eq!(fs::read(&b).unwrap(), bytes);
    assert_eq!(fs::read(&ads).unwrap(), b"destination ADS");
    assert_eq!((get_id(&a), get_id(&b)), ids);
    assert_eq!(fs::metadata(&b).unwrap().modified().unwrap(), mtime);
    let (alcn, ar) = first_extent(&a);
    let (blcn, br) = first_extent(&b);
    assert!(alcn > 0 && alcn == blcn && ar >= 2 && br >= 2);
    let again = dedupe(&report, &[]);
    assert!(
        again.status.success() && logs(&again).contains("submitted 0 logical bytes"),
        "{}",
        logs(&again)
    );

    // Write into a shared cluster: only the destination must change.
    let mut edit = OpenOptions::new().write(true).open(&b).unwrap();
    edit.seek(SeekFrom::Start(17)).unwrap();
    edit.write_all(b"cow").unwrap();
    drop(edit);
    assert_eq!(fs::read(&a).unwrap(), bytes);
    let changed = fs::read(&b).unwrap();
    assert_ne!(changed, bytes);
    old_mtime(&b); // bypass the report's timestamp check, not the backend comparison.
    let stale = dedupe(&report, &["--no-lock"]);
    assert!(
        !stale.status.success() && logs(&stale).contains("files differ"),
        "{}",
        logs(&stale)
    );
    assert_eq!(fs::read(&b).unwrap(), changed);
}

#[test]
#[ignore = "requires a disposable ReFS volume in FCLONES_REFS_TEST_DIR"]
fn refs_cli_multi_request_and_busy_source() {
    let t = refs_temp();
    let a = t.path().join("source.bin");
    let b = t.path().join("target.bin");
    let mut x = File::create(&a).unwrap();
    let mut y = File::create(&b).unwrap();
    let block = vec![0x3a; 1024 * 1024];
    for _ in 0..1025 {
        x.write_all(&block).unwrap();
        y.write_all(&block).unwrap();
    }
    x.sync_all().unwrap();
    y.sync_all().unwrap();
    drop((x, y));
    let report = group(&t, &a, &b);
    // An existing write handle must prevent cloning even with --no-lock.
    let writer = OpenOptions::new().write(true).open(&a).unwrap();
    let busy = dedupe(&report, &["--no-lock"]);
    assert!(!busy.status.success(), "{}", logs(&busy));
    drop(writer);
    let result = dedupe(&report, &[]);
    assert!(
        result.status.success() && logs(&result).contains("submitted 1074790400 logical bytes"),
        "{}",
        logs(&result)
    );
    assert_eq!(first_extent(&a).0, first_extent(&b).0);
    let mut tail = [0u8; 1];
    let mut target = File::open(&b).unwrap();
    target.seek(SeekFrom::End(-1)).unwrap();
    target.read_exact(&mut tail).unwrap();
    assert_eq!(tail, [0x3a]);
}

#[test]
#[ignore = "requires a disposable ReFS volume in FCLONES_REFS_TEST_DIR"]
fn refs_subcluster_and_sparse() {
    let t = refs_temp();
    let a = t.path().join("source.bin");
    let b = t.path().join("target.bin");
    fs::write(&a, b"short").unwrap();
    fs::write(&b, b"short").unwrap();
    let report = group(&t, &a, &b);
    let small = dedupe(&report, &[]);
    assert!(
        small.status.success() && logs(&small).contains("submitted 0 logical bytes"),
        "{}",
        logs(&small)
    );
    let sparse = Command::new("fsutil.exe")
        .args(["sparse", "setflag"])
        .arg(&b)
        .output()
        .unwrap();
    assert!(sparse.status.success(), "{}", logs(&sparse));
    old_mtime(&b);
    let skipped = dedupe(&report, &[]);
    assert!(
        !skipped.status.success() && logs(&skipped).contains("non-sparse"),
        "{}",
        logs(&skipped)
    );
    assert_eq!(fs::read(&b).unwrap(), b"short");
}

#[test]
#[ignore = "requires an NTFS temp directory"]
fn ntfs_is_not_a_copy_fallback() {
    let t = tempfile::tempdir().unwrap();
    let a = t.path().join("source.bin");
    let b = t.path().join("target.bin");
    let data = vec![0x75; 65536];
    fs::write(&a, &data).unwrap();
    fs::write(&b, &data).unwrap();
    let report = group(&t, &a, &b);
    let run = dedupe(&report, &[]);
    assert!(
        !run.status.success() && logs(&run).contains("requires a ReFS volume"),
        "{}",
        logs(&run)
    );
    assert_eq!(fs::read(&a).unwrap(), data);
    assert_eq!(fs::read(&b).unwrap(), data);
}

#[test]
#[ignore = "requires a disposable ReFS volume in FCLONES_REFS_TEST_DIR"]
fn refs_writable_view_readonly_source_and_three_replicas() {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Memory::{
        CreateFileMappingW, MapViewOfFile, UnmapViewOfFile, FILE_MAP_WRITE, PAGE_READWRITE,
    };
    let t = refs_temp();
    let a = t.path().join("source.bin");
    let b = t.path().join("target.bin");
    let c = t.path().join("third.bin");
    let bytes = vec![0x67; 128 * 1024];
    for f in [&a, &b, &c] {
        fs::write(f, &bytes).unwrap();
        old_mtime(f);
    }
    let report = group(&t, &a, &b);
    let file = OpenOptions::new().read(true).write(true).open(&a).unwrap();
    let mapping = unsafe {
        CreateFileMappingW(
            file.as_raw_handle(),
            std::ptr::null(),
            PAGE_READWRITE,
            0,
            0,
            std::ptr::null(),
        )
    };
    assert!(!mapping.is_null());
    let view = unsafe { MapViewOfFile(mapping, FILE_MAP_WRITE, 0, 0, 0) };
    assert!(!view.Value.is_null());
    drop(file);
    unsafe {
        CloseHandle(mapping);
    }
    let mapped = dedupe(&report, &["--no-lock"]);
    unsafe {
        UnmapViewOfFile(view);
    }
    assert!(
        !mapped.status.success(),
        "active writable view was not rejected: {}",
        logs(&mapped)
    );
    assert_ne!(first_extent(&a).0, first_extent(&b).0);
    let original = fs::metadata(&a).unwrap().permissions();
    let mut ro = original.clone();
    ro.set_readonly(true);
    fs::set_permissions(&a, ro).unwrap();
    let readonly = dedupe(&report, &[]);
    fs::set_permissions(&a, original).unwrap();
    assert!(!readonly.status.success(), "{}", logs(&readonly));
    assert_ne!(first_extent(&a).0, first_extent(&b).0);
    // Multiple targets reuse one source; deny-write source handles must not conflict
    // with each other even on a multicore machine.
    let multi = t.path().join("multi.txt");
    let grouped = Command::new(BIN)
        .arg("group")
        .args([&a, &b, &c])
        .arg("-o")
        .arg(&multi)
        .output()
        .unwrap();
    assert!(grouped.status.success(), "{}", logs(&grouped));
    let run = dedupe(&multi, &[]);
    assert!(
        run.status.success() && logs(&run).contains("submitted 262144 logical bytes"),
        "{}",
        logs(&run)
    );
    assert_eq!(first_extent(&a).0, first_extent(&b).0);
    assert_eq!(first_extent(&a).0, first_extent(&c).0);
}

fn scan(t: &TempDir, files: &[&Path], skip: bool) -> (PathBuf, Vec<Vec<String>>, String) {
    let report = t.path().join("physical-report.json");
    let mut cmd = Command::new(BIN);
    cmd.args(["group", "-f", "json"]);
    if skip { cmd.arg("--skip-shared"); }
    let out = cmd.args(files).arg("-o").arg(&report).output().unwrap();
    assert!(out.status.success(), "{}", logs(&out));
    let data: serde_json::Value = serde_json::from_slice(&fs::read(&report).unwrap()).unwrap();
    let groups = data["groups"].as_array().unwrap().iter().map(|g| {
        g["files"].as_array().unwrap().iter().map(|v| {
            // JSON paths also use STFU escaping; compare only the last component.
            v.as_str().unwrap().rsplit(['/', '\\']).next().unwrap().to_owned()
        }).collect()
    }).collect();
    (report, groups, logs(&out))
}

fn consume(report: &Path, args: &[&str]) -> Output {
    Command::new(BIN).args(args)
        .stdin(Stdio::from(File::open(report).unwrap())).output().unwrap()
}

fn share(t: &TempDir, a: &Path, b: &Path) {
    let report = group(t, a, b);
    let run = consume(&report, &["dedupe"]);
    assert!(run.status.success(), "{}", logs(&run));
    assert_eq!(first_extent(a).0, first_extent(b).0);
}

#[test]
#[ignore = "requires ReFS"]
fn group_skip_shared_anchor_new_copy_and_action_guards() {
    let t = refs_temp();
    let a = t.path().join("中-01.bin");
    let b = t.path().join("中-02.bin");
    let c = t.path().join("000-new.bin");
    let bytes = vec![0x51; 2 * 1024 * 1024 + 13];
    for f in [&a, &b, &c] { fs::write(f, &bytes).unwrap(); old_mtime(f); }
    share(&t, &a, &b);
    let (_, pairs, log) = scan(&t, &[&a, &b], true);
    assert!(pairs.is_empty(), "{pairs:?}");
    assert!(log.contains("folded 1 shared paths before hashing; 0 hash candidates"), "{log}");
    // The independent copy deliberately sorts first. It MUST be a target, not the source.
    let (rep, work, log) = scan(&t, &[&c, &a, &b], true);
    assert_eq!(work.len(), 1);
    assert_eq!(work[0].len(), 2);
    assert!(work[0][0].starts_with('中'));
    assert_eq!(work[0][1], "000-new.bin");
    assert!(log.contains("folded 1 shared paths before hashing; 2 hash candidates"), "{log}");
    for args in [&["remove", "--dry-run"][..], &["link", "--dry-run"], &["dedupe", "--priority", "top"]] {
        let out = consume(&rep, args);
        assert!(!out.status.success() && logs(&out).contains("--skip-shared"), "{}", logs(&out));
    }
    let run = consume(&rep, &["dedupe"]);
    assert!(run.status.success(), "{}", logs(&run));
    assert_eq!(first_extent(&a).0, first_extent(&b).0);
    assert_eq!(first_extent(&a).0, first_extent(&c).0);
    let (_, groups, log) = scan(&t, &[&c, &a, &b], true);
    assert!(groups.is_empty() && log.contains("0 hash candidates"), "{log}");
    let (_, groups, _) = scan(&t, &[&c, &a, &b], false);
    assert_eq!(groups[0].len(), 3);
}

#[test]
#[ignore = "requires ReFS"]
fn group_skip_shared_two_existing_classes_converge_once() {
    let t = refs_temp();
    let files: Vec<_> = ["a.bin", "b.bin", "c.bin", "d.bin"].iter().map(|n| t.path().join(n)).collect();
    for f in &files { fs::write(f, vec![0x51; 1024 * 1024]).unwrap(); old_mtime(f); }
    share(&t, &files[0], &files[1]);
    share(&t, &files[2], &files[3]);
    assert_ne!(first_extent(&files[0]).0, first_extent(&files[2]).0);
    let paths: Vec<_> = files.iter().map(|p| p.as_path()).collect();
    let (rep, work, log) = scan(&t, &paths, true);
    assert!(log.contains("folded 2 shared paths before hashing; 2 hash candidates"), "{log}");
    assert_eq!(work[0].len(), 3); // 1 anchor + both members of the second class
    let result = consume(&rep, &["dedupe"]);
    assert!(result.status.success(), "{}", logs(&result));
    for f in &files { assert_eq!(first_extent(f).0, first_extent(&files[0]).0); }
    assert!(scan(&t, &paths, true).1.is_empty());
}

#[test]
#[ignore = "requires ReFS"]
fn group_skip_shared_mismatched_tail_and_partial_cow() {
    let t = refs_temp();
    let a = t.path().join("a.bin");
    let b = t.path().join("b.bin");
    let c = t.path().join("c.bin");
    let bytes = vec![0x31; 512 * 1024 + 9];
    for f in [&a, &b] { fs::write(f, &bytes).unwrap(); }
    share(&t, &a, &b);
    let mut changed = bytes.clone();
    *changed.last_mut().unwrap() = 0xcd;
    let mut file = OpenOptions::new().write(true).open(&b).unwrap();
    file.seek(SeekFrom::End(-1)).unwrap(); file.write_all(&[0xcd]).unwrap();
    file.sync_all().unwrap(); drop(file);
    fs::write(&c, &changed).unwrap();
    let (_, work, log) = scan(&t, &[&a, &b, &c], true);
    assert!(log.contains("folded 0 shared paths"), "{log}");
    assert_eq!(work, vec![vec!["b.bin".to_owned(), "c.bin".to_owned()]]);

    // Restore equal bytes but break COW at a middle cluster. Head/tail/refcounts
    // alone must not make these files disappear from the work list.
    let mut file = OpenOptions::new().write(true).open(&b).unwrap();
    file.seek(SeekFrom::End(-1)).unwrap(); file.write_all(&[0x31]).unwrap();
    file.seek(SeekFrom::Start(128 * 1024)).unwrap(); file.write_all(&[0x67]).unwrap();
    file.sync_all().unwrap();
    file.seek(SeekFrom::Start(128 * 1024)).unwrap(); file.write_all(&[0x31]).unwrap();
    file.sync_all().unwrap(); drop(file);
    let (_, work, log) = scan(&t, &[&a, &b], true);
    assert_eq!(work[0].len(), 2);
    assert!(log.contains("folded 0 shared paths"), "{log}");
}

#[test]
#[ignore = "requires NTFS and two fresh ReFS volumes"]
fn group_skip_shared_volume_boundaries_and_fallback() {
    let t = refs_temp();
    let other = tempfile::tempdir_in(std::env::var_os("FCLONES_REFS_SECOND_DIR").unwrap()).unwrap();
    let ntfs = tempfile::tempdir().unwrap();
    let mut files = Vec::new();
    for dir in [t.path(), other.path(), ntfs.path()] {
        for n in ["left.bin", "right.bin"] {
            let f = dir.join(n);
            fs::write(&f, vec![0x55; 128 * 1024]).unwrap();
            old_mtime(&f);
            files.push(f);
        }
    }
    share(&t, &files[0], &files[1]);
    // The other ReFS disk and NTFS each contain unshared, independent copies.
    let paths: Vec<_> = files.iter().map(|p| p.as_path()).collect();
    let (_, work, log) = scan(&t, &paths, true);
    assert_eq!(work.len(), 2, "{work:?} {log}");
    assert!(work.iter().all(|g| g.len() == 2));
    assert!(log.contains("folded 1 shared paths"), "{log}");
    share(&t, &files[2], &files[3]);
    let (_, work, log) = scan(&t, &paths[..4], true);
    assert!(work.is_empty(), "{work:?} {log}");
    assert!(log.contains("folded 2 shared paths"), "{log}");
}
