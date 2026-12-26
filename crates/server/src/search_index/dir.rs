//! What is on disk under `MAGNETAR_SEARCH_INDEX_DIR`:
//!
//! - `index-<n>/`: one Tantivy index each. The highest complete one answers searches; a higher
//!   one that is not complete is being built. There is no pointer file: the commit that marks a
//!   build complete is the switch, and Tantivy makes it by renaming `meta.json`.
//! - index files directly in the directory: the index of versions before this layout, number 0.
//! - `damaged/`: the last index that could not be read, moved aside.
//! - `serve.lock`: held by the one `serve` that uses the directory. Not empty while it runs.
//!
//! Only these are ever deleted. A directory that holds other things and no index is refused.

use std::fs::{self, File, TryLockError};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use magnetar_core::error::Result;

use super::ix;

const LOCK: &str = "serve.lock";
const DAMAGED: &str = "damaged";
const WRITE_TEST: &str = "write-test";
const PREFIX: &str = "index-";
const META: &str = "meta.json";
const MANAGED: &str = ".managed.json";
/// Tantivy's own lock files, also taken by the versions that kept the index at the top.
const WRITER_LOCK: &str = ".tantivy-writer.lock";
const META_LOCK: &str = ".tantivy-meta.lock";

fn at(path: &Path, e: impl std::fmt::Display) -> magnetar_core::error::Error {
    ix(format!("{}: {e}", path.display()))
}

/// `<32 hex>.<extension>`: a file of a Tantivy segment.
fn is_segment_file(name: &str) -> bool {
    name.split_once('.')
        .is_some_and(|(id, _)| id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit()))
}

fn is_index_file(name: &str) -> bool {
    matches!(name, META | MANAGED | WRITER_LOCK | META_LOCK) || is_segment_file(name)
}

fn number_of(name: &str) -> Option<u64> {
    name.strip_prefix(PREFIX)?.parse().ok().filter(|n| *n > 0)
}

fn names(dir: &Path) -> io::Result<Vec<String>> {
    fs::read_dir(dir)?
        .map(|e| Ok(e?.file_name().to_string_lossy().into_owned()))
        .collect()
}

/// The numbers of the indexes in `root`, highest first.
pub(super) fn indexes(root: &Path) -> Result<Vec<u64>> {
    let names = names(root).map_err(|e| at(root, e))?;
    let mut out: Vec<u64> = names.iter().filter_map(|n| number_of(n)).collect();
    if names.iter().any(|n| n == META || n == MANAGED) {
        out.push(0);
    }
    out.sort_unstable_by(|a, b| b.cmp(a));
    Ok(out)
}

/// Where index `number` is.
pub(super) fn path(root: &Path, number: u64) -> PathBuf {
    match number {
        0 => root.to_path_buf(),
        n => root.join(format!("{PREFIX}{n}")),
    }
}

/// The directory is ours until this is dropped.
pub(super) struct Claim {
    lock: File,
    /// The last process that had it did not get to give it up: it crashed or was killed.
    pub crashed: bool,
}

impl Drop for Claim {
    fn drop(&mut self) {
        // Failing costs one check of the files at the next start.
        let _ = self.lock.set_len(0);
    }
}

/// Take `root` for this process, creating it when missing. The error names the path and the
/// reason: no permission, read-only, other files in it, another `serve`.
pub(super) fn claim(root: &Path) -> Result<Claim> {
    fs::create_dir_all(root).map_err(|e| at(root, format!("cannot be created: {e}")))?;
    let found = names(root).map_err(|e| at(root, format!("cannot be read: {e}")))?;
    let ours = |n: &String| {
        is_index_file(n)
            || number_of(n).is_some()
            || [LOCK, DAMAGED, WRITE_TEST].contains(&n.as_str())
    };
    if !found.iter().any(ours)
        && let Some(other) = found.iter().find(|n| *n != "lost+found")
    {
        return Err(at(
            root,
            format!("holds other files ({other}) and no search index: not using it"),
        ));
    }
    let test = root.join(WRITE_TEST);
    fs::write(&test, b"x")
        .and_then(|()| fs::remove_file(&test))
        .map_err(|e| at(root, format!("cannot be written: {e}")))?;
    let mut lock = lock(&root.join(LOCK), root)?;
    // A `serve` from before this layout holds only the lock of the index at the top.
    if root.join(WRITER_LOCK).exists() {
        self::lock(&root.join(WRITER_LOCK), root)?;
    }
    let crashed = (|| {
        let crashed = lock.metadata()?.len() > 0;
        lock.write_all(b"in use\n")?;
        lock.sync_all()?;
        Ok(crashed)
    })()
    .map_err(|e: io::Error| at(&root.join(LOCK), e))?;
    Ok(Claim { lock, crashed })
}

fn lock(file: &Path, root: &Path) -> Result<File> {
    let f = File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(file)
        .map_err(|e| at(file, e))?;
    match f.try_lock() {
        Ok(()) => Ok(f),
        Err(TryLockError::WouldBlock) => Err(at(root, "is in use by another magnetar-server")),
        Err(TryLockError::Error(e)) => Err(at(file, format!("cannot be locked: {e}"))),
    }
}

/// A new, empty directory for index `number`.
pub(super) fn create(root: &Path, number: u64) -> Result<PathBuf> {
    let p = path(root, number);
    fs::create_dir(&p).map_err(|e| at(&p, format!("cannot be created: {e}")))?;
    sync(root).map_err(|e| at(root, e))?;
    Ok(p)
}

/// The directory entry itself must survive a power cut, not only the files in it.
fn sync(dir: &Path) -> io::Result<()> {
    File::open(dir)?.sync_all()
}

/// Delete index `number`. `meta.json` goes first: what an interruption leaves is then no index
/// at all, instead of a damaged one.
pub(super) fn remove(root: &Path, number: u64) -> Result<()> {
    let p = path(root, number);
    let res = (|| {
        match fs::remove_file(p.join(META)) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
            _ => {}
        }
        if number > 0 {
            return fs::remove_dir_all(&p);
        }
        // `.managed.json` last: it is what still marks the rest as an index.
        let mut files = names(&p)?;
        files.retain(|n| is_index_file(n));
        files.sort_by_key(|n| n == MANAGED);
        files.iter().try_for_each(|n| fs::remove_file(p.join(n)))
    })();
    res.map_err(|e| at(&p, format!("cannot be deleted: {e}")))
}

/// Move index `number` to `damaged/`, in place of the one that was there.
pub(super) fn set_aside(root: &Path, number: u64) -> Result<PathBuf> {
    let (from, to) = (path(root, number), root.join(DAMAGED));
    let res = (|| {
        if to.exists() {
            fs::remove_dir_all(&to)?;
        }
        if number > 0 {
            return fs::rename(&from, &to);
        }
        // The directory itself may be a mount point: move the files.
        fs::create_dir(&to)?;
        let mut files = names(&from)?;
        files.retain(|n| is_index_file(n));
        files.sort_by_key(|n| n == MANAGED);
        files
            .iter()
            .try_for_each(|n| fs::rename(from.join(n), to.join(n)))
    })();
    res.map_err(|e| at(&from, format!("cannot be moved aside: {e}")))?;
    Ok(to)
}

/// Delete `damaged/`, if there is one.
pub(super) fn remove_damaged(root: &Path) -> Result<()> {
    let p = root.join(DAMAGED);
    match fs::remove_dir_all(&p) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => {
            Err(at(&p, format!("cannot be deleted: {e}")))
        }
        _ => Ok(()),
    }
}

/// Read the files directly in `dir` to their end. What the disk cannot read is an error here; an
/// access through a memory map would end the process.
pub(super) fn read_all(dir: &Path) -> io::Result<()> {
    for n in names(dir)? {
        let read = File::open(dir.join(n)).and_then(|mut f| io::copy(&mut f, &mut io::sink()));
        match read {
            // Tantivy deletes files after a merge; a directory is none of its files.
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::IsADirectory
                ) => {}
            res => drop(res?),
        }
    }
    Ok(())
}

/// Bytes of the files directly in `dir`.
pub(super) fn bytes(dir: &Path) -> u64 {
    fs::read_dir(dir)
        .map(|rd| {
            rd.filter_map(|e| e.ok()?.metadata().ok())
                .filter(|m| m.is_file())
                .map(|m| m.len())
                .sum()
        })
        .unwrap_or(0)
}

/// Bytes an unprivileged process can still write on the file system of `path`.
pub fn free_bytes(path: &Path) -> io::Result<u64> {
    use std::os::unix::ffi::OsStrExt;
    let c = std::ffi::CString::new(path.as_os_str().as_bytes())?;
    let mut s = std::mem::MaybeUninit::<libc::statvfs>::uninit();
    // SAFETY: `c` is NUL-terminated and `s` is only read after statvfs filled it (returned 0).
    let s = unsafe {
        if libc::statvfs(c.as_ptr(), s.as_mut_ptr()) != 0 {
            return Err(io::Error::last_os_error());
        }
        s.assume_init()
    };
    Ok(s.f_bavail.saturating_mul(s.f_frsize))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_of_index_files() {
        let id = "0123456789abcdef0123456789abcdef";
        assert!(is_segment_file(&format!("{id}.idx")));
        assert!(is_segment_file(&format!("{id}.1234.del")));
        for other in ["notes.txt", id, "0123.idx", "meta.json", "index-3"] {
            assert!(!is_segment_file(other), "{other}");
        }
        assert_eq!(number_of("index-12"), Some(12));
        for other in ["index-0", "index-", "index-x", "index", "damaged"] {
            assert_eq!(number_of(other), None, "{other}");
        }
    }

    #[test]
    fn free_space_is_read() {
        assert!(free_bytes(&std::env::temp_dir()).unwrap() > 0);
        assert!(free_bytes(Path::new("/no/such/path")).is_err());
    }
}
