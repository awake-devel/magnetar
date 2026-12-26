//! Embedded Tantivy search index (ARCHITECTURE.md D43).
//!
//! Postgres stays the source of truth; this index is derived from it and lives in
//! `MAGNETAR_SEARCH_INDEX_DIR` (default `<state dir>/search-index-v2`). One document per infohash
//! (canonical event as in D6, blocked publishers' events left out).
//!
//! **Build.** A new index is built when there is none, or the one there is damaged, from another
//! database, of another version (`schema::VERSION`), or misses changes. It is built in a
//! directory of its own (`dir`) while the old one keeps answering; the commit that completes it is
//! the switch. With no old index that can answer, searches get the part that is ready, newest
//! torrents first, marked as partial. Commits record the place of the walk, so a restart resumes it.
//!
//! **Updates.** Triggers append every relevant change (torrents, seed counts, torrent_media, media,
//! local_overrides) to `search_changes`; `index_loop` re-indexes the changed torrents in one
//! commit, then deletes the log rows it read (`source` says in which order). That happens every
//! `Options::commit_every`, or when `APPLY_BATCH` changes wait, or at once after a user's edit
//! (`SearchIndex::wake`). While a build runs, both indexes follow the log.
//!
//! **Damage.** There is no other search: when the index fails, the search fails. When that comes
//! from damaged files, a new index is built at once. The damaged one goes on answering what it
//! still can; the other searches get the part of the new one that is ready. Some damage makes
//! Tantivy abort the process; so after a crash all files are checked before they are used.

pub mod collect;
pub mod dir;
mod generation;
mod merge;
pub mod query;
mod read;
pub mod schema;
pub mod source;

use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use futures::StreamExt;
use magnetar_core::api::{FacetCount, FacetSet, FacetsResponse, SearchIndexStatus};
use magnetar_core::enrich::ids::split_media_token;
use magnetar_core::error::{Error, Result};
use magnetar_core::model::TorrentSummary;
use magnetar_core::query::{SearchPage, SearchQuery, Sort};
use tokio::sync::{Notify, watch};

use self::collect::{AttrFilter, FacetTally, Filter, SortBy};
use self::generation::{Generation, Opened, caught, is_lost};
use self::schema::{IndexDoc, VERSION};
use self::source::Source;
use crate::daemons::stop_requested;

pub use self::generation::{BUILD_THREADS, WRITER_MEMORY};

/// Changes applied per commit (one `search_changes` read); this many waiting are applied
/// without waiting for `Options::commit_every`.
pub const APPLY_BATCH: i64 = 5000;
/// `MAGNETAR_SEARCH_COMMIT_SECS`.
pub const COMMIT_EVERY: Duration = Duration::from_secs(60);
/// How often the loop looks whether `APPLY_BATCH` changes wait.
const APPLY_POLL: Duration = Duration::from_secs(5);
/// Pause after a pass that failed.
const APPLY_RETRY: Duration = Duration::from_secs(10);
/// A pass that takes longer is logged with its parts.
const SLOW_PASS: Duration = Duration::from_secs(1);
/// Torrents per document query during a full build, and queries in flight.
pub const BUILD_CHUNK: usize = 2000;
pub const BUILD_PARALLEL: usize = 4;
/// A full build commits (and records its place) after this many torrents. The first commits
/// come sooner, each doubling what is there: the newest torrents are searchable at once.
pub const BUILD_COMMIT_EVERY: u64 = 200_000;
/// Pause after a failed build, doubled up to the second value while the tries get nowhere.
const BUILD_RETRY: (Duration, Duration) = (Duration::from_secs(60), Duration::from_secs(3600));
/// Bytes a build leaves free on the disk; it stops when less is left.
pub const DISK_RESERVE: u64 = 256 << 20;
/// Pauses between the tries of one database read of a build that fails for a passing reason.
const PAGE_RETRY: [Duration; 3] = [
    Duration::from_secs(1),
    Duration::from_secs(4),
    Duration::from_secs(10),
];
/// Bytes that must be free before the change log is written into the index. A commit that runs out
/// of space leaves its files behind, and the database is often on the same disk.
pub const APPLY_RESERVE: u64 = 64 << 20;
/// Index bytes per document when no old index tells (0.7 KiB at 465 k torrents, D43).
const DOC_BYTES: u64 = 1024;
/// Paths looked at per hit for the "matched in file" line (packs list up to 5000 files).
pub const MATCHED_FILE_PATHS: i32 = 1000;
/// Facet values returned at most.
pub const MAX_FACET_VALUES: usize = 200;
/// Values of the `probe_file_kind` facet returned at most (D137): more than sniff's 348
/// labels plus 15 groups, so a client can list every value with a count.
pub const MAX_FILE_KIND_VALUES: usize = 512;

/// The most values facet `name` returns.
pub fn max_facet_values(name: &str) -> usize {
    if name == "probe_file_kind" {
        MAX_FILE_KIND_VALUES
    } else {
        MAX_FACET_VALUES
    }
}

/// Only one index may follow the log: another one deletes the rows this one needs.
pub(crate) fn check_acked(applied: usize, gone: u64) {
    let applied = applied as u64;
    if gone < applied {
        tracing::error!(
            "search index: {} of {applied} change log rows were already gone; is a second \
             `serve` with its own index using this database?",
            applied - gone
        );
    }
}

pub(crate) fn ix(e: impl std::fmt::Display) -> Error {
    Error::Other(format!("search index: {e}"))
}

#[derive(Clone, Copy, Debug)]
pub struct Options {
    /// Changes wait at most this long for a commit.
    pub commit_every: Duration,
    /// Free bytes on the file system of a path.
    pub free_bytes: fn(&Path) -> io::Result<u64>,
}

impl Default for Options {
    fn default() -> Self {
        Options {
            commit_every: COMMIT_EVERY,
            free_bytes: dir::free_bytes,
        }
    }
}

#[derive(Default)]
struct Progress {
    done: u64,
    total: u64,
    build_secs: Option<u64>,
    last_commit: Option<i64>,
    error: Option<String>,
    /// Why the last pass over the change log failed.
    pass_error: Option<String>,
}

/// At least one of the two indexes is there at any time.
#[derive(Default)]
struct Slots {
    /// Complete: answers searches.
    serving: Option<Arc<Generation>>,
    /// Being built; answers for the part it holds when nothing is complete.
    building: Option<Arc<Generation>>,
    /// Why a new index has to be built.
    wanted: Option<String>,
}

pub struct SearchIndex {
    root: PathBuf,
    db_id: String,
    options: Options,
    slots: RwLock<Slots>,
    progress: Mutex<Progress>,
    /// Loading documents and writing them is one step: a slower one must not overwrite newer
    /// documents with older ones.
    turn: tokio::sync::Mutex<()>,
    /// One permit per search or count that runs ([`reading`]).
    readers: Arc<tokio::sync::Semaphore>,
    last_pass: Mutex<Option<Instant>>,
    /// A user's edit waits.
    urgent: AtomicBool,
    wake: Notify,
    /// Last: given up after the indexes are closed.
    _claim: dir::Claim,
}

/// One index query: analysed words plus the resolved filters.
#[derive(Clone, Debug)]
pub struct IndexQuery {
    pub words: Vec<String>,
    pub filter: Filter,
    pub sort: SortBy,
    pub descending: bool,
    pub limit: usize,
    pub offset: usize,
}

pub struct IndexHit {
    pub summary: TorrentSummary,
    /// Not every word is in the title, and some word matched a file name: worth looking for
    /// the matching file (`matched_file`).
    pub file_matched: bool,
    pub torrent_id: i64,
    /// The file list of the names shown, None without files.
    pub files_variant: Option<i16>,
    /// The first `MATCHED_FILE_PATHS` files of a `file_matched` hit, from `Source::hydrate`.
    pub paths: Vec<String>,
}

pub struct IndexResult {
    pub hits: Vec<IndexHit>,
    pub total: u64,
    /// The index does not cover every torrent (`SearchIndex::is_whole`).
    pub partial: bool,
}

fn at(path: &Path, e: impl std::fmt::Display) -> Error {
    ix(format!("{}: {e}", path.display()))
}

impl SearchIndex {
    /// Open what is in `root`: the index that answers and a build to go on with. Without
    /// either, an empty one to build. A damaged index is moved aside. Err when the directory
    /// cannot be used: its path and why. Blocking.
    pub fn open(root: &Path, db_id: &str) -> Result<Self> {
        Self::open_with_options(root, db_id, Options::default())
    }

    pub fn open_with_options(root: &Path, db_id: &str, options: Options) -> Result<Self> {
        let claim = dir::claim(root)?;
        let mut slots = Slots::default();
        for number in dir::indexes(root)? {
            // Older than the one that answers: its deletion was interrupted.
            if slots.serving.is_some() {
                dir::remove(root, number)?;
                continue;
            }
            let path = dir::path(root, number);
            match generation::open(root, number, db_id, claim.crashed) {
                Ok(Opened::Complete(g)) => {
                    let p = g.payload();
                    // Whatever a newer one that did not survive said, this one decides.
                    slots.wanted = if p.schema != VERSION {
                        Some(format!(
                            "version {} of the index is replaced by version {VERSION}",
                            p.schema
                        ))
                    } else {
                        p.stale.then(|| "the index misses changes".into())
                    };
                    slots.serving = Some(Arc::new(g));
                }
                Ok(Opened::Partial(g)) if slots.building.is_none() => {
                    slots.building = Some(Arc::new(g));
                }
                Ok(Opened::Partial(_) | Opened::Useless) => dir::remove(root, number)?,
                Ok(Opened::Unreadable(why)) => {
                    tracing::warn!(
                        "search index in {}: {why}; until a new one is built, searches cover \
                         the part of it that is ready, newest torrents first",
                        path.display()
                    );
                    slots.wanted.get_or_insert(why);
                }
                Err(e) if !is_lost(&path, &e) => return Err(at(&path, e)),
                Err(e) => {
                    let to = dir::set_aside(root, number)?;
                    tracing::warn!(
                        "search index in {}: damaged ({e}); moved to {}, which can be deleted",
                        path.display(),
                        to.display()
                    );
                    slots
                        .wanted
                        .get_or_insert(format!("the index was damaged: {e}"));
                }
            }
        }
        if slots.serving.is_none() {
            slots.wanted.get_or_insert("there was no index".into());
        }
        let idx = SearchIndex {
            root: root.to_path_buf(),
            db_id: db_id.to_string(),
            options,
            slots: RwLock::new(slots),
            progress: Mutex::default(),
            turn: tokio::sync::Mutex::default(),
            readers: Arc::new(tokio::sync::Semaphore::new(most_readers())),
            last_pass: Mutex::default(),
            urgent: AtomicBool::new(false),
            wake: Notify::new(),
            _claim: claim,
        };
        if idx.is_ready() {
            // Left by a build that is no longer needed.
            idx.drop_build();
        } else if idx.serving().is_none() {
            idx.building_or_new()?;
        }
        Ok(idx)
    }

    /// `open_with` and the default options.
    pub async fn open_for<S: Source>(src: &S, dir: PathBuf) -> Result<Arc<Self>> {
        Self::open_with(src, dir, Options::default()).await
    }

    /// Open the index of the database behind `src` and compare it with the change log
    /// (`rebuild_if_out_of_step`). What `serve` uses. Err also when nothing is searchable and
    /// the disk has no room for a build.
    pub async fn open_with<S: Source>(
        src: &S,
        dir: PathBuf,
        options: Options,
    ) -> Result<Arc<Self>> {
        let id = src.database_id().await?;
        let (acked, last_id) = src.log_position().await?;
        let total = src.count().await?;
        let idx =
            blocking(move || Self::open_with_options(&dir, &id, options).map(Arc::new)).await?;
        let (i, stale) = blocking(move || {
            let stale = idx.rebuild_if_out_of_step(acked, last_id)?;
            Ok((idx, stale))
        })
        .await?;
        if stale && i.serving().is_some() {
            // It may have missed a block, and it answers until the new one is complete.
            let blocked = src.blocked().await?;
            let idx = i.clone();
            blocking(move || idx.hide(&blocked.infohashes, &blocked.pubkeys)).await?;
        }
        if i.num_docs() == 0 && !i.is_ready() {
            let idx = i.clone();
            blocking(move || idx.check_space(total)).await?;
        }
        Ok(i)
    }

    fn serving(&self) -> Option<Arc<Generation>> {
        self.slots.read().unwrap().serving.clone()
    }

    fn building(&self) -> Option<Arc<Generation>> {
        self.slots.read().unwrap().building.clone()
    }

    /// The index that answers: the complete one, else the part of a build that is ready.
    fn answering(&self) -> Result<Arc<Generation>> {
        let s = self.slots.read().unwrap();
        s.serving
            .as_ref()
            .or(s.building.as_ref())
            .cloned()
            .ok_or_else(|| at(&self.root, "no index is open"))
    }

    /// A current, complete index answers and no build is needed.
    pub fn is_ready(&self) -> bool {
        let s = self.slots.read().unwrap();
        s.serving.is_some() && s.wanted.is_none()
    }

    /// Whether searches cover every torrent (changes that still wait aside). False during a
    /// first build, and for an old index that misses changes.
    pub fn is_whole(&self) -> bool {
        self.serving().is_some_and(|g| g.is_whole())
    }

    /// Whether a complete index answers, current or old: facets and totals mean something.
    pub fn is_complete(&self) -> bool {
        self.serving().is_some()
    }

    pub fn dir(&self) -> &Path {
        &self.root
    }

    /// Documents searchable now.
    pub fn num_docs(&self) -> u64 {
        self.answering().map_or(0, |g| g.num_docs())
    }

    /// Segments of the index that answers.
    pub fn segments(&self) -> usize {
        self.answering().map_or(0, |g| g.segments())
    }

    /// Apply the queued changes at once: a user edited something (block, trust, correction) and
    /// expects to see it. Call it after the edit is committed.
    pub fn wake(&self) {
        self.urgent.store(true, Ordering::Release);
        self.wake.notify_one();
    }

    fn building_or_new(&self) -> Result<Arc<Generation>> {
        if let Some(g) = self.building() {
            return Ok(g);
        }
        let number = dir::indexes(&self.root)?.first().map_or(1, |n| n + 1);
        let path = dir::create(&self.root, number)?;
        let g = Generation::create(path.clone(), number, &self.db_id).map_err(|e| at(&path, e))?;
        let g = Arc::new(g);
        self.slots.write().unwrap().building = Some(g.clone());
        Ok(g)
    }

    /// Give up the build and its files. The caller knows that another index answers.
    fn drop_build(&self) {
        let Some(g) = self.slots.write().unwrap().building.take() else {
            return;
        };
        g.stop_writing();
        if let Err(e) = dir::remove(&self.root, g.number) {
            tracing::warn!("{e}; tried again at the next start");
        }
    }

    /// Start or resume a full build; returns the place of the walk to go on after. `acked` =
    /// the changes acknowledged so far (`Source::log_position`), which a walk from the start will
    /// meet in the database. Blocking.
    pub fn begin_build(&self, acked: i64) -> Result<String> {
        if let Some(g) = self.serving().filter(|g| g.is_damaged())
            // Without the mark a restart would take it for a good one and drop the build.
            && let Err(e) = g.mark_stale(&[], &[])
        {
            tracing::warn!("search index in {}: {e}", g.path.display());
        }
        let g = self.building_or_new()?;
        let cursor = g.resume(acked).map_err(|e| self.build_error(&g, e))?;
        self.slots
            .write()
            .unwrap()
            .wanted
            .get_or_insert("a rebuild was asked for".into());
        let mut pr = self.progress.lock().unwrap();
        pr.error = None;
        pr.done = g.num_docs();
        Ok(cursor)
    }

    /// After writing to the build failed. Damaged files would fail every further try, so the
    /// next one starts over.
    fn build_error(&self, g: &Arc<Generation>, e: tantivy::TantivyError) -> Error {
        if g.is_damage(&e) {
            self.drop_build();
            if self.serving().is_none()
                && let Err(e) = self.building_or_new()
            {
                tracing::warn!("{e}");
            }
        }
        at(&g.path, e)
    }

    /// What the next commit of the build says it holds of the change log.
    fn build_applied(&self) -> i64 {
        self.building().map_or(0, |g| g.payload().applied)
    }

    /// Add one build chunk that takes the walk to `cursor`; commit when asked. Blocking.
    pub fn add_build_chunk(&self, docs: Vec<IndexDoc>, cursor: &str, commit: bool) -> Result<()> {
        let g = self
            .building()
            .ok_or_else(|| at(&self.root, "no build is running"))?;
        g.add(&docs, cursor, commit)
            .map_err(|e| self.build_error(&g, e))?;
        if commit {
            self.committed();
        }
        Ok(())
    }

    /// Complete the build: its commit makes the new index the one that answers, now and after
    /// a restart. Then the old one is deleted. Blocking.
    pub fn finish_build(&self, secs: u64) -> Result<()> {
        let g = self
            .building()
            .ok_or_else(|| at(&self.root, "no build is running"))?;
        g.complete().map_err(|e| self.build_error(&g, e))?;
        let old = {
            let mut s = self.slots.write().unwrap();
            s.building = None;
            s.wanted = None;
            s.serving.replace(g.clone())
        };
        self.committed();
        {
            let mut pr = self.progress.lock().unwrap();
            pr.build_secs = Some(secs);
            pr.error = None;
        }
        // The new index answers: nothing below can fail the build. What stays behind goes at
        // the next start.
        if let Err(e) = g.follow_log() {
            tracing::warn!("search index in {}: writer: {e}", g.path.display());
        }
        if let Some(old) = old {
            old.stop_writing();
        }
        self.remove_older(g.number);
        Ok(())
    }

    /// Delete the indexes numbered below `number`.
    fn remove_older(&self, number: u64) {
        let gone = dir::indexes(&self.root).and_then(|all| {
            all.into_iter()
                .filter(|n| *n < number)
                .try_for_each(|n| dir::remove(&self.root, n))
        });
        if let Err(e) = gone {
            tracing::warn!("{e}; tried again at the next start");
        }
    }

    fn committed(&self) {
        self.progress.lock().unwrap().last_commit = Some(magnetar_core::now());
    }

    /// Replace the documents of the torrents `ids` with `docs` (absent = deleted) in one commit
    /// that records `applied`, the highest change log id they cover; in the index that answers
    /// and in the one being built. Blocking.
    pub fn replace(&self, ids: &[i64], docs: Vec<IndexDoc>, applied: i64) -> Result<()> {
        let building = self.building();
        let mut answers = false;
        if let Some(g) = self.serving() {
            match g.replace(ids, &docs, applied) {
                Ok(()) => answers = true,
                Err(e) => {
                    let damaged = self.has_damage(&g, &e);
                    let e = at(&g.path, e);
                    if !damaged || !building.as_ref().is_some_and(|b| b.has_begun()) {
                        return Err(e);
                    }
                    // It would go on showing what these changes hide.
                    tracing::warn!("{e}; searches cover the part of the new index that is ready");
                    self.slots.write().unwrap().serving = None;
                }
            }
        }
        if let Some(g) = building
            && let Err(e) = g.replace(ids, &docs, applied)
        {
            if !answers {
                return Err(self.build_error(&g, e));
            }
            let e = at(&g.path, e);
            // The index that answers has these changes: the build must not hold up the next.
            tracing::warn!("{e}; the build starts over");
            self.drop_build();
        }
        self.committed();
        Ok(())
    }

    /// Take blocked content out of an index that missed changes.
    fn hide(&self, infohashes: &[String], pubkeys: &[String]) -> Result<()> {
        let Some(g) = self.serving() else {
            return Ok(());
        };
        let Err(e) = g.mark_stale(infohashes, pubkeys) else {
            return Ok(());
        };
        if !self.has_damage(&g, &e) {
            return Err(at(&g.path, e));
        }
        // Not a reason to refuse every start: like an index too damaged to open.
        tracing::warn!(
            "search index in {}: {e}; it no longer answers",
            g.path.display()
        );
        self.building_or_new()?;
        self.slots.write().unwrap().serving = None;
        Ok(())
    }

    /// An index out of step with the change log of its database has to be built anew: the log
    /// was acknowledged beyond what it holds (an index directory restored from an older backup,
    /// or a second index following the same log), or the log is behind it (the database was
    /// restored from an older dump). `acked` and `last_id` are `Source::log_position`. A complete
    /// one answers meanwhile; a partial one is dropped. Returns whether a rebuild was scheduled.
    /// Blocking.
    pub fn rebuild_if_out_of_step(&self, acked: i64, last_id: i64) -> Result<bool> {
        let out = |g: &Generation| {
            let applied = g.payload().applied;
            let out = acked > applied || applied > last_id;
            if out {
                tracing::warn!(
                    "search index in {}: holds changes up to {applied}, the database's change log \
                     is at {acked} acknowledged / {last_id} issued; rebuilding",
                    g.path.display(),
                );
            }
            out
        };
        // A build without a commit has no place in the log yet.
        if let Some(g) = self.building()
            && g.payload() != self.fresh_payload()
            && out(&g)
        {
            self.drop_build();
            if self.serving().is_none() {
                self.building_or_new()?;
            }
        }
        let Some(g) = self.serving().filter(|g| out(g)) else {
            return Ok(false);
        };
        g.mark_stale(&[], &[]).map_err(|e| at(&g.path, e))?;
        self.slots.write().unwrap().wanted = Some("the index misses changes".into());
        Ok(true)
    }

    fn fresh_payload(&self) -> generation::Payload {
        generation::Payload {
            schema: VERSION,
            db_id: self.db_id.clone(),
            ..Default::default()
        }
    }

    /// Err when the rest of a build of `total` documents does not fit on the disk. A damaged
    /// index and those that cannot answer are deleted first; the one that answers never is.
    /// Blocking.
    fn check_space(&self, total: u64) -> Result<()> {
        let serving = self.serving();
        let per_doc = serving
            .as_ref()
            .map(|g| (g.bytes(), g.num_docs()))
            .filter(|(_, n)| *n >= 10_000)
            .map_or(DOC_BYTES, |(bytes, n)| (bytes / n).max(DOC_BYTES / 2));
        let done = self.building().map_or(0, |g| g.num_docs());
        // Half as much again: a merge writes the new segment before it deletes the old ones.
        let need = total.saturating_sub(done) * per_doc * 3 / 2 + DISK_RESERVE;
        let mut free = self.free()?;
        if free < need {
            dir::remove_damaged(&self.root)?;
            free = self.free()?;
        }
        if free < need && serving.is_none() {
            let keep = self.building().map(|g| g.number);
            for n in dir::indexes(&self.root)? {
                if Some(n) != keep {
                    dir::remove(&self.root, n)?;
                }
            }
            free = self.free()?;
        }
        if free < need {
            if serving.is_some() {
                // What an earlier try left would only take room.
                self.drop_build();
            }
            return Err(at(
                &self.root,
                format!(
                    "a build of {total} torrents needs {} MiB free, {} MiB are{}",
                    need >> 20,
                    free >> 20,
                    if serving.is_some() {
                        "; the old index stays and keeps answering"
                    } else {
                        ""
                    }
                ),
            ));
        }
        Ok(())
    }

    /// Err when a running build has used up the disk. Blocking.
    fn check_reserve(&self) -> Result<()> {
        let free = self.free()?;
        if free >= DISK_RESERVE {
            return Ok(());
        }
        if self.is_complete() {
            self.drop_build();
        }
        Err(at(
            &self.root,
            format!("the build stopped, only {} MiB are free", free >> 20),
        ))
    }

    fn free(&self) -> Result<u64> {
        (self.options.free_bytes)(&self.root)
            .map_err(|e| at(&self.root, format!("free space: {e}")))
    }

    /// Err when too little disk is left to write the changes of a pass. Blocking.
    fn check_apply_reserve(&self) -> Result<()> {
        let free = self.free()?;
        if free >= APPLY_RESERVE {
            return Ok(());
        }
        Err(at(
            &self.root,
            format!("changes wait, only {} MiB are free", free >> 20),
        ))
    }

    /// The place of the walk that the build has committed.
    fn committed_place(&self) -> Option<String> {
        self.building().and_then(|g| g.payload().cursor)
    }

    fn set_build_progress(&self, done: u64, total: u64) {
        let mut pr = self.progress.lock().unwrap();
        pr.done = done;
        pr.total = total;
    }

    fn build_failed(&self, e: &Error) {
        self.progress.lock().unwrap().error = Some(e.to_string());
    }

    /// Run one query. Blocking (CPU-bound: call through `spawn_blocking`).
    pub fn search(&self, q: &IndexQuery) -> Result<IndexResult> {
        let run = |g: &Generation| {
            let partial = !g.is_whole();
            Ok(IndexResult {
                partial,
                ..caught(|| g.search(q))?
            })
        };
        let g = self.answering()?;
        run(&g).or_else(|e| match self.read_failed(&g, &e) {
            Some(other) => run(&other).map_err(|e| at(&other.path, e)),
            None => Err(at(&g.path, e)),
        })
    }

    /// Whether `e` came from damage in `g`, while it is the index that answers. Then a new one
    /// is built.
    fn has_damage(&self, g: &Arc<Generation>, e: &tantivy::TantivyError) -> bool {
        // Without holding the slots: `is_damage` may read the whole index.
        let answers = self.serving().is_some_and(|x| Arc::ptr_eq(&x, g));
        if !answers || !g.is_damage(e) {
            return false;
        }
        let mut s = self.slots.write().unwrap();
        if s.wanted.is_none() && s.serving.as_ref().is_some_and(|x| Arc::ptr_eq(x, g)) {
            s.wanted = Some(format!("the index was damaged: {e}"));
            self.wake.notify_one();
        }
        true
    }

    /// After a search on `g` failed: the index to ask instead. A damaged one stays, for the
    /// searches that do not meet the damage; the others get the part of the new one that is
    /// ready, and fail as long as there is none.
    fn read_failed(
        &self,
        g: &Arc<Generation>,
        e: &tantivy::TantivyError,
    ) -> Option<Arc<Generation>> {
        let damaged = self.has_damage(g, e);
        let s = self.slots.read().unwrap();
        let other = match &s.serving {
            Some(x) if Arc::ptr_eq(x, g) => {
                s.building.as_ref().filter(|b| damaged && b.has_begun())
            }
            Some(x) => Some(x),
            None => s.building.as_ref(),
        }?;
        (!Arc::ptr_eq(other, g)).then(|| other.clone())
    }

    /// Full tallies of facets `names` over the hits of `q` (limit/offset/sort ignored), each
    /// without its own filter (D44): (hits with every filter, one tally per name). Ok(None)
    /// when a name is unknown. Blocking.
    pub fn facet_tallies(
        &self,
        q: &IndexQuery,
        names: &[String],
    ) -> Result<Option<(u64, Vec<FacetTally>)>> {
        let g = self.answering()?;
        caught(|| g.facet_tallies(q, names)).map_err(|e| {
            // Counts over a part would be wrong: no other index is asked.
            self.has_damage(&g, &e);
            at(&g.path, e)
        })
    }

    /// Value counts of facets `names` (`facet_tallies`, most frequent `sizes[i]` values for
    /// `names[i]`, at most `max_facet_values`; a missing size is the last one). Blocking.
    pub fn facet_set(
        &self,
        q: &IndexQuery,
        names: &[String],
        sizes: &[usize],
    ) -> Result<Option<FacetSet>> {
        let Some((total, tallies)) = self.facet_tallies(q, names)? else {
            return Ok(None);
        };
        let facets = names
            .iter()
            .zip(tallies)
            .enumerate()
            .map(|(i, (name, t))| {
                let size = sizes.get(i).or(sizes.last()).copied().unwrap_or(20);
                let mut counts = sorted_counts(t.values);
                counts.truncate(size.clamp(1, max_facet_values(name)));
                FacetsResponse {
                    field: name.clone(),
                    total: t.counted,
                    counts,
                }
            })
            .collect();
        Ok(Some(FacetSet { total, facets }))
    }

    /// Value counts of one facet (`facet_set` with one name). Blocking.
    pub fn facets(
        &self,
        q: &IndexQuery,
        name: &str,
        size: usize,
    ) -> Result<Option<FacetsResponse>> {
        Ok(self
            .facet_set(q, &[name.to_string()], &[size])?
            .and_then(|mut s| s.facets.pop()))
    }

    /// Index-side status (the change-log backlog is added by the caller).
    pub fn status(&self) -> SearchIndexStatus {
        let (serving, building, wanted) = {
            let s = self.slots.read().unwrap();
            (s.serving.clone(), s.building.clone(), s.wanted.clone())
        };
        let pr = self.progress.lock().unwrap();
        let state = match &wanted {
            None => "ready",
            Some(_) if pr.error.is_some() => "error",
            Some(_) => "building",
        };
        SearchIndexStatus {
            state: state.into(),
            coverage: if self.is_whole() { "all" } else { "part" }.into(),
            reason: wanted,
            docs: self.num_docs(),
            build_done: pr.done,
            build_total: pr.total,
            build_secs: pr.build_secs,
            last_commit: pr.last_commit,
            pending: 0,
            lag_secs: None,
            bytes: [serving, building]
                .iter()
                .flatten()
                .map(|g| g.bytes())
                .sum(),
            error: pr.error.clone().or_else(|| pr.pass_error.clone()),
        }
    }
}

async fn blocking<T: Send + 'static>(f: impl FnOnce() -> Result<T> + Send + 'static) -> Result<T> {
    tokio::task::spawn_blocking(f).await.map_err(ix)?
}

/// Searches and counts that run at once: as many as there are processors, more would only make each
/// of them slower.
fn most_readers() -> usize {
    std::thread::available_parallelism().map_or(4, |n| n.get().max(4))
}

/// [`blocking`] for a search or a count, when it is its turn. What runs cannot be stopped, but a
/// request that its client gave up while it waited never starts (a page asks at each pause in the
/// typing).
async fn reading<T: Send + 'static>(
    idx: &Arc<SearchIndex>,
    f: impl FnOnce(&SearchIndex) -> Result<T> + Send + 'static,
) -> Result<T> {
    let turn = idx.readers.clone().acquire_owned().await.map_err(ix)?;
    let idx = idx.clone();
    blocking(move || {
        let _turn = turn;
        f(&idx)
    })
    .await
}

/// Most frequent first, ties by value.
pub fn sorted_counts(values: HashMap<String, u64>) -> Vec<FacetCount> {
    let mut counts: Vec<FacetCount> = values
        .into_iter()
        .map(|(value, count)| FacetCount { value, count })
        .collect();
    counts.sort_unstable_by(|a, b| b.count.cmp(&a.count).then_with(|| a.value.cmp(&b.value)));
    counts
}

/// `SearchQuery` → `IndexQuery` (`text` already stripped of a media token).
pub fn index_query(
    q: &SearchQuery,
    text: &str,
    min_trust: u8,
    media_id: Option<i64>,
) -> IndexQuery {
    let sort = match q.effective_sort() {
        Sort::Relevance if !query::tokens(text).is_empty() => SortBy::Relevance,
        // A bare media token has no words to rank by.
        Sort::Relevance | Sort::Date => SortBy::Date,
        Sort::Size => SortBy::Size,
        Sort::Seeders => SortBy::Seeders,
        Sort::Rating => SortBy::Rating,
    };
    let to_i64 = |v: u64| i64::try_from(v).unwrap_or(i64::MAX);
    IndexQuery {
        words: query::tokens(text),
        filter: Filter {
            categories: q
                .categories
                .iter()
                .fold(0, |m, c| m | 1 << schema::category_code(*c)),
            min_size: q.min_size.map(to_i64),
            max_size: q.max_size.map(to_i64),
            since: q.since,
            until: q.until,
            min_trust: i64::from(min_trust),
            hide_dead: q.hide_dead,
            min_seeders: q.min_seeders.map(i64::from),
            media_id,
            min_rating: q.min_rating.map(|r| (r * 10.0).round() as i64),
            min_year: q.min_year.map(i64::from),
            max_year: q.max_year.map(i64::from),
            attrs: q
                .attr_filters()
                .into_iter()
                // Header-probe filters (D122): the same any-of keyword filters, so their
                // facets count disjunctively too.
                .chain(crate::probes::search_filters(q))
                .chain(
                    // The source chip (D51) is one more any-of keyword filter, so the `origin`
                    // facet is counted disjunctively like the D44 ones.
                    Some(("origin", q.origin_filter())).filter(|(_, v)| !v.is_empty()),
                )
                .map(|(name, values)| AttrFilter {
                    field: schema::facet_field_name(name),
                    values,
                })
                .collect(),
            hide_adult: q.hides_adult(),
            hide_unchecked_dht: q.browse_hides_unchecked_dht(),
        },
        sort,
        // Relevance is always best-first.
        descending: sort == SortBy::Relevance || q.descending,
        limit: q.effective_limit() as usize,
        // The store refuses deeper offsets (D110); clamped again so no caller of this index
        // can make the collector keep every match.
        offset: q.offset.min(magnetar_core::query::MAX_OFFSET) as usize,
    }
}

/// Resolve a media token; Ok(None) = it names nothing, so nothing can match.
async fn media_filter(src: &impl Source, text: &str) -> Result<Option<(String, Option<i64>)>> {
    let (rest, media) = split_media_token(text);
    match media {
        None => Ok(Some((rest, None))),
        Some(r) => Ok(src.resolve_media(&r).await?.map(|id| (rest, Some(id)))),
    }
}

/// `PgStore::search` (D43).
pub async fn search(
    src: &impl Source,
    idx: &Arc<SearchIndex>,
    q: &SearchQuery,
    min_trust: u8,
    now: i64,
) -> Result<SearchPage> {
    let page = |hits, total, partial| SearchPage {
        hits,
        total,
        source: "server".into(),
        total_is_lower_bound: partial,
        partial,
    };
    let Some((text, media_id)) = media_filter(src, &q.text).await? else {
        return Ok(page(Vec::new(), 0, false));
    };
    let iq = index_query(q, &text, min_trust, media_id);
    let words = iq.words.clone();
    let mut res = reading(idx, move |idx| idx.search(&iq)).await?;
    src.hydrate(&mut res.hits, now).await?;
    // Tokenising up to MATCHED_FILE_PATHS paths per hit is CPU work: off the runtime.
    blocking(move || {
        let hits = res.hits.into_iter().map(|h| {
            let mut s = h.summary;
            s.matched_file = query::best_file(&words, h.paths.iter().map(String::as_str));
            s
        });
        Ok(page(hits.collect(), res.total, res.partial))
    })
    .await
}

/// Facet counts through the index (D44: several at once, disjunctive); Ok(None) for an
/// unknown facet name.
pub async fn facet_set(
    src: &impl Source,
    idx: &Arc<SearchIndex>,
    q: &SearchQuery,
    names: &[String],
    sizes: &[usize],
    min_trust: u8,
) -> Result<Option<FacetSet>> {
    let Some((text, media_id)) = media_filter(src, &q.text).await? else {
        // A media token naming nothing: every facet is empty.
        let facets = names
            .iter()
            .map(|n| FacetsResponse {
                field: n.clone(),
                ..Default::default()
            })
            .collect();
        return Ok(Some(FacetSet { total: 0, facets }));
    };
    let iq = index_query(q, &text, min_trust, media_id);
    let names = names.to_vec();
    let sizes = sizes.to_vec();
    reading(idx, move |idx| idx.facet_set(&iq, &names, &sizes)).await
}

/// Full facet tallies through the index (D47 breakdowns: top values, the rest, results without
/// a value); Ok(None) for an unknown facet name.
pub async fn facet_tallies(
    src: &impl Source,
    idx: &Arc<SearchIndex>,
    q: &SearchQuery,
    names: &[String],
    min_trust: u8,
) -> Result<Option<(u64, Vec<FacetTally>)>> {
    let Some((text, media_id)) = media_filter(src, &q.text).await? else {
        return Ok(Some((0, vec![FacetTally::default(); names.len()])));
    };
    let mut iq = index_query(q, &text, min_trust, media_id);
    // Stats breakdowns describe the whole catalogue: the browse-only DHT rule (D76) is not
    // applied there.
    iq.filter.hide_unchecked_dht = false;
    let names = names.to_vec();
    reading(idx, move |idx| idx.facet_tallies(&iq, &names)).await
}

/// Full build (or resume): walks the torrents newest first, documents loaded `BUILD_PARALLEL`
/// chunks at a time; indexing happens on blocking threads, never on the runtime. Between two
/// pages it applies the queued changes, so what answers meanwhile stays current.
pub async fn build(src: &impl Source, idx: &Arc<SearchIndex>) -> Result<u64> {
    let res = walk(src, idx).await;
    if let Err(e) = &res {
        idx.build_failed(e);
    }
    res
}

async fn walk(src: &impl Source, idx: &Arc<SearchIndex>) -> Result<u64> {
    let started = Instant::now();
    let total = patient(|| src.count()).await?;
    // Read before the walk starts: what comes later is still in the log.
    let (acked, _) = patient(|| src.log_position()).await?;
    let mut cursor = {
        let idx = idx.clone();
        blocking(move || {
            idx.check_space(total)?;
            idx.begin_build(acked)
        })
        .await?
    };
    let mut done = idx.building().map_or(0, |g| g.num_docs());
    idx.set_build_progress(done, total);
    tracing::info!(
        "search index: building {total} torrents in {}{}",
        idx.dir().display(),
        if cursor.is_empty() {
            String::new()
        } else {
            format!(" (resuming after {cursor})")
        }
    );
    // Walked at the last commit, and since.
    let mut at_commit = done;
    loop {
        {
            let _turn = idx.turn.lock().await;
            let limit = (BUILD_CHUNK * BUILD_PARALLEL * 2) as i64;
            let page = patient(|| src.newest_after(&cursor, limit)).await?;
            let Some(next) = page.cursor else { break };
            let mut chunks: Vec<Vec<i64>> =
                page.ids.chunks(BUILD_CHUNK).map(<[i64]>::to_vec).collect();
            if chunks.is_empty() {
                // Only rows passed over: the walk still moves on.
                chunks.push(Vec::new());
            }
            let last = chunks.len() - 1;
            let mut loaded = futures::stream::iter(chunks)
                .map(|c| async move {
                    let docs = patient(|| src.load(&c)).await?;
                    Ok::<_, Error>((c.len() as u64, docs))
                })
                .buffered(BUILD_PARALLEL)
                .enumerate();
            while let Some((i, res)) = loaded.next().await {
                let (n, docs) = res?;
                done += n;
                // The place of the walk is known at the end of a page: commits happen there.
                let place = if i == last {
                    next.clone()
                } else {
                    cursor.clone()
                };
                let commit = i == last && done - at_commit >= at_commit.min(BUILD_COMMIT_EVERY);
                if commit {
                    let applied = idx.build_applied();
                    patient(|| src.intent(applied)).await?;
                    at_commit = done;
                }
                let idx2 = idx.clone();
                blocking(move || idx2.add_build_chunk(docs, &place, commit)).await?;
                idx.set_build_progress(done, total.max(done));
            }
            cursor = next;
        }
        // First: a half-built index on a full disk goes before a pass is refused for the disk.
        let idx2 = idx.clone();
        blocking(move || idx2.check_reserve()).await?;
        if patient(|| follow(src, idx, true)).await? {
            at_commit = done;
        }
    }
    let secs = started.elapsed().as_secs();
    {
        let _turn = idx.turn.lock().await;
        let applied = idx.build_applied();
        patient(|| src.intent(applied)).await?;
        let idx = idx.clone();
        blocking(move || idx.finish_build(secs)).await?;
    }
    // What came during the last page.
    *idx.last_pass.lock().unwrap() = None;
    let docs = idx.num_docs();
    tracing::info!("search index: ready, {docs} documents, built in {secs} s");
    Ok(docs)
}

/// A database read of the build, made again after a short pause when it failed for a passing
/// reason (`Error::Timeout`, `Error::Network`: see `Source`). Only reads go through here, which
/// leaves nothing half done in the index.
async fn patient<T, F: Future<Output = Result<T>>>(read: impl Fn() -> F) -> Result<T> {
    for pause in PAGE_RETRY {
        match read().await {
            Err(e @ (Error::Timeout(_) | Error::Network(_))) => {
                tracing::warn!("search index: {e}; trying again in {} s", pause.as_secs());
                tokio::time::sleep(pause).await;
            }
            res => return res,
        }
    }
    read().await
}

/// One read of the change log and its commit.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Pass {
    /// Log rows, the torrents they name, and the documents written for them.
    pub changes: usize,
    pub torrents: usize,
    pub docs: usize,
    pub load: Duration,
    pub commit: Duration,
}

impl Pass {
    /// What to log about a pass that took long, None for one that did not.
    pub fn slow(&self) -> Option<String> {
        (self.load + self.commit > SLOW_PASS).then(|| {
            format!(
                "{} changes to {} torrents ({} documents): load {} ms, commit {} ms",
                self.changes,
                self.torrents,
                self.docs,
                self.load.as_millis(),
                self.commit.as_millis()
            )
        })
    }
}

/// Re-index the torrents of the oldest queued changes; returns how many log rows were done.
pub async fn apply_changes(src: &impl Source, idx: &Arc<SearchIndex>) -> Result<usize> {
    Ok(apply_pass(src, idx, false).await?.changes)
}

/// `apply_changes`, or with `newest` the newest changes first.
async fn apply_pass(src: &impl Source, idx: &Arc<SearchIndex>, newest: bool) -> Result<Pass> {
    let res = one_pass(src, idx, newest).await;
    idx.progress.lock().unwrap().pass_error = res.as_ref().err().map(Error::to_string);
    res
}

async fn one_pass(src: &impl Source, idx: &Arc<SearchIndex>, newest: bool) -> Result<Pass> {
    let _turn = idx.turn.lock().await;
    let started = Instant::now();
    let (log, torrents) = src.pending(APPLY_BATCH, newest).await?;
    let Some(applied) = log.iter().copied().max() else {
        return Ok(Pass::default());
    };
    let idx2 = idx.clone();
    blocking(move || idx2.check_apply_reserve()).await?;
    let docs = src.load(&torrents).await?;
    let mut pass = Pass {
        changes: log.len(),
        torrents: torrents.len(),
        docs: docs.len(),
        load: started.elapsed(),
        commit: Duration::ZERO,
    };
    let started = Instant::now();
    src.intent(applied).await?;
    {
        let idx = idx.clone();
        blocking(move || idx.replace(&torrents, docs, applied)).await?;
    }
    pass.commit = started.elapsed();
    src.ack(&log).await?;
    if let Some(line) = pass.slow() {
        tracing::info!("search index: {line}");
    }
    Ok(pass)
}

/// Apply the queued changes when it is time: `commit_every` after the last pass, when
/// `APPLY_BATCH` of them wait, or after `wake`. All of them, or with `one_pass` at most one
/// batch. Returns whether anything was committed.
async fn follow(src: &impl Source, idx: &Arc<SearchIndex>, one_pass: bool) -> Result<bool> {
    let mut urgent = idx.urgent.swap(false, Ordering::AcqRel);
    let elapsed = idx.last_pass.lock().unwrap().map(|t| t.elapsed());
    let due = urgent || elapsed.is_none_or(|t| t >= idx.options.commit_every);
    if !due && !src.has_pending(APPLY_BATCH).await? {
        return Ok(false);
    }
    let mut committed = false;
    loop {
        // An edit is the newest change; with a long backlog it would come last.
        let pass = match apply_pass(src, idx, urgent).await {
            Ok(p) => p,
            Err(e) => {
                if urgent {
                    idx.urgent.store(true, Ordering::Release);
                }
                return Err(e);
            }
        };
        committed |= pass.changes > 0;
        if (pass.changes as i64) < APPLY_BATCH {
            break;
        }
        if one_pass {
            if urgent {
                // The edit may be longer than one batch: the next call goes on with it.
                idx.urgent.store(true, Ordering::Release);
            }
            break;
        }
        urgent |= idx.urgent.swap(false, Ordering::AcqRel);
    }
    *idx.last_pass.lock().unwrap() = Some(Instant::now());
    Ok(committed)
}

/// Builds the index when needed, and follows the change log until shutdown, also while a build
/// waits to be tried again.
pub async fn index_loop(
    src: impl Source,
    idx: Arc<SearchIndex>,
    mut shutdown: watch::Receiver<bool>,
) {
    let work = async {
        // The clock of the sleeps below, which a test can move.
        let mut try_at = tokio::time::Instant::now();
        let mut delay = BUILD_RETRY.0;
        loop {
            if !idx.is_ready() && tokio::time::Instant::now() >= try_at {
                let before = idx.committed_place();
                match build(&src, &idx).await {
                    Ok(_) => delay = BUILD_RETRY.0,
                    Err(e) => {
                        // A try that got further is no reason to wait longer.
                        let after = idx.committed_place();
                        if after.is_some() && after != before {
                            delay = BUILD_RETRY.0;
                        }
                        tracing::warn!("{e}; building again in {} s", delay.as_secs());
                        try_at = tokio::time::Instant::now() + delay;
                        delay = (delay * 2).min(BUILD_RETRY.1);
                    }
                }
            }
            let pause = match follow(&src, &idx, false).await {
                Ok(_) => APPLY_POLL.min(idx.options.commit_every),
                Err(e) => {
                    tracing::warn!("search index update: {e}");
                    APPLY_RETRY
                }
            };
            tokio::select! {
                _ = tokio::time::sleep(pause) => {}
                _ = idx.wake.notified() => {}
            }
        }
    };
    tokio::select! {
        _ = work => {}
        _ = stop_requested(&mut shutdown) => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use magnetar_core::query::MAX_OFFSET;

    /// A commit of the change log takes seconds on a big index, a merge at the end of a build
    /// longer: neither may hold up a search.
    #[test]
    fn a_search_never_waits_for_a_write() {
        let dir = std::env::temp_dir().join(format!("magnetar-ix-{:016x}", rand::random::<u64>()));
        let idx = Arc::new(SearchIndex::open(&dir, "db").unwrap());
        idx.begin_build(0).unwrap();
        idx.finish_build(0).unwrap();
        idx.begin_build(0).unwrap();
        let (serving, building) = (idx.serving().unwrap(), idx.building().unwrap());
        let writes = (serving.writing(), building.writing());
        let (tx, rx) = std::sync::mpsc::channel();
        let i = idx.clone();
        std::thread::spawn(move || {
            let q = index_query(&SearchQuery::default(), "word", 0, None);
            let page = i.search(&q).unwrap();
            i.facet_tallies(&q, &["category".into()]).unwrap();
            tx.send((page.partial, i.status().state)).unwrap();
        });
        let got = rx.recv_timeout(Duration::from_secs(20));
        drop(writes);
        assert_eq!(got.unwrap(), (false, "building".to_string()));
        drop((serving, building, idx));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A search that its client gave up before its turn never runs; the others do.
    #[tokio::test]
    async fn a_search_given_up_before_its_turn_never_runs() {
        let dir = std::env::temp_dir().join(format!("magnetar-ix-{:016x}", rand::random::<u64>()));
        let idx = Arc::new(SearchIndex::open(&dir, "db").unwrap());
        let all = u32::try_from(most_readers()).unwrap();
        let others = idx.readers.clone().acquire_many_owned(all).await.unwrap();
        let ran = Arc::new(AtomicBool::new(false));
        let gone = {
            let (idx, ran) = (idx.clone(), ran.clone());
            tokio::spawn(async move {
                let run = move |_: &SearchIndex| {
                    ran.store(true, Ordering::SeqCst);
                    Ok(())
                };
                reading(&idx, run).await
            })
        };
        let waits = {
            let idx = idx.clone();
            tokio::spawn(async move { reading(&idx, |i| Ok(i.num_docs())).await })
        };
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!waits.is_finished(), "no permit is free");
        gone.abort();
        drop(others);
        assert_eq!(waits.await.unwrap().unwrap(), 0);
        assert!(!ran.load(Ordering::SeqCst));
        drop(idx);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A query that this program cannot run must not cost a build after a build, nor a read of
    /// all files each time.
    #[test]
    fn an_error_with_sound_files_costs_no_build() {
        let dir = std::env::temp_dir().join(format!("magnetar-ix-{:016x}", rand::random::<u64>()));
        let idx = SearchIndex::open(&dir, "db").unwrap();
        idx.begin_build(0).unwrap();
        idx.finish_build(0).unwrap();
        let g = idx.serving().unwrap();
        let panic = caught::<()>(|| panic!("a bug {}", 1)).unwrap_err();
        assert!(panic.to_string().contains("a bug 1"), "{panic}");
        assert!(idx.read_failed(&g, &panic).is_none());
        assert!(idx.is_ready());

        let number = g.number;
        std::fs::remove_file(dir::path(&dir, number).join("meta.json")).unwrap();
        assert!(!idx.has_damage(&g, &panic), "not looked into again so soon");
        assert!(idx.is_ready());
        let eof = std::io::Error::from(std::io::ErrorKind::UnexpectedEof);
        assert!(idx.has_damage(&g, &eof.into()), "says it itself");
        assert!(!idx.is_ready());
        drop((g, idx));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn only_a_slow_pass_is_logged() {
        let mut p = Pass {
            changes: 4200,
            torrents: 3100,
            docs: 3090,
            load: Duration::from_millis(400),
            commit: Duration::from_millis(600),
        };
        assert_eq!(p.slow(), None);
        p.commit = Duration::from_millis(601);
        assert_eq!(
            p.slow().unwrap(),
            "4200 changes to 3100 torrents (3090 documents): load 400 ms, commit 601 ms"
        );
    }

    #[test]
    fn index_offset_is_clamped() {
        // D110: the collector keeps offset + limit documents per segment.
        let q = SearchQuery {
            offset: u32::MAX,
            ..Default::default()
        };
        let iq = index_query(&q, "", 0, None);
        assert_eq!(iq.offset, MAX_OFFSET as usize);
        let q = SearchQuery {
            offset: 120,
            ..Default::default()
        };
        assert_eq!(index_query(&q, "", 0, None).offset, 120);
    }
}
