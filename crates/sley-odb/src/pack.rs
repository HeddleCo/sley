//! Pack-backed object storage and the content-addressed decoded-object cache.
//!
//! Cloned file handles share a registry snapshot. Its packs own their file
//! descriptors, index data, and offset caches. A refresh drops the registry's
//! reference while in-flight lookups keep their snapshot alive.

use sley_core::{GitError, MissingObjectContext, ObjectFormat, ObjectId, Result};
use sley_object::{Commit, EncodedObject, ObjectType, Tag, TreeEntries};
use sley_pack::{DeltaBase, PackIndex, PackIndexByteSource};
use smallvec::SmallVec;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::{Arc, OnceLock};
use std::{env, fs};

use crate::alternates::{AlternateErrors, error_kind, pack_open_error, printable_path};
use crate::{ObjectReader, ObjectWriter, ReusablePackCandidate, implied_empty_tree_object};

use crate::install::{ObjectPrefixResolution, ObjectStorageInfo};
use crate::loose::LooseObjectStore;
use crate::reachability::{scan_pack_index_offsets, scan_pack_offsets_without_index};
use crate::registry::{
    ObjectPresenceChecker, PackLookup, PackRegistryCache, PackRegistrySnapshot,
    alternate_object_dirs, object_ids_in_objects_dir, object_ids_with_prefix_in_objects_dir,
    repository_objects_dir, scan_pack_registry, validate_object_id_prefix,
};

pub struct ObjectDatabase {
    pub(crate) format: ObjectFormat,
    // Behind a `Mutex` so `write_object` can take `&self` (matching the
    // `ObjectWriter` trait) and a single handle can interleave reads and writes
    // without a `&mut` borrow — the same shared-by-`&` shape the file-backed
    // database uses for its caches. Removes the need for callers to wrap this in
    // a `RefCell`/`&mut` just to write (see sley-fetch's former `RefCell` dance).
    pub(crate) objects: Mutex<HashMap<ObjectId, Arc<EncodedObject>>>,
    pub(crate) promisor: bool,
}

impl ObjectDatabase {
    pub fn new(format: ObjectFormat) -> Self {
        Self {
            format,
            objects: Mutex::new(HashMap::new()),
            promisor: false,
        }
    }

    pub fn with_promisor(mut self, promisor: bool) -> Self {
        self.promisor = promisor;
        self
    }

    pub fn contains(&self, oid: &ObjectId) -> bool {
        self.objects
            .lock()
            .map(|objects| objects.contains_key(oid))
            .unwrap_or(false)
    }

    pub fn validate(&self, oid: &ObjectId) -> Result<()> {
        let object = self.read_object(oid)?;
        let actual = object.object_id(self.format)?;
        if &actual == oid {
            Ok(())
        } else {
            Err(GitError::InvalidObject(format!(
                "object id mismatch: expected {oid}, got {actual}"
            )))
        }
    }
}

impl ObjectReader for ObjectDatabase {
    fn contains(&self, oid: &ObjectId) -> Result<bool> {
        Ok(ObjectDatabase::contains(self, oid))
    }

    fn read_object(&self, oid: &ObjectId) -> Result<Arc<EncodedObject>> {
        self.objects
            .lock()
            .map_err(|_| GitError::object_not_found_in(*oid, MissingObjectContext::Read))?
            .get(oid)
            .map(Arc::clone)
            .or_else(|| implied_empty_tree_object(self.format, oid))
            .ok_or_else(|| GitError::object_not_found_in(*oid, MissingObjectContext::Read))
    }
}

impl ObjectWriter for ObjectDatabase {
    fn write_object(&self, object: EncodedObject) -> Result<ObjectId> {
        let oid = object.object_id(self.format)?;
        self.objects
            .lock()
            .map_err(|_| GitError::IoKind {
                kind: std::io::ErrorKind::Other,
                message: "object cache lock poisoned".into(),
            })?
            .entry(oid)
            .or_insert_with(|| Arc::new(object));
        Ok(oid)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Alternate {
    pub path: std::path::PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PartialClonePolicy {
    pub promisor_remote: Option<String>,
    pub allow_missing_promised_objects: bool,
}

#[cfg(feature = "mmap")]
pub(crate) fn load_pack_index_data(
    index_path: &Path,
) -> std::io::Result<Arc<dyn PackIndexByteSource>> {
    match sley_mmap::MappedFile::open_pack(index_path) {
        Ok(mapped) => Ok(Arc::new(mapped)),
        Err(_) => Ok(Arc::new(fs::read(index_path)?)),
    }
}

#[cfg(not(feature = "mmap"))]
pub(crate) fn load_pack_index_data(
    index_path: &Path,
) -> std::io::Result<Arc<dyn PackIndexByteSource>> {
    Ok(Arc::new(fs::read(index_path)?))
}

/// Memory-capped LRU of recently decoded objects, shared across cloned handles,
/// so hot delta bases and repeated reads during a walk aren't re-decoded. The
/// cache is bounded by an approximate byte budget (not a fixed object count) so
/// it neither thrashes on bulk reads of small objects nor blows up on a few
/// large ones.
pub(crate) type DecodedObjectCache = Arc<Mutex<LruObjectCache>>;

/// Default approximate byte budget for the decoded-object LRU. Sized to comfortably
/// hold the working set of a history walk (commits/trees/blobs and their delta
/// bases) without growing without bound on large repositories. Overridable via the
/// `SLEY_OBJECT_CACHE_BYTES` environment variable; there is currently no git-config
/// hook threaded into the object database, so this constant is the default.
const DEFAULT_OBJECT_CACHE_BYTES: usize = 96 * 1024 * 1024;

/// Default aggregate byte budget for delta-base caches. The database divides
/// this across the packs visible when it opens, preventing a many-pack closure
/// from multiplying the per-process cache by the repository's pack count.
/// Overridable via `SLEY_DELTA_BASE_CACHE_BYTES`.
const DEFAULT_DELTA_BASE_CACHE_BYTES: usize = 96 * 1024 * 1024;

/// Approximate heap cost of caching one [`EncodedObject`]: its body plus a fixed
/// allowance for the key, enum/`Vec` headers, and per-entry map overhead. Used
/// only to drive eviction, so an estimate is fine.
pub(crate) fn cached_object_cost(object: &EncodedObject) -> usize {
    object.body.len().saturating_add(64)
}

/// Read an approximate byte budget from `var`, falling back to `default` when the
/// variable is unset or unparseable. A value of `0` disables the cache.
fn cache_budget_from_env(var: &str, default: usize) -> usize {
    match env::var(var) {
        Ok(value) => value.trim().parse::<usize>().unwrap_or(default),
        Err(_) => default,
    }
}

/// Approximate byte budget for the decoded-object LRU (see
/// [`DEFAULT_OBJECT_CACHE_BYTES`], `SLEY_OBJECT_CACHE_BYTES`).
///
/// Resolved once per process: the environment does not change under us, and a new
/// `FileObjectDatabase` is built often enough (e.g. once per revision resolved)
/// that re-reading the variable each time showed up as per-object overhead.
pub(crate) fn object_cache_budget() -> usize {
    static BUDGET: OnceLock<usize> = OnceLock::new();
    *BUDGET.get_or_init(|| {
        cache_budget_from_env("SLEY_OBJECT_CACHE_BYTES", DEFAULT_OBJECT_CACHE_BYTES)
    })
}

/// Approximate aggregate byte budget for per-pack delta-base caches (see
/// [`DEFAULT_DELTA_BASE_CACHE_BYTES`], `SLEY_DELTA_BASE_CACHE_BYTES`). Resolved
/// once per process for the same reason as [`object_cache_budget`].
pub(crate) fn delta_base_cache_budget() -> usize {
    static BUDGET: OnceLock<usize> = OnceLock::new();
    *BUDGET.get_or_init(|| {
        cache_budget_from_env(
            "SLEY_DELTA_BASE_CACHE_BYTES",
            DEFAULT_DELTA_BASE_CACHE_BYTES,
        )
    })
}

fn per_pack_delta_base_cache_budget(objects_dir: &Path, alternates: &[PathBuf]) -> usize {
    let pack_count = std::iter::once(objects_dir)
        .chain(alternates.iter().map(PathBuf::as_path))
        .map(|object_dir| {
            fs::read_dir(object_dir.join("pack"))
                .ok()
                .into_iter()
                .flatten()
                .filter_map(std::result::Result::ok)
                .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "pack"))
                .count()
        })
        .sum::<usize>()
        .max(1);
    delta_base_cache_budget() / pack_count
}

/// Whether to re-hash every object on read and compare it to the requested id.
///
/// Off by default, matching git: reads trust the pack index → offset mapping and
/// the loose object's on-disk name, and object ids are verified where git verifies
/// them — when a pack is received (the index build re-hashes every object) and on
/// demand via [`FileObjectDatabase`]'s `validate`/fsck. Re-hashing on *every* read
/// dominated bulk-read cost (a scalar pure-Rust SHA-1 over each object's full
/// body), so it is opt-in via `SLEY_VERIFY_READS` (any value other than unset, ``,
/// or `0`) for callers that want the paranoid check back. Read once and cached, so
/// the default path pays only a single relaxed atomic load per read.
pub(crate) fn verify_reads_enabled() -> bool {
    static VERIFY: OnceLock<bool> = OnceLock::new();
    *VERIFY.get_or_init(|| match env::var("SLEY_VERIFY_READS") {
        Ok(value) => !matches!(value.trim(), "" | "0"),
        Err(_) => false,
    })
}

/// A memory-capped LRU map from a key `K` to a decoded [`EncodedObject`].
///
/// Eviction is by approximate byte budget (gix-style), not object count, so the
/// cache adapts to object size. On access an entry is moved to most-recently-used;
/// on insert, least-recently-used entries are dropped until the budget holds. A
/// budget of `0` makes the cache inert. Generic over the key so it backs both the
/// oid-keyed decoded-object cache and the offset-keyed delta-base cache.
#[derive(Debug)]
pub(crate) struct LruCache<K: std::hash::Hash + Eq + Clone> {
    budget: usize,
    used: usize,
    map: HashMap<K, LruEntry<K>>,
    head: Option<K>,
    tail: Option<K>,
}

#[derive(Debug)]
struct LruEntry<K> {
    object: Arc<EncodedObject>,
    prev: Option<K>,
    next: Option<K>,
}

impl<K: std::hash::Hash + Eq + Clone> LruCache<K> {
    pub(crate) fn new(budget: usize) -> Self {
        Self {
            budget,
            used: 0,
            map: HashMap::new(),
            head: None,
            tail: None,
        }
    }

    pub(crate) fn get(&mut self, key: &K) -> Option<Arc<EncodedObject>> {
        let object = Arc::clone(&self.map.get(key)?.object);
        self.touch(key);
        Some(object)
    }

    /// Move `key` to the most-recently-used end in O(1).
    pub(crate) fn touch(&mut self, key: &K) {
        if self.tail.as_ref() == Some(key) {
            return;
        }
        if self.map.contains_key(key) {
            self.detach(key);
            self.attach_back(key.clone());
        }
    }

    /// Drop `key` from both the map and the recency queue, releasing its budget.
    pub(crate) fn remove(&mut self, key: &K) {
        if let Some(entry) = self.map.get(key) {
            self.used = self.used.saturating_sub(cached_object_cost(&entry.object));
        }
        self.detach(key);
        self.map.remove(key);
    }

    pub(crate) fn detach(&mut self, key: &K) {
        let Some((prev, next)) = self.map.get_mut(key).map(|entry| {
            let prev = entry.prev.take();
            let next = entry.next.take();
            (prev, next)
        }) else {
            return;
        };

        match &prev {
            Some(prev_key) => {
                if let Some(prev_entry) = self.map.get_mut(prev_key) {
                    prev_entry.next = next.clone();
                }
            }
            None => self.head = next.clone(),
        }
        match &next {
            Some(next_key) => {
                if let Some(next_entry) = self.map.get_mut(next_key) {
                    next_entry.prev = prev.clone();
                }
            }
            None => self.tail = prev.clone(),
        }
    }

    pub(crate) fn attach_back(&mut self, key: K) {
        let previous_tail = self.tail.replace(key.clone());
        match previous_tail {
            Some(tail_key) => {
                if let Some(tail_entry) = self.map.get_mut(&tail_key) {
                    tail_entry.next = Some(key.clone());
                }
                if let Some(entry) = self.map.get_mut(&key) {
                    entry.prev = Some(tail_key);
                    entry.next = None;
                }
            }
            None => {
                self.head = Some(key.clone());
                if let Some(entry) = self.map.get_mut(&key) {
                    entry.prev = None;
                    entry.next = None;
                }
            }
        }
    }

    pub(crate) fn clear(&mut self) {
        self.map.clear();
        self.head = None;
        self.tail = None;
        self.used = 0;
    }

    pub(crate) fn put(&mut self, key: K, object: Arc<EncodedObject>) {
        if self.budget == 0 {
            return;
        }
        let cost = cached_object_cost(&object);
        // A single object larger than the whole budget is not worth caching; it
        // would immediately evict everything including itself. Drop any stale
        // smaller entry stored under the same key so accounting stays exact.
        if cost > self.budget {
            self.remove(&key);
            return;
        }
        if let Some(entry) = self.map.get_mut(&key) {
            let previous = std::mem::replace(&mut entry.object, object);
            // Replacing an existing entry: adjust accounting and refresh recency.
            self.used = self
                .used
                .saturating_sub(cached_object_cost(&previous))
                .saturating_add(cost);
            self.touch(&key);
        } else {
            self.used = self.used.saturating_add(cost);
            self.map.insert(
                key.clone(),
                LruEntry {
                    object,
                    prev: None,
                    next: None,
                },
            );
            self.attach_back(key);
        }
        while self.used > self.budget {
            let Some(evicted) = self.head.clone() else {
                break;
            };
            self.remove(&evicted);
        }
    }
}

/// Decoded-object cache keyed by object id (loose + packed reads share it).
type LruObjectCache = LruCache<ObjectId>;
/// Delta-base cache keyed by in-pack byte offset, scoped to one pack.
pub(crate) type LruOffsetCache = LruCache<u64>;

/// Active object ids while header-only ref-delta resolution crosses packs.
///
/// This is deliberately stack-backed: `read_object_header` is a batch hot path,
/// so cycle protection must not replace the removed per-object allocations with
/// a `HashSet` allocation. The extra slot is the undeltified base below a chain
/// at the configured delta-depth ceiling.
// SmallVec's default array implementations include 64; that comfortably holds
// the configured 50-link delta ceiling plus its undeltified base.
const HEADER_READ_STACK_CAPACITY: usize = 64;
const HEADER_READ_MAX_ACTIVE: usize = sley_pack::MAX_READ_DELTA_CHAIN_DEPTH + 1;

struct HeaderReadContext {
    active_oids: SmallVec<[ObjectId; HEADER_READ_STACK_CAPACITY]>,
    delta_depth: usize,
}

impl HeaderReadContext {
    fn new() -> Self {
        Self {
            active_oids: SmallVec::new(),
            delta_depth: 0,
        }
    }

    fn enter_pack(&mut self, oid: &ObjectId) -> Result<()> {
        if self.active_oids.contains(oid) {
            return Err(GitError::InvalidObject(format!(
                "pack ref-delta cycle detected at object {oid}"
            )));
        }
        if self.active_oids.len() == HEADER_READ_MAX_ACTIVE {
            return Err(GitError::InvalidObject(format!(
                "pack delta chain exceeds maximum depth {}",
                sley_pack::MAX_READ_DELTA_CHAIN_DEPTH
            )));
        }
        self.active_oids.push(*oid);
        Ok(())
    }

    fn leave_pack(&mut self, oid: &ObjectId) {
        let popped = self.active_oids.pop();
        debug_assert_eq!(popped, Some(*oid));
    }

    fn check_ref_base(&self, oid: &ObjectId) -> Result<()> {
        if self.active_oids.contains(oid) {
            return Err(GitError::InvalidObject(format!(
                "pack ref-delta cycle detected at object {oid}"
            )));
        }
        // The active count includes the ref-delta entry currently asking for
        // its base. A chain exactly at the ceiling may still resolve an
        // undeltified base; the next ref-delta link may not.
        if self.active_oids.len() > sley_pack::MAX_READ_DELTA_CHAIN_DEPTH {
            return Err(GitError::InvalidObject(format!(
                "pack delta chain exceeds maximum depth {}",
                sley_pack::MAX_READ_DELTA_CHAIN_DEPTH
            )));
        }
        Ok(())
    }
}

/// Explicit replacement-object policy injected by repository setup.
///
/// The map is deliberately independent of refs/config/environment: embedders
/// decide whether replacement refs are enabled and pass the already-resolved
/// old-to-new object ids into the ODB.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ObjectReplacements {
    replacements: HashMap<ObjectId, ObjectId>,
}

impl ObjectReplacements {
    pub fn new(replacements: impl IntoIterator<Item = (ObjectId, ObjectId)>) -> Self {
        Self {
            replacements: replacements.into_iter().collect(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.replacements.is_empty()
    }

    /// Follow a replacement chain, rejecting cycles or chains beyond Git's
    /// five-link recursion guard.
    pub fn resolve(&self, oid: &ObjectId) -> Result<ObjectId> {
        let mut current = *oid;
        let mut seen = HashSet::new();
        for _ in 0..5 {
            if !seen.insert(current) {
                return Err(GitError::InvalidObject(format!(
                    "replace depth too high for object {oid}"
                )));
            }
            let Some(next) = self.replacements.get(&current) else {
                return Ok(current);
            };
            // `git replace --graft` may materialize an unchanged commit and
            // consequently write an identity replace ref. Git treats that as
            // a terminal no-op rather than replacement recursion.
            if *next == current {
                return Ok(current);
            }
            current = *next;
        }
        if self.replacements.contains_key(&current) {
            return Err(GitError::InvalidObject(format!(
                "replace depth too high for object {oid}"
            )));
        }
        Ok(current)
    }
}

#[derive(Debug, Clone)]
pub struct FileObjectDatabase {
    pub(crate) loose: LooseObjectStore,
    pub(crate) objects_dir: PathBuf,
    /// `$objects_dir/pack`, stored so the lookup hot path never joins it per object.
    pub(crate) pack_dir: PathBuf,
    pub(crate) alternates: Vec<PathBuf>,
    alternate_stores: Arc<OnceLock<Vec<FileObjectDatabase>>>,
    pub(crate) format: ObjectFormat,
    pub(crate) pack_registry: PackRegistryCache,
    pub(crate) decoded: DecodedObjectCache,
    pub(crate) delta_base_cache_budget_per_pack: usize,
    pub(crate) promisor_objects: Arc<OnceLock<HashSet<ObjectId>>>,
    /// Whether the owning repository actually has a promisor remote configured
    /// (`extensions.partialclone` is set, or some `remote.<name>.promisor` is
    /// true). Mirrors git's `is_promisor_object`, which only treats objects in
    /// `.promisor` packs as "promised" when `repo_has_promisor_remote()` holds:
    /// a stray `.promisor` sidecar in a non-partial repo must NOT excuse missing
    /// objects from fsck. Defaults to `false`; the fsck driver opts in after
    /// reading the repo config.
    pub(crate) promisor_remote_present: bool,
    /// Graft points (`$GIT_DIR/shallow`), loaded lazily on the first
    /// [`ObjectReader::is_shallow_graft`] query. `$GIT_DIR` is taken to be
    /// the parent of `objects_dir`, matching the standard layout.
    pub(crate) shallow_grafts: Arc<std::sync::OnceLock<HashSet<ObjectId>>>,
    pub(crate) replacements: Arc<ObjectReplacements>,
}

/// `$objects_dir/pack` and its `multi-pack-index` path. Cached on
/// [`FileObjectDatabase`] so `find_pack_containing` / header reads do not
/// allocate a `PathBuf` per object (sley#26).
fn read_shallow_grafts(shallow_file: &Path, format: ObjectFormat) -> HashSet<ObjectId> {
    let Ok(contents) = std::fs::read_to_string(shallow_file) else {
        return HashSet::new();
    };
    contents
        .lines()
        .filter_map(|line| ObjectId::from_hex(format, line.trim()).ok())
        .collect()
}

impl FileObjectDatabase {
    /// The object-id format (hash algorithm) this database was opened with.
    pub fn object_format(&self) -> ObjectFormat {
        self.format
    }

    /// The repository object directory this database reads from.
    pub fn objects_dir(&self) -> &Path {
        &self.objects_dir
    }

    pub fn new(objects_dir: impl Into<PathBuf>, format: ObjectFormat) -> Self {
        let objects_dir = objects_dir.into();
        let alternates = alternate_object_dirs(&objects_dir);
        Self::with_alternates(objects_dir, format, alternates)
    }

    pub(crate) fn without_alternates(
        objects_dir: impl Into<PathBuf>,
        format: ObjectFormat,
    ) -> Self {
        Self::with_alternates(objects_dir.into(), format, Vec::new())
    }

    fn with_alternates(
        objects_dir: PathBuf,
        format: ObjectFormat,
        alternates: Vec<PathBuf>,
    ) -> Self {
        let pack_dir = objects_dir.join("pack");
        let delta_base_cache_budget_per_pack =
            per_pack_delta_base_cache_budget(&objects_dir, &alternates);
        Self {
            loose: LooseObjectStore::new(objects_dir.clone(), format),
            pack_dir,
            alternates,
            alternate_stores: Arc::default(),
            objects_dir,
            format,
            pack_registry: Arc::default(),
            decoded: Arc::new(Mutex::new(LruObjectCache::new(object_cache_budget()))),
            delta_base_cache_budget_per_pack,
            promisor_objects: Arc::new(OnceLock::new()),
            promisor_remote_present: false,
            shallow_grafts: Arc::new(std::sync::OnceLock::new()),
            replacements: Arc::new(ObjectReplacements::default()),
        }
    }

    pub fn from_git_dir(git_dir: impl AsRef<Path>, format: ObjectFormat) -> Self {
        let git_dir = git_dir.as_ref();
        let shared_repository = sley_formats::SharedRepositoryPermissions::from_git_dir(git_dir);
        let mut database = Self::new(repository_objects_dir(git_dir), format);
        database.loose = database.loose.with_shared_repository(shared_repository);
        database
    }

    /// Attach an explicit replacement map. Object enumeration/storage queries
    /// remain raw; object content and header reads dereference the map.
    pub fn with_replacements(mut self, replacements: ObjectReplacements) -> Self {
        self.replacements = Arc::new(replacements);
        self
    }

    pub fn replacements(&self) -> &ObjectReplacements {
        &self.replacements
    }

    pub fn replacement_oid(&self, oid: &ObjectId) -> Result<ObjectId> {
        self.replacements.resolve(oid)
    }

    /// Read object contents without consulting the injected replacement map.
    /// Used by raw enumeration surfaces such as `cat-file --batch-all-objects`.
    pub fn read_object_without_replacement(&self, oid: &ObjectId) -> Result<Arc<EncodedObject>> {
        self.read_object_raw(oid)
    }

    /// Read an object header without consulting the injected replacement map.
    pub fn read_object_header_without_replacement(
        &self,
        oid: &ObjectId,
    ) -> Result<Option<(ObjectType, u64)>> {
        self.read_object_header_raw(oid)
            .map(|header| header.map(sley_pack::PackObjectHeader::type_and_size))
    }

    /// Declare whether the owning repository has a promisor remote configured.
    /// Only when this holds does [`ObjectReader::is_promised_object`] treat
    /// objects in `.promisor` packs (and their transitive references) as
    /// promised — matching git's `is_promisor_object`, which is gated on
    /// `repo_has_promisor_remote()`. Callers that know the repo config (e.g. the
    /// fsck driver) opt in; readers built without config keep the safe default
    /// of `false`, so a stray `.promisor` sidecar never silently excuses a
    /// genuinely missing object.
    pub fn with_promisor_remote_present(mut self, present: bool) -> Self {
        self.promisor_remote_present = present;
        self
    }

    pub(crate) fn alternate_stores(&self) -> &[Self] {
        self.alternate_stores.get_or_init(|| {
            self.alternates
                .iter()
                .map(|path| Self::without_alternates(path, self.format))
                .collect()
        })
    }

    /// Drop cached pack registries, indexes, and decoded objects so the next read
    /// sees packs/objects installed after this handle was created (e.g. after
    /// `fetch` or `install_pack`). Long-lived `Repository` sessions call this
    /// via the owning repository's `refresh_objects` hook.
    pub fn refresh_read_cache(&self) {
        *self.pack_registry.lock() = None;
        if let Ok(mut cache) = self.decoded.lock() {
            cache.clear();
        }
        self.loose.invalidate_cache();
        if let Some(alternates) = self.alternate_stores.get() {
            for alternate in alternates {
                alternate.refresh_read_cache();
            }
        }
    }

    pub fn loose(&self) -> &LooseObjectStore {
        &self.loose
    }

    pub fn presence_checker(&self) -> ObjectPresenceChecker {
        ObjectPresenceChecker::new(self.clone())
    }

    pub fn contains(&self, oid: &ObjectId) -> Result<bool> {
        if self.loose.exists(oid)? {
            return Ok(true);
        }
        if self.find_pack_containing(oid)?.is_some() {
            return Ok(true);
        }
        let found = self.find_in_alternates(
            oid,
            |alternate| alternate.contains(oid).map(|found| found.then_some(())),
            // Reprepare-on-miss: a cached negative loose verdict may predate a
            // sibling write. Drop it and exact-probe once before reporting absence.
            || {
                self.loose.invalidate_cache();
                self.loose.exists(oid).map(|found| found.then_some(()))
            },
        )?;
        Ok(found.is_some())
    }

    pub fn object_ids(&self) -> Result<Vec<ObjectId>> {
        let mut oids = object_ids_in_objects_dir(&self.objects_dir, self.format)?
            .into_iter()
            .collect::<HashSet<_>>();
        for alternate in self.alternate_stores() {
            oids.extend(alternate.object_ids()?);
        }
        let mut oids = oids.into_iter().collect::<Vec<_>>();
        oids.sort_by_key(ObjectId::to_hex);
        Ok(oids)
    }

    pub fn object_storage_info(&self, oid: &ObjectId) -> Result<Option<ObjectStorageInfo>> {
        if let Some(disk_size) = self.loose.disk_size(oid)? {
            return Ok(Some(ObjectStorageInfo {
                disk_size,
                deltabase: ObjectId::null(self.format),
            }));
        }
        if let Some(info) = self.packed_object_storage_info(oid)? {
            return Ok(Some(info));
        }
        self.find_in_alternates(
            oid,
            |alternate| alternate.object_storage_info(oid),
            // Reprepare-on-miss: drop any stale negative loose cache and
            // exact-probe once before reporting absence (see `read_object`).
            || {
                self.loose.invalidate_cache();
                Ok(self
                    .loose
                    .disk_size(oid)?
                    .map(|disk_size| ObjectStorageInfo {
                        disk_size,
                        deltabase: ObjectId::null(self.format),
                    }))
            },
        )
    }

    pub fn resolve_prefix(&self, prefix: &str) -> Result<ObjectPrefixResolution> {
        let mut matches = self.object_ids_with_prefix(prefix)?;
        Ok(match matches.len() {
            0 => ObjectPrefixResolution::Missing,
            1 => ObjectPrefixResolution::Unique(matches.remove(0)),
            _ => ObjectPrefixResolution::Ambiguous(matches),
        })
    }

    pub fn object_ids_with_prefix(&self, prefix: &str) -> Result<Vec<ObjectId>> {
        validate_object_id_prefix(self.format, prefix)?;
        let prefix_bytes = prefix.as_bytes();
        let mut matches =
            object_ids_with_prefix_in_objects_dir(&self.objects_dir, self.format, prefix_bytes)?
                .into_iter()
                .collect::<HashSet<_>>();
        for alternate in self.alternate_stores() {
            for oid in alternate.object_ids_with_prefix(prefix)? {
                matches.insert(oid);
            }
        }
        let mut matches = matches.into_iter().collect::<Vec<_>>();
        matches.sort_by_key(ObjectId::to_hex);
        Ok(matches)
    }

    /// The object type and content size of `oid` without decoding its full body —
    /// git's `cat-file --batch-check` fast path. Tries the decoded-object cache,
    /// then packs (entry header; for deltas, only the leading size varints), then
    /// loose storage, then alternates. Pack-first matches [`ObjectReader::read_object`]
    /// so a packed-only batch never pays a loose probe, and a corrupt loose copy
    /// cannot shadow a good pack (sley#26). Returns `Ok(None)` if the object is
    /// not present.
    ///
    /// Unlike [`ObjectReader::read_object`], this never materializes the body, so it
    /// stays cheap on huge blobs and deep delta chains. It does not populate the
    /// decoded-object cache (nothing is decoded).
    pub fn read_object_header(&self, oid: &ObjectId) -> Result<Option<(ObjectType, u64)>> {
        let read_oid = self.replacements.resolve(oid)?;
        self.read_object_header_raw(&read_oid)
            .map(|header| header.map(sley_pack::PackObjectHeader::type_and_size))
    }

    fn read_object_header_raw(
        &self,
        oid: &ObjectId,
    ) -> Result<Option<sley_pack::PackObjectHeader>> {
        let mut context = HeaderReadContext::new();
        self.read_object_header_raw_with_context(oid, &mut context, None)
    }

    fn read_object_header_raw_with_context(
        &self,
        oid: &ObjectId,
        context: &mut HeaderReadContext,
        registry: Option<&Arc<PackRegistrySnapshot>>,
    ) -> Result<Option<sley_pack::PackObjectHeader>> {
        if implied_empty_tree_object(self.format, oid).is_some() {
            return Ok(Some(sley_pack::PackObjectHeader::undeltified(
                ObjectType::Tree,
                0,
            )));
        }
        // A decoded body does not retain the chain depth that produced it. It is
        // safe as a top-level header hit, but a ref-delta base must be resolved
        // through storage so its depth participates in the cumulative limit.
        if context.delta_depth == 0
            && let Ok(mut cache) = self.decoded.lock()
            && let Some(object) = cache.get(oid)
        {
            return Ok(Some(sley_pack::PackObjectHeader::undeltified(
                object.object_type,
                object.body.len() as u64,
            )));
        }
        // Same source order as `read_object_raw`: pack first. The header path used
        // to probe loose storage on every call, which defeated the packed fast path
        // on `cat-file --batch-check` (sley#26) and let a corrupt loose file abort
        // the read before the pack was consulted.
        let found = match registry {
            Some(registry) => registry.find(oid),
            None => self.find_pack_containing(oid),
        };
        let mut first_error = None;
        match found {
            Ok(Some(lookup)) => match self
                .read_packed_object_header_at_lookup(oid, &lookup, context)
            {
                Ok(header) => return Ok(Some(header)),
                Err(error) => {
                    first_error = Some(error);
                    for (index, pack) in lookup.registry.packs.iter().enumerate() {
                        if !Arc::ptr_eq(pack, lookup.pack())
                            && let Some(candidate) = lookup.registry.indexed_lookup_at(index, oid)
                            && let Ok(header) =
                                self.read_packed_object_header_at_lookup(oid, &candidate, context)
                        {
                            return Ok(Some(header));
                        }
                    }
                }
            },
            Ok(None) => {}
            Err(err) => first_error = Some(err),
        }

        match self.loose.read_header(oid) {
            Ok(Some((object_type, size))) => {
                return Ok(Some(sley_pack::PackObjectHeader::undeltified(
                    object_type,
                    size,
                )));
            }
            Ok(None) => {}
            Err(err) if first_error.is_none() => first_error = Some(err),
            Err(_) => {}
        }
        let mut errors = AlternateErrors::after(*oid, first_error);
        if let Some(header) = self.search_alternates(&mut errors, |alternate| {
            alternate.read_object_header_raw_with_context(oid, context, None)
        }) {
            return Ok(Some(header));
        }
        // Reprepare-on-miss: discard any stale negative loose cache and retry an
        // exact path probe once before reporting absence (see `read_object`).
        self.loose.invalidate_cache();
        let retry = self.loose.read_header(oid).map(|header| {
            header.map(|(object_type, size)| {
                sley_pack::PackObjectHeader::undeltified(object_type, size)
            })
        });
        errors.conclude(retry)
    }

    fn read_packed_object_header_at_lookup(
        &self,
        oid: &ObjectId,
        pack_lookup: &PackLookup,
        context: &mut HeaderReadContext,
    ) -> Result<sley_pack::PackObjectHeader> {
        context.enter_pack(oid)?;
        let result = (|| {
            // Per-pack offset->(type,size) memo so the ofs-delta chain walk that
            // resolves a packed object's type runs at most once per chain across the
            // batch, instead of re-walking (and re-inflating each link's leading
            // varints) on every header read — the sley#26 super-linear
            // `cat-file --batch-check`.
            let mut memo = pack_lookup.pack().as_ref();
            let initial_delta_depth = context.delta_depth;
            let source = pack_lookup.pack().decoder()?;
            let resolve_ref_base = |base: &ObjectId, delta_depth: usize| {
                context.check_ref_base(base)?;
                let previous_delta_depth = context.delta_depth;
                context.delta_depth = delta_depth;
                let result = self.read_object_header_raw_with_context(
                    base,
                    context,
                    Some(&pack_lookup.registry),
                );
                context.delta_depth = previous_delta_depth;
                result
            };
            source.read_header_at(
                pack_lookup.offset(),
                initial_delta_depth,
                resolve_ref_base,
                &mut memo,
            )
        })();
        context.leave_pack(oid);
        result
    }

    /// Serialize load and publication with invalidation from refresh_read_cache.
    /// A miss may discover packs installed since the current snapshot was loaded.
    pub(crate) fn pack_snapshot(
        &self,
        refresh_on_change: bool,
    ) -> Result<Arc<PackRegistrySnapshot>> {
        let mut cache = self.pack_registry.lock();
        if !refresh_on_change && let Some(registry) = cache.as_ref() {
            return Ok(Arc::clone(registry));
        }
        let registry = scan_pack_registry(
            &self.pack_dir,
            self.format,
            self.delta_base_cache_budget_per_pack,
            cache.as_ref(),
            None,
        )?;
        *cache = Some(Arc::clone(&registry));
        Ok(registry)
    }

    pub(crate) fn find_pack_containing(&self, oid: &ObjectId) -> Result<Option<PackLookup>> {
        if oid.format() != self.format {
            return Err(GitError::InvalidObjectId(format!(
                "object {oid} uses {}, store uses {}",
                oid.format().name(),
                self.format.name()
            )));
        }
        let registry = self.pack_snapshot(false)?;
        if let Some(found) = registry.find(oid)? {
            return Ok(Some(found));
        }
        let refreshed = self.pack_snapshot(true)?;
        if Arc::ptr_eq(&registry, &refreshed) {
            return Ok(None);
        }
        refreshed.find(oid)
    }

    pub(crate) fn reusable_pinned_packs(
        &self,
        object_ids: &HashSet<ObjectId>,
    ) -> Result<Vec<(Arc<crate::registry::PinnedPack>, PackIndex)>> {
        // Replacement bodies do not belong to the original OIDs on disk.
        if object_ids.is_empty() || !self.replacements.is_empty() {
            return Ok(Vec::new());
        }
        let mut candidates = Vec::new();
        // Object reads surface errors from any alternate the transfer needs.
        // Reuse discovery is optional for alternates beyond those reads.
        let snapshots = std::iter::once(self.reuse_snapshot(object_ids)?).chain(
            self.alternate_stores()
                .iter()
                .filter_map(|store| store.reuse_snapshot(object_ids).ok()),
        );
        for snapshot in snapshots {
            let mut packs: Vec<_> = snapshot.packs.iter().collect();
            packs.sort_unstable_by_key(|pack| pack.path());
            for pack in packs {
                let Some(bytes) = pack.index_bytes() else {
                    continue;
                };
                let Ok(index) = PackIndex::parse(bytes, self.format) else {
                    continue;
                };
                if index
                    .entries
                    .iter()
                    .any(|entry| object_ids.contains(&entry.oid))
                {
                    candidates.push((Arc::clone(pack), index));
                }
            }
        }
        Ok(candidates)
    }

    /// This store's packs for reuse discovery. A pack that cannot be bound is
    /// not a candidate: it is skipped with one warning naming it and the error
    /// kind. Skipping never serves its bytes; its objects still go through the
    /// strict read path. Fails only when the skipped pack holds a requested
    /// object, or the directory cannot be listed.
    fn reuse_snapshot(
        &self,
        object_ids: &HashSet<ObjectId>,
    ) -> Result<Arc<crate::registry::PackRegistrySnapshot>> {
        match self.pack_snapshot(false) {
            Err(error) if pack_open_error(&error).is_some() => {}
            loaded => return loaded,
        }
        let mut unbound = Vec::new();
        let snapshot = scan_pack_registry(
            &self.pack_dir,
            self.format,
            self.delta_base_cache_budget_per_pack,
            None,
            Some(&mut unbound),
        )?;
        for error in unbound {
            let Some(open) = pack_open_error(&error) else {
                return Err(error);
            };
            if snapshot.may_hold_any(&open.pack_path, object_ids, self.format) {
                return Err(error);
            }
            sley_core::diagnostic!(
                Stderr,
                true,
                "warning: pack '{}' is not a reuse candidate ({})",
                printable_path(&open.pack_path),
                error_kind(&error)
            );
        }
        Ok(snapshot)
    }

    pub(crate) fn packed_object_storage_info(
        &self,
        oid: &ObjectId,
    ) -> Result<Option<ObjectStorageInfo>> {
        let Some(lookup) = self.find_pack_containing(oid)? else {
            let snapshot = self.pack_snapshot(false)?;
            let Some((index, offset)) = snapshot.orphan_index(oid)? else {
                return Ok(None);
            };
            let info = scan_pack_index_offsets(index, offset, None, None)?;
            return Ok(Some(ObjectStorageInfo {
                disk_size: info.end_offset - offset,
                deltabase: ObjectId::null(self.format),
            }));
        };
        let pack = lookup.pack().decoder()?;
        let delta_base = pack.entry_delta_base(lookup.offset())?;
        let delta_base_offset = match delta_base {
            Some(DeltaBase::Offset(offset)) => Some(offset),
            _ => None,
        };
        let (end_offset, delta_base_oid) = if let Some(index) = lookup.pack().index() {
            let info = scan_pack_index_offsets(
                index,
                lookup.offset(),
                Some(pack.trailer_offset()),
                delta_base_offset,
            )?;
            (info.end_offset, info.delta_base_oid)
        } else {
            let end_offset =
                scan_pack_offsets_without_index(self.format, lookup.pack(), lookup.offset())?
                    .ok_or_else(|| {
                        GitError::InvalidFormat(format!(
                            "pack offset {} not found",
                            lookup.offset()
                        ))
                    })?;
            let base_oid = match delta_base_offset {
                Some(offset) => lookup.oid_at_offset(self.format, offset)?,
                None => None,
            };
            (end_offset, base_oid)
        };
        let disk_size = end_offset
            .checked_sub(lookup.offset())
            .ok_or_else(|| GitError::InvalidFormat("pack index offsets are not sorted".into()))?;
        let deltabase = match delta_base {
            Some(DeltaBase::Offset(offset)) => delta_base_oid.ok_or_else(|| {
                GitError::InvalidFormat(format!("ofs-delta base offset {offset} not found"))
            })?,
            Some(DeltaBase::Ref(oid)) => oid,
            _ => ObjectId::null(self.format),
        };
        Ok(Some(ObjectStorageInfo {
            disk_size,
            deltabase,
        }))
    }
}

impl ObjectReader for FileObjectDatabase {
    fn contains(&self, oid: &ObjectId) -> Result<bool> {
        FileObjectDatabase::contains(self, oid)
    }

    fn reusable_pack_candidates(
        &self,
        object_ids: &HashSet<ObjectId>,
    ) -> Result<Vec<ReusablePackCandidate>> {
        Ok(self
            .reusable_pinned_packs(object_ids)?
            .into_iter()
            .map(|(pack, index)| ReusablePackCandidate {
                pack: Arc::from([]),
                pack_path: Some(pack.path().to_path_buf()),
                entries: index.entries,
                pack_checksum: index.pack_checksum,
            })
            .collect())
    }

    fn as_file_object_database(&self) -> Option<&FileObjectDatabase> {
        Some(self)
    }

    fn reusable_delta_base(&self, oid: &ObjectId) -> Result<Option<ObjectId>> {
        let Some(lookup) = self.find_pack_containing(oid)? else {
            return Ok(None);
        };
        match lookup.pack().decoder()?.entry_delta_base(lookup.offset())? {
            Some(DeltaBase::Ref(base)) => Ok(Some(base)),
            Some(DeltaBase::Offset(offset)) => lookup
                .oid_at_offset(self.format, offset)?
                .map(Some)
                .ok_or_else(|| {
                    GitError::InvalidFormat(format!("ofs-delta base offset {offset} not found"))
                }),
            _ => Ok(None),
        }
    }

    fn is_promised_object(&self, oid: &ObjectId) -> bool {
        // Gate on a configured promisor remote, exactly like git's
        // `is_promisor_object` (which short-circuits when
        // `repo_has_promisor_remote()` is false). Without this, a `.promisor`
        // sidecar left in an ordinary repository would wrongly excuse missing
        // objects from fsck connectivity checks.
        self.promisor_remote_present && self.promisor_objects().contains(oid)
    }

    fn has_shallow_grafts(&self) -> bool {
        !self
            .shallow_grafts
            .get_or_init(|| {
                let shallow_file = self
                    .objects_dir
                    .parent()
                    .map(|git_dir| git_dir.join("shallow"));
                match shallow_file {
                    Some(path) => read_shallow_grafts(&path, self.format),
                    None => HashSet::new(),
                }
            })
            .is_empty()
    }

    fn is_shallow_graft(&self, oid: &ObjectId) -> bool {
        self.shallow_grafts
            .get_or_init(|| {
                let shallow_file = self
                    .objects_dir
                    .parent()
                    .map(|git_dir| git_dir.join("shallow"));
                match shallow_file {
                    Some(path) => read_shallow_grafts(&path, self.format),
                    None => HashSet::new(),
                }
            })
            .contains(oid)
    }

    fn read_object(&self, oid: &ObjectId) -> Result<Arc<EncodedObject>> {
        let read_oid = self.replacements.resolve(oid)?;
        self.read_object_raw(&read_oid)
    }
}

impl sley_formats::TreeObjectSource for FileObjectDatabase {
    fn read_tree_object_header(&self, oid: &ObjectId) -> Result<Option<(ObjectType, u64)>> {
        self.read_object_header(oid)
    }

    fn read_tree_object(&self, oid: &ObjectId) -> Result<Arc<EncodedObject>> {
        ObjectReader::read_object(self, oid)
    }
}

impl FileObjectDatabase {
    /// Read `oid` from every source in git's order without replacement
    /// mapping. Pack copies come first, so a corrupt loose file never shadows
    /// a good packed copy; a corrupt packed copy falls back to loose storage,
    /// other packs, and alternates before its error is reported; a hard miss
    /// re-probes loose storage once. Delta chains, including REF bases that
    /// come back through this lookup, are resolved on a heap work stack (see
    /// `read.rs`), so chain depth never grows the call stack.
    fn read_object_raw(&self, oid: &ObjectId) -> Result<Arc<EncodedObject>> {
        crate::read::read_object(self, oid)
    }
}
impl FileObjectDatabase {
    fn promisor_objects(&self) -> &HashSet<ObjectId> {
        self.promisor_objects.get_or_init(|| {
            // Seed from local and alternate `.promisor` packs. Quarantine
            // validation uses the destination object directory as an alternate,
            // so historical promisor packs must be visible here — otherwise
            // `is_promised_object` would not recognize destination-promised
            // missing blobs and connectivity walks would report false broken
            // links (git's packed_git list includes alternate promisor packs).
            let mut promised =
                promisor_pack_object_ids(&self.objects_dir, self.format).unwrap_or_default();
            for alternate in &self.alternates {
                if let Ok(oids) = promisor_pack_object_ids(alternate, self.format) {
                    promised.extend(oids);
                }
            }
            let mut pending = promised.iter().copied().collect::<Vec<_>>();
            while let Some(oid) = pending.pop() {
                let Ok(object) = self.read_object(&oid) else {
                    continue;
                };
                for link in promisor_object_links(self.format, &object) {
                    if promised.insert(link) {
                        pending.push(link);
                    }
                }
            }
            promised
        })
    }

    fn freshen_existing_object(&self, oid: &ObjectId) -> Result<bool> {
        if self.freshen_loose_object(oid)? {
            return Ok(true);
        }
        if self.freshen_packed_object(oid)? {
            return Ok(true);
        }
        let mut errors = AlternateErrors::after(*oid, None);
        let freshened = self.search_alternates(&mut errors, |alternate| {
            alternate
                .freshen_existing_object(oid)
                .map(|found| found.then_some(()))
        });
        if freshened.is_some() {
            return Ok(true);
        }
        // A previous negative loose-cache probe may predate a sibling write.
        self.loose.invalidate_cache();
        if self.freshen_loose_object(oid)? {
            return Ok(true);
        }
        // No store holds a usable copy, so a damaged alternate must not stop
        // the write.
        errors.warn_and_write_locally();
        Ok(false)
    }

    fn freshen_loose_object(&self, oid: &ObjectId) -> Result<bool> {
        let path = self.loose.object_path(oid)?;
        freshen_file_mtime(&path)
    }

    fn freshen_packed_object(&self, oid: &ObjectId) -> Result<bool> {
        let Some(pack_lookup) = self.find_pack_containing(oid)? else {
            return Ok(false);
        };
        if !pack_lookup.pack_path().with_extension("mtimes").exists() {
            return freshen_file_mtime(pack_lookup.pack_path());
        }

        // Cruft packs carry per-object mtimes in their `.mtimes` sidecar. Git
        // deliberately never freshens the pack itself: doing so would make
        // every unreachable object in it look recent. If another, non-cruft
        // pack also contains the object, freshen that copy; otherwise return a
        // miss so the caller writes a new loose copy with its own mtime.
        for pack in &pack_lookup.registry.packs {
            if !pack.path().with_extension("mtimes").exists() && pack.index_offset(oid).is_some() {
                return freshen_file_mtime(pack.path());
            }
        }
        Ok(false)
    }
}
pub(crate) fn freshen_file_mtime(path: &Path) -> Result<bool> {
    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt as _;
        // SetFileTime needs FILE_WRITE_ATTRIBUTES; a read-only handle lacks
        // it, but no permission to overwrite the object's body is needed.
        const FILE_WRITE_ATTRIBUTES: u32 = 0x0100;
        options.access_mode(FILE_WRITE_ATTRIBUTES);
    }
    let file = match options.open(path) {
        Ok(file) => file,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(err) => return Err(GitError::from(err)),
    };
    file.set_modified(std::time::SystemTime::now())
        .map_err(GitError::from)?;
    Ok(true)
}

pub(crate) fn promisor_pack_object_ids(
    objects_dir: &Path,
    format: ObjectFormat,
) -> Result<HashSet<ObjectId>> {
    let pack_dir = objects_dir.join("pack");
    let mut oids = HashSet::new();
    if !pack_dir.exists() {
        return Ok(oids);
    }
    for entry in fs::read_dir(pack_dir)? {
        let path = entry?.path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("idx") {
            continue;
        }
        if !path.with_extension("pack").exists() || !path.with_extension("promisor").exists() {
            continue;
        }
        let index = PackIndex::parse(&fs::read(path)?, format)?;
        oids.extend(index.entries.into_iter().map(|entry| entry.oid));
    }
    Ok(oids)
}

pub(crate) fn promisor_object_links(format: ObjectFormat, object: &EncodedObject) -> Vec<ObjectId> {
    match object.object_type {
        ObjectType::Commit => Commit::parse_ref(format, &object.body)
            .map(|commit| {
                let mut links = Vec::with_capacity(commit.parents.len() + 1);
                links.push(commit.tree);
                links.extend(commit.parents);
                links
            })
            .unwrap_or_default(),
        ObjectType::Tree => TreeEntries::new(format, &object.body)
            .filter_map(|entry| entry.ok().map(|entry| entry.oid))
            .collect(),
        ObjectType::Tag => Tag::parse_ref(format, &object.body)
            .map(|tag| vec![tag.object])
            .unwrap_or_default(),
        ObjectType::Blob => Vec::new(),
    }
}
impl ObjectWriter for FileObjectDatabase {
    fn write_object(&self, object: EncodedObject) -> Result<ObjectId> {
        // Mirror git's freshen semantics (`write_object_file`:
        // `freshen_packed_object || freshen_loose_object`): an object already
        // present in a normal pack is not written again, but its backing pack is
        // touched so concurrent GC treats it as recent. Cruft packs are excluded
        // from freshening, so rewriting a cruft-only object creates a loose copy
        // whose per-object mtime can be honored by the next cruft repack.
        let oid = object.object_id(self.format)?;
        if self.freshen_existing_object(&oid)? {
            return Ok(oid);
        }
        self.loose.write_object(object)
    }
}

#[cfg(test)]
mod pinned_pack_tests {
    use super::*;
    use sley_pack::{PackFile, PackWriteOptions};

    #[test]
    fn pinned_header_read_keeps_its_memo_during_ref_base_rename() {
        let format = ObjectFormat::Sha1;
        let root = crate::unique_temp_path(&std::env::temp_dir());
        let db = FileObjectDatabase::new(root.join("objects"), format);
        let base = EncodedObject::new(ObjectType::Blob, vec![b'a'; 16_384]);
        let base_oid = base.object_id(format).expect("base id");
        let mut target = base.clone();
        target.body.extend_from_slice(b"different header size");
        let target_oid = target.object_id(format).expect("target id");
        let pack = PackFile::write_packed_with_options(
            &[base.clone(), target.clone()],
            format,
            &PackWriteOptions::new()
                .with_reorder(false)
                .with_prefer_ofs_delta(false),
        )
        .expect("write REF delta");
        assert_eq!(pack.delta_count, 1);
        let installed = db.install_pack(&pack).expect("install REF pack");
        let base_pack = PackFile::write_undeltified_sha1(&[base]).expect("write base pack");
        let base_install = db.install_pack(&base_pack).expect("install base pack");
        let staged = root.join("staged.pack");
        fs::write(&staged, &base_pack.pack).expect("stage replacement");
        let lookup = db
            .find_pack_containing(&target_oid)
            .expect("find target")
            .expect("packed target");
        let base_pack = lookup
            .registry
            .packs
            .iter()
            .find(|pack| pack.path() == base_install.pack_path)
            .expect("base pack in snapshot");
        let other_offset = base_pack.index_offset(&base_oid).expect("base in index");
        let source = lookup.pack().decoder().expect("target decoder");
        let mut memo = lookup.pack().as_ref();
        let header = source
            .read_header_at(
                lookup.offset(),
                0,
                |oid, _| {
                    assert_eq!(*oid, base_oid);
                    std::thread::scope(|scope| {
                        scope
                            .spawn(|| {
                                fs::rename(&staged, &installed.pack_path)
                                    .expect("replace target path")
                            })
                            .join()
                            .expect("concurrent rename");
                    });
                    base_pack
                        .decoder()?
                        .read_header_at(other_offset, 1, |_, _| Ok(None), &mut base_pack.as_ref())
                        .map(Some)
                },
                &mut memo,
            )
            .expect("read REF header across rename");
        assert_eq!(
            header.type_and_size(),
            (ObjectType::Blob, target.body.len() as u64)
        );
        assert_eq!(
            db.read_object_header(&target_oid)
                .expect("read the pinned pack memo"),
            Some(header.type_and_size())
        );
        drop(lookup);
        drop(db);
        fs::remove_dir_all(root).expect("remove fixture");
    }
}

#[cfg(all(test, unix))]
#[test]
fn pinned_header_memo_keeps_its_pack_across_refresh() {
    use sley_pack::PackFile;

    let root = crate::unique_temp_path(&std::env::temp_dir());
    let format = ObjectFormat::Sha1;
    let db = FileObjectDatabase::new(root.join("objects"), format);
    let warm = EncodedObject::new(ObjectType::Blob, b"memoized".to_vec());
    let cold = EncodedObject::new(ObjectType::Blob, b"cold entry".to_vec());
    let warm_oid = warm.object_id(format).expect("warm oid");
    let cold_oid = cold.object_id(format).expect("cold oid");
    let pack = PackFile::write_undeltified(&[&warm, &cold], format).expect("write A");
    let installed = db.install_pack(&pack).expect("install A");
    let warm_lookup = db
        .find_pack_containing(&warm_oid)
        .expect("lookup warm")
        .expect("warm pack");
    let cold_lookup = db
        .find_pack_containing(&cold_oid)
        .expect("lookup cold")
        .expect("cold pack");
    let mut context = HeaderReadContext::new();
    let warm_header = db
        .read_packed_object_header_at_lookup(&warm_oid, &warm_lookup, &mut context)
        .expect("prime original memo");
    fs::remove_file(&installed.pack_path).expect("unlink old pack");
    fs::remove_file(&installed.index_path).expect("unlink old index");
    db.refresh_read_cache();
    assert_eq!(
        db.read_object_header(&warm_oid)
            .expect("new snapshot lookup"),
        None
    );
    assert_eq!(
        db.read_packed_object_header_at_lookup(&warm_oid, &warm_lookup, &mut context)
            .expect("read in-flight memo")
            .type_and_size(),
        warm_header.type_and_size()
    );
    assert_eq!(
        db.read_packed_object_header_at_lookup(&cold_oid, &cold_lookup, &mut context)
            .expect("read cold header from the memo's retained descriptor")
            .type_and_size(),
        (ObjectType::Blob, cold.body.len() as u64)
    );
    fs::remove_dir_all(root).expect("remove fixture");
}
