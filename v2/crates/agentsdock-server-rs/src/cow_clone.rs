//! Zero-copy Copy-on-Write (CoW) file, directory, and SQLite database cloning:
//! - macOS APFS: single-syscall `clonefile(2)` for both `.db` files and entire directory trees (`brain/<id>`).
//! - Linux Btrfs/XFS: `ioctl(FICLONE)` per regular file.
//! - Automatic fallback to standard copy / SQLite online backup on unsupported filesystems or active WAL locks.

use anyhow::Result;
use rusqlite::{Connection, OpenFlags};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

#[cfg(target_os = "macos")]
mod platform {
    use std::ffi::CString;
    use std::io;
    use std::os::raw::{c_char, c_int};
    use std::os::unix::ffi::OsStrExt;
    use std::path::Path;

    extern "C" {
        fn clonefile(src: *const c_char, dst: *const c_char, flags: u32) -> c_int;
    }

    pub fn cow_clone_path(src: &Path, dst: &Path) -> io::Result<()> {
        let c_src = CString::new(src.as_os_str().as_bytes())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "interior NUL in src path"))?;
        let c_dst = CString::new(dst.as_os_str().as_bytes())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "interior NUL in dst path"))?;
        let rc = unsafe { clonefile(c_src.as_ptr(), c_dst.as_ptr(), 0) };
        if rc == 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    }
}

#[cfg(target_os = "linux")]
mod platform {
    use std::fs::File;
    use std::io;
    use std::os::raw::{c_int, c_ulong};
    use std::os::unix::io::AsRawFd;
    use std::path::Path;

    // `_IOW(0x94, 9, int)` on Linux (x86_64 & aarch64)
    const FICLONE: c_ulong = 0x4004_9409;

    extern "C" {
        fn ioctl(fd: c_int, request: c_ulong, ...) -> c_int;
    }

    pub fn cow_clone_file(src: &Path, dst: &Path) -> io::Result<()> {
        let src_f = File::open(src)?;
        let dst_f = File::create(dst)?;
        let rc = unsafe { ioctl(dst_f.as_raw_fd(), FICLONE, src_f.as_raw_fd() as c_int) };
        if rc == 0 {
            Ok(())
        } else {
            let err = io::Error::last_os_error();
            drop(dst_f);
            let _ = std::fs::remove_file(dst);
            Err(err)
        }
    }
}

/// Attempts an atomic OS Copy-on-Write clone of a single file (`clonefile` on macOS,
/// `FICLONE` on Linux) without falling back to a non-atomic byte copy.
pub fn cow_clone_file_only(src: &Path, dst: &Path) -> io::Result<()> {
    if dst.exists() {
        let _ = fs::remove_file(dst);
    }
    #[cfg(target_os = "macos")]
    {
        platform::cow_clone_path(src, dst)
    }
    #[cfg(target_os = "linux")]
    {
        platform::cow_clone_file(src, dst)
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = (src, dst);
        Err(io::Error::new(io::ErrorKind::Unsupported, "CoW clone unsupported"))
    }
}

/// Clones a single file using OS Copy-on-Write (`clonefile` / `FICLONE`), falling back
/// transparently to `std::fs::copy`. Returns `Ok(true)` if CoW succeeded, `Ok(false)` if copied.
pub fn clone_file_or_copy(src: &Path, dst: &Path) -> io::Result<bool> {
    if dst.exists() {
        let _ = fs::remove_file(dst);
    }
    #[cfg(target_os = "macos")]
    {
        if platform::cow_clone_path(src, dst).is_ok() {
            return Ok(true);
        }
    }
    #[cfg(target_os = "linux")]
    {
        if platform::cow_clone_file(src, dst).is_ok() {
            return Ok(true);
        }
    }
    fs::copy(src, dst)?;
    Ok(false)
}

/// Clones a directory tree using APFS single-syscall `clonefile` on macOS, or recursive per-file
/// CoW/copy fallback on Linux and cross-volume mounts. Returns `Ok(true)` if directory-level CoW succeeded.
pub fn clone_dir_or_copy(src: &Path, dst: &Path) -> io::Result<bool> {
    #[cfg(target_os = "macos")]
    {
        if !dst.exists() && platform::cow_clone_path(src, dst).is_ok() {
            return Ok(true);
        }
    }
    copy_dir_cow_recursive(src, dst)?;
    Ok(false)
}

fn copy_dir_cow_recursive(src: &Path, dst: &Path) -> io::Result<()> {
    fs::create_dir_all(dst)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let ty = entry.file_type()?;
        let sp = entry.path();
        let dp = dst.join(entry.file_name());
        if ty.is_symlink() {
            #[cfg(unix)]
            {
                let target = fs::read_link(&sp)?;
                let _ = std::os::unix::fs::symlink(target, &dp);
            }
        } else if ty.is_dir() {
            copy_dir_cow_recursive(&sp, &dp)?;
        } else if ty.is_file() {
            let _ = clone_file_or_copy(&sp, &dp)?;
        }
    }
    Ok(())
}

fn sidecar_path(db: &Path, suffix: &str) -> PathBuf {
    PathBuf::from(format!("{}{}", db.display(), suffix))
}

fn sidecar_non_empty(db: &Path, suffix: &str) -> bool {
    fs::metadata(sidecar_path(db, suffix))
        .map(|m| m.len() > 0)
        .unwrap_or(false)
}

/// Attempts an instant CoW clone of a SQLite database file after flushing any pending WAL pages
/// cleanly with `PRAGMA wal_checkpoint(TRUNCATE)`. Returns `Ok(true)` if `dst_db` was cloned
/// cleanly (0600 permissions on Unix); returns `Ok(false)` if an external writer still holds a
/// non-empty WAL/journal so the caller can fall back to SQLite online backup.
pub fn clone_sqlite_db_or_defer(src_db: &Path, dst_db: &Path) -> Result<bool> {
    if sidecar_non_empty(src_db, "-journal") {
        return Ok(false);
    }
    if sidecar_non_empty(src_db, "-wal") {
        // Attempt a quick TRUNCATE checkpoint so the main `.db` file is self-contained.
        if let Ok(conn) = Connection::open_with_flags(
            src_db,
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        ) {
            let _ = conn.busy_timeout(Duration::from_millis(500));
            let _ = conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);");
        }
        if sidecar_non_empty(src_db, "-wal") {
            return Ok(false);
        }
    }

    if dst_db.exists() {
        let _ = fs::remove_file(dst_db);
    }
    let _ = clone_file_or_copy(src_db, dst_db)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(dst_db, fs::Permissions::from_mode(0o600));
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cow_clone_file_dir_and_sqlite_db_are_independent_copies() {
        let tmp = tempfile::tempdir().unwrap();
        let src_dir = tmp.path().join("brain_src");
        fs::create_dir_all(src_dir.join("nested")).unwrap();
        fs::write(src_dir.join("nested/a.txt"), b"original-payload").unwrap();

        let dst_dir = tmp.path().join("brain_dst");
        let _ = clone_dir_or_copy(&src_dir, &dst_dir).unwrap();
        assert_eq!(fs::read(dst_dir.join("nested/a.txt")).unwrap(), b"original-payload");

        // Mutating the clone MUST NOT affect the source (true CoW independence).
        fs::write(dst_dir.join("nested/a.txt"), b"mutated").unwrap();
        assert_eq!(fs::read(src_dir.join("nested/a.txt")).unwrap(), b"original-payload");

        // SQLite WAL DB -> checkpoint + CoW clone produces independent consistent DB.
        let src_db = tmp.path().join("src.db");
        {
            let c = Connection::open(&src_db).unwrap();
            c.execute_batch("PRAGMA journal_mode=WAL; CREATE TABLE t(k TEXT PRIMARY KEY, v TEXT); INSERT INTO t VALUES('a','1');").unwrap();
        }
        let dst_db = tmp.path().join("dst.db");
        assert!(clone_sqlite_db_or_defer(&src_db, &dst_db).unwrap());
        let dc = Connection::open(&dst_db).unwrap();
        let v: String = dc.query_row("SELECT v FROM t WHERE k='a'", [], |r| r.get(0)).unwrap();
        assert_eq!(v, "1");
        dc.execute("UPDATE t SET v='2' WHERE k='a'", []).unwrap();
        let sc = Connection::open(&src_db).unwrap();
        let sv: String = sc.query_row("SELECT v FROM t WHERE k='a'", [], |r| r.get(0)).unwrap();
        assert_eq!(sv, "1");
    }
}
