use parking_lot::Mutex;
use sley_core::{CallbackError, GitError, ObjectFormat, ObjectId, Result};
use sley_pack::{
    BoundedPackDecoder, MultiPackIndex, MultiPackIndexOidLookup, PackIndex, PackIndexByteSource,
    PackIndexViewData, PackReadLimits, PackReadSource, PackReverseIndex,
};
use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::{env, fmt, fs, io};

use crate::loose::collect_loose_object_ids;
use crate::pack::{FileObjectDatabase, LruOffsetCache, load_pack_index_data};

/// A pack or its sidecar could not be opened or bound while loading the pack registry.
/// The error is preserved in the source chain of the returned [`GitError`].
#[derive(Debug)]
pub struct PackOpenError {
    /// Path of the pack being loaded.
    pub pack_path: PathBuf,
    /// Path of the `.pack` or `.idx` that failed to open or validate.
    pub failed_path: PathBuf,
    /// Number of packs successfully loaded into this snapshot before the failure.
    pub loaded_packs: usize,
    /// The underlying I/O error or an invalid-data error describing the mismatch.
    pub source: io::Error,
}

impl fmt::Display for PackOpenError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let action = if self.source.kind() == io::ErrorKind::InvalidData {
            "Validating"
        } else {
            "Opening"
        };
        write!(
            f,
            "could not load pack {} with {} already loaded. {action} {} failed: {}. Run `git repack` to consolidate packs.",
            self.pack_path.display(),
            self.loaded_packs,
            self.failed_path.display(),
            self.source,
        )
    }
}

impl std::error::Error for PackOpenError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.source)
    }
}

/// One installed pack and its offset-addressed state. Only the registry loader
/// can create one. Renaming or unlinking its path leaves its descriptor intact.
#[derive(Debug)]
pub(crate) struct PinnedPack {
    path: PathBuf,
    payload: PackPayload,
    index: Option<PackIndexViewData>,
    index_bytes: Option<Arc<dyn PackIndexByteSource>>,
    reverse_index: Option<PackReverseIndex>,
    delta_cache: std::sync::Mutex<LruOffsetCache>,
    // Memoized header depth keeps a warm delta read subject to the same
    // cumulative depth limit as a cold walk.
    header_type_cache: std::sync::Mutex<HashMap<u64, sley_pack::PackObjectHeader>>,
}

#[derive(Debug)]
enum PackPayload {
    Readable(BoundedPackDecoder<fs::File>),
    Truncated(fs::File),
}

impl PinnedPack {
    /// `index` is the parsed view of `index_bytes`; callers parse it so a
    /// sidecar that exists but does not parse is refused, never dropped.
    fn from_sources(
        path: PathBuf,
        file: fs::File,
        index: Option<(Arc<dyn PackIndexByteSource>, PackIndexViewData)>,
        format: ObjectFormat,
        delta_base_cache_budget: usize,
    ) -> Result<Self> {
        let payload = if file.metadata()?.len() < format.raw_len() as u64 {
            PackPayload::Truncated(file)
        } else {
            PackPayload::Readable(BoundedPackDecoder::new(
                file,
                format,
                PackReadLimits {
                    // The ODB owns decoded-object and delta-base caching, and
                    // preserves its object size support with bounded input reads.
                    max_materialized_bytes: usize::MAX,
                    max_cached_bytes: 0,
                    ..PackReadLimits::default()
                },
            )?)
        };
        let (index_bytes, index) = index.unzip();
        let reverse_index = index.as_ref().and_then(|index| {
            let bytes = fs::read(path.with_extension("rev")).ok()?;
            PackReverseIndex::parse(&bytes, format, index.count())
                .ok()
                .filter(|reverse| reverse.pack_checksum == index.pack_checksum)
        });
        Ok(Self {
            path,
            payload,
            index,
            index_bytes,
            reverse_index,
            delta_cache: std::sync::Mutex::new(LruOffsetCache::new(delta_base_cache_budget)),
            header_type_cache: std::sync::Mutex::new(HashMap::new()),
        })
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    pub(crate) fn decoder(&self) -> Result<&BoundedPackDecoder<fs::File>> {
        match &self.payload {
            PackPayload::Readable(decoder) => Ok(decoder),
            PackPayload::Truncated(_) => Err(GitError::InvalidFormat(
                "pack smaller than its trailer".into(),
            )),
        }
    }

    pub(crate) fn index(&self) -> Option<&PackIndexViewData> {
        self.index.as_ref()
    }

    pub(crate) fn index_bytes(&self) -> Option<&[u8]> {
        self.index_bytes.as_ref().map(|bytes| bytes.as_bytes())
    }

    pub(crate) fn index_offset(&self, oid: &ObjectId) -> Option<u64> {
        Some(self.index()?.find(oid)?.offset)
    }

    fn oid_at_offset(&self, offset: u64) -> Option<ObjectId> {
        let index = self.index()?;
        match &self.reverse_index {
            Some(reverse) => reverse.oid_at_offset(index, offset),
            None => index.oid_at_offset_linear(offset),
        }
    }
}

impl sley_pack::PackDeltaCache for PinnedPack {
    fn get(&self, offset: u64) -> Option<Arc<sley_object::EncodedObject>> {
        self.delta_cache.lock().ok()?.get(&offset)
    }

    fn insert(&self, offset: u64, object: Arc<sley_object::EncodedObject>) {
        if let Ok(mut cache) = self.delta_cache.lock() {
            cache.put(offset, object);
        }
    }
}

impl sley_pack::HeaderTypeCache for &PinnedPack {
    fn get(&self, offset: u64) -> Option<sley_pack::PackObjectHeader> {
        self.header_type_cache.lock().ok()?.get(&offset).copied()
    }

    fn put(&mut self, offset: u64, header: sley_pack::PackObjectHeader) {
        if let Ok(mut cache) = self.header_type_cache.lock() {
            cache.insert(offset, header);
        }
    }
}

impl PackReadSource for PinnedPack {
    fn len(&self) -> io::Result<u64> {
        match &self.payload {
            PackPayload::Readable(decoder) => decoder.source().len(),
            PackPayload::Truncated(file) => file.len(),
        }
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
        match &self.payload {
            PackPayload::Readable(decoder) => decoder.source().read_at(offset, buf),
            PackPayload::Truncated(file) => file.read_at(offset, buf),
        }
    }
}

#[derive(Debug)]
struct MidxLayer {
    monolithic: bool,
    bytes: Arc<dyn PackIndexByteSource>,
    lookup: MultiPackIndexOidLookup,
}

#[derive(Debug, PartialEq, Eq)]
struct PackDirFingerprint {
    modified: Option<std::time::SystemTime>,
    incremental_modified: Option<std::time::SystemTime>,
    indexes: HashSet<PathBuf>,
    packs: HashSet<PathBuf>,
}

/// The packs and all lookup metadata observed by one load of the directory.
#[derive(Debug)]
pub(crate) struct PackRegistrySnapshot {
    fingerprint: PackDirFingerprint,
    pub(crate) packs: Vec<Arc<PinnedPack>>,
    by_stem: HashMap<OsString, usize>,
    midx: Result<Vec<MidxLayer>>,
    // Legacy storage-size queries through a MIDX can describe an entry from
    // two indexed offsets even when the payload is gone.
    orphan_indexes: HashMap<OsString, PackIndexViewData>,
    recent_pack: Mutex<Option<usize>>,
}

#[derive(Debug)]
struct PackPosition {
    pack: usize,
    offset: u64,
    midx: Option<(usize, u32)>,
}

impl PackRegistrySnapshot {
    pub(crate) fn find(self: &Arc<Self>, oid: &ObjectId) -> Result<Option<PackLookup>> {
        Ok(self.locate(oid)?.map(|position| PackLookup {
            registry: Arc::clone(self),
            position,
        }))
    }

    fn locate(&self, oid: &ObjectId) -> Result<Option<PackPosition>> {
        let midx = self.find_in_midx(oid);
        if matches!(midx, Ok(Some(_))) {
            return midx;
        }
        if let Some(position) = self.find_in_indexes(oid) {
            return Ok(Some(position));
        }
        midx
    }

    fn find_in_midx(&self, oid: &ObjectId) -> Result<Option<PackPosition>> {
        for (layer, midx) in self.midx.as_ref().map_err(Clone::clone)?.iter().enumerate() {
            let Some(entry) = midx.lookup.find(oid)? else {
                continue;
            };
            let Some(name) = midx.lookup.pack_name(entry.pack_int_id) else {
                continue;
            };
            let name = Path::new(name);
            let Some(&index) = name.file_stem().and_then(|stem| self.by_stem.get(stem)) else {
                continue;
            };
            let pack = &self.packs[index];
            // A sidecar is authoritative for that pack. The MIDX selects
            // among packs and can outlive a removed pack or an alias.
            let position = if pack.index().is_some() {
                let Some(offset) = pack.index_offset(oid) else {
                    continue;
                };
                PackPosition {
                    pack: index,
                    offset,
                    midx: None,
                }
            } else {
                PackPosition {
                    pack: index,
                    offset: entry.offset,
                    midx: Some((layer, entry.pack_int_id)),
                }
            };
            return Ok(Some(position));
        }
        Ok(None)
    }

    /// Whether this store's MIDX, or the pack's own (unbound) index, places
    /// one of `object_ids` in the pack at `pack_path`. Never serves the pack.
    pub(crate) fn may_hold_any(
        &self,
        pack_path: &Path,
        object_ids: &HashSet<ObjectId>,
        format: ObjectFormat,
    ) -> bool {
        let stem = pack_path.file_stem();
        let in_midx = self.midx.as_ref().is_ok_and(|layers| {
            object_ids.iter().any(|oid| {
                layers.iter().any(|layer| {
                    layer
                        .lookup
                        .find(oid)
                        .ok()
                        .flatten()
                        .and_then(|entry| layer.lookup.pack_name(entry.pack_int_id))
                        .is_some_and(|name| Path::new(name).file_stem() == stem)
                })
            })
        });
        in_midx
            || read_sidecar(&pack_path.with_extension("idx"))
                .ok()
                .flatten()
                .and_then(|bytes| {
                    PackIndexViewData::parse_trusted_source_without_checksum(bytes, format).ok()
                })
                .is_some_and(|index| object_ids.iter().any(|oid| index.find(oid).is_some()))
    }

    pub(crate) fn orphan_index(&self, oid: &ObjectId) -> Result<Option<(&PackIndexViewData, u64)>> {
        if self.orphan_indexes.is_empty() {
            return Ok(None);
        }
        for layer in self.midx.as_ref().map_err(Clone::clone)? {
            let Some(entry) = layer.lookup.find(oid)? else {
                continue;
            };
            let Some(name) = layer.lookup.pack_name(entry.pack_int_id) else {
                continue;
            };
            if let Some(index) = Path::new(name)
                .file_stem()
                .and_then(|stem| self.orphan_indexes.get(stem))
                && let Some(entry) = index.find(oid)
            {
                return Ok(Some((index, entry.offset)));
            }
        }
        Ok(None)
    }

    pub(crate) fn indexed_lookup_at(
        self: &Arc<Self>,
        index: usize,
        oid: &ObjectId,
    ) -> Option<PackLookup> {
        let position = self.indexed_position_at(index, oid)?;
        Some(PackLookup {
            registry: Arc::clone(self),
            position,
        })
    }

    fn indexed_position_at(&self, index: usize, oid: &ObjectId) -> Option<PackPosition> {
        Some(PackPosition {
            pack: index,
            offset: self.packs.get(index)?.index_offset(oid)?,
            midx: None,
        })
    }

    fn find_in_indexes(&self, oid: &ObjectId) -> Option<PackPosition> {
        let hint = *self.recent_pack.lock();
        if let Some(index) = hint
            && let Some(found) = self.indexed_position_at(index, oid)
        {
            return Some(found);
        }
        for index in 0..self.packs.len() {
            if Some(index) != hint
                && let Some(found) = self.indexed_position_at(index, oid)
            {
                *self.recent_pack.lock() = Some(index);
                return Some(found);
            }
        }
        None
    }
}

pub(crate) type PackRegistryCache = Arc<Mutex<Option<Arc<PackRegistrySnapshot>>>>;

#[derive(Debug)]
pub(crate) struct PackLookup {
    pub(crate) registry: Arc<PackRegistrySnapshot>,
    position: PackPosition,
}

impl PackLookup {
    pub(crate) fn pack(&self) -> &Arc<PinnedPack> {
        &self.registry.packs[self.position.pack]
    }

    pub(crate) fn offset(&self) -> u64 {
        self.position.offset
    }

    pub(crate) fn pack_path(&self) -> &Path {
        self.pack().path()
    }

    pub(crate) fn oid_at_offset(
        &self,
        format: ObjectFormat,
        offset: u64,
    ) -> Result<Option<ObjectId>> {
        if let Some((layer, pack_int_id)) = self.position.midx {
            let layers = self.registry.midx.as_ref().map_err(Clone::clone)?;
            let layer = &layers[layer];
            if !layer.monolithic {
                return Ok(None);
            }
            let midx = MultiPackIndex::parse(layer.bytes.as_bytes(), format)?;
            return Ok(midx.objects.iter().find_map(|entry| {
                (entry.pack_int_id == pack_int_id && entry.offset == offset).then_some(entry.oid)
            }));
        }
        Ok(self.pack().oid_at_offset(offset))
    }
}

pub struct ObjectPresenceChecker {
    db: FileObjectDatabase,
    registry: Option<Arc<PackRegistrySnapshot>>,
}

impl ObjectPresenceChecker {
    pub(crate) fn new(db: FileObjectDatabase) -> Self {
        Self { db, registry: None }
    }

    pub fn contains(&mut self, oid: &ObjectId) -> Result<bool> {
        self.contains_inner(oid, true)
    }

    /// Check object presence without refreshing prepared pack/loose snapshots
    /// after a miss.
    ///
    /// This is intended for closed-world batches such as one fast-import
    /// checkpoint: the caller tracks its own staged writes and recreates the
    /// checker after installing a pack. Avoiding a directory/registry rescan on
    /// every known-new object keeps a large batch at one repository scan while
    /// [`Self::contains`] retains its live-filesystem semantics.
    pub fn contains_without_refresh(&mut self, oid: &ObjectId) -> Result<bool> {
        self.contains_inner(oid, false)
    }

    fn contains_inner(&mut self, oid: &ObjectId, refresh_on_miss: bool) -> Result<bool> {
        if oid.format() != self.db.format {
            return Err(GitError::InvalidObjectId(format!(
                "object {oid} uses {}, store uses {}",
                oid.format().name(),
                self.db.format.name()
            )));
        }
        if self.db.loose.exists(oid)? {
            return Ok(true);
        }
        let registry = match self.registry.as_ref() {
            Some(registry) => registry,
            None => self.registry.insert(self.db.pack_snapshot(false)?),
        };
        if registry.locate(oid)?.is_some() {
            return Ok(true);
        }
        if refresh_on_miss {
            let refreshed = self.db.pack_snapshot(true)?;
            if !Arc::ptr_eq(registry, &refreshed) {
                let found = refreshed.locate(oid)?.is_some();
                self.registry = Some(refreshed);
                if found {
                    return Ok(true);
                }
            }
        }
        let found = self.db.find_in_alternates(
            oid,
            |alternate| alternate.contains(oid).map(|found| found.then_some(())),
            || {
                if !refresh_on_miss {
                    return Ok(None);
                }
                self.db.loose.invalidate_cache();
                self.db.loose.exists(oid).map(|found| found.then_some(()))
            },
        )?;
        Ok(found.is_some())
    }
}

pub fn repository_objects_dir(git_dir: impl AsRef<Path>) -> PathBuf {
    env::var_os("GIT_OBJECT_DIRECTORY")
        .map(PathBuf::from)
        .unwrap_or_else(|| repository_common_dir(git_dir).join("objects"))
}

/// Infallible adapter over the canonical resolver in [`sley_formats`]: on any
/// resolution failure (missing/unreadable paths) fall back to the raw git dir
/// rather than failing object-store access.
pub fn repository_common_dir(git_dir: impl AsRef<Path>) -> PathBuf {
    let git_dir = git_dir.as_ref();
    sley_formats::repository_common_dir(git_dir, true).unwrap_or_else(|_| git_dir.to_path_buf())
}

pub fn repository_object_ids(
    git_dir: impl AsRef<Path>,
    format: ObjectFormat,
) -> Result<Vec<ObjectId>> {
    object_ids_in_objects_dir(repository_objects_dir(git_dir), format)
}

pub fn object_ids_in_objects_dir(
    objects_dir: impl AsRef<Path>,
    format: ObjectFormat,
) -> Result<Vec<ObjectId>> {
    let objects_dir = objects_dir.as_ref();
    let mut oids = HashSet::new();
    collect_loose_object_ids(objects_dir, format, &mut oids)?;
    collect_packed_object_ids(&objects_dir.join("pack"), format, &mut oids)?;
    let mut oids = oids.into_iter().collect::<Vec<_>>();
    oids.sort_by_key(ObjectId::to_hex);
    Ok(oids)
}

pub fn packed_object_ids(
    objects_dir: impl AsRef<Path>,
    format: ObjectFormat,
) -> Result<HashSet<ObjectId>> {
    let mut oids = HashSet::new();
    collect_packed_object_ids(&objects_dir.as_ref().join("pack"), format, &mut oids)?;
    Ok(oids)
}

pub fn kept_pack_object_ids(
    objects_dir: impl AsRef<Path>,
    format: ObjectFormat,
) -> Result<HashSet<ObjectId>> {
    let pack_dir = objects_dir.as_ref().join("pack");
    let mut oids = HashSet::new();
    if !pack_dir.exists() {
        return Ok(oids);
    }
    for entry in fs::read_dir(pack_dir)? {
        let path = entry?.path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("idx") {
            continue;
        }
        if !path.with_extension("pack").exists() || !path.with_extension("keep").exists() {
            continue;
        }
        let index = PackIndex::parse(&fs::read(path)?, format)?;
        oids.extend(index.entries.into_iter().map(|entry| entry.oid));
    }
    Ok(oids)
}

pub(crate) fn collect_packed_object_ids(
    pack_dir: &Path,
    format: ObjectFormat,
    oids: &mut HashSet<ObjectId>,
) -> Result<()> {
    if !pack_dir.exists() {
        return Ok(());
    }
    let mut midx_pack_names = HashSet::new();
    let midx_path = pack_dir.join("multi-pack-index");
    if midx_path.exists() {
        let midx = MultiPackIndex::parse_without_checksum(&fs::read(&midx_path)?, format)?;
        midx_pack_names.extend(midx.pack_names.iter().cloned());
        oids.extend(midx.objects.into_iter().map(|entry| entry.oid));
    }
    collect_incremental_midx_object_ids(pack_dir, format, oids)?;
    for entry in fs::read_dir(pack_dir)? {
        let path = entry?.path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("idx") {
            continue;
        }
        if !path.with_extension("pack").exists() {
            continue;
        }
        let index = match PackIndex::parse(&fs::read(&path)?, format) {
            Ok(index) => index,
            Err(_err)
                if path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| midx_pack_names.contains(name)) =>
            {
                sley_core::diagnostic!(
                    Stderr,
                    true,
                    "error: packfile {} index unavailable",
                    path.with_extension("pack").display()
                );
                continue;
            }
            Err(err) => return Err(err),
        };
        oids.extend(index.entries.into_iter().map(|entry| entry.oid));
    }
    Ok(())
}

pub(crate) fn read_incremental_midx_chain(pack_dir: &Path) -> Result<Vec<String>> {
    let path = pack_dir
        .join("multi-pack-index.d")
        .join("multi-pack-index-chain");
    let Ok(contents) = fs::read_to_string(path) else {
        return Ok(Vec::new());
    };
    Ok(contents
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(ToString::to_string)
        .collect())
}

pub(crate) fn collect_incremental_midx_object_ids(
    pack_dir: &Path,
    format: ObjectFormat,
    oids: &mut HashSet<ObjectId>,
) -> Result<()> {
    let chain = read_incremental_midx_chain(pack_dir)?;
    if chain.is_empty() {
        return Ok(());
    }
    let midx_dir = pack_dir.join("multi-pack-index.d");
    for checksum in chain {
        let path = midx_dir.join(format!("multi-pack-index-{checksum}.midx"));
        let midx = MultiPackIndex::parse_without_checksum(&fs::read(path)?, format)?;
        oids.extend(midx.objects.into_iter().map(|entry| entry.oid));
    }
    Ok(())
}

pub(crate) fn object_ids_with_prefix_in_objects_dir(
    objects_dir: &Path,
    format: ObjectFormat,
    prefix: &[u8],
) -> Result<Vec<ObjectId>> {
    let mut matches = HashSet::new();
    collect_loose_object_ids_with_prefix(objects_dir, format, prefix, &mut matches)?;
    collect_packed_object_ids_with_prefix(&objects_dir.join("pack"), format, prefix, &mut matches)?;
    let mut matches = matches.into_iter().collect::<Vec<_>>();
    matches.sort_by_key(ObjectId::to_hex);
    Ok(matches)
}

pub(crate) fn collect_loose_object_ids_with_prefix(
    objects_dir: &Path,
    format: ObjectFormat,
    prefix: &[u8],
    oids: &mut HashSet<ObjectId>,
) -> Result<()> {
    if prefix.len() < 2 {
        return Ok(());
    }
    let fanout_hex = std::str::from_utf8(&prefix[..2])
        .map_err(|_| GitError::InvalidObjectId("object id prefix must be ASCII hex".into()))?;
    let fanout_dir = objects_dir.join(fanout_hex);
    let entries = match fs::read_dir(&fanout_dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(GitError::from(err)),
    };
    let hex_len = format.hex_len();
    for object_entry in entries {
        let object_entry = object_entry?;
        if !object_entry.file_type()?.is_file() {
            continue;
        }
        let name = object_entry.file_name();
        let Some(suffix) = name.to_str() else {
            continue;
        };
        if suffix.len() != hex_len - 2 || !suffix.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            continue;
        }
        let oid = ObjectId::from_hex(format, &format!("{fanout_hex}{suffix}"))?;
        if oid.hex_prefix_matches(prefix) {
            oids.insert(oid);
        }
    }
    Ok(())
}

pub(crate) fn collect_packed_object_ids_with_prefix(
    pack_dir: &Path,
    format: ObjectFormat,
    prefix: &[u8],
    oids: &mut HashSet<ObjectId>,
) -> Result<()> {
    if !pack_dir.exists() {
        return Ok(());
    }
    let floor = object_id_floor_for_hex_prefix(format, prefix)?;
    let mut midx_pack_names = HashSet::new();
    let midx_path = pack_dir.join("multi-pack-index");
    if midx_path.exists() {
        let midx = MultiPackIndex::parse_without_checksum(&fs::read(&midx_path)?, format)?;
        midx_pack_names.extend(midx.pack_names.iter().cloned());
        collect_multi_pack_index_prefix_matches(&midx, prefix, &floor, oids);
    }
    collect_incremental_midx_prefix_matches(pack_dir, format, prefix, &floor, oids)?;
    for entry in fs::read_dir(pack_dir)? {
        let path = entry?.path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("idx") {
            continue;
        }
        if !path.with_extension("pack").exists() {
            continue;
        }
        let index = match PackIndex::parse(&fs::read(&path)?, format) {
            Ok(index) => index,
            Err(_err)
                if path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| midx_pack_names.contains(name)) =>
            {
                sley_core::diagnostic!(
                    Stderr,
                    true,
                    "error: packfile {} index unavailable",
                    path.with_extension("pack").display()
                );
                continue;
            }
            Err(err) => return Err(err),
        };
        collect_pack_index_prefix_matches(&index, prefix, &floor, oids);
    }
    Ok(())
}

pub(crate) fn collect_incremental_midx_prefix_matches(
    pack_dir: &Path,
    format: ObjectFormat,
    prefix: &[u8],
    floor: &ObjectId,
    oids: &mut HashSet<ObjectId>,
) -> Result<()> {
    let chain = read_incremental_midx_chain(pack_dir)?;
    if chain.is_empty() {
        return Ok(());
    }
    let midx_dir = pack_dir.join("multi-pack-index.d");
    for checksum in chain {
        let path = midx_dir.join(format!("multi-pack-index-{checksum}.midx"));
        let midx = MultiPackIndex::parse_without_checksum(&fs::read(path)?, format)?;
        collect_multi_pack_index_prefix_matches(&midx, prefix, floor, oids);
    }
    Ok(())
}

pub(crate) fn collect_multi_pack_index_prefix_matches(
    midx: &MultiPackIndex,
    prefix: &[u8],
    floor: &ObjectId,
    oids: &mut HashSet<ObjectId>,
) {
    if midx.objects.is_empty() {
        return;
    }
    let (start, end) = pack_index_fanout_range(&midx.fanout, floor.as_bytes()[0]);
    if start >= end || end > midx.objects.len() {
        return;
    }
    let lower =
        lower_bound_pack_index_entries(&midx.objects, start, end, floor.as_bytes(), |entry| {
            &entry.oid
        });
    for entry in &midx.objects[lower..end] {
        if entry.oid.hex_prefix_matches(prefix) {
            oids.insert(entry.oid.clone());
        } else {
            break;
        }
    }
}

pub(crate) fn collect_pack_index_prefix_matches(
    index: &PackIndex,
    prefix: &[u8],
    floor: &ObjectId,
    oids: &mut HashSet<ObjectId>,
) {
    if index.entries.is_empty() {
        return;
    }
    let (start, end) = pack_index_fanout_range(&index.fanout, floor.as_bytes()[0]);
    if start >= end || end > index.entries.len() {
        return;
    }
    let lower =
        lower_bound_pack_index_entries(&index.entries, start, end, floor.as_bytes(), |entry| {
            &entry.oid
        });
    for entry in &index.entries[lower..end] {
        if entry.oid.hex_prefix_matches(prefix) {
            oids.insert(entry.oid.clone());
        } else {
            break;
        }
    }
}

pub(crate) fn pack_index_fanout_range(fanout: &[u32; 256], first_byte: u8) -> (usize, usize) {
    let bucket = usize::from(first_byte);
    let start = if bucket == 0 {
        0
    } else {
        fanout[bucket - 1] as usize
    };
    let end = fanout[bucket] as usize;
    (start, end)
}

pub(crate) fn lower_bound_pack_index_entries<T>(
    entries: &[T],
    start: usize,
    end: usize,
    floor: &[u8],
    oid: impl Fn(&T) -> &ObjectId,
) -> usize {
    let mut lo = start;
    let mut hi = end;
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        if oid(&entries[mid]).as_bytes() < floor {
            lo = mid + 1;
        } else {
            hi = mid;
        }
    }
    lo
}

pub(crate) fn object_id_floor_for_hex_prefix(
    format: ObjectFormat,
    prefix: &[u8],
) -> Result<ObjectId> {
    let mut hex = String::with_capacity(format.hex_len());
    for &byte in prefix {
        hex.push(char::from(byte.to_ascii_lowercase()));
    }
    while hex.len() < format.hex_len() {
        hex.push('0');
    }
    ObjectId::from_hex(format, &hex)
}

pub(crate) fn validate_object_id_prefix(format: ObjectFormat, prefix: &str) -> Result<()> {
    if prefix.len() < 4 || prefix.len() > format.hex_len() {
        return Err(GitError::InvalidObjectId(format!(
            "expected 4 to {} hex digits for {}, got {}",
            format.hex_len(),
            format.name(),
            prefix.len()
        )));
    }
    if !prefix.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(GitError::InvalidObjectId(format!(
            "non-hex object id prefix {prefix}"
        )));
    }
    Ok(())
}

fn pack_dir_modified(pack_dir: &Path) -> Result<Option<std::time::SystemTime>> {
    match fs::metadata(pack_dir) {
        Ok(metadata) => Ok(metadata.modified().ok()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err.into()),
    }
}

/// Load the pack directory. A pack that cannot be bound fails the load, unless
/// `unbound` collects such packs' errors (reuse discovery, which only
/// optimises with them); a listing failure always fails it.
pub(crate) fn scan_pack_registry(
    pack_dir: &Path,
    format: ObjectFormat,
    delta_base_cache_budget: usize,
    current: Option<&Arc<PackRegistrySnapshot>>,
    mut unbound: Option<&mut Vec<GitError>>,
) -> Result<Arc<PackRegistrySnapshot>> {
    let modified = pack_dir_modified(pack_dir)?;
    let incremental_modified = pack_dir_modified(&pack_dir.join("multi-pack-index.d"))?;
    let mut paths = HashSet::new();
    let mut indexes = HashSet::new();
    match fs::read_dir(pack_dir) {
        Ok(entries) => {
            for entry in entries {
                let path = entry?.path();
                match path.extension().and_then(|ext| ext.to_str()) {
                    Some("idx") => {
                        indexes.insert(path);
                    }
                    Some("pack") => {
                        paths.insert(path);
                    }
                    _ => {}
                }
            }
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => return Err(err.into()),
    }
    let fingerprint = PackDirFingerprint {
        modified,
        incremental_modified,
        indexes,
        packs: paths,
    };
    if let Some(current) = current
        && current.fingerprint == fingerprint
    {
        return Ok(Arc::clone(current));
    }
    #[cfg(test)]
    scan_hook::fire(pack_dir);
    let mut paths: Vec<_> = fingerprint
        .packs
        .iter()
        .filter_map(|path| match fs::metadata(path) {
            Ok(metadata) if metadata.is_file() => {
                Some((metadata.modified().ok(), metadata.len(), path))
            }
            Ok(_) => None,
            // Unlinked since the listing (a concurrent repack): skip it.
            Err(err) if err.kind() == io::ErrorKind::NotFound => None,
            Err(_) => Some((None, 0, path)),
        })
        .collect();
    // Seed Git's most-recently-used search order with newer/larger packs.
    paths.sort_unstable_by(|a, b| {
        b.0.cmp(&a.0)
            .then_with(|| b.1.cmp(&a.1))
            .then_with(|| a.2.cmp(b.2))
    });
    let midx = load_midx_layers(pack_dir, format);
    let mut midx_stems = HashSet::new();
    if let Ok(layers) = &midx {
        for layer in layers {
            for id in 0.. {
                let Some(name) = layer.lookup.pack_name(id) else {
                    break;
                };
                if let Some(stem) = Path::new(name).file_stem() {
                    midx_stems.insert(stem);
                }
            }
        }
    }
    let mut packs = Vec::with_capacity(paths.len());
    let mut by_stem = HashMap::with_capacity(paths.len());
    for (_, _, path) in paths {
        let listed = BindListing {
            indexes: &fingerprint.indexes,
            midx_stems: &midx_stems,
            loaded_packs: packs.len(),
        };
        match bind_listed_pack(path, &listed, format, delta_base_cache_budget) {
            Ok(Some((stem, pack))) => {
                by_stem.insert(stem, packs.len());
                packs.push(Arc::new(pack));
            }
            Ok(None) => {}
            // A pack that cannot be bound is not a candidate for a caller
            // that only optimises with it; every other caller fails.
            Err(error) => match unbound.as_deref_mut() {
                Some(unbound) if crate::alternates::pack_open_error(&error).is_some() => {
                    unbound.push(error);
                }
                _ => return Err(error),
            },
        }
    }
    let mut orphan_indexes = HashMap::new();
    for stem in midx_stems {
        if by_stem.contains_key(stem) {
            continue;
        }
        let mut name = stem.to_os_string();
        name.push(".idx");
        // The payload is gone; its sidecar is read only if it is a file.
        if let Ok(Some(bytes)) = read_sidecar(&pack_dir.join(name))
            && let Ok(index) =
                PackIndexViewData::parse_trusted_source_without_checksum(bytes, format)
        {
            orphan_indexes.insert(stem.to_os_string(), index);
        }
    }
    Ok(Arc::new(PackRegistrySnapshot {
        fingerprint,
        packs,
        by_stem,
        midx,
        orphan_indexes,
        recent_pack: Mutex::new(None),
    }))
}

/// What the directory listing saw, for binding one listed pack.
struct BindListing<'a> {
    indexes: &'a HashSet<PathBuf>,
    midx_stems: &'a HashSet<&'a std::ffi::OsStr>,
    loaded_packs: usize,
}

/// Bind one listed pack to its index. `None` means the pack is not loaded: it
/// has no sidecar and no MIDX lists it, or it was unlinked since the listing.
fn bind_listed_pack(
    path: &Path,
    listed: &BindListing<'_>,
    format: ObjectFormat,
    delta_base_cache_budget: usize,
) -> Result<Option<(OsString, PinnedPack)>> {
    let Some(stem) = path.file_stem().map(|stem| stem.to_owned()) else {
        return Ok(None);
    };
    let idx = path.with_extension("idx");
    let open_error = |failed_path: &Path, source| {
        GitError::Callback(CallbackError::new(PackOpenError {
            pack_path: path.to_path_buf(),
            failed_path: failed_path.to_path_buf(),
            loaded_packs: listed.loaded_packs,
            source,
        }))
    };
    let invalid_data = |failed_path: &Path, message| {
        open_error(
            failed_path,
            io::Error::new(io::ErrorKind::InvalidData, message),
        )
    };
    // Only an `.idx` slot that is empty and was empty at the listing is
    // absent. Anything at the path, even a dangling symlink or a directory, is
    // a sidecar that must bind.
    let has_sidecar = match fs::symlink_metadata(&idx) {
        Ok(_) => true,
        // Listed, then unlinked (a concurrent repack): skip this pack alone,
        // so a stale MIDX never serves it.
        Err(err) if err.kind() == io::ErrorKind::NotFound && listed.indexes.contains(&idx) => {
            return Ok(None);
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => false,
        Err(source) => return Err(open_error(&idx, source)),
    };
    if !has_sidecar && !listed.midx_stems.contains(stem.as_os_str()) {
        return Ok(None);
    }
    #[cfg(test)]
    scan_hook::fire(path);
    // A pack unlinked since the listing (a concurrent repack) is skipped
    // alone; the rest of the snapshot still loads.
    let mut file = match fs::File::open(path) {
        Ok(file) => file,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(source) => return Err(open_error(path, source)),
    };
    // A sidecar that exists must parse: only an absent one lets MIDX
    // offsets serve the pack.
    let index = if has_sidecar {
        let Some(bytes) = read_sidecar(&idx).map_err(|source| open_error(&idx, source))? else {
            return Ok(None);
        };
        let index =
            PackIndexViewData::parse_trusted_source_without_checksum(Arc::clone(&bytes), format)
                .map_err(|err| invalid_data(&idx, format!("index does not parse: {err}")))?;
        Some((bytes, index))
    } else {
        None
    };
    // The trailer comes from the same descriptor that later serves reads.
    let mut raw = [0; 32];
    let raw = &mut raw[..format.raw_len()];
    file.seek(SeekFrom::End(-(raw.len() as i64)))
        .and_then(|_| file.read_exact(raw))
        .map_err(|source| open_error(path, source))?;
    let trailer = ObjectId::from_raw(format, raw)?;
    let pack = PinnedPack::from_sources(
        path.to_path_buf(),
        file,
        index,
        format,
        delta_base_cache_budget,
    )?;
    match pack.index() {
        Some(index) if index.pack_checksum != trailer => {
            return Err(invalid_data(
                &idx,
                format!(
                    "index pack checksum {} does not match pack trailer {trailer}",
                    index.pack_checksum
                ),
            ));
        }
        Some(_) => {}
        // No sidecar: the pack is listed by the MIDX, whose offsets serve
        // it, so only its name binds it. JGit and older Git name indexed
        // packs otherwise.
        None => {
            let stem_hash = stem
                .to_str()
                .and_then(|stem| stem.strip_prefix("pack-"))
                .and_then(|hex| ObjectId::from_hex(format, hex).ok())
                .ok_or_else(|| invalid_data(path, "pack name has no valid checksum".to_owned()))?;
            if trailer != stem_hash {
                return Err(invalid_data(
                    path,
                    format!("pack trailer {trailer} does not match name {stem_hash}"),
                ));
            }
        }
    }
    Ok(Some((stem, pack)))
}

/// Read a pack's present `.idx` without ever opening anything but a regular
/// file. `None` means the slot is empty (unlinked since the listing). Anything
/// else at the path that does not resolve to a regular file, a dangling or
/// looping symlink, a directory or a FIFO, is invalid data.
pub(crate) fn read_sidecar(idx: &Path) -> io::Result<Option<Arc<dyn PackIndexByteSource>>> {
    let unresolved = |err: io::Error| match fs::symlink_metadata(idx) {
        Err(slot) if slot.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(slot) => Err(slot),
        Ok(_) => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("index path does not resolve to a file: {err}"),
        )),
    };
    match fs::metadata(idx) {
        Ok(metadata) if metadata.is_file() => {}
        Ok(_) => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "index is not a regular file",
            ));
        }
        Err(err) => return unresolved(err),
    }
    match load_pack_index_data(idx) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(err) if err.kind() == io::ErrorKind::NotFound => unresolved(err),
        Err(err) => Err(err),
    }
}

/// A test-only callback the registry scan fires with the pack directory once
/// it is listed, and with each pack path just before that pack is opened, so
/// tests can unlink files inside the listing-to-open window.
#[cfg(test)]
pub(crate) mod scan_hook {
    use std::cell::RefCell;
    use std::path::Path;

    type Hook = Box<dyn FnMut(&Path)>;

    thread_local! {
        static HOOK: RefCell<Option<Hook>> = const { RefCell::new(None) };
    }

    /// Run `hook` on this thread's scans until [`clear`].
    pub(crate) fn set(hook: impl FnMut(&Path) + 'static) {
        HOOK.with(|slot| *slot.borrow_mut() = Some(Box::new(hook)));
    }

    pub(crate) fn clear() {
        HOOK.with(|slot| *slot.borrow_mut() = None);
    }

    pub(super) fn fire(path: &Path) {
        HOOK.with(|slot| {
            if let Some(hook) = slot.borrow_mut().as_mut() {
                hook(path);
            }
        });
    }
}

/// Load a legacy ObjectReader candidate into its own one-pack store. The
/// writer validates the caller's index entries against this descriptor and
/// keeps it all the way through copy.
pub(crate) fn load_reuse_candidate(path: &Path, format: ObjectFormat) -> Result<Arc<PinnedPack>> {
    let file = fs::File::open(path)?;
    let index = match read_sidecar(&path.with_extension("idx"))? {
        Some(bytes) => {
            let index = PackIndexViewData::parse_trusted_source_without_checksum(
                Arc::clone(&bytes),
                format,
            )?;
            Some((bytes, index))
        }
        None => None,
    };
    PinnedPack::from_sources(path.to_path_buf(), file, index, format, 0).map(Arc::new)
}

fn load_midx_layers(pack_dir: &Path, format: ObjectFormat) -> Result<Vec<MidxLayer>> {
    let mut layers = Vec::new();
    let path = pack_dir.join("multi-pack-index");
    match load_midx_layer(&path, format, true) {
        Ok(layer) => layers.push(layer),
        Err(err) if err.io_kind() == Some(io::ErrorKind::NotFound) => {}
        Err(GitError::InvalidFormat(message))
            if message.starts_with("multi-pack-index hash id ") =>
        {
            let actual = message.split_whitespace().nth(3).unwrap_or("0");
            let expected = match format {
                ObjectFormat::Sha1 => 1,
                ObjectFormat::Sha256 => 2,
            };
            sley_core::diagnostic!(
                Stderr,
                true,
                "error: multi-pack-index hash version {actual} does not match version {expected}"
            );
        }
        Err(err) => return Err(err),
    }
    let midx_dir = pack_dir.join("multi-pack-index.d");
    for checksum in read_incremental_midx_chain(pack_dir)?.iter().rev() {
        let path = midx_dir.join(format!("multi-pack-index-{checksum}.midx"));
        match load_midx_layer(&path, format, false) {
            Ok(layer) => layers.push(layer),
            Err(GitError::InvalidFormat(_)) => {}
            Err(err) if err.io_kind() == Some(io::ErrorKind::NotFound) => {}
            Err(err) => return Err(err),
        }
    }
    Ok(layers)
}

fn load_midx_layer(path: &Path, format: ObjectFormat, monolithic: bool) -> Result<MidxLayer> {
    #[cfg(feature = "mmap")]
    let mapped = sley_mmap::MappedFile::open_multi_pack_index(path).ok();
    #[cfg(feature = "mmap")]
    let bytes: Arc<dyn PackIndexByteSource> = match mapped {
        Some(mapped) => Arc::new(mapped),
        None => Arc::new(fs::read(path)?),
    };
    #[cfg(not(feature = "mmap"))]
    let bytes: Arc<dyn PackIndexByteSource> = Arc::new(fs::read(path)?);
    let lookup = MultiPackIndexOidLookup::parse(Arc::clone(&bytes), format)?;
    Ok(MidxLayer {
        monolithic,
        bytes,
        lookup,
    })
}

pub(crate) fn alternate_object_dirs(objects_dir: &Path) -> Vec<PathBuf> {
    let mut alternates = Vec::new();
    if let Some(value) = env::var_os("GIT_ALTERNATE_OBJECT_DIRECTORIES") {
        for raw in value.to_string_lossy().split(':') {
            if !raw.is_empty() {
                alternates.push(PathBuf::from(raw));
            }
        }
    }
    let alternates_path = objects_dir.join("info").join("alternates");
    if let Ok(contents) = fs::read(&alternates_path) {
        for raw in contents.split(|byte| *byte == b'\n') {
            let line = raw.strip_suffix(b"\r").unwrap_or(raw);
            if line.is_empty() || line.starts_with(b"#") {
                continue;
            }
            let Ok(value) = std::str::from_utf8(line) else {
                continue;
            };
            let path = Path::new(value);
            let absolute = if path.is_absolute() {
                path.to_path_buf()
            } else {
                objects_dir.join(path)
            };
            alternates.push(absolute);
        }
    }
    alternates
}

/// A pack unlinked between the directory listing and its open (a concurrent
/// `git repack`) is skipped alone; the rest of the snapshot still serves.
#[cfg(all(test, unix))]
mod vanished_pack_tests {
    use super::scan_hook;
    use crate::{FileObjectDatabase, ObjectReader};
    use sley_core::ObjectFormat;
    use sley_object::{EncodedObject, ObjectType};
    use sley_pack::{MultiPackIndex, MultiPackIndexEntry, PackFile, PackWrite};
    use std::fs;
    use std::path::{Path, PathBuf};

    const FORMAT: ObjectFormat = ObjectFormat::Sha1;

    fn blob(body: &str) -> EncodedObject {
        EncodedObject::new(ObjectType::Blob, body.as_bytes().to_vec())
    }

    /// Write a MIDX over `packs` (installed name, written pack) into `store_dir`.
    fn install_midx(store_dir: &Path, packs: &[(&str, &PackWrite)]) {
        let mut packs = packs.to_vec();
        packs.sort_by_key(|(name, _)| *name);
        let names: Vec<_> = packs
            .iter()
            .map(|(name, _)| format!("{name}.idx"))
            .collect();
        let mut entries: Vec<_> = (0u32..)
            .zip(&packs)
            .flat_map(|(id, (_, pack))| {
                pack.entries.iter().map(move |entry| MultiPackIndexEntry {
                    oid: entry.oid,
                    pack_int_id: id,
                    offset: entry.offset,
                    force_large_offset: false,
                })
            })
            .collect();
        entries.sort_by_key(|entry| entry.oid);
        entries.dedup_by(|a, b| a.oid == b.oid);
        let midx = MultiPackIndex::write(FORMAT, 1, &names, &entries).expect("write MIDX");
        fs::write(store_dir.join("pack/multi-pack-index"), midx).expect("install MIDX");
    }

    #[derive(Clone, Copy, Debug)]
    enum Window {
        /// After the listing, before the pack's metadata is read.
        Listed,
        /// After the metadata and sidecar checks, at the pack's open.
        Opening,
    }

    #[derive(Clone, Copy, Debug)]
    enum Unlinked {
        Payload,
        Index,
    }

    /// One cell: store `old` (the pack being repacked away) and its
    /// replacement in `store_dir`, optionally under a MIDX that still lists
    /// `old`, unlink one of `old`'s files in `window`, then look up through
    /// `reader_dir` (the store itself or a store that lists it as an
    /// alternate).
    fn cell(
        root: &Path,
        midx: bool,
        alternate: bool,
        window: Window,
        unlinked: Unlinked,
    ) -> Vec<String> {
        let label = format!("midx-{midx}-{alternate}-{window:?}-{unlinked:?}");
        let case = root.join(&label);
        let store_dir = case.join("store");
        let store = FileObjectDatabase::new(&store_dir, FORMAT);
        let shared = blob(&format!("repacked into the replacement {label}"));
        let only_old = blob(&format!("only in the vanished pack {label}"));
        let only_new = blob(&format!("only in the replacement {label}"));
        let old = PackFile::write_undeltified(&[&shared, &only_old], FORMAT).expect("old pack");
        let new = PackFile::write_undeltified(&[&shared, &only_new], FORMAT).expect("new pack");
        let old_installed = store.install_pack(&old).expect("install old pack");
        let new_installed = store.install_pack(&new).expect("install replacement");
        if midx {
            install_midx(
                &store_dir,
                &[
                    (&old_installed.pack_name, &old),
                    (&new_installed.pack_name, &new),
                ],
            );
        }
        let old = old_installed;
        let reader_dir = if alternate {
            let local = case.join("local");
            fs::create_dir_all(local.join("info")).expect("local info");
            fs::write(
                local.join("info/alternates"),
                format!("{}\n", store_dir.display()),
            )
            .expect("alternates");
            local
        } else {
            store_dir.clone()
        };
        let trigger: PathBuf = match window {
            Window::Listed => store_dir.join("pack"),
            Window::Opening => old.pack_path.clone(),
        };
        let victim = match unlinked {
            Unlinked::Payload => old.pack_path,
            Unlinked::Index => old.index_path,
        };
        let mut armed = true;
        scan_hook::set(move |path| {
            if armed && path == trigger {
                armed = false;
                fs::remove_file(&victim).expect("unlink inside the window");
            }
        });
        let db = FileObjectDatabase::new(&reader_dir, FORMAT);
        let oid = |object: &EncodedObject| object.object_id(FORMAT).expect("oid");
        let mut failures = Vec::new();
        let mut check = |what: &str, outcome: sley_core::Result<bool>, want: bool| match outcome {
            Ok(found) if found == want => {}
            other => failures.push(format!("{label} {what}: {other:?}, want Ok({want})")),
        };
        // The scan that races the unlink never binds the vanished pack, and
        // a stale MIDX never serves it from that snapshot.
        let racing = if alternate {
            db.alternate_stores()[0].pack_snapshot(false)
        } else {
            db.pack_snapshot(false)
        };
        check(
            "racing snapshot holds only_old",
            racing.and_then(|snapshot| snapshot.find(&oid(&only_old)).map(|hit| hit.is_some())),
            false,
        );
        check("contains(shared)", db.contains(&oid(&shared)), true);
        check("contains(only_new)", db.contains(&oid(&only_new)), true);
        check(
            "read_object(shared)",
            db.read_object(&oid(&shared))
                .map(|object| object.body == shared.body),
            true,
        );
        check(
            "header(only_new)",
            db.read_object_header(&oid(&only_new))
                .map(|header| header.is_some()),
            true,
        );
        // The vanished pack held the only copy: a plain miss, never an error.
        // With a MIDX and only the `.idx` gone, a miss rescans and the fresh
        // scan finds the payload with no listed sidecar: a MIDX-only pack it
        // may bind, so only the racing snapshot is checked above.
        if !(midx && matches!(unlinked, Unlinked::Index)) {
            check("contains(only_old)", db.contains(&oid(&only_old)), false);
            check(
                "read_object(only_old) is absent",
                match db.read_object(&oid(&only_old)) {
                    Err(sley_core::GitError::NotFound(_)) => Ok(false),
                    other => other.map(|_| true),
                },
                false,
            );
        }
        scan_hook::clear();
        failures
    }

    #[test]
    fn a_pack_unlinked_between_listing_and_open_is_skipped_alone() {
        let root = crate::unique_temp_path(&std::env::temp_dir());
        let mut failures = Vec::new();
        for midx in [false, true] {
            for alternate in [false, true] {
                for window in [Window::Listed, Window::Opening] {
                    for unlinked in [Unlinked::Payload, Unlinked::Index] {
                        failures.extend(cell(&root, midx, alternate, window, unlinked));
                    }
                }
            }
        }
        let _ = fs::remove_dir_all(&root);
        assert!(failures.is_empty(), "{failures:#?}");
    }

    /// r9 review BLOCK 2: a MIDX still lists a pack whose payload is gone and
    /// whose `.idx` slot holds a FIFO. Loading the snapshot never opens the
    /// FIFO, so the healthy pack still serves. Bounded: a blocked load is
    /// released by opening the FIFO's write end, and fails the test.
    #[test]
    fn a_fifo_left_at_a_vanished_payloads_index_never_stalls_the_snapshot() {
        use std::sync::mpsc;
        use std::time::Duration;

        let root = crate::unique_temp_path(&std::env::temp_dir());
        let store = FileObjectDatabase::new(&root, FORMAT);
        let healthy = blob("served by the healthy pack");
        let healthy_oid = healthy.object_id(FORMAT).expect("oid");
        let gone = blob("only in the vanished pack");
        let healthy_pack = PackFile::write_undeltified(&[&healthy], FORMAT).expect("pack");
        let gone_pack = PackFile::write_undeltified(&[&gone], FORMAT).expect("pack");
        let healthy_installed = store.install_pack(&healthy_pack).expect("install");
        let gone_installed = store.install_pack(&gone_pack).expect("install");
        install_midx(
            &root,
            &[
                (&healthy_installed.pack_name, &healthy_pack),
                (&gone_installed.pack_name, &gone_pack),
            ],
        );
        fs::remove_file(&gone_installed.pack_path).expect("payload vanishes");
        fs::remove_file(&gone_installed.index_path).expect("remove index");
        let status = std::process::Command::new("mkfifo")
            .arg(&gone_installed.index_path)
            .status()
            .expect("run mkfifo");
        assert!(status.success(), "mkfifo failed");

        let (sent, received) = mpsc::channel();
        let objects_dir = root.clone();
        std::thread::spawn(move || {
            let db = FileObjectDatabase::new(&objects_dir, FORMAT);
            let outcomes = (
                db.read_object(&healthy_oid)
                    .map(|object| object.body.clone()),
                db.object_storage_info(&healthy_oid)
                    .map(|info| info.is_some()),
            );
            let _ = sent.send(outcomes);
        });
        let Ok((read, info)) = received.recv_timeout(Duration::from_secs(20)) else {
            // Release the blocked open so the thread can finish, then fail.
            let fifo = gone_installed.index_path;
            std::thread::spawn(move || drop(fs::OpenOptions::new().write(true).open(fifo)));
            panic!("loading the snapshot blocked on the FIFO at the vanished pack's .idx");
        };
        assert_eq!(read.expect("the healthy pack serves"), healthy.body);
        assert!(
            info.expect("storage info"),
            "healthy object has storage info"
        );
        let _ = fs::remove_dir_all(&root);
    }
}
