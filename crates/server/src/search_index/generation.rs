//! One Tantivy index on disk: opening, writing, commits. `SearchIndex` holds up to two of them,
//! the one that answers and the one being built. Everything here blocks.

use std::collections::HashSet;
use std::io;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, RwLock};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use tantivy::directory::error::{LockError, OpenDirectoryError, OpenReadError, OpenWriteError};
use tantivy::error::DataCorruption;
use tantivy::indexer::IndexWriterOptions;
use tantivy::merge_policy::NoMergePolicy;
use tantivy::{Index, IndexReader, IndexWriter, ReloadPolicy, TantivyDocument, TantivyError, Term};

use super::dir;
use super::merge::CappedMergePolicy;
use super::schema::{Fields, IndexDoc, TOKENIZER, VERSION, analyzer};

type Writer = IndexWriter<TantivyDocument>;

/// Indexing memory over all writer threads.
pub const WRITER_MEMORY: usize = 128 << 20;
/// Writer threads of a full build (at most one per CPU). An index that only follows the change
/// log has one: every thread that gets a document writes a segment of its own, a dozen synced
/// files each, so four threads made four segments of a commit of any size.
pub const BUILD_THREADS: usize = 4;
/// After the checksums of all files were found right, errors that do not name the files as their
/// cause are not looked into for this long.
const CHECK_AGAIN: Duration = Duration::from_secs(600);

/// Commit payload: what the index is, and how far a full build got.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub(super) struct Payload {
    pub schema: u32,
    pub db_id: String,
    pub complete: bool,
    /// Where the build walk was at this commit (build incomplete).
    pub cursor: Option<String>,
    /// Highest `search_changes` id whose change the index holds (at a fresh build: the last one
    /// acknowledged before its start). Compared with the database on open.
    pub applied: i64,
    /// Changes are missing that the log no longer has. Stored, because the commits that follow
    /// raise `applied` over the gap.
    pub stale: bool,
}

/// What writing needs. Held for as long as a commit takes: searches never lock it.
struct Work {
    /// None after the writer could not be opened again; the next write tries once more.
    writer: Option<Writer>,
    walk: Walk,
}

/// Where a build is.
struct Walk {
    /// Walk position of the documents added since the last commit; the next one records it.
    cursor: Option<String>,
    /// Torrents the change log wrote into a build: the walk replaces them instead of adding a
    /// second document. None = a build taken up again, which replaces every document: the
    /// index may hold part of the page it goes on with.
    touched: Option<HashSet<i64>>,
}

pub(super) struct Generation {
    pub number: u64,
    pub path: PathBuf,
    pub(super) fields: Fields,
    index: Index,
    pub(super) reader: IndexReader,
    work: Mutex<Work>,
    /// Payload of the last commit.
    payload: RwLock<Payload>,
    /// Damage was met in its files.
    damaged: AtomicBool,
    files: Mutex<Files>,
}

/// What is known about the files of an index.
#[derive(Default)]
struct Files {
    /// There is damage, and it is not known in which files.
    unsure: bool,
    /// Files that deletions read are damaged: none can be applied.
    undeletable: bool,
    /// When an error was last looked into and no damage found.
    right_at: Option<Instant>,
}

pub(super) enum Opened {
    Complete(Generation),
    /// A build to go on with.
    Partial(Generation),
    /// Complete, but it cannot answer here: why. Kept until a new one is complete.
    Unreadable(String),
    /// Nothing worth keeping.
    Useless,
}

/// What an error says about the index it came from.
#[derive(Debug, PartialEq)]
pub(super) enum Fault {
    /// Its files are missing or wrong: a new one has to be built.
    Damaged,
    /// Written in a format this Tantivy cannot read.
    Format,
    /// Permissions, a full disk, too many open files, a lock: nothing wrong with the index.
    Access,
    /// It does not say; the checksums of the files do.
    Unclear,
}

pub(super) fn fault(e: &TantivyError) -> Fault {
    let io_fault = |e: &io::Error| match e.kind() {
        io::ErrorKind::NotFound | io::ErrorKind::UnexpectedEof | io::ErrorKind::InvalidData => {
            Fault::Damaged
        }
        // The medium failed under these files.
        _ if e.raw_os_error() == Some(libc::EIO) => Fault::Damaged,
        // Not from the system: Tantivy also makes these up when it cannot decode a file.
        io::ErrorKind::Other | io::ErrorKind::InvalidInput | io::ErrorKind::Unsupported
            if e.raw_os_error().is_none() =>
        {
            Fault::Unclear
        }
        _ => Fault::Access,
    };
    match e {
        TantivyError::IoError(e)
        | TantivyError::OpenDirectoryError(OpenDirectoryError::IoError { io_error: e, .. })
        | TantivyError::OpenReadError(OpenReadError::IoError { io_error: e, .. })
        | TantivyError::OpenWriteError(OpenWriteError::IoError { io_error: e, .. })
        | TantivyError::LockFailure(LockError::IoError(e), _) => io_fault(e),
        TantivyError::LockFailure(LockError::LockBusy, _) => Fault::Access,
        // The last one is also what `caught` makes of a panic.
        TantivyError::SystemError(_)
        | TantivyError::ErrorInThread(_)
        | TantivyError::InternalError(_) => Fault::Unclear,
        TantivyError::IncompatibleIndex(_)
        | TantivyError::OpenReadError(OpenReadError::IncompatibleIndex(_)) => Fault::Format,
        _ => Fault::Damaged,
    }
}

/// Tantivy panics on many damaged files instead of returning an error.
pub(super) fn caught<T>(f: impl FnOnce() -> tantivy::Result<T>) -> tantivy::Result<T> {
    catch_unwind(AssertUnwindSafe(f)).unwrap_or_else(|p| {
        let why = p
            .downcast_ref::<String>()
            .map(String::as_str)
            .or_else(|| p.downcast_ref::<&str>().copied())
            .unwrap_or("no message");
        Err(TantivyError::InternalError(format!("panic: {why}")))
    })
}

/// The files of the index in `path` that do not have their checksum. Reads all of them.
fn damaged_files(path: &Path, index: &Index) -> tantivy::Result<HashSet<PathBuf>> {
    dir::read_all(path)?;
    let mut again = 3;
    loop {
        match caught(|| index.validate_checksum()) {
            // A merge may have replaced it after the list of files was read.
            Err(TantivyError::OpenReadError(OpenReadError::FileDoesNotExist(_))) if again > 0 => {
                again -= 1;
            }
            res => return res,
        }
    }
}

/// Whether the index in `path`, which did not open because of `e`, has to be built anew.
pub(super) fn is_lost(path: &Path, e: &TantivyError) -> bool {
    match fault(e) {
        Fault::Damaged | Fault::Format => true,
        Fault::Access => false,
        Fault::Unclear => {
            matches!(e, TantivyError::InternalError(_))
                || match caught(|| damaged_files(path, &Index::open_in_dir(path)?)) {
                    Ok(files) => !files.is_empty(),
                    Err(e) => fault(&e) != Fault::Access,
                }
        }
    }
}

fn open_writer(index: &Index, threads: usize) -> tantivy::Result<Writer> {
    let w = index.writer_with_options(
        IndexWriterOptions::builder()
            .num_worker_threads(threads)
            .memory_budget_per_thread(WRITER_MEMORY / threads)
            // Following the log, merges run one after another: they are never urgent.
            .num_merge_threads(threads)
            .build(),
    )?;
    w.set_merge_policy(Box::new(CappedMergePolicy));
    Ok(w)
}

fn build_threads() -> usize {
    std::thread::available_parallelism().map_or(1, |n| n.get().clamp(1, BUILD_THREADS))
}

fn read_payload(index: &Index) -> tantivy::Result<Option<Payload>> {
    let p = index.load_metas()?.payload;
    Ok(p.and_then(|p| serde_json::from_str(&p).ok()))
}

impl Generation {
    /// An empty index in the new directory `path`.
    pub fn create(path: PathBuf, number: u64, db_id: &str) -> tantivy::Result<Self> {
        let fields = Fields::default();
        let index = Index::create_in_dir(&path, fields.schema.clone())?;
        let payload = Payload {
            schema: VERSION,
            db_id: db_id.to_string(),
            ..Payload::default()
        };
        Self::with_index(path, number, fields, index, payload, Some(HashSet::new()))
    }

    pub fn open(path: PathBuf, number: u64, db_id: &str) -> tantivy::Result<Opened> {
        if !path.join("meta.json").exists() {
            // Just created, or its deletion was interrupted (`dir::remove`).
            return Ok(Opened::Useless);
        }
        let index = match Index::open_in_dir(&path) {
            Err(e) if fault(&e) == Fault::Format => return Ok(Opened::Unreadable(e.to_string())),
            res => res?,
        };
        let p = match read_payload(&index)? {
            Some(p) => p,
            // A build that never committed.
            None if number > 0 => return Ok(Opened::Useless),
            None => {
                let e = "its last commit was not made by this program";
                return Err(io::Error::new(io::ErrorKind::InvalidData, e).into());
            }
        };
        let current = p.schema == VERSION && index.schema() == Fields::default().schema;
        if !p.complete && !(current && p.db_id == db_id) {
            return Ok(Opened::Useless);
        }
        if p.db_id != db_id {
            return Ok(Opened::Unreadable(
                "it was built from another database".into(),
            ));
        }
        let Some(fields) = Fields::of(index.schema()) else {
            return Ok(Opened::Unreadable(format!(
                "it has version {}, whose fields this program (version {VERSION}) cannot read",
                p.schema
            )));
        };
        let complete = p.complete;
        match Self::with_index(path, number, fields, index, p, None) {
            Ok(g) if complete => Ok(Opened::Complete(g)),
            Ok(g) => Ok(Opened::Partial(g)),
            Err(e) if fault(&e) == Fault::Format => Ok(Opened::Unreadable(e.to_string())),
            Err(e) => Err(e),
        }
    }

    /// Writer first (it takes the directory lock), then the reader, which opens every segment
    /// and so fails on missing or damaged files.
    fn with_index(
        path: PathBuf,
        number: u64,
        fields: Fields,
        mut index: Index,
        payload: Payload,
        touched: Option<HashSet<i64>>,
    ) -> tantivy::Result<Self> {
        index.tokenizers().register(TOKENIZER, analyzer());
        let cpus = std::thread::available_parallelism().map_or(2, |n| n.get());
        // Queries fan out over segments; leave a core or two for Postgres and the API.
        index.set_multithread_executor(cpus.saturating_sub(2).clamp(1, 16))?;
        let threads = if payload.complete { 1 } else { build_threads() };
        let writer = open_writer(&index, threads)?;
        let reader = index
            .reader_builder()
            .reload_policy(ReloadPolicy::Manual)
            .try_into()?;
        Ok(Generation {
            number,
            path,
            fields,
            index,
            reader,
            work: Mutex::new(Work {
                writer: Some(writer),
                walk: Walk {
                    cursor: payload.cursor.clone(),
                    touched,
                },
            }),
            payload: RwLock::new(payload),
            damaged: AtomicBool::new(false),
            files: Mutex::default(),
        })
    }

    /// Whether damage was met in its files.
    pub fn is_damaged(&self) -> bool {
        self.damaged.load(Ordering::Acquire)
    }

    /// Whether `e`, from a search or a write, comes from damaged files. When it does not say so
    /// itself, the checksums decide, which reads the whole index: a query that this program
    /// cannot run must not cost a build. Remembers damage.
    pub fn is_damage(&self, e: &TantivyError) -> bool {
        let certain = match fault(e) {
            Fault::Access => return false,
            Fault::Damaged => matches!(
                e,
                TantivyError::IoError(_)
                    | TantivyError::OpenReadError(_)
                    | TantivyError::DataCorruption(_)
            ),
            Fault::Format | Fault::Unclear => false,
        };
        // Searches that fail during a check wait for its result.
        let mut files = self.files.lock().unwrap();
        if self.is_damaged() {
            return true;
        }
        if certain {
            // Which files, the next deletion has to find out.
            files.unsure = true;
            self.damaged.store(true, Ordering::Release);
        } else if files.right_at.is_none_or(|t| t.elapsed() >= CHECK_AGAIN) {
            self.check(&mut files);
            files.right_at = Some(Instant::now());
        }
        if self.is_damaged() {
            tracing::warn!(
                "search index in {}: damaged ({e}); a new one has to be built",
                self.path.display()
            );
        }
        self.is_damaged()
    }

    /// Compare the checksums.
    fn check(&self, files: &mut Files) {
        let started = Instant::now();
        let (damaged, undeletable) = match damaged_files(&self.path, &self.index) {
            Ok(bad) => {
                let read_by_deletions = |p: &PathBuf| {
                    p.extension()
                        .is_none_or(|x| x == "term" || x == "idx" || x == "del")
                };
                (!bad.is_empty(), bad.iter().any(read_by_deletions))
            }
            Err(e) if fault(&e) == Fault::Damaged => (true, true),
            Err(e) => {
                tracing::warn!(
                    "search index in {}: its files could not be checked: {e}",
                    self.path.display()
                );
                return;
            }
        };
        files.unsure = false;
        files.undeletable = undeletable;
        if damaged {
            self.damaged.store(true, Ordering::Release);
        }
        tracing::info!(
            "search index in {}: files checked in {} ms: {}",
            self.path.display(),
            started.elapsed().as_millis(),
            if damaged { "damaged" } else { "all right" }
        );
    }

    pub fn payload(&self) -> Payload {
        self.payload.read().unwrap().clone()
    }

    /// Complete, no change is missing that the log no longer has, and no damage is known.
    pub fn is_whole(&self) -> bool {
        let p = self.payload.read().unwrap();
        p.complete && !p.stale && !self.is_damaged()
    }

    pub fn num_docs(&self) -> u64 {
        self.reader.searcher().num_docs()
    }

    /// Of a build: whether a page of its walk is committed. Before that it holds nothing, or only
    /// what changed meanwhile, and would answer almost every search with "nothing found".
    pub fn has_begun(&self) -> bool {
        self.payload.read().unwrap().cursor.is_some() && self.num_docs() > 0
    }

    pub fn segments(&self) -> usize {
        self.reader.searcher().segment_readers().len()
    }

    pub fn bytes(&self) -> u64 {
        dir::bytes(&self.path)
    }

    /// What a commit in progress holds.
    #[cfg(test)]
    pub fn writing(&self) -> impl Sized + '_ {
        self.work.lock().unwrap()
    }

    /// Run `f` on the writer. After an error the index is back at its last commit: half a batch
    /// must not ride along with the next one.
    fn write<T>(
        &self,
        f: impl FnOnce(&mut Writer, &mut Walk) -> tantivy::Result<T>,
    ) -> tantivy::Result<T> {
        let mut work = self.work.lock().unwrap();
        let Work { writer, walk } = &mut *work;
        if writer.is_none() {
            *writer = Some(caught(|| open_writer(&self.index, 1))?);
        }
        let w = writer.as_mut().expect("opened above");
        let res = caught(|| f(w, walk));
        if res.is_err() {
            // The walk may meet documents again.
            walk.touched = None;
            if let Err(e) = caught(|| self.back_to_commit(w, walk)) {
                tracing::warn!("search index in {}: rollback: {e}", self.path.display());
                *writer = None;
            }
        }
        res
    }

    fn back_to_commit(&self, w: &mut Writer, walk: &mut Walk) -> tantivy::Result<()> {
        // Whether a failed commit reached the disk is only known from the disk.
        let on_disk = read_payload(&self.index);
        if let Ok(Some(p)) = &on_disk {
            *self.payload.write().unwrap() = p.clone();
        }
        walk.cursor = self.payload().cursor;
        // Tantivy replaces the writer, merge policy included.
        w.rollback()?;
        w.set_merge_policy(Box::new(CappedMergePolicy));
        on_disk.map(drop)
    }

    fn commit(
        &self,
        w: &mut Writer,
        walk: &mut Walk,
        change: impl FnOnce(&mut Payload),
    ) -> tantivy::Result<()> {
        let mut p = self.payload();
        p.cursor = walk.cursor.clone();
        change(&mut p);
        let json =
            serde_json::to_string(&p).map_err(|e| TantivyError::InternalError(e.to_string()))?;
        let mut pc = w.prepare_commit()?;
        pc.set_payload(&json);
        pc.commit()?;
        walk.cursor = p.cursor.clone();
        *self.payload.write().unwrap() = p;
        self.reader.reload()
    }

    /// Start a build or go on with one: drops what was not committed and returns the position
    /// of the walk ("" = the start). `acked` = the changes the walk itself will meet.
    pub fn resume(&self, acked: i64) -> tantivy::Result<String> {
        self.write(|w, walk| {
            // Always: a page that failed half way leaves documents without moving the cursor.
            self.back_to_commit(w, walk)?;
            if walk.cursor.is_some() {
                // A commit of the change log may have taken such a half page in.
                walk.touched = None;
            }
            let mut p = self.payload.write().unwrap();
            if p.cursor.is_none() {
                p.applied = p.applied.max(acked);
            }
            Ok(p.cursor.clone().unwrap_or_default())
        })
    }

    /// Add documents of the walk, which is now at `cursor`; commit when asked.
    pub fn add(&self, docs: &[IndexDoc], cursor: &str, commit: bool) -> tantivy::Result<()> {
        self.write(|w, walk| {
            for d in docs {
                if (walk.touched.as_ref()).is_none_or(|t| t.contains(&d.torrent_id)) {
                    self.delete_term(w, self.fields.id_term(d.torrent_id))?;
                }
                w.add_document(self.fields.document(d))?;
            }
            walk.cursor = Some(cursor.to_string());
            if commit {
                self.commit(w, walk, |_| {})?;
            }
            Ok(())
        })
    }

    /// Every deletion goes through here. Tantivy applies them in a thread of its own, where a
    /// panic aborts the process: none may meet known damage.
    fn delete_term(&self, w: &Writer, term: Term) -> tantivy::Result<()> {
        let mut files = self.files.lock().unwrap();
        if files.unsure {
            self.check(&mut files);
        }
        if files.undeletable {
            let e = "files that deletions read are damaged";
            return Err(DataCorruption::comment_only(e).into());
        }
        w.delete_term(term);
        Ok(())
    }

    /// Replace the documents of the torrents `ids` with `docs` (absent = deleted) in one commit
    /// that records `applied`, the highest change log id they cover.
    pub fn replace(&self, ids: &[i64], docs: &[IndexDoc], applied: i64) -> tantivy::Result<()> {
        let complete = self.payload.read().unwrap().complete;
        self.write(|w, walk| {
            if !complete && let Some(t) = &mut walk.touched {
                t.extend(ids);
            }
            for id in ids {
                self.delete_term(w, self.fields.id_term(*id))?;
            }
            for d in docs {
                w.add_document(self.fields.document(d))?;
            }
            self.commit(w, walk, |p| p.applied = p.applied.max(applied))
        })
    }

    /// Mark a complete index as missing changes, and take out what must not be shown: the
    /// documents of `infohashes` and every document with an event of one of `pubkeys`.
    pub fn mark_stale(&self, infohashes: &[String], pubkeys: &[String]) -> tantivy::Result<()> {
        self.write(|w, walk| {
            for ih in infohashes {
                self.delete_term(w, self.fields.infohash_term(ih))?;
            }
            for p in pubkeys {
                self.delete_term(w, self.fields.publisher_term(p))?;
            }
            self.commit(w, walk, |p| p.stale = true)
        })
    }

    /// The commit that makes a build the index: from here on a restart opens this one.
    pub fn complete(&self) -> tantivy::Result<()> {
        self.write(|w, walk| {
            self.commit(w, walk, |p| {
                p.complete = true;
                p.cursor = None;
            })?;
            walk.touched = None;
            Ok(())
        })
    }

    /// Let running merges finish and start no others, then give up the writer.
    pub fn stop_writing(&self) {
        let Some(w) = self.work.lock().unwrap().writer.take() else {
            return;
        };
        w.set_merge_policy(Box::new(NoMergePolicy));
        if let Err(e) = w.wait_merging_threads() {
            tracing::warn!("search index in {}: merges: {e}", self.path.display());
        }
    }

    /// After a build: one writer thread, for the change log.
    pub fn follow_log(&self) -> tantivy::Result<()> {
        self.stop_writing();
        let w = open_writer(&self.index, 1)?;
        self.work.lock().unwrap().writer = Some(w);
        Ok(())
    }
}

/// Open index `number` of `root`, after a crash only when all its files are sound: damage that
/// made Tantivy abort the process would do so at every start.
pub(super) fn open(
    root: &Path,
    number: u64,
    db_id: &str,
    crashed: bool,
) -> tantivy::Result<Opened> {
    let path = dir::path(root, number);
    caught(|| {
        // One that does not open at all gets its reason below.
        if crashed && let Ok(index) = Index::open_in_dir(&path) {
            let started = Instant::now();
            let bad = damaged_files(&path, &index)?;
            if !bad.is_empty() {
                let e = format!("wrong checksum: {bad:?}");
                return Err(DataCorruption::comment_only(e).into());
            }
            tracing::info!(
                "search index in {}: the last process crashed or was killed; files checked in {} \
                 ms, all right",
                path.display(),
                started.elapsed().as_millis()
            );
        }
        Generation::open(path.clone(), number, db_id)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn a_fault_of_access_is_not_damage() {
        let io = |k: io::ErrorKind| TantivyError::IoError(Arc::new(io::Error::from(k)));
        assert_eq!(fault(&io(io::ErrorKind::PermissionDenied)), Fault::Access);
        assert_eq!(fault(&io(io::ErrorKind::StorageFull)), Fault::Access);
        assert_eq!(fault(&io(io::ErrorKind::UnexpectedEof)), Fault::Damaged);
        let many = io::Error::from_raw_os_error(libc::EMFILE);
        assert_eq!(fault(&TantivyError::IoError(Arc::new(many))), Fault::Access);
        let medium = io::Error::from_raw_os_error(libc::EIO);
        assert_eq!(
            fault(&TantivyError::IoError(Arc::new(medium))),
            Fault::Damaged
        );
        let missing: TantivyError = OpenReadError::FileDoesNotExist("x.idx".into()).into();
        assert_eq!(fault(&missing), Fault::Damaged);
        // What it says about a term dictionary it cannot decode.
        let dictionary = TantivyError::IoError(Arc::new(io::Error::other("Unsupported")));
        assert_eq!(fault(&dictionary), Fault::Unclear);
        assert_eq!(
            fault(&TantivyError::LockFailure(LockError::LockBusy, None)),
            Fault::Access
        );
    }
}
