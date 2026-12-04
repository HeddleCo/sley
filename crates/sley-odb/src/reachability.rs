use flate2::Compression;
use flate2::write::ZlibEncoder;
use sley_core::{
    CancelFlag, GitError, MissingObjectContext, ObjectFormat, ObjectId, Result, StreamingDigest,
    primitives::u32_be,
};
use sley_object::{Commit, EncodedObject, ObjectType, Tag, TreeEntries, tree_entry_object_type};
use sley_pack::{
    MultiPackIndex, PackBitmapIndex, PackBitmapWriter, PackFile, PackIndex, PackIndexEntry,
    PackIndexViewData, PackInput, PackPlanningHints, PackWrite, PackWriteLimits, PackWriteOptions,
    PackWriteSummary,
};
use std::collections::{HashMap, HashSet};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::{env, fs};

use crate::{
    ObjectReader, ObjectWriter, grafted_parents, unique_temp_path, with_missing_object_context,
};

use crate::install::{
    PackInstallResult, REACHABLE_PACK_STREAMING_MIN_OBJECTS, RawPackInstallOptions,
    RawPackInstallResult, RawPackInstaller, ReachablePackFile, ReachablePackWriteSummary,
};
use crate::loose::{LooseObjectStore, collect_loose_object_ids};
use crate::pack::FileObjectDatabase;
use crate::registry::{
    PinnedPack, load_reuse_candidate, read_incremental_midx_chain, repository_objects_dir,
};
use sley_pack::{PackReadSource, SlicePackSource};

pub fn collect_reachable_object_ids<R, I>(
    reader: &R,
    format: ObjectFormat,
    starts: I,
) -> Result<HashSet<ObjectId>>
where
    R: ObjectReader,
    I: IntoIterator<Item = ObjectId>,
{
    walk_reachable_objects(reader, format, starts, &HashSet::new(), |_, _| {})
}

pub fn collect_reachable_object_ids_tolerating_promised_missing<R, I>(
    reader: &R,
    format: ObjectFormat,
    starts: I,
) -> Result<HashSet<ObjectId>>
where
    R: ObjectReader,
    I: IntoIterator<Item = ObjectId>,
{
    collect_reachable_object_ids_excluding_promised_missing(reader, format, starts, &HashSet::new())
}

pub fn collect_reachable_object_ids_tolerating_missing<R, I>(
    reader: &R,
    format: ObjectFormat,
    starts: I,
) -> Result<HashSet<ObjectId>>
where
    R: ObjectReader,
    I: IntoIterator<Item = ObjectId>,
{
    walk_reachable_objects_tolerating_missing(reader, format, starts)
}

/// [`collect_reachable_object_ids`] with a cut set: commits in `cut` are
/// collected, but the walk does not continue to their parents — the view a
/// shallow repository has of its own refs (`$GIT_DIR/shallow` of the *other*
/// side, threaded explicitly because `reader` belongs to this side).
pub fn collect_reachable_object_ids_with_cut<R, I>(
    reader: &R,
    format: ObjectFormat,
    starts: I,
    cut: &HashSet<ObjectId>,
) -> Result<HashSet<ObjectId>>
where
    R: ObjectReader,
    I: IntoIterator<Item = ObjectId>,
{
    walk_reachable_objects_with_cut(reader, format, starts, &HashSet::new(), cut, |_, _| {})
}

/// [`collect_reachable_object_ids`] with a stop set: objects in `excluded` are
/// not visited and not expanded, so the walk never sees anything reachable only
/// through them (used to truncate history at a shallow boundary).
pub fn collect_reachable_object_ids_excluding<R, I>(
    reader: &R,
    format: ObjectFormat,
    starts: I,
    excluded: &HashSet<ObjectId>,
) -> Result<HashSet<ObjectId>>
where
    R: ObjectReader,
    I: IntoIterator<Item = ObjectId>,
{
    walk_reachable_objects(reader, format, starts, excluded, |_, _| {})
}

pub(crate) fn collect_reachable_object_ids_excluding_promised_missing<R, I>(
    reader: &R,
    format: ObjectFormat,
    starts: I,
    excluded: &HashSet<ObjectId>,
) -> Result<HashSet<ObjectId>>
where
    R: ObjectReader,
    I: IntoIterator<Item = ObjectId>,
{
    walk_reachable_objects_excluding_promised_missing(reader, format, starts, excluded, |_, _| {})
}

fn walk_reachable_objects_excluding_promised_missing<R, I, F>(
    reader: &R,
    format: ObjectFormat,
    starts: I,
    excluded: &HashSet<ObjectId>,
    mut visit: F,
) -> Result<HashSet<ObjectId>>
where
    R: ObjectReader,
    I: IntoIterator<Item = ObjectId>,
    F: FnMut(&ObjectId, &Arc<EncodedObject>),
{
    let mut seen = HashSet::new();
    let mut pending: Vec<ObjectId> = starts.into_iter().collect();
    while let Some(oid) = pending.pop() {
        if excluded.contains(&oid) || !seen.insert(oid) {
            continue;
        }
        let object = match reader
            .read_object(&oid)
            .map_err(|err| with_missing_object_context(err, oid, MissingObjectContext::Traversal))
        {
            Ok(object) => object,
            Err(GitError::NotFound(_)) if reader.is_promised_object(&oid) => continue,
            Err(err) => return Err(err),
        };
        match object.object_type {
            ObjectType::Commit => {
                let commit = Commit::parse_ref(format, &object.body)?;
                visit(&oid, &object);
                pending.extend(grafted_parents(reader, &oid, commit.parents));
                pending.push(commit.tree);
            }
            ObjectType::Tree => {
                visit(&oid, &object);
                for entry in TreeEntries::new(format, &object.body) {
                    let entry = entry?;
                    if !entry.is_gitlink() {
                        pending.push(entry.oid);
                    }
                }
            }
            ObjectType::Tag => {
                let tag = Tag::parse_ref(format, &object.body)?;
                visit(&oid, &object);
                pending.push(tag.object);
            }
            ObjectType::Blob => visit(&oid, &object),
        }
    }
    Ok(seen)
}

pub fn collect_reachable_objects<R, I>(
    reader: &R,
    format: ObjectFormat,
    starts: I,
    excluded: &HashSet<ObjectId>,
) -> Result<Vec<Arc<EncodedObject>>>
where
    R: ObjectReader,
    I: IntoIterator<Item = ObjectId>,
{
    let mut objects = Vec::new();
    walk_reachable_objects(reader, format, starts, excluded, |_, object| {
        objects.push(Arc::clone(object));
    })?;
    Ok(objects)
}

#[derive(Debug, Clone)]
pub(crate) struct ReachablePackObject {
    pub(crate) oid: ObjectId,
    pub(crate) object: Arc<EncodedObject>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ReachablePackObjectMeta {
    pub(crate) oid: ObjectId,
    pub(crate) object_type: ObjectType,
    pub(crate) size: u64,
    pub(crate) name_hash: u32,
}

pub(crate) enum ReachablePackObjectsForWrite {
    Buffered {
        objects: Vec<ReachablePackObject>,
        name_hashes: HashMap<ObjectId, u32>,
    },
    Streaming(Vec<ReachablePackObjectMeta>),
}

#[derive(Clone, Copy)]
enum ReachablePackTraversal {
    Natural,
    RepackLegacy,
}

fn collect_reachable_pack_objects<R, I>(
    reader: &R,
    format: ObjectFormat,
    starts: I,
    excluded: &HashSet<ObjectId>,
) -> Result<Vec<ReachablePackObject>>
where
    R: ObjectReader,
    I: IntoIterator<Item = ObjectId>,
{
    let mut objects = Vec::new();
    walk_reachable_objects(reader, format, starts, excluded, |oid, object| {
        objects.push(ReachablePackObject {
            oid: *oid,
            object: Arc::clone(object),
        });
    })?;
    Ok(objects)
}

fn collect_reachable_pack_objects_tolerating_promised_missing<R, I>(
    reader: &R,
    format: ObjectFormat,
    starts: I,
    excluded: &HashSet<ObjectId>,
) -> Result<Vec<ReachablePackObject>>
where
    R: ObjectReader,
    I: IntoIterator<Item = ObjectId>,
{
    let mut objects = Vec::new();
    walk_reachable_objects_excluding_promised_missing(
        reader,
        format,
        starts,
        excluded,
        |oid, object| {
            objects.push(ReachablePackObject {
                oid: *oid,
                object: Arc::clone(object),
            });
        },
    )?;
    Ok(objects)
}

pub(crate) fn collect_reachable_pack_objects_for_write<R, I>(
    reader: &R,
    format: ObjectFormat,
    starts: I,
    excluded: &HashSet<ObjectId>,
) -> Result<ReachablePackObjectsForWrite>
where
    R: ObjectReader,
    I: IntoIterator<Item = ObjectId>,
{
    collect_reachable_pack_objects_for_write_with_order(
        reader,
        format,
        starts,
        excluded,
        true,
        ReachablePackTraversal::Natural,
    )
}

fn collect_reachable_pack_objects_for_write_with_order<R, I>(
    reader: &R,
    format: ObjectFormat,
    starts: I,
    excluded: &HashSet<ObjectId>,
    reorder: bool,
    traversal: ReachablePackTraversal,
) -> Result<ReachablePackObjectsForWrite>
where
    R: ObjectReader,
    I: IntoIterator<Item = ObjectId>,
{
    let mut buffered = Some(Vec::new());
    let mut metadata: Vec<ReachablePackObjectMeta> = Vec::new();
    let mut metadata_positions: HashMap<ObjectId, usize> = HashMap::new();
    let mut seen = HashSet::new();
    let starts = starts.into_iter().collect::<Vec<_>>();
    let mut pending = Vec::with_capacity(starts.len());
    match traversal {
        ReachablePackTraversal::Natural => {
            pending.extend(starts.into_iter().rev().map(|oid| (oid, None::<Vec<u8>>)))
        }
        ReachablePackTraversal::RepackLegacy => {
            pending.extend(starts.into_iter().map(|oid| (oid, None::<Vec<u8>>)));
        }
    }
    while let Some((oid, path)) = pending.pop() {
        if excluded.contains(&oid) {
            continue;
        }
        let hash = path
            .as_deref()
            .filter(|path| !path.is_empty())
            .map(pack_name_hash)
            .unwrap_or(0);
        if !seen.insert(oid) {
            if hash != 0
                && let Some(position) = metadata_positions.get(&oid).copied()
                && metadata[position].name_hash == 0
            {
                metadata[position].name_hash = hash;
            }
            continue;
        }
        let object = reader.read_object(&oid).map_err(|err| {
            with_missing_object_context(err, oid, MissingObjectContext::Traversal)
        })?;
        match object.object_type {
            ObjectType::Commit => {
                let commit = Commit::parse_ref(format, &object.body)?;
                let parents = grafted_parents(reader, &oid, commit.parents);
                match traversal {
                    ReachablePackTraversal::Natural => {
                        pending.extend(parents.into_iter().rev().map(|parent| (parent, None)))
                    }
                    ReachablePackTraversal::RepackLegacy => {
                        pending.extend(parents.into_iter().map(|parent| (parent, None)));
                    }
                }
                pending.push((commit.tree, Some(Vec::new())));
            }
            ObjectType::Tree => {
                let prefix = path.as_deref().unwrap_or_default();
                let mut children = Vec::new();
                for entry in TreeEntries::new(format, &object.body) {
                    let entry = entry?;
                    if entry.is_gitlink() {
                        continue;
                    }
                    let mut child_path = Vec::with_capacity(
                        prefix.len() + usize::from(!prefix.is_empty()) + entry.name.len(),
                    );
                    child_path.extend_from_slice(prefix);
                    if !prefix.is_empty() {
                        child_path.push(b'/');
                    }
                    child_path.extend_from_slice(entry.name);
                    children.push((entry.oid, Some(child_path)));
                }
                pending.extend(children.into_iter().rev());
            }
            ObjectType::Tag => {
                let tag = Tag::parse_ref(format, &object.body)?;
                pending.push((tag.object, None));
            }
            ObjectType::Blob => {}
        }
        metadata_positions.insert(oid, metadata.len());
        metadata.push(ReachablePackObjectMeta {
            oid,
            object_type: object.object_type,
            size: object.body.len() as u64,
            name_hash: hash,
        });
        let should_stream = buffered
            .as_ref()
            .is_some_and(|objects| objects.len() + 1 >= REACHABLE_PACK_STREAMING_MIN_OBJECTS);
        if should_stream {
            buffered = None;
        }
        if let Some(objects) = buffered.as_mut() {
            objects.push(ReachablePackObject {
                oid,
                object: Arc::clone(&object),
            });
        }
    }

    match buffered {
        Some(objects) => Ok(ReachablePackObjectsForWrite::Buffered {
            objects,
            name_hashes: metadata
                .into_iter()
                .filter(|meta| meta.name_hash != 0)
                .map(|meta| (meta.oid, meta.name_hash))
                .collect(),
        }),
        None => {
            if reorder {
                sort_reachable_pack_metadata(&mut metadata);
            }
            Ok(ReachablePackObjectsForWrite::Streaming(metadata))
        }
    }
}

pub(crate) fn sort_reachable_pack_metadata(metadata: &mut [ReachablePackObjectMeta]) {
    sley_pack::sort_by_pack_planning_order(metadata, |entry| {
        (entry.oid, entry.object_type, entry.size, entry.name_hash)
    });
}

pub(crate) fn pack_inputs(objects: &[ReachablePackObject]) -> Vec<PackInput<'_>> {
    objects
        .iter()
        .map(|entry| PackInput {
            oid: &entry.oid,
            object: &entry.object,
        })
        .collect()
}

pub fn install_reachable_pack<I>(
    source: &impl ObjectReader,
    destination: &impl RawPackInstaller,
    format: ObjectFormat,
    starts: I,
) -> Result<Option<RawPackInstallResult>>
where
    I: IntoIterator<Item = ObjectId>,
{
    install_reachable_pack_excluding(source, destination, format, starts, &HashSet::new())
}

pub fn install_reachable_pack_excluding<I>(
    source: &impl ObjectReader,
    destination: &impl RawPackInstaller,
    format: ObjectFormat,
    starts: I,
    excluded: &HashSet<ObjectId>,
) -> Result<Option<RawPackInstallResult>>
where
    I: IntoIterator<Item = ObjectId>,
{
    let pack = match build_reachable_pack(source, format, starts, excluded)? {
        Some(pack) => pack,
        None => return Ok(None),
    };
    let mut reader = pack.pack.as_slice();
    destination
        .install_raw_pack_from_reader(&mut reader)
        .map(Some)
}

pub fn build_reachable_pack<R, I>(
    reader: &R,
    format: ObjectFormat,
    starts: I,
    excluded: &HashSet<ObjectId>,
) -> Result<Option<PackWrite>>
where
    R: ObjectReader,
    I: IntoIterator<Item = ObjectId>,
{
    build_reachable_pack_with_reuse_stats(reader, format, starts, excluded)
        .map(|build| build.map(|build| build.pack))
}

/// Pack-reuse counters for one reachable-pack build.
///
/// `verbatim_entries` were copied from existing pack storage without delta
/// search or recompression. `redeltified_entries` went through the ordinary
/// pack writer. `whole_pack` means the output bytes are one self-contained
/// source pack, including its original header and trailer.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ReachablePackReuseStats {
    pub verbatim_entries: u32,
    pub redeltified_entries: u32,
    pub whole_pack: bool,
}

/// A reachable pack together with evidence that its reuse path engaged.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReachablePackBuild {
    pub pack: PackWrite,
    pub reuse: ReachablePackReuseStats,
}

/// A reachable pack written directly to a caller-owned stream, together with
/// its checksum/object-count evidence and retained-entry reuse counters.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReachablePackReuseWrite {
    pub summary: ReachablePackWriteSummary,
    pub reuse: ReachablePackReuseStats,
}

/// [`build_reachable_pack`] with explicit reuse counters.
pub fn build_reachable_pack_with_reuse_stats<R, I>(
    reader: &R,
    format: ObjectFormat,
    starts: I,
    excluded: &HashSet<ObjectId>,
) -> Result<Option<ReachablePackBuild>>
where
    R: ObjectReader,
    I: IntoIterator<Item = ObjectId>,
{
    let objects = collect_reachable_pack_objects_for_write(reader, format, starts, excluded)?;
    match &objects {
        ReachablePackObjectsForWrite::Buffered { objects, .. } if objects.is_empty() => {
            return Ok(None);
        }
        ReachablePackObjectsForWrite::Streaming(objects) if objects.is_empty() => return Ok(None),
        ReachablePackObjectsForWrite::Buffered { .. }
        | ReachablePackObjectsForWrite::Streaming(_) => {}
    }
    build_reachable_pack_objects_with_reuse(reader, format, objects).map(Some)
}

pub fn build_reachable_pack_file<R, I>(
    reader: &R,
    format: ObjectFormat,
    starts: I,
    excluded: &HashSet<ObjectId>,
    pack_path: impl AsRef<Path>,
) -> Result<Option<ReachablePackFile>>
where
    R: ObjectReader,
    I: IntoIterator<Item = ObjectId>,
{
    let pack_path = pack_path.as_ref();
    let parent = pack_path
        .parent()
        .ok_or_else(|| GitError::InvalidPath("prepared pack path has no parent".into()))?;
    fs::create_dir_all(parent)?;
    let temp_path = unique_temp_path(parent).with_extension("pack");
    let result = (|| -> Result<Option<ReachablePackFile>> {
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp_path)?;
        let summary = write_reachable_pack_to_writer(reader, format, starts, excluded, &mut file)?;
        let Some(summary) = summary else {
            return Ok(None);
        };
        file.sync_all()?;
        drop(file);
        fs::rename(&temp_path, pack_path)?;
        sync_directory(parent)?;
        Ok(Some(ReachablePackFile {
            pack_path: pack_path.to_path_buf(),
            pack_size: summary.pack_size,
            checksum: summary.checksum,
            object_count: summary.object_count,
            delta_count: summary.delta_count,
        }))
    })();
    if result.is_err() || matches!(result.as_ref(), Ok(None)) {
        let _ = fs::remove_file(&temp_path);
    }
    result
}

fn sync_directory(path: &Path) -> Result<()> {
    #[cfg(unix)]
    fs::File::open(path)?.sync_all()?;
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

pub fn write_reachable_pack_to_writer<R, I, W>(
    reader: &R,
    format: ObjectFormat,
    starts: I,
    excluded: &HashSet<ObjectId>,
    writer: &mut W,
) -> Result<Option<ReachablePackWriteSummary>>
where
    R: ObjectReader,
    I: IntoIterator<Item = ObjectId>,
    W: Write,
{
    write_reachable_pack_to_writer_with_options_and_cancel(
        reader,
        format,
        starts,
        excluded,
        &PackWriteOptions::new(),
        writer,
        CancelFlag::never(),
    )
}

/// Like [`write_reachable_pack_to_writer`], polling `cancel` on the streaming
/// path and once before a buffered known-ids write.
pub fn write_reachable_pack_to_writer_with_cancel<R, I, W>(
    reader: &R,
    format: ObjectFormat,
    starts: I,
    excluded: &HashSet<ObjectId>,
    writer: &mut W,
    cancel: CancelFlag<'_>,
) -> Result<Option<ReachablePackWriteSummary>>
where
    R: ObjectReader,
    I: IntoIterator<Item = ObjectId>,
    W: Write,
{
    write_reachable_pack_to_writer_with_options_and_cancel(
        reader,
        format,
        starts,
        excluded,
        &PackWriteOptions::new(),
        writer,
        cancel,
    )
}

/// Option-aware and cancel-aware reachable pack streaming.
#[allow(clippy::too_many_arguments)]
pub(crate) fn write_reachable_pack_to_writer_with_options_and_cancel<R, I, W>(
    reader: &R,
    format: ObjectFormat,
    starts: I,
    excluded: &HashSet<ObjectId>,
    options: &PackWriteOptions,
    writer: &mut W,
    cancel: CancelFlag<'_>,
) -> Result<Option<ReachablePackWriteSummary>>
where
    R: ObjectReader,
    I: IntoIterator<Item = ObjectId>,
    W: Write,
{
    write_reachable_pack_to_writer_with_traversal(
        reader,
        format,
        starts,
        excluded,
        options,
        writer,
        cancel,
        ReachablePackTraversal::Natural,
    )
}

/// Reachable pack streaming with the traversal order historically used by
/// repository repacks. Kept crate-private so transfer callers retain their
/// natural root and parent order.
pub(crate) fn write_repack_reachable_pack_to_writer_with_options<R, I, W>(
    reader: &R,
    format: ObjectFormat,
    starts: I,
    excluded: &HashSet<ObjectId>,
    options: &PackWriteOptions,
    writer: &mut W,
) -> Result<Option<ReachablePackWriteSummary>>
where
    R: ObjectReader,
    I: IntoIterator<Item = ObjectId>,
    W: Write,
{
    write_reachable_pack_to_writer_with_traversal(
        reader,
        format,
        starts,
        excluded,
        options,
        writer,
        CancelFlag::never(),
        ReachablePackTraversal::RepackLegacy,
    )
}

#[allow(clippy::too_many_arguments)]
fn write_reachable_pack_to_writer_with_traversal<R, I, W>(
    reader: &R,
    format: ObjectFormat,
    starts: I,
    excluded: &HashSet<ObjectId>,
    options: &PackWriteOptions,
    writer: &mut W,
    cancel: CancelFlag<'_>,
    traversal: ReachablePackTraversal,
) -> Result<Option<ReachablePackWriteSummary>>
where
    R: ObjectReader,
    I: IntoIterator<Item = ObjectId>,
    W: Write,
{
    match collect_reachable_pack_objects_for_write_with_order(
        reader,
        format,
        starts,
        excluded,
        options.reorder,
        traversal,
    )? {
        ReachablePackObjectsForWrite::Buffered {
            objects,
            name_hashes,
        } => {
            if objects.is_empty() {
                return Ok(None);
            }
            cancel.check()?;
            let inputs = pack_inputs(&objects);
            let summary = PackFile::write_packed_with_known_ids_and_options_and_hints_to_writer(
                &inputs,
                format,
                options,
                PackPlanningHints::new().with_name_hashes(&name_hashes),
                writer,
            )?;
            Ok(Some(reachable_pack_write_summary(summary)))
        }
        ReachablePackObjectsForWrite::Streaming(metadata) => {
            if metadata.is_empty() {
                return Ok(None);
            }
            let object_count = u32::try_from(metadata.len())
                .map_err(|_| GitError::InvalidFormat("too many pack objects".into()))?;
            let name_hashes = metadata
                .iter()
                .filter(|meta| meta.name_hash != 0)
                .map(|meta| (meta.oid, meta.name_hash))
                .collect::<HashMap<_, _>>();
            let streaming_options = options.clone().with_reorder(false);
            let summary = PackFile::write_packed_from_source_to_writer_with_hints_and_cancel(
                metadata.iter().map(|meta| meta.oid),
                object_count,
                format,
                &streaming_options,
                PackPlanningHints::new().with_name_hashes(&name_hashes),
                PackWriteLimits::default(),
                |oid| reader.read_object(oid),
                writer,
                cancel,
            )?;
            Ok(Some(reachable_pack_write_summary(summary)))
        }
    }
}

pub fn write_object_id_pack_to_writer<R, I, W>(
    reader: &R,
    format: ObjectFormat,
    selected_objects: I,
    object_count: u32,
    writer: &mut W,
) -> Result<ReachablePackWriteSummary>
where
    R: ObjectReader,
    I: IntoIterator<Item = ObjectId>,
    W: Write,
{
    write_object_id_pack_to_writer_with_cancel(
        reader,
        format,
        selected_objects,
        object_count,
        writer,
        CancelFlag::never(),
    )
}

/// Streaming object-id pack write that polls `cancel` between compression
/// windows via [`PackFile::write_packed_from_source_to_writer_with_cancel`].
pub fn write_object_id_pack_to_writer_with_cancel<R, I, W>(
    reader: &R,
    format: ObjectFormat,
    selected_objects: I,
    object_count: u32,
    writer: &mut W,
    cancel: CancelFlag<'_>,
) -> Result<ReachablePackWriteSummary>
where
    R: ObjectReader,
    I: IntoIterator<Item = ObjectId>,
    W: Write,
{
    let summary = PackFile::write_packed_from_source_to_writer_with_cancel(
        selected_objects,
        object_count,
        format,
        &PackWriteOptions::new(),
        PackWriteLimits::default(),
        |oid| reader.read_object(oid),
        writer,
        cancel,
    )?;
    Ok(reachable_pack_write_summary(summary))
}

fn reachable_pack_write_summary(summary: PackWriteSummary) -> ReachablePackWriteSummary {
    ReachablePackWriteSummary {
        index: summary.index,
        checksum: summary.checksum,
        object_count: summary.entries.len(),
        delta_count: summary.delta_count,
        pack_size: summary.pack_size,
    }
}

pub fn build_and_install_reachable_pack<R, I>(
    source: &R,
    destination: &FileObjectDatabase,
    format: ObjectFormat,
    starts: I,
    excluded: &HashSet<ObjectId>,
    options: RawPackInstallOptions,
) -> Result<Option<PackInstallResult>>
where
    R: ObjectReader,
    I: IntoIterator<Item = ObjectId>,
{
    build_and_install_reachable_pack_filtered(
        source,
        destination,
        format,
        starts,
        excluded,
        options,
        None,
        None,
    )
}

/// A partial-clone object filter applied while building a transfer pack.
///
/// Mirrors the subset of upstream's `list-objects-filter` the in-process local
/// server supports: directly-wanted tips are always packed; the filter only
/// prunes objects reached *through* the traversal (upstream's
/// `filter_blobs_none` runs on traversed blobs, never on wanted tips).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PackObjectFilter {
    /// `blob:none`: omit every blob reached through tree traversal.
    BlobNone,
    /// `blob:limit=<n>`: omit traversed blobs whose body is at least `n` bytes.
    BlobLimit(u64),
    /// `tree:<n>`: keep only trees shallower than `n`, and omit traversed blobs.
    TreeDepth(u32),
    /// `sparse:oid=<blob>`: keep only blobs whose repo path is listed.
    SparsePathSet(Vec<String>),
}

/// How a transfer-pack walk treats objects promised by an incomplete source.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ReachablePackMissingPolicy {
    /// Missing reachable objects are transfer errors.
    #[default]
    RequireComplete,
    /// Omit only objects proven to be promised by the source repository.
    OmitPromised,
}

/// Optional client-owned objects that upload-pack may use as external delta
/// bases while building a thin transfer pack.
///
/// The candidates are object ids from the negotiated have closure. They stay
/// separate from `excluded`: exclusion controls which objects are sent, while
/// this option controls which already-owned objects may participate in delta
/// selection. Keeping those concerns explicit prevents a have from being sent
/// merely so it can act as a base.
#[derive(Debug, Clone, Copy, Default)]
pub struct ReachablePackThinBaseCandidates<'a> {
    pub object_ids: Option<&'a HashSet<ObjectId>>,
}

impl<'a> ReachablePackThinBaseCandidates<'a> {
    pub fn from_object_ids(object_ids: &'a HashSet<ObjectId>) -> Self {
        Self {
            object_ids: Some(object_ids),
        }
    }
}

/// [`build_and_install_reachable_pack`] with an optional partial-clone
/// `filter`. With `Some(BlobNone)`, blobs are dropped from the pack unless
/// they are directly wanted (named in `starts`).
#[allow(clippy::too_many_arguments)]
/// Apply a partial-clone object `filter` to a collected reachable pack in place,
/// dropping the objects the filter omits. Explicitly-`wanted` objects (the tips
/// the client asked for) are always retained even when the filter would drop
/// them. Shared by the in-process fetch pack builders and the upload-pack server.
pub(crate) fn retain_filtered_pack_objects<R>(
    objects: &mut Vec<ReachablePackObject>,
    filter: Option<&PackObjectFilter>,
    wanted: &HashSet<ObjectId>,
    source: &R,
    format: ObjectFormat,
) -> Result<()>
where
    R: ObjectReader,
{
    match filter {
        Some(PackObjectFilter::BlobNone) => {
            objects.retain(|entry| {
                entry.object.object_type != ObjectType::Blob || wanted.contains(&entry.oid)
            });
        }
        Some(PackObjectFilter::BlobLimit(limit)) => {
            let limit = *limit;
            objects.retain(|entry| {
                entry.object.object_type != ObjectType::Blob
                    || wanted.contains(&entry.oid)
                    || (entry.object.body.len() as u64) < limit
            });
        }
        Some(PackObjectFilter::TreeDepth(depth)) => {
            let depth = *depth;
            let tree_depths = collect_tree_filter_depths(source, format, objects)?;
            objects.retain(|entry| {
                if wanted.contains(&entry.oid) {
                    return true;
                }
                match entry.object.object_type {
                    ObjectType::Blob => false,
                    ObjectType::Tree => tree_depths
                        .get(&entry.oid)
                        .is_some_and(|tree_depth| *tree_depth < depth),
                    _ => true,
                }
            });
        }
        Some(PackObjectFilter::SparsePathSet(paths)) => {
            let allowed_blobs = collect_sparse_filter_blobs(source, format, objects, paths)?;
            objects.retain(|entry| {
                entry.object.object_type != ObjectType::Blob
                    || wanted.contains(&entry.oid)
                    || allowed_blobs.contains(&entry.oid)
            });
        }
        None => {}
    }
    Ok(())
}

/// Build a self-contained pack of the objects reachable from `starts` (excluding
/// `excluded`) with a partial-clone `filter` applied, returning the packed bytes
/// without installing them. This is the upload-pack server's counterpart to
/// [`build_reachable_pack`]: it honors `filter blob:none` / `blob:limit=<n>` /
/// `tree:<depth>` requests so a filtered fetch omits the corresponding objects.
pub fn build_reachable_pack_filtered<R, I>(
    reader: &R,
    format: ObjectFormat,
    starts: I,
    excluded: &HashSet<ObjectId>,
    filter: Option<PackObjectFilter>,
) -> Result<Option<PackWrite>>
where
    R: ObjectReader,
    I: IntoIterator<Item = ObjectId>,
{
    build_reachable_pack_filtered_with_reuse_stats(reader, format, starts, excluded, filter)
        .map(|build| build.map(|build| build.pack))
}

/// [`build_reachable_pack_filtered`] with explicit reuse counters.
pub fn build_reachable_pack_filtered_with_reuse_stats<R, I>(
    reader: &R,
    format: ObjectFormat,
    starts: I,
    excluded: &HashSet<ObjectId>,
    filter: Option<PackObjectFilter>,
) -> Result<Option<ReachablePackBuild>>
where
    R: ObjectReader,
    I: IntoIterator<Item = ObjectId>,
{
    let starts: Vec<ObjectId> = starts.into_iter().collect();
    let wanted: HashSet<ObjectId> = starts.iter().copied().collect();
    let mut objects = collect_reachable_pack_objects(reader, format, starts, excluded)?;
    retain_filtered_pack_objects(&mut objects, filter.as_ref(), &wanted, reader, format)?;
    if objects.is_empty() {
        return Ok(None);
    }
    build_reachable_pack_objects_with_reuse(
        reader,
        format,
        ReachablePackObjectsForWrite::Buffered {
            objects,
            name_hashes: HashMap::new(),
        },
    )
    .map(Some)
}

#[derive(Debug)]
struct ValidatedReusablePack {
    pack: Arc<ReusablePack>,
    entries: Vec<ValidatedReusableEntry>,
    oids: HashSet<ObjectId>,
    self_contained: bool,
}

#[derive(Debug, Clone)]
struct ValidatedReusableEntry {
    oid: ObjectId,
    start: u64,
    end: u64,
    payload_start: usize,
    kind: u8,
    base_oid: Option<ObjectId>,
    crc32: u32,
}

#[derive(Debug)]
struct SelectedReusableEntry {
    pack: Arc<ReusablePack>,
    entry: ValidatedReusableEntry,
}

#[derive(Debug)]
struct ReusablePack {
    data: ReusablePackData,
    checksum: ObjectId,
    len: u64,
}

impl ReusablePack {
    fn copy_to(&self, writer: &mut impl Write) -> Result<()> {
        let format = self.checksum.format();
        let trailer_offset = self.len - format.raw_len() as u64;
        let mut digest = StreamingDigest::new(format);
        visit_pack_range(
            &self.data,
            0,
            trailer_offset,
            &mut [0; PACK_COPY_WINDOW_BYTES],
            |chunk| {
                writer.write_all(chunk)?;
                digest.update(chunk);
                Ok(())
            },
        )?;
        let trailer = read_pack_trailer(format, &self.data, trailer_offset)?;
        if trailer != self.checksum || digest.finalize()? != trailer {
            return Err(GitError::InvalidFormat(
                "reused pack checksum changed during copy".into(),
            ));
        }
        writer.write_all(trailer.as_bytes())?;
        Ok(())
    }
}

#[derive(Debug)]
enum ReusablePackData {
    Bytes(Arc<[u8]>),
    Pinned(Arc<PinnedPack>),
}

impl PackReadSource for ReusablePackData {
    fn len(&self) -> io::Result<u64> {
        match self {
            Self::Bytes(bytes) => Ok(bytes.len() as u64),
            Self::Pinned(pack) => pack.len(),
        }
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Bytes(bytes) => SlicePackSource::new(bytes).read_at(offset, buf),
            Self::Pinned(pack) => pack.read_at(offset, buf),
        }
    }
}

const PACK_COPY_WINDOW_BYTES: usize = 16 * 1024;

struct PackRange<'a, S> {
    source: &'a S,
    offset: u64,
    end: u64,
}

impl<S: PackReadSource> Read for PackRange<'_, S> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let wanted = (self.end - self.offset).min(buf.len() as u64) as usize;
        if wanted == 0 {
            return Ok(0);
        }
        let count = self.source.read_at(self.offset, &mut buf[..wanted])?;
        self.offset += count as u64;
        Ok(count)
    }
}

fn visit_pack_range(
    source: &impl PackReadSource,
    start: u64,
    end: u64,
    window: &mut [u8],
    mut visit: impl FnMut(&[u8]) -> Result<()>,
) -> Result<()> {
    let mut range = PackRange {
        source,
        offset: start,
        end,
    };
    while range.offset < end {
        let wanted = (end - range.offset).min(window.len() as u64) as usize;
        range.read_exact(&mut window[..wanted])?;
        visit(&window[..wanted])?;
    }
    Ok(())
}

fn read_pack_header(source: &impl PackReadSource) -> Result<Option<u32>> {
    let mut header = [0; 12];
    PackRange {
        source,
        offset: 0,
        end: 12,
    }
    .read_exact(&mut header)?;
    if &header[..4] != b"PACK" {
        return Ok(None);
    }
    let version = u32_be(&header[4..8]);
    if !matches!(version, 2 | 3) {
        return Err(GitError::Unsupported(format!("pack version {version}")));
    }
    Ok(Some(u32_be(&header[8..])))
}

fn read_pack_checksum(
    format: ObjectFormat,
    source: &impl PackReadSource,
    trailer_offset: u64,
    window: &mut [u8],
) -> Result<(ObjectId, ObjectId)> {
    let expected = read_pack_trailer(format, source, trailer_offset)?;
    let mut digest = StreamingDigest::new(format);
    visit_pack_range(source, 0, trailer_offset, window, |chunk| {
        digest.update(chunk);
        Ok(())
    })?;
    Ok((digest.finalize()?, expected))
}

pub(crate) fn read_pack_trailer(
    format: ObjectFormat,
    source: &impl PackReadSource,
    trailer_offset: u64,
) -> Result<ObjectId> {
    let mut trailer = [0; 32];
    let trailer = &mut trailer[..format.raw_len()];
    PackRange {
        source,
        offset: trailer_offset,
        end: trailer_offset + format.raw_len() as u64,
    }
    .read_exact(trailer)?;
    ObjectId::from_raw(format, trailer)
}

fn build_reachable_pack_objects_with_reuse<R: ObjectReader>(
    reader: &R,
    format: ObjectFormat,
    objects: ReachablePackObjectsForWrite,
) -> Result<ReachablePackBuild> {
    let selected: HashSet<ObjectId> = match &objects {
        ReachablePackObjectsForWrite::Buffered { objects, .. } => {
            objects.iter().map(|entry| entry.oid).collect()
        }
        ReachablePackObjectsForWrite::Streaming(objects) => {
            objects.iter().map(|entry| entry.oid).collect()
        }
    };
    let validated = validate_reusable_packs(reader, format, &selected)?;

    // Degenerate pack-reuse case: the selected closure is exactly one
    // self-contained source pack. Preserve the complete byte stream, including
    // OFS_DELTA distances, header, and checksum.
    for candidate in &validated {
        if candidate.self_contained && candidate.oids == selected {
            let entries = candidate
                .entries
                .iter()
                .map(|entry| PackIndexEntry {
                    oid: entry.oid,
                    crc32: entry.crc32,
                    offset: entry.start,
                })
                .collect::<Vec<_>>();
            let index = PackIndex::write_v2(format, &entries, &candidate.pack.checksum)?;
            let delta_count = candidate
                .entries
                .iter()
                .filter(|entry| matches!(entry.kind, 6 | 7))
                .count() as u32;
            let reuse = ReachablePackReuseStats {
                verbatim_entries: entries.len() as u32,
                redeltified_entries: 0,
                whole_pack: true,
            };
            trace_reachable_pack_reuse(reuse);
            return Ok(ReachablePackBuild {
                pack: PackWrite {
                    pack: {
                        let mut pack = Vec::new();
                        candidate.pack.copy_to(&mut pack)?;
                        pack
                    },
                    index,
                    checksum: candidate.pack.checksum,
                    entries,
                    delta_count,
                },
                reuse,
            });
        }
    }

    // General case: reuse every selected entry whose immediate delta base is
    // selected too. REF_DELTA entries and non-deltas stay byte-for-byte intact.
    // OFS_DELTA entries retain their size header, compressed delta program, and
    // chain, but their location-dependent base header is changed to REF_DELTA.
    let mut reused_oids = HashSet::new();
    let mut reused_entries = Vec::new();
    for candidate in validated {
        for entry in candidate.entries {
            if !selected.contains(&entry.oid)
                || entry
                    .base_oid
                    .is_some_and(|base_oid| !selected.contains(&base_oid))
                || !reused_oids.insert(entry.oid)
            {
                continue;
            }
            reused_entries.push(SelectedReusableEntry {
                pack: Arc::clone(&candidate.pack),
                entry,
            });
        }
    }

    let fresh_oids = match &objects {
        ReachablePackObjectsForWrite::Buffered { objects, .. } => objects
            .iter()
            .filter_map(|entry| (!reused_oids.contains(&entry.oid)).then_some(entry.oid))
            .collect::<Vec<_>>(),
        ReachablePackObjectsForWrite::Streaming(objects) => objects
            .iter()
            .filter_map(|entry| (!reused_oids.contains(&entry.oid)).then_some(entry.oid))
            .collect::<Vec<_>>(),
    };
    let fresh_pack = if fresh_oids.is_empty() {
        None
    } else {
        match &objects {
            ReachablePackObjectsForWrite::Buffered {
                objects,
                name_hashes,
            } => {
                let inputs = objects
                    .iter()
                    .filter(|entry| !reused_oids.contains(&entry.oid))
                    .map(|entry| PackInput {
                        oid: &entry.oid,
                        object: &entry.object,
                    })
                    .collect::<Vec<_>>();
                Some(PackFile::write_packed_with_known_ids_and_options_and_hints(
                    &inputs,
                    format,
                    &PackWriteOptions::new(),
                    PackPlanningHints::new().with_name_hashes(name_hashes),
                )?)
            }
            ReachablePackObjectsForWrite::Streaming(_) => {
                let mut pack = Vec::new();
                let object_count = u32::try_from(fresh_oids.len())
                    .map_err(|_| GitError::InvalidFormat("too many pack objects".into()))?;
                let summary = PackFile::write_packed_from_source_to_writer(
                    fresh_oids.iter().copied(),
                    object_count,
                    format,
                    &PackWriteOptions::new(),
                    PackWriteLimits::default(),
                    |oid| reader.read_object(oid),
                    &mut pack,
                )?;
                Some(PackWrite {
                    pack,
                    index: summary.index,
                    checksum: summary.checksum,
                    entries: summary.entries,
                    delta_count: summary.delta_count,
                })
            }
        }
    };
    let pack = assemble_generated_and_reused_entries(format, fresh_pack, &reused_entries)?;
    let reuse = ReachablePackReuseStats {
        verbatim_entries: u32::try_from(reused_entries.len())
            .map_err(|_| GitError::InvalidFormat("too many reusable pack entries".into()))?,
        redeltified_entries: u32::try_from(fresh_oids.len())
            .map_err(|_| GitError::InvalidFormat("too many generated pack entries".into()))?,
        whole_pack: false,
    };
    trace_reachable_pack_reuse(reuse);
    Ok(ReachablePackBuild { pack, reuse })
}

/// Write a reachable pack directly to `writer` while preserving retained-pack
/// entries. Large walks retain object metadata rather than every decoded body;
/// fresh objects are compressed through the pack writer's bounded window, and
/// reused entries are copied to the destination as they are selected.
pub fn write_reachable_pack_with_reuse_stats_to_writer<R, I, W>(
    reader: &R,
    format: ObjectFormat,
    starts: I,
    excluded: &HashSet<ObjectId>,
    writer: &mut W,
) -> Result<Option<ReachablePackReuseWrite>>
where
    R: ObjectReader,
    I: IntoIterator<Item = ObjectId>,
    W: Write,
{
    let objects = collect_reachable_pack_objects_for_write(reader, format, starts, excluded)?;
    let selected: HashSet<ObjectId> = match &objects {
        ReachablePackObjectsForWrite::Buffered { objects, .. } => {
            objects.iter().map(|entry| entry.oid).collect()
        }
        ReachablePackObjectsForWrite::Streaming(objects) => {
            objects.iter().map(|entry| entry.oid).collect()
        }
    };
    if selected.is_empty() {
        return Ok(None);
    }

    let validated = validate_reusable_packs(reader, format, &selected)?;

    for candidate in &validated {
        if candidate.self_contained && candidate.oids == selected {
            candidate.pack.copy_to(writer)?;
            let entries = candidate
                .entries
                .iter()
                .map(|entry| PackIndexEntry {
                    oid: entry.oid,
                    crc32: entry.crc32,
                    offset: entry.start,
                })
                .collect::<Vec<_>>();
            let index = PackIndex::write_v2(format, &entries, &candidate.pack.checksum)?;
            let delta_count = candidate
                .entries
                .iter()
                .filter(|entry| matches!(entry.kind, 6 | 7))
                .count() as u32;
            let reuse = ReachablePackReuseStats {
                verbatim_entries: entries.len() as u32,
                redeltified_entries: 0,
                whole_pack: true,
            };
            trace_reachable_pack_reuse(reuse);
            return Ok(Some(ReachablePackReuseWrite {
                summary: ReachablePackWriteSummary {
                    index,
                    checksum: candidate.pack.checksum,
                    object_count: entries.len(),
                    delta_count,
                    pack_size: candidate.pack.len,
                },
                reuse,
            }));
        }
    }

    let mut reused_oids = HashSet::new();
    let mut reused_entries = Vec::new();
    for candidate in validated {
        for entry in candidate.entries {
            if !selected.contains(&entry.oid)
                || entry
                    .base_oid
                    .is_some_and(|base_oid| !selected.contains(&base_oid))
                || !reused_oids.insert(entry.oid)
            {
                continue;
            }
            reused_entries.push(SelectedReusableEntry {
                pack: Arc::clone(&candidate.pack),
                entry,
            });
        }
    }

    let fresh_oids = match &objects {
        ReachablePackObjectsForWrite::Buffered { objects, .. } => objects
            .iter()
            .filter_map(|entry| (!reused_oids.contains(&entry.oid)).then_some(entry.oid))
            .collect::<Vec<_>>(),
        ReachablePackObjectsForWrite::Streaming(objects) => objects
            .iter()
            .filter_map(|entry| (!reused_oids.contains(&entry.oid)).then_some(entry.oid))
            .collect::<Vec<_>>(),
    };
    let object_count = fresh_oids
        .len()
        .checked_add(reused_entries.len())
        .ok_or_else(|| GitError::InvalidFormat("too many pack objects".into()))?;
    let declared_count = u32::try_from(object_count)
        .map_err(|_| GitError::InvalidFormat("too many pack objects".into()))?;

    let mut output = ReachablePackDigestWriter::new(writer, format);
    output.write_pack_bytes(b"PACK")?;
    output.write_pack_bytes(&2u32.to_be_bytes())?;
    output.write_pack_bytes(&declared_count.to_be_bytes())?;

    let mut entries = Vec::with_capacity(object_count);
    let mut delta_count = 0u32;
    if !fresh_oids.is_empty() {
        let mut fresh_body = GeneratedPackBodyWriter::new(&mut output, format.raw_len());
        let fresh_count = u32::try_from(fresh_oids.len())
            .map_err(|_| GitError::InvalidFormat("too many pack objects".into()))?;
        let fresh = PackFile::write_packed_from_source_to_writer(
            fresh_oids.iter().copied(),
            fresh_count,
            format,
            &PackWriteOptions::new(),
            PackWriteLimits::default(),
            |oid| reader.read_object(oid),
            &mut fresh_body,
        )?;
        fresh_body.finish(&fresh.checksum, fresh_oids.len())?;
        delta_count = fresh.delta_count;
        entries.extend(fresh.entries);
    }

    let mut window = [0; PACK_COPY_WINDOW_BYTES];
    for reused in &reused_entries {
        let offset = output.position();
        let source = &reused.pack.data;
        let crc32 = write_selected_reusable_entry(source, &reused.entry, &mut window, |chunk| {
            output.write_pack_bytes(chunk)
        })?;
        entries.push(PackIndexEntry {
            oid: reused.entry.oid,
            crc32,
            offset,
        });
        if matches!(reused.entry.kind, 6 | 7) {
            delta_count = delta_count
                .checked_add(1)
                .ok_or_else(|| GitError::InvalidFormat("too many pack deltas".into()))?;
        }
    }

    let (checksum, pack_size) = output.finish()?;
    let index = PackIndex::write_v2(format, &entries, &checksum)?;
    let reuse = ReachablePackReuseStats {
        verbatim_entries: u32::try_from(reused_entries.len())
            .map_err(|_| GitError::InvalidFormat("too many reusable pack entries".into()))?,
        redeltified_entries: u32::try_from(fresh_oids.len())
            .map_err(|_| GitError::InvalidFormat("too many generated pack entries".into()))?,
        whole_pack: false,
    };
    trace_reachable_pack_reuse(reuse);
    Ok(Some(ReachablePackReuseWrite {
        summary: ReachablePackWriteSummary {
            index,
            checksum,
            object_count,
            delta_count,
            pack_size,
        },
        reuse,
    }))
}

fn validate_reusable_packs(
    reader: &impl ObjectReader,
    format: ObjectFormat,
    selected: &HashSet<ObjectId>,
) -> Result<Vec<ValidatedReusablePack>> {
    let mut validated = Vec::new();
    if let Some(db) = reader.as_file_object_database() {
        for (pack, index) in db.reusable_pinned_packs(selected)? {
            if let Some(candidate) = validate_reusable_pack_candidate(
                format,
                ReusablePackData::Pinned(pack),
                index.entries,
                index.pack_checksum,
                index.version != 1,
            )? {
                validated.push(candidate);
            }
        }
        return Ok(validated);
    }
    // Generic ObjectReaders can still supply the published candidate shape.
    // A legacy path hint is loaded once with its sidecars before validation.
    let mut packs = HashMap::new();
    for candidate in reader.reusable_pack_candidates(selected)? {
        let mut entries = candidate.entries;
        let all_zero = entries.iter().all(|entry| entry.crc32 == 0);
        let (data, has_crcs) = if let Some(path) = candidate.pack_path {
            let pack = packs
                .entry(path)
                .or_insert_with_key(|path| load_reuse_candidate(path, format).ok());
            let Some(pack) = pack else { continue };
            let has_v1_sidecar = all_zero
                && pack.index().is_some_and(|index| index.version == 1)
                && pack
                    .index_bytes()
                    .and_then(|bytes| PackIndex::parse(bytes, format).ok())
                    .is_some_and(|index| {
                        index.pack_checksum == candidate.pack_checksum
                            && index.entries.len() == entries.len()
                            && entries
                                .iter()
                                .all(|entry| index.find(&entry.oid) == Some(entry))
                    });
            (ReusablePackData::Pinned(Arc::clone(pack)), !has_v1_sidecar)
        } else {
            // The public candidate has no index version. All-zero entries may
            // come from v1, so establish CRCs by verifying the indexed objects
            // and their offsets against the bytes, including any external base.
            if all_zero {
                let Ok(index) =
                    PackIndex::write_v2_for_pack_with_base(&candidate.pack, format, |oid| {
                        match reader.read_object(oid) {
                            Ok(object) => Ok(Some(Arc::unwrap_or_clone(object))),
                            Err(GitError::NotFound(_)) => Ok(None),
                            Err(error) => Err(error),
                        }
                    })
                else {
                    continue;
                };
                entries.sort_unstable_by_key(|entry| entry.offset);
                if entries.len() != index.entries.len()
                    || entries.iter().zip(&index.entries).any(|(claimed, actual)| {
                        claimed.offset != actual.offset || claimed.oid != actual.oid
                    })
                {
                    continue;
                }
                entries = index.entries;
            }
            (ReusablePackData::Bytes(candidate.pack), true)
        };
        if let Some(candidate) = validate_reusable_pack_candidate(
            format,
            data,
            entries,
            candidate.pack_checksum,
            has_crcs,
        )? {
            validated.push(candidate);
        }
    }
    Ok(validated)
}

fn validate_reusable_pack_candidate(
    format: ObjectFormat,
    pack: ReusablePackData,
    mut by_offset: Vec<PackIndexEntry>,
    checksum: ObjectId,
    has_index_crcs: bool,
) -> Result<Option<ValidatedReusablePack>> {
    let pack_len = pack.len()?;
    let hash_len = format.raw_len() as u64;
    if pack_len < 12 + hash_len || checksum.format() != format {
        return Ok(None);
    }
    let Ok(Some(declared_count)) = read_pack_header(&pack) else {
        return Ok(None);
    };
    if declared_count as usize != by_offset.len() {
        return Ok(None);
    }
    let trailer_offset = pack_len - hash_len;
    let mut window = [0; PACK_COPY_WINDOW_BYTES];
    let (actual, trailer) = read_pack_checksum(format, &pack, trailer_offset, &mut window)?;
    if actual != trailer || trailer != checksum {
        return Ok(None);
    }

    // V1 sidecars lack CRCs. Establish the baseline from the verified bytes.
    by_offset.sort_by_key(|entry| entry.offset);
    let mut oids = HashSet::with_capacity(by_offset.len());
    let mut offset_oids = HashMap::with_capacity(by_offset.len());
    for entry in &by_offset {
        if entry.oid.format() != format
            || !oids.insert(entry.oid)
            || offset_oids.insert(entry.offset, entry.oid).is_some()
        {
            return Ok(None);
        }
    }

    let mut entries = Vec::with_capacity(by_offset.len());
    for (idx, index_entry) in by_offset.iter().enumerate() {
        let start = index_entry.offset;
        let end = by_offset
            .get(idx + 1)
            .map_or(trailer_offset, |next| next.offset);
        if start < 12 || start >= end || end > trailer_offset {
            return Ok(None);
        }
        let mut crc = crc32fast::Hasher::new();
        let mut parsed = None;
        let mut first = true;
        visit_pack_range(&pack, start, end, &mut window, |chunk| {
            if first {
                parsed = reusable_entry_header(format, chunk, start, &offset_oids)?;
                first = false;
            }
            crc.update(chunk);
            Ok(())
        })?;
        let Some((kind, payload_start, base_oid)) = parsed else {
            return Ok(None);
        };
        let crc32 = crc.finalize();
        if has_index_crcs && crc32 != index_entry.crc32 {
            return Ok(None);
        }
        entries.push(ValidatedReusableEntry {
            oid: index_entry.oid,
            start,
            end,
            payload_start,
            kind,
            base_oid,
            crc32,
        });
    }
    let self_contained = entries.iter().all(|entry| {
        entry
            .base_oid
            .is_none_or(|base_oid| oids.contains(&base_oid))
    });
    Ok(Some(ValidatedReusablePack {
        pack: Arc::new(ReusablePack {
            data: pack,
            checksum: trailer,
            len: pack_len,
        }),
        entries,
        oids,
        self_contained,
    }))
}

fn reusable_entry_header(
    format: ObjectFormat,
    raw: &[u8],
    entry_offset: u64,
    offset_oids: &HashMap<u64, ObjectId>,
) -> Result<Option<(u8, usize, Option<ObjectId>)>> {
    let Some(first) = raw.first().copied() else {
        return Ok(None);
    };
    let kind = (first >> 4) & 0x07;
    if !matches!(kind, 1 | 2 | 3 | 4 | 6 | 7) {
        return Ok(None);
    }
    let mut cursor = 1usize;
    let mut byte = first;
    while byte & 0x80 != 0 {
        let Some(next) = raw.get(cursor).copied() else {
            return Ok(None);
        };
        cursor += 1;
        byte = next;
    }
    let base_oid = match kind {
        6 => {
            let Some(first_offset) = raw.get(cursor).copied() else {
                return Ok(None);
            };
            cursor += 1;
            let mut byte = first_offset;
            let mut relative = u64::from(byte & 0x7f);
            while byte & 0x80 != 0 {
                let Some(next) = raw.get(cursor).copied() else {
                    return Ok(None);
                };
                cursor += 1;
                byte = next;
                let Some(next_relative) = relative
                    .checked_add(1)
                    .and_then(|value| value.checked_shl(7))
                    .and_then(|value| value.checked_add(u64::from(byte & 0x7f)))
                else {
                    return Ok(None);
                };
                relative = next_relative;
            }
            let Some(base_offset) = entry_offset.checked_sub(relative) else {
                return Ok(None);
            };
            let Some(base_oid) = offset_oids.get(&base_offset).copied() else {
                return Ok(None);
            };
            Some(base_oid)
        }
        7 => {
            let end = match cursor.checked_add(format.raw_len()) {
                Some(end) if end <= raw.len() => end,
                _ => return Ok(None),
            };
            let base_oid = ObjectId::from_raw(format, &raw[cursor..end])?;
            cursor = end;
            Some(base_oid)
        }
        _ => None,
    };
    if cursor >= raw.len() {
        return Ok(None);
    }
    Ok(Some((kind, cursor, base_oid)))
}

fn assemble_generated_and_reused_entries(
    format: ObjectFormat,
    fresh: Option<PackWrite>,
    reused: &[SelectedReusableEntry],
) -> Result<PackWrite> {
    let fresh_count = fresh.as_ref().map_or(0usize, |pack| pack.entries.len());
    let total = fresh_count
        .checked_add(reused.len())
        .and_then(|count| u32::try_from(count).ok())
        .ok_or_else(|| GitError::InvalidFormat("too many pack objects".into()))?;
    let mut out = Vec::new();
    out.extend_from_slice(b"PACK");
    out.extend_from_slice(&2u32.to_be_bytes());
    out.extend_from_slice(&total.to_be_bytes());

    let mut entries = Vec::with_capacity(total as usize);
    let mut delta_count = 0u32;
    if let Some(fresh) = fresh {
        let hash_len = format.raw_len();
        if fresh.pack.len() < 12 + hash_len || &fresh.pack[..4] != b"PACK" {
            return Err(GitError::InvalidFormat(
                "generated pack is not reusable".into(),
            ));
        }
        out.extend_from_slice(&fresh.pack[12..fresh.pack.len() - hash_len]);
        delta_count = fresh.delta_count;
        entries.extend(fresh.entries);
    }

    let mut window = [0; PACK_COPY_WINDOW_BYTES];
    for reused in reused {
        let offset = out.len() as u64;
        let source = &reused.pack.data;
        let crc32 = write_selected_reusable_entry(source, &reused.entry, &mut window, |chunk| {
            out.extend_from_slice(chunk);
            Ok(())
        })?;
        entries.push(PackIndexEntry {
            oid: reused.entry.oid,
            crc32,
            offset,
        });
        if matches!(reused.entry.kind, 6 | 7) {
            delta_count = delta_count
                .checked_add(1)
                .ok_or_else(|| GitError::InvalidFormat("too many pack deltas".into()))?;
        }
    }

    let checksum = sley_core::digest_bytes(format, &out)?;
    out.extend_from_slice(checksum.as_bytes());
    let index = PackIndex::write_v2(format, &entries, &checksum)?;
    Ok(PackWrite {
        pack: out,
        index,
        checksum,
        entries,
        delta_count,
    })
}

pub(crate) fn copy_pack_source(pack: &PinnedPack, len: u64, writer: &mut impl Write) -> Result<()> {
    let mut window = [0; PACK_COPY_WINDOW_BYTES];
    visit_pack_range(pack, 0, len, &mut window, |chunk| {
        writer.write_all(chunk)?;
        Ok(())
    })
}

fn write_selected_reusable_entry(
    source: &ReusablePackData,
    entry: &ValidatedReusableEntry,
    window: &mut [u8],
    mut write: impl FnMut(&[u8]) -> Result<()>,
) -> Result<u32> {
    let crc_error =
        || GitError::InvalidFormat(format!("reused pack entry {} CRC32 changed", entry.oid));
    let mut original_crc = crc32fast::Hasher::new();
    visit_pack_range(source, entry.start, entry.end, window, |chunk| {
        original_crc.update(chunk);
        Ok(())
    })?;
    if original_crc.finalize() != entry.crc32 {
        return Err(crc_error());
    }

    // The verified descriptor survives rename-replacement. Also check the
    // bytes actually copied in case the already-open inode was modified.
    let mut original_crc = crc32fast::Hasher::new();
    let mut output_crc = crc32fast::Hasher::new();
    let mut start = entry.start;
    let mut emit = |bytes: &[u8]| {
        output_crc.update(bytes);
        write(bytes)
    };
    if entry.kind == 6 {
        let base_oid = entry
            .base_oid
            .ok_or_else(|| GitError::InvalidFormat("reused ofs-delta has no base oid".into()))?;
        let end = start + entry.payload_start as u64;
        let header = &mut window[..entry.payload_start];
        PackRange {
            source,
            offset: start,
            end,
        }
        .read_exact(header)?;
        original_crc.update(header);
        let header_end = header
            .iter()
            .position(|byte| byte & 0x80 == 0)
            .ok_or_else(|| {
                GitError::InvalidFormat("truncated reused ofs-delta entry header".into())
            })?
            + 1;
        header[0] = (header[0] & 0x8f) | (7 << 4);
        emit(&header[..header_end])?;
        emit(base_oid.as_bytes())?;
        start = end;
    }
    visit_pack_range(source, start, entry.end, window, |chunk| {
        original_crc.update(chunk);
        emit(chunk)
    })?;
    if original_crc.finalize() != entry.crc32 {
        return Err(crc_error());
    }
    Ok(output_crc.finalize())
}

struct ReachablePackDigestWriter<'a, W> {
    writer: &'a mut W,
    digest: StreamingDigest,
    position: u64,
}

impl<'a, W: Write> ReachablePackDigestWriter<'a, W> {
    fn new(writer: &'a mut W, format: ObjectFormat) -> Self {
        Self {
            writer,
            digest: StreamingDigest::new(format),
            position: 0,
        }
    }

    fn position(&self) -> u64 {
        self.position
    }

    fn write_pack_bytes(&mut self, bytes: &[u8]) -> Result<()> {
        self.writer.write_all(bytes)?;
        self.digest.update(bytes);
        self.position = self
            .position
            .checked_add(bytes.len() as u64)
            .ok_or_else(|| GitError::InvalidFormat("pack offset overflow".into()))?;
        Ok(())
    }

    fn finish(mut self) -> Result<(ObjectId, u64)> {
        let checksum = self.digest.finalize()?;
        self.writer.write_all(checksum.as_bytes())?;
        self.position = self
            .position
            .checked_add(checksum.as_bytes().len() as u64)
            .ok_or_else(|| GitError::InvalidFormat("pack offset overflow".into()))?;
        Ok((checksum, self.position))
    }
}

/// Strip a generated pack's header and trailer while forwarding its entry
/// bytes into the combined output digest. `pending_trailer` never exceeds one
/// object-id, so large compressed payload writes are not duplicated.
struct GeneratedPackBodyWriter<'a, 'b, W> {
    output: &'a mut ReachablePackDigestWriter<'b, W>,
    prefix: Vec<u8>,
    pending_trailer: Vec<u8>,
    hash_len: usize,
}

impl<'a, 'b, W: Write> GeneratedPackBodyWriter<'a, 'b, W> {
    fn new(output: &'a mut ReachablePackDigestWriter<'b, W>, hash_len: usize) -> Self {
        Self {
            output,
            prefix: Vec::with_capacity(12),
            pending_trailer: Vec::with_capacity(hash_len),
            hash_len,
        }
    }

    fn finish(self, checksum: &ObjectId, object_count: usize) -> Result<()> {
        if self.prefix.len() != 12 || &self.prefix[..4] != b"PACK" {
            return Err(GitError::InvalidFormat(
                "generated pack is missing its header".into(),
            ));
        }
        let declared_count = u32::from_be_bytes([
            self.prefix[8],
            self.prefix[9],
            self.prefix[10],
            self.prefix[11],
        ]);
        if declared_count as usize != object_count {
            return Err(GitError::InvalidFormat(format!(
                "generated pack declared {declared_count} objects, expected {object_count}"
            )));
        }
        if self.pending_trailer.as_slice() != checksum.as_bytes() {
            return Err(GitError::InvalidFormat(
                "generated pack checksum trailer mismatch".into(),
            ));
        }
        Ok(())
    }

    fn forward_body(&mut self, mut bytes: &[u8]) -> Result<()> {
        if self.pending_trailer.len() < self.hash_len {
            let fill = (self.hash_len - self.pending_trailer.len()).min(bytes.len());
            self.pending_trailer.extend_from_slice(&bytes[..fill]);
            bytes = &bytes[fill..];
        }
        if bytes.is_empty() {
            return Ok(());
        }

        if bytes.len() >= self.hash_len {
            self.output.write_pack_bytes(&self.pending_trailer)?;
            let body_len = bytes.len() - self.hash_len;
            self.output.write_pack_bytes(&bytes[..body_len])?;
            self.pending_trailer.clear();
            self.pending_trailer.extend_from_slice(&bytes[body_len..]);
            return Ok(());
        }

        self.output
            .write_pack_bytes(&self.pending_trailer[..bytes.len()])?;
        self.pending_trailer.copy_within(bytes.len().., 0);
        let retained = self.hash_len - bytes.len();
        self.pending_trailer.truncate(retained);
        self.pending_trailer.extend_from_slice(bytes);
        Ok(())
    }
}

impl<W: Write> Write for GeneratedPackBodyWriter<'_, '_, W> {
    fn write(&mut self, mut bytes: &[u8]) -> io::Result<usize> {
        let input_len = bytes.len();
        if self.prefix.len() < 12 {
            let fill = (12 - self.prefix.len()).min(bytes.len());
            self.prefix.extend_from_slice(&bytes[..fill]);
            bytes = &bytes[fill..];
        }
        self.forward_body(bytes)
            .map_err(|err| io::Error::other(err.to_string()))?;
        Ok(input_len)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.output
            .writer
            .flush()
            .map_err(|err| io::Error::other(err.to_string()))
    }
}

fn trace_reachable_pack_reuse(stats: ReachablePackReuseStats) {
    sley_core::trace2::data(
        "pack-objects",
        "verbatim-entries",
        u64::from(stats.verbatim_entries),
    );
    sley_core::trace2::data(
        "pack-objects",
        "redeltified-entries",
        u64::from(stats.redeltified_entries),
    );
    sley_core::trace2::data(
        "pack-objects",
        "whole-pack-reused",
        u64::from(stats.whole_pack),
    );
}

// Keep the public call shape aligned with the unfiltered installer while the
// two filter inputs remain independent policy knobs.
#[allow(clippy::too_many_arguments)]
pub fn build_and_install_reachable_pack_filtered<R, I>(
    source: &R,
    destination: &FileObjectDatabase,
    format: ObjectFormat,
    starts: I,
    excluded: &HashSet<ObjectId>,
    options: RawPackInstallOptions,
    filter: Option<PackObjectFilter>,
    unpack_limit: Option<usize>,
) -> Result<Option<PackInstallResult>>
where
    R: ObjectReader,
    I: IntoIterator<Item = ObjectId>,
{
    build_and_install_reachable_pack_filtered_with_missing_policy(
        source,
        destination,
        format,
        starts,
        excluded,
        options,
        filter,
        unpack_limit,
        ReachablePackMissingPolicy::RequireComplete,
    )
}

/// Build and install a filtered transfer pack with an explicit promised-object
/// policy. The omission mode is reserved for a server whose client accepted a
/// protocol-v2 `promisor-remote` advertisement.
#[allow(clippy::too_many_arguments)]
pub fn build_and_install_reachable_pack_filtered_with_missing_policy<R, I>(
    source: &R,
    destination: &FileObjectDatabase,
    format: ObjectFormat,
    starts: I,
    excluded: &HashSet<ObjectId>,
    options: RawPackInstallOptions,
    filter: Option<PackObjectFilter>,
    unpack_limit: Option<usize>,
    missing_policy: ReachablePackMissingPolicy,
) -> Result<Option<PackInstallResult>>
where
    R: ObjectReader,
    I: IntoIterator<Item = ObjectId>,
{
    build_and_install_reachable_pack_filtered_with_thin_bases(
        source,
        destination,
        format,
        starts,
        excluded,
        options,
        filter,
        unpack_limit,
        missing_policy,
        ReachablePackThinBaseCandidates::default(),
    )
    .map(|outcome| outcome.install)
}

/// Result of one reachable transfer installation. `object_count` describes
/// equal work independently of storage policy: it is retained when a small
/// transfer is unpacked into loose objects and `install` is therefore `None`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReachablePackInstallOutcome {
    /// Installed pack metadata, or `None` when the transfer was empty or was
    /// exploded into loose objects by `unpack_limit`.
    pub install: Option<PackInstallResult>,
    /// Number of objects selected and written by this transfer.
    pub object_count: usize,
    /// Number of selected objects eligible for Git's delta-compression search.
    /// Git excludes objects smaller than 50 bytes before displaying its
    /// `Compressing objects` phase; the Sley writer applies the same threshold.
    pub compression_count: usize,
    /// Number of deltified objects written into the generated transfer pack.
    /// This remains available when the receiving side subsequently explodes a
    /// small transfer into loose objects.
    pub delta_count: u32,
}

/// Build and install a filtered transfer pack, optionally considering objects
/// from the client's negotiated have closure as external thin-pack bases.
/// Candidate selection is bounded per object type and deterministic so a large
/// client repository cannot turn delta planning into an unbounded comparison.
#[allow(clippy::too_many_arguments)]
pub fn build_and_install_reachable_pack_filtered_with_thin_bases<R, I>(
    source: &R,
    destination: &FileObjectDatabase,
    format: ObjectFormat,
    starts: I,
    excluded: &HashSet<ObjectId>,
    options: RawPackInstallOptions,
    filter: Option<PackObjectFilter>,
    unpack_limit: Option<usize>,
    missing_policy: ReachablePackMissingPolicy,
    thin_base_candidates: ReachablePackThinBaseCandidates<'_>,
) -> Result<ReachablePackInstallOutcome>
where
    R: ObjectReader,
    I: IntoIterator<Item = ObjectId>,
{
    let starts: Vec<ObjectId> = starts.into_iter().collect();
    let wanted: HashSet<ObjectId> = starts.iter().copied().collect();
    let mut objects = match missing_policy {
        ReachablePackMissingPolicy::RequireComplete => {
            collect_reachable_pack_objects(source, format, starts, excluded)?
        }
        ReachablePackMissingPolicy::OmitPromised => {
            collect_reachable_pack_objects_tolerating_promised_missing(
                source, format, starts, excluded,
            )?
        }
    };
    retain_filtered_pack_objects(&mut objects, filter.as_ref(), &wanted, source, format)?;
    let object_count = objects.len();
    let compression_count = objects
        .iter()
        .filter(|entry| entry.object.body.len() >= 50)
        .count();
    if objects.is_empty() {
        return Ok(ReachablePackInstallOutcome {
            install: None,
            object_count,
            compression_count,
            delta_count: 0,
        });
    }
    // upload-pack always prepares the transfer pack. `unpack_limit` is a
    // client-side storage choice made after receiving its header; retain the
    // server's real delta/compression work and counts even when the destination
    // ultimately explodes the transfer into loose objects.
    let unpack_loose = unpack_limit.is_some_and(|limit| objects.len() < limit);
    let inputs = pack_inputs(&objects);
    let (thin_bases, preferred_thin_bases) =
        select_reachable_pack_thin_bases(source, &objects, thin_base_candidates.object_ids)?;
    let pack_dir = destination.objects_dir.join("pack");
    fs::create_dir_all(&pack_dir)?;
    let temp_pack_path = unique_temp_path(&pack_dir);
    let result = (|| -> Result<(Option<PackInstallResult>, u32)> {
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp_pack_path)?;
        let pack_options = PackWriteOptions::new()
            .with_thin_bases(thin_bases)
            .with_preferred_thin_bases(preferred_thin_bases);
        let summary = PackFile::write_packed_with_known_ids_to_writer(
            &inputs,
            format,
            &pack_options,
            &mut file,
        )?;
        file.flush()?;
        file.sync_all()?;
        drop(file);
        trace_packfile_path(&temp_pack_path)?;
        let delta_count = summary.delta_count;
        if unpack_loose {
            for entry in &objects {
                destination.loose().write_object((*entry.object).clone())?;
            }
            fs::remove_file(&temp_pack_path)?;
            return Ok((None, delta_count));
        }
        destination
            .install_pack_file_from_temp(
                &temp_pack_path,
                summary.checksum,
                &summary.index,
                summary.entries.iter().map(|entry| entry.oid).collect(),
                options,
            )
            .map(|install| (Some(install), delta_count))
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temp_pack_path);
    }
    result.map(|(install, delta_count)| ReachablePackInstallOutcome {
        install,
        object_count,
        compression_count,
        delta_count,
    })
}

/// Select only bases of deltas already stored by the source. This performs one
/// metadata lookup per object being sent and never decodes the complete client
/// have closure. Base bodies are decoded once per distinct reusable base.
fn select_reachable_pack_thin_bases<R: ObjectReader>(
    source: &R,
    objects: &[ReachablePackObject],
    candidate_ids: Option<&HashSet<ObjectId>>,
) -> Result<(
    HashMap<ObjectId, EncodedObject>,
    HashMap<ObjectId, ObjectId>,
)> {
    let Some(candidate_ids) = candidate_ids else {
        return Ok((HashMap::new(), HashMap::new()));
    };
    if candidate_ids.is_empty() || objects.is_empty() {
        return Ok((HashMap::new(), HashMap::new()));
    }

    let mut bases = HashMap::new();
    let mut preferred = HashMap::new();
    for entry in objects {
        let Some(base_oid) = source.reusable_delta_base(&entry.oid)? else {
            continue;
        };
        if !candidate_ids.contains(&base_oid) {
            continue;
        }
        if let std::collections::hash_map::Entry::Vacant(slot) = bases.entry(base_oid) {
            slot.insert((*source.read_object(&base_oid)?).clone());
        }
        preferred.insert(entry.oid, base_oid);
    }
    Ok((bases, preferred))
}

#[cfg(test)]
mod thin_base_tests {
    use super::*;

    #[test]
    fn reachable_transfer_retains_count_when_unpacking_loose_objects() {
        let format = ObjectFormat::Sha1;
        let root = unique_temp_path(&env::temp_dir());
        let source = FileObjectDatabase::new(root.join("source/objects"), format);
        let destination = FileObjectDatabase::new(root.join("destination/objects"), format);
        let blob = EncodedObject::new(ObjectType::Blob, b"small transfer\n".to_vec());
        let oid = source.write_object(blob).expect("write source blob");

        let outcome = build_and_install_reachable_pack_filtered_with_thin_bases(
            &source,
            &destination,
            format,
            [oid],
            &HashSet::new(),
            RawPackInstallOptions::default(),
            None,
            Some(100),
            ReachablePackMissingPolicy::RequireComplete,
            ReachablePackThinBaseCandidates::default(),
        )
        .expect("install loose transfer");

        assert_eq!(outcome.object_count, 1);
        assert_eq!(outcome.compression_count, 0);
        assert_eq!(outcome.delta_count, 0);
        assert!(outcome.install.is_none());
        assert!(destination.contains(&oid).expect("read destination blob"));
        fs::remove_dir_all(root).expect("remove test repositories");
    }

    #[test]
    fn reachable_transfer_reuses_stored_client_owned_blob_base() {
        for format in [ObjectFormat::Sha1, ObjectFormat::Sha256] {
            let root = unique_temp_path(&env::temp_dir());
            let source = FileObjectDatabase::new(root.join("source/objects"), format);
            let destination = FileObjectDatabase::new(root.join("destination/objects"), format);

            let base = EncodedObject::new(ObjectType::Blob, vec![b'a'; 16_384]);
            let mut target_body = base.body.clone();
            target_body[8_192..8_256].fill(b'b');
            let target = EncodedObject::new(ObjectType::Blob, target_body);
            let base_oid = base.object_id(format).expect("base oid");
            let target_oid = target.object_id(format).expect("target oid");
            let source_pack = PackFile::write_packed_with_options(
                &[base.clone(), target.clone()],
                format,
                &PackWriteOptions::new().with_reorder(false),
            )
            .expect("write source pack");
            source
                .install_pack(&source_pack)
                .expect("install source pack");
            assert_eq!(
                source
                    .reusable_delta_base(&target_oid)
                    .expect("read source delta metadata"),
                Some(base_oid)
            );
            destination
                .write_object(base)
                .expect("client already owns base");

            let candidates = HashSet::from([base_oid]);

            let result = build_and_install_reachable_pack_filtered_with_thin_bases(
                &source,
                &destination,
                format,
                [target_oid],
                &HashSet::new(),
                RawPackInstallOptions::default(),
                None,
                Some(1),
                ReachablePackMissingPolicy::RequireComplete,
                ReachablePackThinBaseCandidates::from_object_ids(&candidates),
            )
            .expect("build thin transfer")
            .install
            .expect("installed pack");

            let index = PackIndex::parse(
                &fs::read(&result.index_path).expect("read transfer index"),
                format,
            )
            .expect("parse transfer index");
            let target_offset = index
                .entries
                .iter()
                .find(|entry| entry.oid == target_oid)
                .expect("target index entry")
                .offset as usize;
            let pack = fs::read(&result.pack_path).expect("read transfer pack");
            let first = pack[target_offset];
            assert_eq!((first >> 4) & 0x07, 7, "target must be a ref-delta");
            let mut base_offset = target_offset + 1;
            let mut header_byte = first;
            while header_byte & 0x80 != 0 {
                header_byte = pack[base_offset];
                base_offset += 1;
            }
            assert_eq!(
                &pack[base_offset..base_offset + format.raw_len()],
                base_oid.as_bytes(),
                "thin delta should use the buried client-owned base"
            );

            destination.refresh_read_cache();
            assert_eq!(
                destination
                    .read_object(&target_oid)
                    .expect("read target through external pack base")
                    .as_ref(),
                &target
            );
            fs::remove_dir_all(root).expect("remove test repository");
        }
    }
}

#[cfg(test)]
mod pack_reuse_tests {
    use super::*;
    use crate::ReusablePackCandidate;
    use std::io::{Seek, SeekFrom};

    #[derive(Clone)]
    struct CandidateReader {
        objects: HashMap<ObjectId, Arc<EncodedObject>>,
        candidates: Vec<ReusablePackCandidate>,
    }

    impl ObjectReader for CandidateReader {
        fn read_object(&self, oid: &ObjectId) -> Result<Arc<EncodedObject>> {
            self.objects
                .get(oid)
                .cloned()
                .ok_or_else(|| GitError::object_not_found_in(*oid, MissingObjectContext::Read))
        }

        fn reusable_pack_candidates(
            &self,
            object_ids: &HashSet<ObjectId>,
        ) -> Result<Vec<ReusablePackCandidate>> {
            Ok(self
                .candidates
                .iter()
                .filter(|candidate| {
                    candidate
                        .entries
                        .iter()
                        .any(|entry| object_ids.contains(&entry.oid))
                })
                .cloned()
                .collect())
        }
    }

    fn reusable_candidate(pack: &PackWrite) -> ReusablePackCandidate {
        ReusablePackCandidate {
            pack: Arc::from(pack.pack.clone()),
            pack_path: None,
            entries: pack.entries.clone(),
            pack_checksum: pack.checksum,
        }
    }

    fn file_candidate(path: &Path, pack: &PackWrite) -> ReusablePackCandidate {
        fs::write(path, &pack.pack).expect("write pack");
        ReusablePackCandidate {
            pack: Arc::from([]),
            pack_path: Some(path.to_path_buf()),
            entries: pack.entries.clone(),
            pack_checksum: pack.checksum,
        }
    }

    #[test]
    fn r6_crc_reuses_generic_bytes_with_v1_entries() {
        let format = ObjectFormat::Sha1;
        let blob = EncodedObject::new(ObjectType::Blob, b"v1 source entry".to_vec());
        let pack = PackFile::write_undeltified_sha1(std::slice::from_ref(&blob)).unwrap();
        let sidecar = PackIndex::write_v1(format, &pack.entries, &pack.checksum).unwrap();
        let index = PackIndex::parse(&sidecar, format).unwrap();
        assert_ne!(pack.entries[0].crc32, 0);
        assert_eq!(index.entries[0].crc32, 0);
        let oid = index.entries[0].oid;
        let reader = CandidateReader {
            objects: HashMap::from([(oid, Arc::new(blob))]),
            candidates: vec![ReusablePackCandidate {
                entries: index.entries,
                ..reusable_candidate(&pack)
            }],
        };

        let build = build_reachable_pack_with_reuse_stats(&reader, format, [oid], &HashSet::new())
            .unwrap()
            .expect("nonempty transfer");
        assert!(
            build.reuse.whole_pack,
            "generic v1 entries must reuse the source pack"
        );
        assert_eq!(build.pack.pack, pack.pack);
    }

    #[test]
    fn r6_crc_v1_sidecar_cannot_override_a_supplied_crc() {
        let root = unique_temp_path(&env::temp_dir());
        fs::create_dir(&root).expect("create pack directory");
        let format = ObjectFormat::Sha1;
        let blob = EncodedObject::new(ObjectType::Blob, b"legacy source entry".to_vec());
        let pack = PackFile::write_undeltified_sha1(std::slice::from_ref(&blob)).unwrap();
        let path = root.join("legacy.pack");
        let mut candidate = file_candidate(&path, &pack);
        let sidecar = PackIndex::write_v1(format, &pack.entries, &pack.checksum).unwrap();
        fs::write(path.with_extension("idx"), sidecar).expect("install legacy v1 index");
        candidate.entries[0].crc32 = if pack.entries[0].crc32 == 1 { 2 } else { 1 };
        let oid = candidate.entries[0].oid;
        let reader = CandidateReader {
            objects: HashMap::from([(oid, Arc::new(blob))]),
            candidates: vec![candidate],
        };

        let build = build_reachable_pack_with_reuse_stats(&reader, format, [oid], &HashSet::new())
            .unwrap()
            .expect("nonempty transfer");
        fs::remove_dir_all(root).expect("remove pack directory");
        assert_eq!(
            build.reuse.verbatim_entries, 0,
            "v1 sidecar must not hide a wrong candidate CRC"
        );
    }

    #[test]
    fn r6_crc_real_zero_v2_crc_is_checked() {
        // Empty blob with seven empty nonfinal stored DEFLATE blocks. The ignored
        // alignment bits make the packed entry's CRC32 exactly zero.
        let entry = b"\x30\x78\x01\x58\x00\x00\xff\xff\x90\x00\x00\xff\xff\x90\x00\x00\xff\xff\x60\x00\x00\xff\xff\x10\x00\x00\xff\xff\x48\x00\x00\xff\xff\x28\x00\x00\xff\xff\x01\x00\x00\xff\xff\x00\x00\x00\x01";
        let format = ObjectFormat::Sha1;
        let mut bytes = b"PACK\0\0\0\x02\0\0\0\x01".to_vec();
        bytes.extend_from_slice(entry);
        let checksum = sley_core::digest_bytes(format, &bytes).unwrap();
        bytes.extend_from_slice(checksum.as_bytes());
        let index = PackIndex::write_v2_for_pack(&bytes, format).unwrap();
        let index = PackIndex::parse(&index.index, format).unwrap();
        assert_eq!(index.version, 2);
        assert_eq!(index.entries[0].crc32, 0);
        let oid = index.entries[0].oid;
        let candidate = ReusablePackCandidate {
            pack: Arc::from(bytes),
            pack_path: None,
            entries: index.entries,
            pack_checksum: checksum,
        };
        let mut reader = CandidateReader {
            objects: HashMap::from([(oid, Arc::new(EncodedObject::new(ObjectType::Blob, vec![])))]),
            candidates: vec![candidate],
        };
        let build = build_reachable_pack_with_reuse_stats(&reader, format, [oid], &HashSet::new())
            .unwrap()
            .expect("nonempty transfer");
        assert!(build.reuse.whole_pack, "zero is a valid v2 CRC");
        reader.candidates[0].entries[0].crc32 = 1;
        let build = build_reachable_pack_with_reuse_stats(&reader, format, [oid], &HashSet::new())
            .unwrap()
            .expect("nonempty transfer");
        assert_eq!(
            build.reuse.verbatim_entries, 0,
            "v2 CRC provenance must be enforced"
        );
    }

    fn change_pack_byte(path: &Path, offset: u64, byte: u8) {
        let mut file = fs::OpenOptions::new()
            .write(true)
            .open(path)
            .expect("open fixture");
        file.seek(SeekFrom::Start(offset)).expect("seek into pack");
        file.write_all(&[byte]).expect("replace byte in fixture");
    }

    struct OnFirstWrite<F> {
        action: Option<F>,
        bytes: Vec<u8>,
    }

    impl<F: FnOnce()> Write for OnFirstWrite<F> {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            if let Some(action) = self.action.take() {
                action();
            }
            self.bytes.write(buf)
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn pinned_whole_reuse_checks_the_emitted_trailer() {
        let root = unique_temp_path(&env::temp_dir());
        fs::create_dir(&root).expect("create fixture directory");
        let path = root.join("original.pack");
        let mut random = 0x1234_5678u32;
        let body: Vec<_> = (0..PACK_COPY_WINDOW_BYTES * 3)
            .map(|_| {
                random ^= random << 13;
                random ^= random >> 17;
                random ^= random << 5;
                random as u8
            })
            .collect();
        let object = Arc::new(EncodedObject::new(ObjectType::Blob, body));
        let pack = PackFile::write_undeltified_sha1(&[Arc::clone(&object)]).expect("write pack");
        let oid = pack.entries[0].oid;
        let changed_at = PACK_COPY_WINDOW_BYTES + 32;
        assert!(pack.pack.len() > changed_at + ObjectFormat::Sha1.raw_len());
        let reader = CandidateReader {
            objects: HashMap::from([(oid, object)]),
            candidates: vec![file_candidate(&path, &pack)],
        };
        let mut writer = OnFirstWrite {
            action: Some(|| change_pack_byte(&path, changed_at as u64, pack.pack[changed_at] ^ 1)),
            bytes: Vec::new(),
        };
        let result = write_reachable_pack_with_reuse_stats_to_writer(
            &reader,
            ObjectFormat::Sha1,
            [oid],
            &HashSet::new(),
            &mut writer,
        );
        assert!(
            matches!(result, Err(GitError::InvalidFormat(ref message))
            if message == "reused pack checksum changed during copy"),
            "{result:?}"
        );
        assert_eq!(
            writer.bytes.len(),
            pack.pack.len() - ObjectFormat::Sha1.raw_len()
        );
        fs::remove_dir_all(root).expect("remove fixture");
    }

    #[test]
    fn pinned_whole_reuse_survives_rename_during_copy() {
        let root = unique_temp_path(&env::temp_dir());
        fs::create_dir(&root).expect("create fixture directory");
        let path = root.join("original.pack");
        let replacement_path = root.join("replacement.pack");
        let object = Arc::new(EncodedObject::new(ObjectType::Blob, b"selected".to_vec()));
        let original =
            PackFile::write_undeltified_sha1(&[Arc::clone(&object)]).expect("write pack");
        let oid = original.entries[0].oid;
        let reader = CandidateReader {
            objects: HashMap::from([(oid, object)]),
            candidates: vec![file_candidate(&path, &original)],
        };
        let replacement = PackFile::write_undeltified_sha1(&[EncodedObject::new(
            ObjectType::Blob,
            b"different".to_vec(),
        )])
        .expect("write replacement");
        fs::write(&replacement_path, replacement.pack).expect("stage replacement");
        let mut writer = OnFirstWrite {
            action: Some(|| {
                std::thread::scope(|scope| {
                    scope
                        .spawn(|| {
                            fs::rename(&replacement_path, &path).expect("publish replacement")
                        })
                        .join()
                        .expect("concurrent rename");
                })
            }),
            bytes: Vec::new(),
        };
        let build = write_reachable_pack_with_reuse_stats_to_writer(
            &reader,
            ObjectFormat::Sha1,
            [oid],
            &HashSet::new(),
            &mut writer,
        )
        .expect("copy original descriptor")
        .expect("whole pack");
        assert!(build.reuse.whole_pack);
        assert_eq!(writer.bytes, original.pack);
        fs::remove_dir_all(root).expect("remove fixture");
    }

    #[test]
    fn pinned_partial_reuse_checks_entry_crc_before_emitting() {
        let root = unique_temp_path(&env::temp_dir());
        fs::create_dir(&root).expect("create fixture directory");
        let path = root.join("original.pack");
        let selected = Arc::new(EncodedObject::new(ObjectType::Blob, b"selected".to_vec()));
        let unrelated = Arc::new(EncodedObject::new(ObjectType::Blob, b"unrelated".to_vec()));
        let pack = PackFile::write_undeltified_sha1(&[Arc::clone(&selected), unrelated])
            .expect("write pack");
        let oid = selected.object_id(ObjectFormat::Sha1).expect("selected id");
        let entry = pack
            .entries
            .iter()
            .find(|entry| entry.oid == oid)
            .expect("selected entry");
        let changed_at = entry.offset + 3;
        let reader = CandidateReader {
            objects: HashMap::from([(oid, selected)]),
            candidates: vec![file_candidate(&path, &pack)],
        };
        let mut writer = OnFirstWrite {
            action: Some(|| {
                change_pack_byte(&path, changed_at, pack.pack[changed_at as usize] ^ 1)
            }),
            bytes: Vec::new(),
        };
        let result = write_reachable_pack_with_reuse_stats_to_writer(
            &reader,
            ObjectFormat::Sha1,
            [oid],
            &HashSet::new(),
            &mut writer,
        );
        assert!(
            matches!(result, Err(GitError::InvalidFormat(ref message))
            if message.contains("CRC32 changed")),
            "{result:?}"
        );
        assert_eq!(writer.bytes, b"PACK\0\0\0\x02\0\0\0\x01");
        fs::remove_dir_all(root).expect("remove fixture");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn reuse_shares_each_loaded_descriptor_until_the_last_reference_drops() {
        let root = unique_temp_path(&env::temp_dir());
        let db = FileObjectDatabase::new(root.join("objects"), ObjectFormat::Sha1);
        let open_packs = || {
            fs::read_dir("/proc/self/fd")
                .expect("list this process's descriptors")
                .filter_map(|entry| fs::read_link(entry.ok()?.path()).ok())
                .filter(|path| path.starts_with(&root))
                .count()
        };
        let mut oids = HashSet::new();
        for id in 0..12 {
            let object = EncodedObject::new(ObjectType::Blob, vec![id]);
            let pack = PackFile::write_undeltified_sha1(&[object]).expect("write pack");
            db.install_pack(&pack).expect("install pack");
            oids.insert(pack.entries[0].oid);
        }
        assert_eq!(open_packs(), 0);
        let candidates =
            validate_reusable_packs(&db, ObjectFormat::Sha1, &oids).expect("validate candidates");
        assert_eq!(candidates.len(), 12);
        assert_eq!(open_packs(), 12);
        let again = validate_reusable_packs(&db, ObjectFormat::Sha1, &oids)
            .expect("validate candidates again");
        assert_eq!(open_packs(), 12);
        db.refresh_read_cache();
        drop(again);
        assert_eq!(open_packs(), 12);
        drop(candidates);
        assert_eq!(open_packs(), 0);
        fs::remove_dir_all(root).expect("remove fixture");
    }

    fn similar_blobs(format: ObjectFormat) -> (EncodedObject, ObjectId, EncodedObject, ObjectId) {
        let base = EncodedObject::new(ObjectType::Blob, vec![b'a'; 16_384]);
        let mut target_body = base.body.clone();
        target_body[8_192..8_256].fill(b'b');
        let target = EncodedObject::new(ObjectType::Blob, target_body);
        let base_oid = base.object_id(format).expect("base oid");
        let target_oid = target.object_id(format).expect("target oid");
        (base, base_oid, target, target_oid)
    }

    #[test]
    fn exact_self_contained_pack_is_returned_verbatim() {
        for format in [ObjectFormat::Sha1, ObjectFormat::Sha256] {
            let root = unique_temp_path(&env::temp_dir());
            let source = FileObjectDatabase::new(root.join("objects"), format);
            let (base, base_oid, target, target_oid) = similar_blobs(format);
            let stored = PackFile::write_packed_with_options(
                &[base, target],
                format,
                &PackWriteOptions::new().with_reorder(false),
            )
            .expect("write source pack");
            assert_eq!(stored.delta_count, 1);
            source.install_pack(&stored).expect("install source pack");

            let build = build_reachable_pack_with_reuse_stats(
                &source,
                format,
                [base_oid, target_oid],
                &HashSet::new(),
            )
            .expect("build reachable pack")
            .expect("non-empty pack");

            assert_eq!(build.pack.pack, stored.pack);
            assert_eq!(
                build.reuse,
                ReachablePackReuseStats {
                    verbatim_entries: 2,
                    redeltified_entries: 0,
                    whole_pack: true,
                }
            );
            assert_eq!(build.pack.delta_count, 1);
            PackFile::parse(&build.pack.pack, format).expect("verbatim pack is self-contained");

            let mut streamed = Vec::new();
            let streamed_build = write_reachable_pack_with_reuse_stats_to_writer(
                &source,
                format,
                [base_oid, target_oid],
                &HashSet::new(),
                &mut streamed,
            )
            .expect("stream reachable pack")
            .expect("non-empty streamed pack");
            assert_eq!(streamed, stored.pack);
            assert_eq!(streamed_build.reuse, build.reuse);
            assert_eq!(streamed_build.summary.checksum, stored.checksum);
            assert_eq!(streamed_build.summary.object_count, 2);
            fs::remove_dir_all(root).expect("remove test repository");
        }
    }

    #[test]
    fn partial_pack_reuses_existing_delta_chain_without_redeltifying() {
        let format = ObjectFormat::Sha1;
        let root = unique_temp_path(&env::temp_dir());
        let source = FileObjectDatabase::new(root.join("objects"), format);
        let (base, base_oid, target, target_oid) = similar_blobs(format);
        let unrelated = EncodedObject::new(ObjectType::Blob, b"not selected\n".to_vec());
        let stored = PackFile::write_packed_with_options(
            &[base.clone(), target.clone(), unrelated],
            format,
            &PackWriteOptions::new().with_reorder(false),
        )
        .expect("write source pack");
        assert_eq!(stored.delta_count, 1);
        source.install_pack(&stored).expect("install source pack");

        let build = build_reachable_pack_with_reuse_stats(
            &source,
            format,
            [base_oid, target_oid],
            &HashSet::new(),
        )
        .expect("build partial reuse pack")
        .expect("non-empty pack");

        assert_ne!(build.pack.pack, stored.pack);
        assert_eq!(
            build.reuse,
            ReachablePackReuseStats {
                verbatim_entries: 2,
                redeltified_entries: 0,
                whole_pack: false,
            }
        );
        assert_eq!(build.pack.delta_count, 1);
        let parsed =
            PackFile::parse(&build.pack.pack, format).expect("partial reuse is self-contained");
        let parsed = parsed
            .entries
            .into_iter()
            .map(|entry| (entry.entry.oid, entry.object))
            .collect::<HashMap<_, _>>();
        assert_eq!(parsed.get(&base_oid), Some(&base));
        assert_eq!(parsed.get(&target_oid), Some(&target));
        fs::remove_dir_all(root).expect("remove test repository");
    }

    #[test]
    fn thin_whole_pack_candidate_is_refused_and_regenerated() {
        let format = ObjectFormat::Sha1;
        let (base, base_oid, target, target_oid) = similar_blobs(format);
        let thin = PackFile::write_packed_with_options(
            std::slice::from_ref(&target),
            format,
            &PackWriteOptions::new().with_thin_bases(HashMap::from([(base_oid, base)])),
        )
        .expect("write thin source pack");
        assert_eq!(thin.delta_count, 1, "test candidate must really be thin");
        let reader = CandidateReader {
            objects: HashMap::from([(target_oid, Arc::new(target.clone()))]),
            candidates: vec![reusable_candidate(&thin)],
        };

        let build =
            build_reachable_pack_with_reuse_stats(&reader, format, [target_oid], &HashSet::new())
                .expect("refuse thin candidate and regenerate")
                .expect("non-empty pack");

        assert_ne!(build.pack.pack, thin.pack);
        assert_eq!(
            build.reuse,
            ReachablePackReuseStats {
                verbatim_entries: 0,
                redeltified_entries: 1,
                whole_pack: false,
            }
        );
        let parsed =
            PackFile::parse(&build.pack.pack, format).expect("fallback pack is self-contained");
        assert_eq!(parsed.entries.len(), 1);
        assert_eq!(parsed.entries[0].object, target);

        let mut streamed = Vec::new();
        let streamed_build = write_reachable_pack_with_reuse_stats_to_writer(
            &reader,
            format,
            [target_oid],
            &HashSet::new(),
            &mut streamed,
        )
        .expect("stream regenerated pack")
        .expect("non-empty streamed pack");
        assert_eq!(streamed, build.pack.pack);
        assert_eq!(streamed_build.reuse, build.reuse);
        assert_eq!(streamed_build.summary.object_count, 1);
        assert_eq!(streamed_build.summary.checksum, build.pack.checksum);
    }

    #[test]
    fn selected_cross_pack_ref_delta_is_reused_safely() {
        let format = ObjectFormat::Sha1;
        let (base, base_oid, target, target_oid) = similar_blobs(format);
        let base_pack =
            PackFile::write_packed(std::slice::from_ref(&base), format).expect("write base pack");
        let target_pack = PackFile::write_packed_with_options(
            std::slice::from_ref(&target),
            format,
            &PackWriteOptions::new().with_thin_bases(HashMap::from([(base_oid, base.clone())])),
        )
        .expect("write cross-pack ref-delta");
        assert_eq!(target_pack.delta_count, 1);
        let reader = CandidateReader {
            objects: HashMap::from([
                (base_oid, Arc::new(base.clone())),
                (target_oid, Arc::new(target.clone())),
            ]),
            candidates: vec![
                reusable_candidate(&target_pack),
                reusable_candidate(&base_pack),
            ],
        };

        let build = build_reachable_pack_with_reuse_stats(
            &reader,
            format,
            [base_oid, target_oid],
            &HashSet::new(),
        )
        .expect("reuse cross-pack delta")
        .expect("non-empty pack");

        assert_eq!(
            build.reuse,
            ReachablePackReuseStats {
                verbatim_entries: 2,
                redeltified_entries: 0,
                whole_pack: false,
            }
        );
        assert_eq!(build.pack.delta_count, 1);
        let parsed =
            PackFile::parse(&build.pack.pack, format).expect("cross-pack reuse is self-contained");
        let parsed = parsed
            .entries
            .into_iter()
            .map(|entry| (entry.entry.oid, entry.object))
            .collect::<HashMap<_, _>>();
        assert_eq!(parsed.get(&base_oid), Some(&base));
        assert_eq!(parsed.get(&target_oid), Some(&target));
    }

    #[test]
    fn closure_spanning_multiple_packs_never_serves_one_partial_pack() {
        let format = ObjectFormat::Sha1;
        let root = unique_temp_path(&env::temp_dir());
        let source = FileObjectDatabase::new(root.join("objects"), format);

        let blob = EncodedObject::new(ObjectType::Blob, b"across packs\n".to_vec());
        let blob_oid = blob.object_id(format).expect("blob oid");
        let mut tree_body = b"100644 file\0".to_vec();
        tree_body.extend_from_slice(blob_oid.as_bytes());
        let tree = EncodedObject::new(ObjectType::Tree, tree_body);
        let tree_oid = tree.object_id(format).expect("tree oid");
        let commit = EncodedObject::new(
            ObjectType::Commit,
            format!(
                "tree {tree_oid}\nauthor A <a@example.com> 0 +0000\ncommitter A <a@example.com> 0 +0000\n\nsplit closure\n"
            )
            .into_bytes(),
        );
        let commit_oid = commit.object_id(format).expect("commit oid");

        let data_pack = PackFile::write_packed(&[blob, tree], format).expect("write data pack");
        let commit_pack = PackFile::write_packed(std::slice::from_ref(&commit), format)
            .expect("write commit pack");
        source.install_pack(&data_pack).expect("install data pack");
        source
            .install_pack(&commit_pack)
            .expect("install commit pack");

        let build =
            build_reachable_pack_with_reuse_stats(&source, format, [commit_oid], &HashSet::new())
                .expect("build multi-pack closure")
                .expect("non-empty pack");

        assert!(!build.reuse.whole_pack);
        assert_eq!(build.reuse.verbatim_entries, 3);
        assert_eq!(build.reuse.redeltified_entries, 0);
        assert_ne!(build.pack.pack, data_pack.pack);
        assert_ne!(build.pack.pack, commit_pack.pack);
        let parsed =
            PackFile::parse(&build.pack.pack, format).expect("combined closure is self-contained");
        assert_eq!(parsed.entries.len(), 3);
        assert!(
            parsed
                .entries
                .iter()
                .any(|entry| entry.entry.oid == commit_oid && entry.object == commit)
        );

        let mut streamed = Vec::new();
        let streamed_build = write_reachable_pack_with_reuse_stats_to_writer(
            &source,
            format,
            [commit_oid],
            &HashSet::new(),
            &mut streamed,
        )
        .expect("stream multi-pack closure")
        .expect("non-empty streamed pack");
        assert_eq!(streamed, build.pack.pack);
        assert_eq!(streamed_build.reuse, build.reuse);
        assert_eq!(streamed_build.summary.object_count, 3);
        assert_eq!(streamed_build.summary.checksum, build.pack.checksum);
        fs::remove_dir_all(root).expect("remove test repository");
    }
}

fn trace_packfile_path(pack_path: &Path) -> Result<()> {
    let Some(path) = env::var_os("GIT_TRACE_PACKFILE").filter(|value| !value.is_empty()) else {
        return Ok(());
    };
    fs::copy(pack_path, path)?;
    Ok(())
}

fn collect_tree_filter_depths<R>(
    reader: &R,
    format: ObjectFormat,
    objects: &[ReachablePackObject],
) -> Result<HashMap<ObjectId, u32>>
where
    R: ObjectReader,
{
    let available: HashSet<ObjectId> = objects.iter().map(|entry| entry.oid).collect();
    let mut depths = HashMap::new();
    let mut stack = Vec::new();
    for entry in objects {
        if entry.object.object_type != ObjectType::Commit {
            continue;
        }
        let commit = Commit::parse(format, &entry.object.body)?;
        if available.contains(&commit.tree) {
            stack.push((commit.tree, 0u32));
        }
    }
    while let Some((tree_oid, depth)) = stack.pop() {
        if depths
            .get(&tree_oid)
            .is_some_and(|old_depth| *old_depth <= depth)
        {
            continue;
        }
        depths.insert(tree_oid, depth);
        let tree = reader.read_object(&tree_oid)?;
        if tree.object_type != ObjectType::Tree {
            continue;
        }
        let child_depth = depth.saturating_add(1);
        for entry in TreeEntries::new(format, &tree.body) {
            let entry = entry?;
            if tree_entry_object_type(entry.mode) == ObjectType::Tree
                && available.contains(&entry.oid)
            {
                stack.push((entry.oid, child_depth));
            }
        }
    }
    Ok(depths)
}

fn collect_sparse_filter_blobs<R>(
    reader: &R,
    format: ObjectFormat,
    objects: &[ReachablePackObject],
    paths: &[String],
) -> Result<HashSet<ObjectId>>
where
    R: ObjectReader,
{
    let wanted_paths: HashSet<&str> = paths.iter().map(String::as_str).collect();
    let mut allowed = HashSet::new();
    let mut seen_trees = HashSet::new();
    for entry in objects {
        if entry.object.object_type != ObjectType::Commit {
            continue;
        }
        let commit = Commit::parse(format, &entry.object.body)?;
        collect_sparse_tree_blobs(
            reader,
            format,
            &commit.tree,
            "",
            &wanted_paths,
            &mut seen_trees,
            &mut allowed,
        )?;
    }
    Ok(allowed)
}

fn collect_sparse_tree_blobs<R>(
    reader: &R,
    format: ObjectFormat,
    tree_oid: &ObjectId,
    prefix: &str,
    wanted_paths: &HashSet<&str>,
    seen_trees: &mut HashSet<ObjectId>,
    allowed: &mut HashSet<ObjectId>,
) -> Result<()>
where
    R: ObjectReader,
{
    if !seen_trees.insert(*tree_oid) {
        return Ok(());
    }
    let tree = reader.read_object(tree_oid)?;
    if tree.object_type != ObjectType::Tree {
        return Ok(());
    }
    for entry in TreeEntries::new(format, &tree.body) {
        let entry = entry?;
        let name = String::from_utf8_lossy(entry.name);
        let path = if prefix.is_empty() {
            name.into_owned()
        } else {
            format!("{prefix}/{name}")
        };
        if tree_entry_object_type(entry.mode) == ObjectType::Tree {
            collect_sparse_tree_blobs(
                reader,
                format,
                &entry.oid,
                &path,
                wanted_paths,
                seen_trees,
                allowed,
            )?;
        } else if wanted_paths.contains(path.as_str()) {
            allowed.insert(entry.oid);
        }
    }
    Ok(())
}

/// Assemble a pack stream that reuses an existing pack's object data verbatim
/// (upstream pack-objects' "pack reuse" fast path, full-pack case) and appends
/// `appended` as freshly encoded undeltified entries.
///
/// The reused pack's entry bytes are copied as-is between our own header and
/// trailer: a full-pack copy preserves every relative distance, so internal
/// `OFS_DELTA` bases stay valid. The header object count covers both the
/// reused and appended entries, and the trailing pack checksum is recomputed
/// over the assembled stream.
pub fn assemble_pack_with_verbatim_reuse(
    format: ObjectFormat,
    reused_pack_bytes: &[u8],
    appended: &[PackInput<'_>],
) -> Result<(Vec<u8>, u32)> {
    assemble_pack_with_verbatim_reuses(format, &[reused_pack_bytes], appended)
}

/// Like [`assemble_pack_with_verbatim_reuse`], but concatenates multiple whole
/// packs before appending fresh entries.
pub fn assemble_pack_with_verbatim_reuses(
    format: ObjectFormat,
    reused_packs: &[&[u8]],
    appended: &[PackInput<'_>],
) -> Result<(Vec<u8>, u32)> {
    let hash_len = format.raw_len();
    let mut reused_count = 0u32;
    let mut capacity = 12 + hash_len + 64 * appended.len();
    for reused_pack_bytes in reused_packs {
        if reused_pack_bytes.len() < 12 + hash_len {
            return Err(GitError::InvalidFormat("reused pack too short".into()));
        }
        if &reused_pack_bytes[..4] != b"PACK" {
            return Err(GitError::InvalidFormat(
                "reused pack has no signature".into(),
            ));
        }
        let version = u32::from_be_bytes([
            reused_pack_bytes[4],
            reused_pack_bytes[5],
            reused_pack_bytes[6],
            reused_pack_bytes[7],
        ]);
        if version != 2 {
            return Err(GitError::Unsupported(format!(
                "reused pack version {version}"
            )));
        }
        let count = u32::from_be_bytes([
            reused_pack_bytes[8],
            reused_pack_bytes[9],
            reused_pack_bytes[10],
            reused_pack_bytes[11],
        ]);
        reused_count = reused_count
            .checked_add(count)
            .ok_or_else(|| GitError::InvalidFormat("too many pack objects".into()))?;
        capacity = capacity.saturating_add(reused_pack_bytes.len().saturating_sub(12 + hash_len));
    }
    let total = reused_count
        .checked_add(appended.len() as u32)
        .ok_or_else(|| GitError::InvalidFormat("too many pack objects".into()))?;

    let mut out = Vec::with_capacity(capacity);
    out.extend_from_slice(b"PACK");
    out.extend_from_slice(&2u32.to_be_bytes());
    out.extend_from_slice(&total.to_be_bytes());
    for reused_pack_bytes in reused_packs {
        out.extend_from_slice(&reused_pack_bytes[12..reused_pack_bytes.len() - hash_len]);
    }
    for input in appended {
        write_undeltified_pack_entry(&mut out, input.object)?;
    }
    let checksum = sley_core::digest_bytes(format, &out)?;
    out.extend_from_slice(checksum.as_bytes());
    Ok((out, reused_count))
}

/// Assemble a pack stream by copying already-encoded pack entries verbatim and
/// appending freshly encoded undeltified entries.
pub fn assemble_pack_with_verbatim_entries(
    format: ObjectFormat,
    reused_entries: &[&[u8]],
    appended: &[PackInput<'_>],
) -> Result<(Vec<u8>, u32)> {
    let reused_count = u32::try_from(reused_entries.len())
        .map_err(|_| GitError::InvalidFormat("too many pack objects".into()))?;
    let total = reused_count
        .checked_add(appended.len() as u32)
        .ok_or_else(|| GitError::InvalidFormat("too many pack objects".into()))?;

    let mut capacity = 12 + format.raw_len() + 64 * appended.len();
    for entry in reused_entries {
        capacity = capacity.saturating_add(entry.len());
    }
    let mut out = Vec::with_capacity(capacity);
    out.extend_from_slice(b"PACK");
    out.extend_from_slice(&2u32.to_be_bytes());
    out.extend_from_slice(&total.to_be_bytes());
    for entry in reused_entries {
        out.extend_from_slice(entry);
    }
    for input in appended {
        write_undeltified_pack_entry(&mut out, input.object)?;
    }
    let checksum = sley_core::digest_bytes(format, &out)?;
    out.extend_from_slice(checksum.as_bytes());
    Ok((out, reused_count))
}

/// Append one undeltified pack entry (type/size varint header + zlib body).
fn write_undeltified_pack_entry(out: &mut Vec<u8>, object: &EncodedObject) -> Result<()> {
    let type_bits: u8 = match object.object_type {
        ObjectType::Commit => 1,
        ObjectType::Tree => 2,
        ObjectType::Blob => 3,
        ObjectType::Tag => 4,
    };
    let mut size = object.body.len() as u64;
    let mut byte = (type_bits << 4) | (size & 0x0f) as u8;
    size >>= 4;
    while size > 0 {
        out.push(byte | 0x80);
        byte = (size & 0x7f) as u8;
        size >>= 7;
    }
    out.push(byte);
    let mut encoder = ZlibEncoder::new(Vec::new(), Compression::default());
    encoder.write_all(&object.body)?;
    out.extend_from_slice(&encoder.finish()?);
    Ok(())
}
/// List loose objects under `git_dir` that are *not* reachable from `roots`,
/// optionally deleting them.
///
/// Reachability is computed with [`collect_reachable_object_ids`] over the
/// repository's object database, so trees, parents, and tag targets are all
/// followed. When `delete` is `false` the returned ids are merely reported;
/// when `true` each unreachable loose object file is removed (packed copies are
/// never touched). Deletion is therefore opt-in.
pub fn prune_unreachable_loose<I>(
    git_dir: &Path,
    format: ObjectFormat,
    roots: I,
    delete: bool,
) -> Result<Vec<ObjectId>>
where
    I: IntoIterator<Item = ObjectId>,
{
    prune_unreachable_loose_with_reachability(git_dir, format, roots, delete, false)
}

/// Like [`prune_unreachable_loose`], but missing links encountered while walking
/// reachable roots are ignored. `git gc` uses this mode for pre-existing broken
/// unreachable commits/trees/tags: the broken object itself is kept when recent,
/// but its absent children do not make housekeeping fail.
pub fn prune_unreachable_loose_tolerating_missing<I>(
    git_dir: &Path,
    format: ObjectFormat,
    roots: I,
    delete: bool,
) -> Result<Vec<ObjectId>>
where
    I: IntoIterator<Item = ObjectId>,
{
    prune_unreachable_loose_with_reachability(git_dir, format, roots, delete, true)
}

fn prune_unreachable_loose_with_reachability<I>(
    git_dir: &Path,
    format: ObjectFormat,
    roots: I,
    delete: bool,
    tolerate_missing: bool,
) -> Result<Vec<ObjectId>>
where
    I: IntoIterator<Item = ObjectId>,
{
    let objects_dir = repository_objects_dir(git_dir);
    let database = FileObjectDatabase::new(objects_dir.clone(), format);
    let reachable = if tolerate_missing {
        collect_reachable_object_ids_tolerating_missing(&database, format, roots)?
    } else {
        collect_reachable_object_ids(&database, format, roots)?
    };

    let store = LooseObjectStore::new(objects_dir.clone(), format);
    let mut pruned: Vec<ObjectId> = loose_object_ids(&objects_dir, format)?
        .into_iter()
        .filter(|oid| !reachable.contains(oid))
        .collect();
    pruned.sort_by(|left, right| left.as_bytes().cmp(right.as_bytes()));

    if delete {
        for oid in &pruned {
            let path = store.object_path(oid)?;
            match fs::remove_file(&path) {
                Ok(()) => {}
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                Err(err) => return Err(GitError::from(err)),
            }
        }
    }
    Ok(pruned)
}

/// Loose object ids under `objects_dir`, sorted by hex, with packed objects
/// excluded.
pub(crate) fn loose_object_ids(objects_dir: &Path, format: ObjectFormat) -> Result<Vec<ObjectId>> {
    let oids = loose_object_id_set(objects_dir, format)?;
    let mut oids = oids.into_iter().collect::<Vec<_>>();
    oids.sort_by(|left, right| left.as_bytes().cmp(right.as_bytes()));
    Ok(oids)
}

pub(crate) fn loose_object_id_set(
    objects_dir: &Path,
    format: ObjectFormat,
) -> Result<HashSet<ObjectId>> {
    let mut oids = HashSet::new();
    collect_loose_object_ids(objects_dir, format, &mut oids)?;
    Ok(oids)
}

/// Absolute paths of every `*.pack` file directly inside `pack_dir`, sorted for
/// deterministic output.
pub(crate) fn existing_pack_files(pack_dir: &Path) -> Result<Vec<PathBuf>> {
    if !pack_dir.exists() {
        return Ok(Vec::new());
    }
    let mut packs = Vec::new();
    for entry in fs::read_dir(pack_dir)? {
        let path = entry?.path();
        if path.extension().and_then(|ext| ext.to_str()) == Some("pack") && path.is_file() {
            packs.push(path);
        }
    }
    packs.sort();
    Ok(packs)
}

/// Remove pre-existing packs whose every object is contained in `present`,
/// skipping `keep` (the pack just written), `.keep` packs, and `.promisor` packs.
/// A stale multi-pack-index that references any removed pack is removed too.
pub(crate) fn prune_obsolete_pack_paths(
    objects_dir: &Path,
    format: ObjectFormat,
    packs: &[PathBuf],
    keep: &Path,
    retained_pack_stems: &[String],
    prune_promisor: bool,
) -> Result<()> {
    prune_pack_paths_matching(
        objects_dir,
        format,
        packs.iter(),
        keep,
        retained_pack_stems,
        prune_promisor,
        |_| Ok(true),
    )
}

fn prune_pack_paths_matching<'a>(
    objects_dir: &Path,
    format: ObjectFormat,
    packs: impl IntoIterator<Item = &'a PathBuf>,
    keep: &Path,
    retained_pack_stems: &[String],
    prune_promisor: bool,
    mut should_prune: impl FnMut(&Path) -> Result<bool>,
) -> Result<()> {
    let pack_dir = objects_dir.join("pack");
    let keep_stem = keep.file_stem().map(|stem| stem.to_owned());
    let retained_pack_stems: HashSet<&str> =
        retained_pack_stems.iter().map(String::as_str).collect();
    let mut removed_stems: HashSet<String> = HashSet::new();

    for pack_path in packs {
        if pack_path == keep {
            continue;
        }
        let Some(stem) = pack_path.file_stem() else {
            continue;
        };
        if Some(stem) == keep_stem.as_deref() {
            continue;
        }
        if let Some(stem) = stem.to_str()
            && retained_pack_stems.contains(stem)
        {
            continue;
        }
        if pack_path.with_extension("keep").exists() {
            continue;
        }
        if pack_path.with_extension("promisor").exists() && !prune_promisor {
            continue;
        }
        if !should_prune(pack_path)? {
            continue;
        }
        remove_file_if_exists(pack_path)?;
        remove_file_if_exists(&pack_path.with_extension("idx"))?;
        for ext in ["rev", "mtimes", "bitmap", "promisor"] {
            remove_file_if_exists(&pack_path.with_extension(ext))?;
        }
        removed_stems.insert(stem.to_string_lossy().into_owned());
    }

    prune_stale_multi_pack_index(&pack_dir, format, &removed_stems)?;
    Ok(())
}

/// Remove a `multi-pack-index` if it names *any* pack that was removed.
///
/// A MIDX that still references a deleted pack makes reads fail (the lookup
/// resolves to a pack that is gone) before any fallback. Removing the whole MIDX
/// when even one of its packs is pruned forces readers back to the individual pack
/// indexes, which are correct; `multi-pack-index write` can rebuild it later.
pub(crate) fn prune_stale_multi_pack_index(
    pack_dir: &Path,
    format: ObjectFormat,
    removed_stems: &HashSet<String>,
) -> Result<()> {
    if removed_stems.is_empty() {
        return Ok(());
    }
    let midx_path = pack_dir.join("multi-pack-index");
    if !midx_path.exists() {
        return Ok(());
    }
    let midx = MultiPackIndex::parse(&fs::read(&midx_path)?, format)?;
    let references_removed_pack = midx.pack_names.iter().any(|name| {
        let stem = name.strip_suffix(".idx").unwrap_or(name);
        removed_stems.contains(stem)
    });
    if references_removed_pack {
        // Mirror git's `clear_midx_file`: drop the MIDX and every sidecar
        // (`multi-pack-index-*.bitmap`, `.rev`, …).
        remove_file_if_exists(&midx_path)?;
        if let Ok(entries) = fs::read_dir(pack_dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                    continue;
                };
                if name.starts_with("multi-pack-index") {
                    let _ = fs::remove_file(&path);
                }
            }
        }
    }
    Ok(())
}

/// Remove each loose object in `candidates` whose id is in `present`, leaving
/// any object not actually packed untouched.
pub(crate) fn prune_loose_objects<'a, I>(
    objects_dir: &Path,
    format: ObjectFormat,
    candidates: I,
    present: &HashSet<ObjectId>,
) -> Result<()>
where
    I: IntoIterator<Item = &'a ObjectId>,
{
    let store = LooseObjectStore::new(objects_dir.to_path_buf(), format);
    for oid in candidates {
        if !present.contains(oid) {
            continue;
        }
        remove_file_if_exists(&store.object_path(oid)?)?;
    }
    Ok(())
}

pub(crate) struct PackIndexOffsetInfo {
    pub(crate) end_offset: u64,
    pub(crate) delta_base_oid: Option<ObjectId>,
}

pub(crate) fn scan_pack_index_offsets(
    index: &PackIndexViewData,
    target_offset: u64,
    trailer_offset: Option<u64>,
    delta_base_offset: Option<u64>,
) -> Result<PackIndexOffsetInfo> {
    let mut target_count = 0usize;
    let mut next_offset = None;
    let mut delta_base_oid = None;

    for idx in 0..index.count {
        let Some(lookup) = index.lookup_at(idx) else {
            continue;
        };
        if lookup.offset == target_offset {
            target_count += 1;
        } else if lookup.offset > target_offset {
            match next_offset {
                Some(current) if current <= lookup.offset => {}
                _ => next_offset = Some(lookup.offset),
            }
        }
        if Some(lookup.offset) == delta_base_offset {
            delta_base_oid = Some(index.oid_at(idx)?);
        }
    }

    if target_count == 0 {
        return Err(GitError::InvalidFormat(format!(
            "pack index offset {target_offset} not found"
        )));
    }
    if let Some(offset) = delta_base_offset
        && delta_base_oid.is_none()
    {
        return Err(GitError::InvalidFormat(format!(
            "ofs-delta base offset {offset} not found"
        )));
    }

    Ok(PackIndexOffsetInfo {
        // Preserve the old sorted-vector behavior for malformed indexes with
        // duplicate offsets: the next sorted entry has the same offset.
        end_offset: if target_count > 1 {
            target_offset
        } else if let Some(offset) = next_offset {
            offset
        } else {
            trailer_offset.ok_or_else(|| {
                GitError::InvalidFormat("pack size unavailable for final indexed object".into())
            })?
        },
        delta_base_oid,
    })
}

pub(crate) fn scan_pack_offsets_without_index(
    format: ObjectFormat,
    source: &PinnedPack,
    target_offset: u64,
) -> Result<Option<u64>> {
    let pack = source.decoder()?;
    let trailer_offset = pack.trailer_offset();
    if trailer_offset < 12 {
        return Err(GitError::InvalidFormat("pack file too short".into()));
    }
    let (actual, expected) = read_pack_checksum(
        format,
        source,
        trailer_offset,
        &mut [0; PACK_COPY_WINDOW_BYTES],
    )?;
    if actual != expected {
        return Err(GitError::InvalidFormat(format!(
            "pack checksum mismatch: expected {expected}, got {actual}"
        )));
    }
    let count = read_pack_header(source)?
        .ok_or_else(|| GitError::InvalidFormat("missing PACK signature".into()))?;
    let mut cursor = 12;
    for _ in 0..count {
        let end = pack.entry_end_at(cursor)?;
        if cursor == target_offset {
            return Ok(Some(end));
        }
        cursor = end;
    }
    if cursor != trailer_offset {
        return Err(GitError::InvalidFormat(format!(
            "pack has {} trailing bytes before checksum",
            trailer_offset - cursor
        )));
    }
    Ok(None)
}

/// Remove `path` if it exists, treating a missing file as success.
pub(crate) fn remove_file_if_exists(path: &Path) -> Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(GitError::from(err)),
    }
}

fn walk_reachable_objects<R, I, F>(
    reader: &R,
    format: ObjectFormat,
    starts: I,
    excluded: &HashSet<ObjectId>,
    visit: F,
) -> Result<HashSet<ObjectId>>
where
    R: ObjectReader,
    I: IntoIterator<Item = ObjectId>,
    F: FnMut(&ObjectId, &Arc<EncodedObject>),
{
    walk_reachable_objects_with_cut(reader, format, starts, excluded, &HashSet::new(), visit)
}

/// [`walk_reachable_objects`] with an additional `cut` set: commits in `cut`
/// are visited (their trees and blobs too) but their parents are not followed,
/// mirroring a shallow client's view of its own history during negotiation.
fn walk_reachable_objects_with_cut<R, I, F>(
    reader: &R,
    format: ObjectFormat,
    starts: I,
    excluded: &HashSet<ObjectId>,
    cut: &HashSet<ObjectId>,
    mut visit: F,
) -> Result<HashSet<ObjectId>>
where
    R: ObjectReader,
    I: IntoIterator<Item = ObjectId>,
    F: FnMut(&ObjectId, &Arc<EncodedObject>),
{
    let mut seen = HashSet::new();
    let mut pending = Vec::new();
    for start in starts {
        pending.push(start);
        while let Some(oid) = pending.pop() {
            if excluded.contains(&oid) {
                continue;
            }
            if !seen.insert(oid) {
                continue;
            }
            let object = reader.read_object(&oid).map_err(|err| {
                with_missing_object_context(err, oid, MissingObjectContext::Traversal)
            })?;
            match object.object_type {
                ObjectType::Commit => {
                    let (tree, parents) = {
                        let commit = Commit::parse_ref(format, &object.body)?;
                        (commit.tree, commit.parents)
                    };
                    visit(&oid, &object);
                    if !cut.contains(&oid) {
                        for parent in grafted_parents(reader, &oid, parents).into_iter().rev() {
                            pending.push(parent);
                        }
                    }
                    pending.push(tree);
                }
                ObjectType::Tree => {
                    let mut child_oids = Vec::new();
                    for entry in TreeEntries::new(format, &object.body) {
                        let entry = entry?;
                        if entry.is_gitlink() {
                            continue;
                        }
                        child_oids.push(entry.oid);
                    }
                    visit(&oid, &object);
                    pending.extend(child_oids.into_iter().rev());
                }
                ObjectType::Tag => {
                    let target = {
                        let tag = Tag::parse_ref(format, &object.body)?;
                        tag.object
                    };
                    visit(&oid, &object);
                    pending.push(target);
                }
                ObjectType::Blob => visit(&oid, &object),
            }
        }
    }
    Ok(seen)
}

fn walk_reachable_objects_tolerating_missing<R, I>(
    reader: &R,
    format: ObjectFormat,
    starts: I,
) -> Result<HashSet<ObjectId>>
where
    R: ObjectReader,
    I: IntoIterator<Item = ObjectId>,
{
    let mut seen = HashSet::new();
    let mut pending: Vec<ObjectId> = starts.into_iter().collect();
    while let Some(oid) = pending.pop() {
        if !seen.insert(oid) {
            continue;
        }
        let object = match reader
            .read_object(&oid)
            .map_err(|err| with_missing_object_context(err, oid, MissingObjectContext::Traversal))
        {
            Ok(object) => object,
            Err(GitError::NotFound(_)) => continue,
            Err(err) => return Err(err),
        };
        match object.object_type {
            ObjectType::Commit => {
                let commit = Commit::parse_ref(format, &object.body)?;
                pending.extend(grafted_parents(reader, &oid, commit.parents));
                pending.push(commit.tree);
            }
            ObjectType::Tree => {
                for entry in TreeEntries::new(format, &object.body) {
                    let entry = entry?;
                    if !entry.is_gitlink() {
                        pending.push(entry.oid);
                    }
                }
            }
            ObjectType::Tag => {
                let tag = Tag::parse_ref(format, &object.body)?;
                pending.push(tag.object);
            }
            ObjectType::Blob => {}
        }
    }
    Ok(seen)
}

// ===== reachability bitmaps (.bitmap write + consult) =====

#[derive(Debug, Clone)]
pub struct BitmapPseudoMergeGroup {
    pub commits: Vec<ObjectId>,
    pub exclude_selected: bool,
    pub partition: Option<BitmapPseudoMergePartition>,
}

#[derive(Debug, Clone)]
pub struct BitmapPseudoMergePartition {
    pub max_merges: usize,
    pub decay: f64,
    pub sample_rate: f64,
}

/// Optional extensions for a reachability bitmap write. The hash cache is in
/// oid-sorted index order (pack index or MIDX OIDL order), independent of the
/// bitmap's pack-order bit numbering.
#[derive(Debug, Clone, Default)]
pub struct ReachabilityBitmapOptions {
    pub write_lookup_table: bool,
    pub name_hash_cache: Option<Vec<u32>>,
    /// Limit commit selection to the ancestry visible from `preferred_tips`.
    /// Used for `multi-pack-index --refs-snapshot`, where the snapshot replaces
    /// the live ref universe rather than merely influencing selection.
    pub restrict_to_tips: bool,
}

/// Bit accessors over a `Vec<u64>` bitset using git's bitmap convention:
/// bit `i` lives in word `i / 64` at bit `i % 64` (LSB-first within a word).
fn bitset_get(words: &[u64], position: u32) -> bool {
    let word = (position / 64) as usize;
    word < words.len() && words[word] & (1u64 << (position % 64)) != 0
}

fn bitset_set(words: &mut [u64], position: u32) {
    let word = (position / 64) as usize;
    if word < words.len() {
        words[word] |= 1u64 << (position % 64);
    }
}

fn bitset_or(acc: &mut [u64], other: &[u64]) {
    for (dst, src) in acc.iter_mut().zip(other) {
        *dst |= *src;
    }
}

fn bitset_is_subset(needles: &[u64], haystack: &[u64]) -> bool {
    needles
        .iter()
        .zip(haystack)
        .all(|(needle, hay)| needle & !hay == 0)
}

/// Sorted set-bit positions of a bitset (the inverse of repeated [`bitset_set`]).
fn bitset_positions(words: &[u64]) -> Vec<u32> {
    let mut positions = Vec::new();
    for (word_index, word) in words.iter().enumerate() {
        let mut remaining = *word;
        while remaining != 0 {
            let bit = remaining.trailing_zeros();
            positions.push(word_index as u32 * 64 + bit);
            remaining &= remaining - 1;
        }
    }
    positions
}

/// Committer timestamp (epoch seconds) of a commit identity line
/// (`Name <email> <timestamp> <tz>`); 0 when unparseable, matching git's
/// tolerance for bogus dates during bitmap commit selection.
fn commit_identity_timestamp(identity: &[u8]) -> i64 {
    let mut fields = identity.rsplitn(3, |byte| *byte == b' ');
    let _tz = fields.next();
    fields
        .next()
        .and_then(|raw| std::str::from_utf8(raw).ok())
        .and_then(|raw| raw.parse::<i64>().ok())
        .unwrap_or(0)
}

/// Upstream `next_commit_index` (pack-bitmap-write.c): the spacing schedule for
/// bitmap commit selection over the date-descending commit list.
fn bitmap_next_commit_index(idx: u32) -> u32 {
    const MIN_COMMITS: u32 = 100;
    const MAX_COMMITS: u32 = 5000;
    const MUST_REGION: u32 = 100;
    const MIN_REGION: u32 = 20000;

    if idx <= MUST_REGION {
        return 0;
    }
    if idx <= MIN_REGION {
        let offset = idx - MUST_REGION;
        return offset.min(MIN_COMMITS);
    }
    let offset = idx - MIN_REGION;
    offset.clamp(MIN_COMMITS, MAX_COMMITS)
}

/// Builds a serialised `.bitmap` for the pack described by `index_entries` /
/// `pack_checksum`, mirroring upstream pack-bitmap-write.c:
///
/// * commit selection walks the pack's commits in committer-date-descending
///   order through `bitmap_next_commit_index`'s spacing schedule, preferring
///   `preferred_tips` (ref tips — upstream's `NEEDS_BITMAP`) and merge commits
///   inside each window;
/// * each selected commit stores its full reachability closure (commits, trees,
///   blobs) as pack-order bit positions (no XOR compression — `xor_offset` 0 is
///   valid on disk and what readers see after resolution anyway).
///
/// Returns `Ok(None)` — mirroring upstream's warn-and-skip — when the pack
/// lacks full closure (a reachable object is missing from it).
pub fn build_pack_bitmap(
    db: &FileObjectDatabase,
    format: ObjectFormat,
    index_entries: &[PackIndexEntry],
    pack_checksum: &ObjectId,
    preferred_tips: &HashSet<ObjectId>,
    pseudo_merge_groups: &[BitmapPseudoMergeGroup],
) -> Result<Option<Vec<u8>>> {
    // `index_entries` carries no ordering guarantee (writer provenance is in
    // pack-write order); bit numbering follows pack (offset) order.
    let mut by_offset: Vec<usize> = (0..index_entries.len()).collect();
    by_offset.sort_by_key(|&slot| index_entries[slot].offset);
    let bit_order: Vec<ObjectId> = by_offset
        .into_iter()
        .map(|slot| index_entries[slot].oid)
        .collect();
    build_reachability_bitmap(
        db,
        BitmapObjectTypes::Database(db),
        format,
        pack_checksum,
        &bit_order,
        preferred_tips,
        pseudo_merge_groups,
        &ReachabilityBitmapOptions::default(),
    )
}

/// Compute the bitmap name-hash cache in pack-index (oid-sorted) order.
/// Commits and unnamed root trees retain Git's zero sentinel; named tree/blob
/// objects receive the v1 pack-name hash of the first path encountered while
/// walking packed commit trees.
pub(crate) fn build_pack_name_hash_cache<R: ObjectReader>(
    db: &R,
    format: ObjectFormat,
    index_entries: &[PackIndexEntry],
    known_object_types: &HashMap<ObjectId, ObjectType>,
) -> Result<Vec<u32>> {
    let packed_objects = index_entries
        .iter()
        .map(|entry| {
            known_object_types
                .get(&entry.oid)
                .copied()
                .map(|object_type| (entry.oid, object_type))
                .ok_or_else(|| {
                    GitError::InvalidFormat(format!(
                        "repack bitmap type cache is missing packed object {}",
                        entry.oid
                    ))
                })
        })
        .collect::<Result<Vec<_>>>()?;
    let by_oid = build_pack_name_hashes(db, format, &packed_objects)?;
    let mut sorted: Vec<&PackIndexEntry> = index_entries.iter().collect();
    sorted.sort_by(|left, right| left.oid.as_bytes().cmp(right.oid.as_bytes()));
    Ok(sorted
        .into_iter()
        .map(|entry| by_oid.get(&entry.oid).copied().unwrap_or(0))
        .collect())
}

/// Compute Git's v1 pack-name hash for each named tree/blob object in a pack.
/// Commits, tags, and unnamed root trees retain the implicit zero hash.
pub(crate) fn build_pack_name_hashes<R: ObjectReader>(
    db: &R,
    format: ObjectFormat,
    packed_objects: &[(ObjectId, ObjectType)],
) -> Result<HashMap<ObjectId, u32>> {
    let packed: HashSet<ObjectId> = packed_objects.iter().map(|(oid, _)| *oid).collect();
    let mut by_oid = HashMap::new();
    let mut seen_trees = HashSet::new();
    for (oid, object_type) in packed_objects {
        if *object_type != ObjectType::Commit {
            continue;
        }
        let object = db.read_object(oid)?;
        let commit = Commit::parse_ref(format, &object.body)?;
        collect_tree_name_hashes(
            db,
            format,
            &commit.tree,
            &[],
            &packed,
            &mut seen_trees,
            &mut by_oid,
        )?;
    }
    Ok(by_oid)
}

fn collect_tree_name_hashes<R: ObjectReader>(
    db: &R,
    format: ObjectFormat,
    tree: &ObjectId,
    prefix: &[u8],
    packed: &HashSet<ObjectId>,
    seen_trees: &mut HashSet<ObjectId>,
    by_oid: &mut HashMap<ObjectId, u32>,
) -> Result<()> {
    if !seen_trees.insert(*tree) {
        return Ok(());
    }
    let object = db.read_object(tree)?;
    for entry in TreeEntries::new(format, &object.body) {
        let entry = entry?;
        if entry.is_gitlink() {
            continue;
        }
        let mut path =
            Vec::with_capacity(prefix.len() + usize::from(!prefix.is_empty()) + entry.name.len());
        path.extend_from_slice(prefix);
        if !prefix.is_empty() {
            path.push(b'/');
        }
        path.extend_from_slice(entry.name);
        if packed.contains(&entry.oid) {
            by_oid
                .entry(entry.oid)
                .or_insert_with(|| pack_name_hash(&path));
        }
        if entry.is_tree() {
            collect_tree_name_hashes(db, format, &entry.oid, &path, packed, seen_trees, by_oid)?;
        }
    }
    Ok(())
}

pub(crate) fn pack_name_hash(name: &[u8]) -> u32 {
    let mut hash = 0u32;
    for &byte in name {
        if byte.is_ascii_whitespace() {
            continue;
        }
        hash = (hash >> 2).wrapping_add(u32::from(byte) << 24);
    }
    hash
}

/// [`build_pack_bitmap`]'s multi-pack sibling: builds the serialised
/// `multi-pack-index-<checksum>.bitmap` for `midx_entries`, with bits in
/// pseudo-pack order (preferred pack first, then pack id, then offset — the
/// same order [`MultiPackIndex::write_with_reverse_index`] records in `RIDX`)
/// and the midx checksum in the BITM checksum field.
pub fn build_midx_bitmap(
    db: &FileObjectDatabase,
    format: ObjectFormat,
    midx_entries: &[sley_pack::MultiPackIndexEntry],
    midx_checksum: &ObjectId,
    preferred_pack: u32,
    preferred_tips: &HashSet<ObjectId>,
    pseudo_merge_groups: &[BitmapPseudoMergeGroup],
) -> Result<Option<Vec<u8>>> {
    build_midx_bitmap_with_options(
        db,
        format,
        midx_entries,
        midx_checksum,
        preferred_pack,
        preferred_tips,
        pseudo_merge_groups,
        &ReachabilityBitmapOptions::default(),
    )
}

#[allow(clippy::too_many_arguments)]
pub fn build_midx_bitmap_with_options(
    db: &FileObjectDatabase,
    format: ObjectFormat,
    midx_entries: &[sley_pack::MultiPackIndexEntry],
    midx_checksum: &ObjectId,
    preferred_pack: u32,
    preferred_tips: &HashSet<ObjectId>,
    pseudo_merge_groups: &[BitmapPseudoMergeGroup],
    options: &ReachabilityBitmapOptions,
) -> Result<Option<Vec<u8>>> {
    let mut pseudo: Vec<usize> = (0..midx_entries.len()).collect();
    pseudo.sort_by_key(|&slot| {
        let entry = &midx_entries[slot];
        (
            entry.pack_int_id != preferred_pack,
            entry.pack_int_id,
            entry.offset,
        )
    });
    let bit_order: Vec<ObjectId> = pseudo
        .into_iter()
        .map(|slot| midx_entries[slot].oid)
        .collect();
    build_reachability_bitmap(
        db,
        BitmapObjectTypes::Database(db),
        format,
        midx_checksum,
        &bit_order,
        preferred_tips,
        pseudo_merge_groups,
        options,
    )
}

/// Repack fast path for bitmap construction. The repack walk has already read
/// every object which was fed to the pack writer, so retaining those shared
/// object handles until installation avoids reopening the new ODB and decoding
/// the same commits and trees a second time.
#[allow(clippy::too_many_arguments)]
pub(crate) fn build_pack_bitmap_with_cached_objects<R: ObjectReader>(
    db: &R,
    format: ObjectFormat,
    index_entries: &[PackIndexEntry],
    pack_checksum: &ObjectId,
    preferred_tips: &HashSet<ObjectId>,
    pseudo_merge_groups: &[BitmapPseudoMergeGroup],
    known_object_types: &HashMap<ObjectId, ObjectType>,
    options: &ReachabilityBitmapOptions,
) -> Result<Option<Vec<u8>>> {
    let mut by_offset: Vec<usize> = (0..index_entries.len()).collect();
    by_offset.sort_by_key(|&slot| index_entries[slot].offset);
    let bit_order: Vec<ObjectId> = by_offset
        .into_iter()
        .map(|slot| index_entries[slot].oid)
        .collect();
    build_reachability_bitmap(
        db,
        BitmapObjectTypes::Cached(known_object_types),
        format,
        pack_checksum,
        &bit_order,
        preferred_tips,
        pseudo_merge_groups,
        options,
    )
}

enum BitmapObjectTypes<'a> {
    Database(&'a FileObjectDatabase),
    Cached(&'a HashMap<ObjectId, ObjectType>),
}

/// Upstream `bitmap_builder_init`'s `num_maximal` counter (pack-bitmap-write.c):
/// walk the first-parent ancestry of the selected commits, children before
/// parents, propagating per-commit "which selected commits reach me" masks.
/// A commit counts as maximal when it is selected, or when distinct selected
/// lineages converge on it (its mask gains bits its last contributing child
/// did not carry). Only the count is needed (for the trace2 data event), so no
/// reverse-edge bookkeeping is kept.
fn bitmap_num_maximal_commits(
    db: &impl ObjectReader,
    format: ObjectFormat,
    selected: &[ObjectId],
) -> Result<usize> {
    // First-parent subgraph reachable from the selected commits.
    let mut first_parent: HashMap<ObjectId, Option<ObjectId>> = HashMap::new();
    let mut stack: Vec<ObjectId> = selected.to_vec();
    while let Some(oid) = stack.pop() {
        if first_parent.contains_key(&oid) {
            continue;
        }
        let object = db.read_object(&oid)?;
        let commit = Commit::parse_ref(format, &object.body)?;
        let parent = grafted_parents(db, &oid, commit.parents).first().copied();
        first_parent.insert(oid, parent);
        if let Some(parent) = parent {
            stack.push(parent);
        }
    }
    // Children-before-parents order (Kahn over the single first-parent edge).
    let mut pending_children: HashMap<ObjectId, usize> = HashMap::new();
    for parent in first_parent.values().flatten() {
        *pending_children.entry(*parent).or_default() += 1;
    }
    let word_count = selected.len().div_ceil(64);
    struct MaximalEnt {
        mask: Vec<u64>,
        maximal: bool,
    }
    let mut ents: HashMap<ObjectId, MaximalEnt> = HashMap::new();
    for (bit, oid) in selected.iter().enumerate() {
        let ent = ents.entry(*oid).or_insert_with(|| MaximalEnt {
            mask: vec![0u64; word_count],
            maximal: true,
        });
        ent.mask[bit / 64] |= 1u64 << (bit % 64);
        ent.maximal = true;
    }
    let mut queue: Vec<ObjectId> = first_parent
        .keys()
        .filter(|oid| pending_children.get(*oid).copied().unwrap_or(0) == 0)
        .copied()
        .collect();
    let mut num_maximal = 0usize;
    while let Some(oid) = queue.pop() {
        if let Some(ent) = ents.remove(&oid) {
            if ent.maximal {
                num_maximal += 1;
            }
            if let Some(Some(parent)) = first_parent.get(&oid) {
                match ents.entry(*parent) {
                    std::collections::hash_map::Entry::Vacant(vacant) => {
                        // Fresh parent mask: c_not_p, !p_not_c -> not maximal.
                        vacant.insert(MaximalEnt {
                            mask: ent.mask.clone(),
                            maximal: false,
                        });
                    }
                    std::collections::hash_map::Entry::Occupied(mut occupied) => {
                        let parent_ent = occupied.get_mut();
                        let c_not_p = ent
                            .mask
                            .iter()
                            .zip(&parent_ent.mask)
                            .any(|(child, parent)| child & !parent != 0);
                        if c_not_p {
                            let p_not_c = parent_ent
                                .mask
                                .iter()
                                .zip(&ent.mask)
                                .any(|(parent, child)| parent & !child != 0);
                            for (parent, child) in parent_ent.mask.iter_mut().zip(&ent.mask) {
                                *parent |= child;
                            }
                            parent_ent.maximal = p_not_c;
                        }
                    }
                }
            }
        }
        if let Some(Some(parent)) = first_parent.get(&oid)
            && let Some(remaining) = pending_children.get_mut(parent)
        {
            *remaining -= 1;
            if *remaining == 0 {
                queue.push(*parent);
            }
        }
    }
    Ok(num_maximal)
}

/// Shared write half: `bit_order` lists every covered object's oid in bit
/// order (pack order for a single pack, pseudo-pack order for a midx);
/// `checksum` fills the BITM checksum field (pack checksum / midx checksum).
#[allow(clippy::too_many_arguments)]
fn build_reachability_bitmap<R: ObjectReader>(
    db: &R,
    object_types_source: BitmapObjectTypes<'_>,
    format: ObjectFormat,
    checksum: &ObjectId,
    bit_order: &[ObjectId],
    preferred_tips: &HashSet<ObjectId>,
    pseudo_merge_groups: &[BitmapPseudoMergeGroup],
    options: &ReachabilityBitmapOptions,
) -> Result<Option<Vec<u8>>> {
    if bit_order.is_empty() || bit_order.len() > u32::MAX as usize {
        return Ok(None);
    }
    let object_count = bit_order.len();

    // The on-disk entry position space is the oid-sorted lookup order (.idx /
    // midx OIDL); derive each bit-order slot's rank there.
    let mut oid_sorted: Vec<u32> = (0..object_count as u32).collect();
    oid_sorted.sort_by(|&left, &right| {
        bit_order[left as usize]
            .as_bytes()
            .cmp(bit_order[right as usize].as_bytes())
    });
    let mut index_position = vec![0u32; object_count];
    for (position, &slot) in oid_sorted.iter().enumerate() {
        index_position[slot as usize] = position as u32;
    }
    let mut oid_to_pack = HashMap::with_capacity(object_count);
    for (pack_pos, oid) in bit_order.iter().enumerate() {
        oid_to_pack.insert(*oid, pack_pos as u32);
    }
    // Object types in bit order; commits also collect (date, parent count).
    let mut object_types = Vec::with_capacity(object_count);
    struct IndexedCommit {
        oid: ObjectId,
        pack_pos: u32,
        index_pos: u32,
        date: i64,
        parent_count: usize,
    }
    let mut indexed_commits = Vec::new();
    for (pack_pos, oid) in bit_order.iter().enumerate() {
        // Type via the header fast path: blobs (the bulk of most packs) never
        // need their bodies inflated here.
        let object_type = match &object_types_source {
            BitmapObjectTypes::Database(database) => match database.read_object_header(oid)? {
                Some((object_type, _)) => object_type,
                None => db.read_object(oid)?.object_type,
            },
            BitmapObjectTypes::Cached(object_types) => {
                object_types.get(oid).copied().ok_or_else(|| {
                    GitError::InvalidFormat(format!(
                        "repack bitmap cache is missing packed object {oid}"
                    ))
                })?
            }
        };
        object_types.push(object_type);
        if object_type == ObjectType::Commit {
            let object = db.read_object(oid)?;
            let commit = Commit::parse_ref(format, &object.body)?;
            indexed_commits.push(IndexedCommit {
                oid: *oid,
                pack_pos: pack_pos as u32,
                index_pos: index_position[pack_pos],
                date: commit_identity_timestamp(commit.committer),
                parent_count: grafted_parents(db, oid, commit.parents).len(),
            });
        }
    }
    if options.restrict_to_tips {
        let visible = bitmap_visible_commits(db, format, preferred_tips)?;
        indexed_commits.retain(|commit| visible.contains(&commit.oid));
    }

    // Selection: date-descending, then the spacing schedule.
    indexed_commits.sort_by_key(|commit| std::cmp::Reverse(commit.date));
    let mut selected: Vec<&IndexedCommit> = Vec::new();
    let commit_count = indexed_commits.len() as u32;
    if commit_count < 100 {
        selected.extend(indexed_commits.iter());
    } else {
        let mut i = 0u32;
        loop {
            let next = bitmap_next_commit_index(i);
            if i + next >= commit_count {
                break;
            }
            let mut chosen = &indexed_commits[(i + next) as usize];
            if next > 0 {
                for j in 0..=next {
                    let candidate = &indexed_commits[(i + j) as usize];
                    if preferred_tips.contains(&candidate.oid) {
                        chosen = candidate;
                        break;
                    }
                    if candidate.parent_count >= 2 {
                        chosen = candidate;
                    }
                }
            }
            selected.push(chosen);
            i += next + 1;
        }
    }

    // Trace2 selection counters (upstream bitmap_builder_init): emitted before
    // the closure walk, like upstream emits them before building the ewah
    // bitmaps. Computing num_maximal_commits needs its own first-parent walk,
    // so it only runs when the trace2 event target is active.
    if std::env::var_os("GIT_TRACE2_EVENT").is_some() {
        let selected_oids: Vec<ObjectId> = selected.iter().map(|commit| commit.oid).collect();
        let num_maximal = bitmap_num_maximal_commits(db, format, &selected_oids)?;
        sley_core::trace2::data("pack-bitmap-write", "num_selected_commits", selected.len());
        sley_core::trace2::data("pack-bitmap-write", "num_maximal_commits", num_maximal);
        let reusable_pseudo_merges = pseudo_merge_groups
            .iter()
            .filter(|group| !group.exclude_selected)
            .count();
        sley_core::trace2::data(
            "pack-bitmap-write",
            "building_bitmaps_pseudo_merge_reused",
            reusable_pseudo_merges,
        );
    }

    // Reachability closures, oldest-first so newer walks stop at memoised
    // older selected commits.
    let word_count = object_count.div_ceil(64);
    let mut memo: HashMap<ObjectId, Arc<Vec<u64>>> = HashMap::new();
    for commit in selected.iter().rev() {
        let Some(acc) =
            bitmap_commit_closure(db, format, &[commit.oid], &oid_to_pack, word_count, &memo)?
        else {
            return Ok(None);
        };
        memo.insert(commit.oid, Arc::new(acc));
    }

    let mut writer = PackBitmapWriter::new(format, *checksum, &object_types)?
        .with_lookup_table(options.write_lookup_table);
    if let Some(cache) = &options.name_hash_cache {
        writer = writer.with_name_hash_cache(cache.clone())?;
    }
    for commit in &selected {
        let words = match memo.get(&commit.oid) {
            Some(words) => words,
            None => continue,
        };
        writer.add_commit(commit.pack_pos, commit.index_pos, &bitset_positions(words))?;
    }
    if !pseudo_merge_groups.is_empty() {
        let selected_oids: HashSet<ObjectId> = selected.iter().map(|commit| commit.oid).collect();
        for group in pseudo_merge_groups {
            let mut commits = Vec::new();
            for oid in &group.commits {
                if group.exclude_selected && selected_oids.contains(oid) {
                    continue;
                }
                let Some(&pack_pos) = oid_to_pack.get(oid) else {
                    continue;
                };
                if object_types.get(pack_pos as usize) != Some(&ObjectType::Commit) {
                    continue;
                }
                commits.push((*oid, pack_pos));
            }
            if commits.is_empty() {
                continue;
            }
            if let Some(partition) = &group.partition {
                let mut start = 0usize;
                for merge_index in 0..partition.max_merges {
                    if start >= commits.len() {
                        break;
                    }
                    let size = bitmap_pseudo_merge_group_size(
                        partition.max_merges,
                        partition.decay,
                        commits.len(),
                        merge_index,
                    );
                    let end = if size < 8 {
                        commits.len()
                    } else {
                        start.saturating_add(size).min(commits.len())
                    };
                    let sample_stride = if partition.sample_rate <= 0.0 {
                        usize::MAX
                    } else {
                        ((1.0 / partition.sample_rate) as usize).max(1)
                    };
                    let sampled: Vec<(ObjectId, u32)> = commits[start..end]
                        .iter()
                        .enumerate()
                        .filter(|(offset, _candidate)| *offset % sample_stride == 0)
                        .map(|(_offset, candidate)| *candidate)
                        .collect();
                    if !sampled.is_empty()
                        && !bitmap_add_pseudo_merge(
                            &mut writer,
                            db,
                            format,
                            &sampled,
                            &oid_to_pack,
                            word_count,
                            &memo,
                        )?
                    {
                        return Ok(None);
                    }
                    start = end;
                    if end >= commits.len() {
                        break;
                    }
                }
            } else if !bitmap_add_pseudo_merge(
                &mut writer,
                db,
                format,
                &commits,
                &oid_to_pack,
                word_count,
                &memo,
            )? {
                return Ok(None);
            }
        }
    }
    writer.write().map(Some)
}

fn bitmap_visible_commits(
    db: &impl ObjectReader,
    format: ObjectFormat,
    tips: &HashSet<ObjectId>,
) -> Result<HashSet<ObjectId>> {
    let mut visible = HashSet::new();
    let mut pending: Vec<ObjectId> = tips.iter().copied().collect();
    while let Some(oid) = pending.pop() {
        if !visible.insert(oid) {
            continue;
        }
        let object = db.read_object(&oid)?;
        let commit = Commit::parse_ref(format, &object.body)?;
        pending.extend(grafted_parents(db, &oid, commit.parents));
    }
    Ok(visible)
}

fn bitmap_pseudo_merge_group_size(
    max_merges: usize,
    decay: f64,
    unstable_len: usize,
    index: usize,
) -> usize {
    let mut scale = 0.0;
    for n in 0..max_merges {
        scale += 1.0 / ((n + 1) as f64).powf(decay);
    }
    if scale == 0.0 {
        return 0;
    }
    ((unstable_len as f64 / scale) / ((index + 1) as f64).powf(decay) + 0.5) as usize
}

fn bitmap_add_pseudo_merge(
    writer: &mut PackBitmapWriter,
    db: &impl ObjectReader,
    format: ObjectFormat,
    commits: &[(ObjectId, u32)],
    oid_to_pack: &HashMap<ObjectId, u32>,
    word_count: usize,
    memo: &HashMap<ObjectId, Arc<Vec<u64>>>,
) -> Result<bool> {
    let roots: Vec<ObjectId> = commits.iter().map(|(oid, _position)| *oid).collect();
    let Some(words) = bitmap_commit_closure(db, format, &roots, oid_to_pack, word_count, memo)?
    else {
        return Ok(false);
    };
    let commit_positions: Vec<u32> = commits.iter().map(|(_oid, position)| *position).collect();
    writer.add_pseudo_merge(&commit_positions, &bitset_positions(&words))?;
    Ok(true)
}

fn bitmap_commit_closure(
    db: &impl ObjectReader,
    format: ObjectFormat,
    roots: &[ObjectId],
    oid_to_pack: &HashMap<ObjectId, u32>,
    word_count: usize,
    memo: &HashMap<ObjectId, Arc<Vec<u64>>>,
) -> Result<Option<Vec<u64>>> {
    let mut acc = vec![0u64; word_count];
    let mut pending = roots.to_vec();
    while let Some(oid) = pending.pop() {
        let Some(&pack_pos) = oid_to_pack.get(&oid) else {
            sley_core::diagnostic!(
                Stderr,
                true,
                "warning: Failed to write bitmap index. Packfile doesn't have full closure (object {oid} is missing)"
            );
            return Ok(None);
        };
        if bitset_get(&acc, pack_pos) {
            continue;
        }
        if let Some(stored) = memo.get(&oid) {
            bitset_or(&mut acc, stored);
            continue;
        }
        bitset_set(&mut acc, pack_pos);
        let object = db.read_object(&oid)?;
        let parsed = Commit::parse_ref(format, &object.body)?;
        pending.extend(grafted_parents(db, &oid, parsed.parents));
        if !bitmap_mark_tree(db, format, &parsed.tree, oid_to_pack, &mut acc)? {
            return Ok(None);
        }
    }
    Ok(Some(acc))
}

/// Marks `tree` and everything below it (sub-trees, blobs) in `acc`, skipping
/// already-set bits (their closure is already covered). Returns `false` when an
/// object is missing from the pack (no full closure), after warning.
fn bitmap_mark_tree(
    db: &impl ObjectReader,
    format: ObjectFormat,
    tree: &ObjectId,
    oid_to_pack: &HashMap<ObjectId, u32>,
    acc: &mut [u64],
) -> Result<bool> {
    let Some(&pack_pos) = oid_to_pack.get(tree) else {
        sley_core::diagnostic!(
            Stderr,
            true,
            "warning: Failed to write bitmap index. Packfile doesn't have full closure (object {tree} is missing)"
        );
        return Ok(false);
    };
    if bitset_get(acc, pack_pos) {
        return Ok(true);
    }
    bitset_set(acc, pack_pos);
    let object = db.read_object(tree)?;
    for entry in TreeEntries::new(format, &object.body) {
        let entry = entry?;
        if entry.is_gitlink() {
            continue;
        }
        if entry.is_tree() {
            if !bitmap_mark_tree(db, format, &entry.oid, oid_to_pack, acc)? {
                return Ok(false);
            }
        } else {
            let Some(&blob_pos) = oid_to_pack.get(&entry.oid) else {
                sley_core::diagnostic!(
                    Stderr,
                    true,
                    "warning: Failed to write bitmap index. Packfile doesn't have full closure (object {} is missing)",
                    entry.oid
                );
                return Ok(false);
            };
            bitset_set(acc, blob_pos);
        }
    }
    Ok(true)
}

/// A pack's `.bitmap` loaded for consultation: oid <-> pack-position mappings,
/// resolved (XOR-expanded) per-commit reachability bitsets, and the four object
/// type bitmaps. Bit numbering follows pack order throughout.
pub struct LoadedPackBitmap {
    object_count: u32,
    oid_to_pack: HashMap<ObjectId, u32>,
    pack_to_oid: Vec<ObjectId>,
    commit_words: HashMap<ObjectId, Arc<Vec<u64>>>,
    pseudo_merges: Vec<LoadedPseudoMerge>,
    commits: Vec<u64>,
    trees: Vec<u64>,
    blobs: Vec<u64>,
    tags: Vec<u64>,
}

struct LoadedPseudoMerge {
    commits: Arc<Vec<u64>>,
    bitmap: Arc<Vec<u64>>,
}

impl LoadedPackBitmap {
    pub fn object_count(&self) -> u32 {
        self.object_count
    }

    /// Pack-order position of `oid`, when the object is in the bitmapped pack.
    pub fn pack_position(&self, oid: &ObjectId) -> Option<u32> {
        self.oid_to_pack.get(oid).copied()
    }

    pub fn oid_at(&self, position: u32) -> Option<&ObjectId> {
        self.pack_to_oid.get(position as usize)
    }

    /// The resolved reachability bitset stored for `oid`, when it was one of
    /// the writer's selected commits.
    pub fn bitmap_for_commit(&self, oid: &ObjectId) -> Option<&Arc<Vec<u64>>> {
        self.commit_words.get(oid)
    }

    /// Oids of every commit with a stored bitmap entry (unordered).
    pub fn bitmapped_commits(&self) -> impl Iterator<Item = &ObjectId> {
        self.commit_words.keys()
    }

    pub fn pseudo_merge_count(&self) -> usize {
        self.pseudo_merges.len()
    }

    pub fn pseudo_merge_words(&self, index: usize) -> Option<(&[u64], &[u64])> {
        self.pseudo_merges
            .get(index)
            .map(|merge| (merge.commits.as_slice(), merge.bitmap.as_slice()))
    }

    /// The type bitmap for `object_type` (bit per pack position).
    pub fn type_words(&self, object_type: ObjectType) -> &[u64] {
        match object_type {
            ObjectType::Commit => &self.commits,
            ObjectType::Tree => &self.trees,
            ObjectType::Blob => &self.blobs,
            ObjectType::Tag => &self.tags,
        }
    }

    fn word_count(&self) -> usize {
        (self.object_count as usize).div_ceil(64)
    }
}

/// Loads the single-pack `.bitmap` of `objects_dir/pack`, if a valid one
/// exists. Scans `pack-*.bitmap` files (sorted, first valid wins, like
/// upstream's "first bitmap" behaviour), requires the sibling `.idx`, and
/// verifies the recorded pack checksum. Any unreadable/corrupt bitmap yields
/// `Ok(None)` — consumers fall back to a regular object walk, mirroring
/// upstream's warn-and-ignore on bitmap load failure.
pub fn load_pack_bitmap(
    objects_dir: &Path,
    format: ObjectFormat,
) -> Result<Option<LoadedPackBitmap>> {
    let pack_dir = objects_dir.join("pack");
    if !pack_dir.exists() {
        return Ok(None);
    }
    // A multi-pack bitmap wins over single-pack bitmaps, like upstream's
    // open_bitmap trying the midx first.
    if let Some(bitmap) = load_incremental_midx_bitmap(&pack_dir, format)? {
        return Ok(Some(bitmap));
    }
    if let Some(bitmap) = load_midx_bitmap(&pack_dir, format)? {
        return Ok(Some(bitmap));
    }
    let mut bitmap_paths = Vec::new();
    for entry in fs::read_dir(&pack_dir)? {
        let path = entry?.path();
        if path.extension().and_then(|ext| ext.to_str()) == Some("bitmap")
            && path
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with("pack-"))
        {
            bitmap_paths.push(path);
        }
    }
    bitmap_paths.sort();
    let has_extra_bitmap = bitmap_paths.len() > 1;
    for bitmap_path in bitmap_paths {
        match load_pack_bitmap_file(&bitmap_path, format) {
            Ok(Some(bitmap)) => {
                sley_core::trace2::data("bitmap", "message", "opened bitmap");
                if has_extra_bitmap {
                    sley_core::trace2::data("bitmap", "message", "ignoring extra bitmap");
                }
                return Ok(Some(bitmap));
            }
            Ok(None) => continue,
            Err(err) => {
                let message = err.to_string();
                if message.contains("EWAH") {
                    sley_core::diagnostic!(Stderr, true, "error: corrupt ewah bitmap: {message}");
                } else {
                    sley_core::diagnostic!(
                        Stderr,
                        true,
                        "error: corrupted bitmap index: {message}"
                    );
                }
                continue;
            }
        }
    }
    Ok(None)
}

fn load_incremental_midx_bitmap(
    pack_dir: &Path,
    format: ObjectFormat,
) -> Result<Option<LoadedPackBitmap>> {
    let chain = read_incremental_midx_chain(pack_dir)?;
    if chain.is_empty() {
        return Ok(None);
    }
    let midx_dir = pack_dir.join("multi-pack-index.d");
    if !chain.iter().any(|checksum| {
        midx_dir
            .join(format!("multi-pack-index-{checksum}.bitmap"))
            .exists()
    }) {
        return Ok(None);
    }

    let mut pack_to_oid = Vec::new();
    for checksum in &chain {
        let path = midx_dir.join(format!("multi-pack-index-{checksum}.midx"));
        let Ok(bytes) = fs::read(path) else {
            return Ok(None);
        };
        let Ok(midx) = MultiPackIndex::parse(&bytes, format) else {
            return Ok(None);
        };
        let positions: Vec<usize> = match &midx.reverse_index {
            Some(reverse) => reverse.iter().map(|position| *position as usize).collect(),
            None => {
                let mut positions: Vec<usize> = (0..midx.objects.len()).collect();
                positions.sort_by_key(|&position| {
                    let entry = &midx.objects[position];
                    (entry.pack_int_id, entry.offset)
                });
                positions
            }
        };
        for position in positions {
            let Some(entry) = midx.objects.get(position) else {
                return Ok(None);
            };
            pack_to_oid.push(entry.oid);
        }
    }

    let object_count = pack_to_oid.len();
    if object_count == 0 || object_count > u32::MAX as usize {
        return Ok(None);
    }
    let mut oid_to_pack = HashMap::with_capacity(object_count);
    for (position, oid) in pack_to_oid.iter().enumerate() {
        oid_to_pack.insert(*oid, position as u32);
    }

    let Some(objects_dir) = pack_dir.parent() else {
        return Ok(None);
    };
    let db = FileObjectDatabase::new(objects_dir.to_path_buf(), format);
    let word_count = object_count.div_ceil(64);
    let mut commits = vec![0u64; word_count];
    let mut trees = vec![0u64; word_count];
    let mut blobs = vec![0u64; word_count];
    let mut tags = vec![0u64; word_count];
    let mut commit_oids = Vec::new();
    for (position, oid) in pack_to_oid.iter().enumerate() {
        let Ok(Some((object_type, _size))) = db.read_object_header(oid) else {
            return Ok(None);
        };
        let position = position as u32;
        match object_type {
            ObjectType::Commit => {
                bitset_set(&mut commits, position);
                commit_oids.push(*oid);
            }
            ObjectType::Tree => bitset_set(&mut trees, position),
            ObjectType::Blob => bitset_set(&mut blobs, position),
            ObjectType::Tag => bitset_set(&mut tags, position),
        }
    }

    let mut loaded = LoadedPackBitmap {
        object_count: object_count as u32,
        oid_to_pack,
        pack_to_oid,
        commit_words: HashMap::new(),
        pseudo_merges: Vec::new(),
        commits,
        trees,
        blobs,
        tags,
    };
    for oid in commit_oids {
        let result = bitmap_reachable(&loaded, &db, format, &[oid], true)?;
        if result.extended.is_empty() {
            loaded.commit_words.insert(oid, Arc::new(result.words));
        }
    }
    Ok(Some(loaded))
}

/// Loads `multi-pack-index-<checksum>.bitmap` when the pack directory has a
/// multi-pack-index with a `RIDX` chunk (the bit-order permutation) and a
/// matching bitmap file. Returns `Ok(None)` — never an error — on any missing
/// or unusable piece, so callers fall through to single-pack bitmaps.
fn load_midx_bitmap(pack_dir: &Path, format: ObjectFormat) -> Result<Option<LoadedPackBitmap>> {
    let midx_path = pack_dir.join("multi-pack-index");
    if !midx_path.exists() {
        return Ok(None);
    }
    let Ok(midx_bytes) = fs::read(&midx_path) else {
        return Ok(None);
    };
    if midx_has_bad_ridx_chunk(&midx_bytes, format) {
        sley_core::diagnostic!(
            Stderr,
            true,
            "error: multi-pack-index reverse-index chunk is the wrong size"
        );
        sley_core::diagnostic!(
            Stderr,
            true,
            "warning: multi-pack bitmap is missing required reverse index"
        );
        return Ok(None);
    }
    let midx = match MultiPackIndex::parse(&midx_bytes, format) {
        Ok(midx) => midx,
        Err(GitError::InvalidFormat(message))
            if message == "multi-pack-index reverse-index chunk is the wrong size" =>
        {
            sley_core::diagnostic!(Stderr, true, "error: {message}");
            sley_core::diagnostic!(
                Stderr,
                true,
                "warning: multi-pack bitmap is missing required reverse index"
            );
            return Ok(None);
        }
        Err(_) => return Ok(None),
    };
    let bitmap_path = pack_dir.join(format!(
        "multi-pack-index-{}.bitmap",
        midx.checksum.to_hex()
    ));
    if !bitmap_path.exists() {
        return Ok(None);
    }
    let object_count = midx.objects.len();
    // Upstream `load_midx_revindex`: prefer the midx's own RIDX chunk unless
    // GIT_TEST_MIDX_READ_RIDX=0 disables it, else fall back to the separate
    // `multi-pack-index-<checksum>.rev` file; a trace2 data event records
    // which source supplied the permutation.
    let read_ridx_chunk = env::var("GIT_TEST_MIDX_READ_RIDX")
        .map(|value| value != "0" && !value.eq_ignore_ascii_case("false"))
        .unwrap_or(true);
    let reverse_index: Vec<u32> = match (&midx.reverse_index, read_ridx_chunk) {
        (Some(chunk), true) => {
            sley_core::trace2::data("load_midx_revindex", "source", "midx");
            chunk.clone()
        }
        _ => {
            let rev_path =
                pack_dir.join(format!("multi-pack-index-{}.rev", midx.checksum.to_hex()));
            let Ok(rev_bytes) = fs::read(&rev_path) else {
                // Without the RIDX permutation the bit numbering is unknown.
                return Ok(None);
            };
            let Ok(parsed_rev) =
                sley_pack::PackReverseIndex::parse(&rev_bytes, format, object_count)
            else {
                return Ok(None);
            };
            sley_core::trace2::data("load_midx_revindex", "source", "rev");
            parsed_rev.positions
        }
    };
    let Ok(bitmap_bytes) = fs::read(&bitmap_path) else {
        return Ok(None);
    };
    let parsed = match PackBitmapIndex::parse(&bitmap_bytes, format, object_count) {
        Ok(parsed) => parsed,
        Err(_) => return Ok(None),
    };
    if parsed.pack_checksum != midx.checksum {
        return Ok(None);
    }

    // midx.objects is in lookup (oid-sorted) order; RIDX maps bit positions
    // to lookup positions.
    let mut pack_to_oid = Vec::with_capacity(object_count);
    for &midx_pos in &reverse_index {
        let Some(entry) = midx.objects.get(midx_pos as usize) else {
            return Ok(None);
        };
        pack_to_oid.push(entry.oid);
    }
    let mut oid_to_pack = HashMap::with_capacity(object_count);
    for (pack_pos, oid) in pack_to_oid.iter().enumerate() {
        oid_to_pack.insert(*oid, pack_pos as u32);
    }
    match assemble_loaded_bitmap(parsed, object_count, pack_to_oid, oid_to_pack, |position| {
        midx.objects.get(position).map(|entry| entry.oid)
    }) {
        Ok(loaded) => Ok(Some(loaded)),
        Err(_) => Ok(None),
    }
}

fn midx_has_bad_ridx_chunk(bytes: &[u8], format: ObjectFormat) -> bool {
    let hash_len = format.raw_len();
    if bytes.len() < 12 + 12 + hash_len || &bytes[..4] != b"MIDX" {
        return false;
    }
    let chunk_count = bytes[6] as usize;
    let table_len = match (chunk_count + 1).checked_mul(12) {
        Some(table_len) => table_len,
        None => return false,
    };
    let table_end = match 12usize.checked_add(table_len) {
        Some(table_end) if table_end <= bytes.len().saturating_sub(hash_len) => table_end,
        _ => return false,
    };
    let mut entries = Vec::with_capacity(chunk_count + 1);
    let mut cursor = 12usize;
    while cursor < table_end {
        let id = [
            bytes[cursor],
            bytes[cursor + 1],
            bytes[cursor + 2],
            bytes[cursor + 3],
        ];
        let mut raw_offset = [0u8; 8];
        raw_offset.copy_from_slice(&bytes[cursor + 4..cursor + 12]);
        entries.push((id, u64::from_be_bytes(raw_offset) as usize));
        cursor += 12;
    }
    let mut oidf = None;
    let mut ridx = None;
    for pair in entries.windows(2) {
        let start = pair[0].1;
        let end = pair[1].1;
        if end < start || end > bytes.len().saturating_sub(hash_len) {
            return false;
        }
        match &pair[0].0 {
            b"OIDF" => oidf = Some((start, end)),
            b"RIDX" => ridx = Some((start, end)),
            _ => {}
        }
    }
    let Some((oidf_start, oidf_end)) = oidf else {
        return false;
    };
    let Some((ridx_start, ridx_end)) = ridx else {
        return false;
    };
    if oidf_end.saturating_sub(oidf_start) != 256 * 4 {
        return false;
    }
    let object_count_start = oidf_end - 4;
    let object_count = u32::from_be_bytes([
        bytes[object_count_start],
        bytes[object_count_start + 1],
        bytes[object_count_start + 2],
        bytes[object_count_start + 3],
    ]) as usize;
    ridx_end.saturating_sub(ridx_start) != object_count.saturating_mul(4)
}

fn load_pack_bitmap_file(
    bitmap_path: &Path,
    format: ObjectFormat,
) -> Result<Option<LoadedPackBitmap>> {
    let index_path = bitmap_path.with_extension("idx");
    if !index_path.exists() {
        return Ok(None);
    }
    let index = PackIndex::parse(&fs::read(&index_path)?, format)?;
    let object_count = index.entries.len();
    let parsed = PackBitmapIndex::parse(&fs::read(bitmap_path)?, format, object_count)?;
    if parsed.pack_checksum != index.pack_checksum {
        return Ok(None);
    }

    let mut pack_order: Vec<u32> = (0..object_count as u32).collect();
    pack_order.sort_by_key(|index_pos| index.entries[*index_pos as usize].offset);
    let mut pack_to_oid = Vec::with_capacity(object_count);
    for index_pos in &pack_order {
        pack_to_oid.push(index.entries[*index_pos as usize].oid);
    }
    let mut oid_to_pack = HashMap::with_capacity(object_count);
    for (pack_pos, oid) in pack_to_oid.iter().enumerate() {
        oid_to_pack.insert(*oid, pack_pos as u32);
    }

    assemble_loaded_bitmap(parsed, object_count, pack_to_oid, oid_to_pack, |position| {
        index.entries.get(position).map(|entry| entry.oid)
    })
    .map(Some)
}

/// Shared tail of the bitmap loaders: expands the type bitmaps, resolves the
/// per-commit entries (XOR offsets reference earlier entries in file order),
/// and maps each entry's lookup-order position back to a commit oid via
/// `lookup_oid`.
fn assemble_loaded_bitmap(
    parsed: PackBitmapIndex,
    object_count: usize,
    pack_to_oid: Vec<ObjectId>,
    oid_to_pack: HashMap<ObjectId, u32>,
    lookup_oid: impl Fn(usize) -> Option<ObjectId>,
) -> Result<LoadedPackBitmap> {
    let word_count = object_count.div_ceil(64);
    let expand = |bitmap: &sley_pack::EwahBitmap| -> Result<Vec<u64>> {
        let mut words = bitmap.to_words()?;
        words.resize(word_count, 0);
        Ok(words)
    };

    let mut resolved: Vec<Arc<Vec<u64>>> = Vec::with_capacity(parsed.entries.len());
    let mut commit_words = HashMap::with_capacity(parsed.entries.len());
    for (entry_index, entry) in parsed.entries.iter().enumerate() {
        let mut words = expand(&entry.bitmap)?;
        if entry.xor_offset > 0 {
            let base_index = entry_index - entry.xor_offset as usize;
            let base = &resolved[base_index];
            for (dst, src) in words.iter_mut().zip(base.iter()) {
                *dst ^= *src;
            }
        }
        let words = Arc::new(words);
        resolved.push(Arc::clone(&words));
        let commit_oid = lookup_oid(entry.object_position as usize)
            .ok_or_else(|| GitError::InvalidFormat("bitmap entry position out of range".into()))?;
        commit_words.insert(commit_oid, words);
    }
    let mut pseudo_merges = Vec::with_capacity(parsed.pseudo_merges.len());
    for merge in &parsed.pseudo_merges {
        pseudo_merges.push(LoadedPseudoMerge {
            commits: Arc::new(expand(&merge.commits)?),
            bitmap: Arc::new(expand(&merge.bitmap)?),
        });
    }

    Ok(LoadedPackBitmap {
        object_count: object_count as u32,
        oid_to_pack,
        pack_to_oid,
        commit_words,
        pseudo_merges,
        commits: expand(&parsed.type_bitmaps.commits)?,
        trees: expand(&parsed.type_bitmaps.trees)?,
        blobs: expand(&parsed.type_bitmaps.blobs)?,
        tags: expand(&parsed.type_bitmaps.tags)?,
    })
}

/// Result of a bitmap-assisted reachability walk: pack-position bits for
/// in-pack objects plus the "extended" objects encountered outside the
/// bitmapped pack (in first-seen order, like upstream's extended index).
pub struct BitmapWalkResult {
    pub words: Vec<u64>,
    pub extended: Vec<(ObjectId, ObjectType)>,
    pub pseudo_merges_satisfied: usize,
    pub pseudo_merges_cascades: usize,
}

/// Strategy used to compute the bitmap closure of the receiver's `have` tips.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BitmapHaveTraversal {
    /// Traditional depth-first fill-in walk.
    #[default]
    Classic,
    /// Find the first have-covered commits reached from wants, then fill only
    /// those boundary tips instead of expanding unrelated have-side objects.
    Boundary,
}

impl BitmapHaveTraversal {
    fn trace_label(self) -> &'static str {
        match self {
            Self::Classic => "haves/classic",
            Self::Boundary => "haves/boundary",
        }
    }
}

impl BitmapWalkResult {
    /// Removes everything reachable in `haves` from this result.
    pub fn subtract(&mut self, haves: &BitmapWalkResult) {
        for (dst, src) in self.words.iter_mut().zip(haves.words.iter()) {
            *dst &= !*src;
        }
        let have_ext: HashSet<ObjectId> = haves.extended.iter().map(|(oid, _)| *oid).collect();
        self.extended.retain(|(oid, _)| !have_ext.contains(oid));
    }

    fn union(&mut self, other: &BitmapWalkResult) {
        for (dst, src) in self.words.iter_mut().zip(other.words.iter()) {
            *dst |= *src;
        }
        let mut seen = self
            .extended
            .iter()
            .map(|(oid, _)| *oid)
            .collect::<HashSet<_>>();
        self.extended.extend(
            other
                .extended
                .iter()
                .filter(|(oid, _)| seen.insert(*oid))
                .copied(),
        );
        self.pseudo_merges_satisfied += other.pseudo_merges_satisfied;
        self.pseudo_merges_cascades += other.pseudo_merges_cascades;
    }
}

/// Computes the set of objects reachable from `roots` using stored bitmaps
/// where available and a fill-in object walk where not — the consult half of
/// the bitmap engine (upstream `find_objects` + `fill_in_bitmap`).
///
/// Roots may be any object type; tag chains are peeled with every tag object
/// itself included, like the pending-object handling in
/// `prepare_bitmap_walk`. When `include_objects` is false only commits are
/// walked (tree contents of fill-in commits are not marked) — callers that
/// only count/enumerate commits mask with the commit type bitmap, so the
/// extra non-commit bits OR-ed in from stored (closed) bitmaps are harmless.
pub fn bitmap_reachable(
    bitmap: &LoadedPackBitmap,
    db: &impl ObjectReader,
    format: ObjectFormat,
    roots: &[ObjectId],
    include_objects: bool,
) -> Result<BitmapWalkResult> {
    bitmap_reachable_fill(bitmap, db, format, roots, include_objects)
}

/// Compute wants minus haves using the selected have-side bitmap traversal.
/// The trace2 region is emitted here, around real bitmap-engine work, so every
/// transport/CLI consumer observes the same strategy decision.
pub fn bitmap_reachable_excluding_haves(
    bitmap: &LoadedPackBitmap,
    db: &impl ObjectReader,
    format: ObjectFormat,
    want_roots: &[ObjectId],
    have_roots: &[ObjectId],
    include_objects: bool,
    have_traversal: BitmapHaveTraversal,
) -> Result<BitmapWalkResult> {
    let mut result = bitmap_reachable(bitmap, db, format, want_roots, include_objects)?;
    if have_roots.is_empty() {
        return Ok(result);
    }
    sley_core::trace2::region("bitmap", have_traversal.trace_label());
    let haves = match have_traversal {
        BitmapHaveTraversal::Classic => {
            bitmap_reachable(bitmap, db, format, have_roots, include_objects)?
        }
        BitmapHaveTraversal::Boundary => {
            bitmap_boundary_haves(bitmap, db, format, want_roots, have_roots, include_objects)?.0
        }
    };
    result.subtract(&haves);
    Ok(result)
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct BitmapBoundaryStats {
    have_commits_walked: usize,
    want_commits_walked: usize,
    boundary_tips_filled: usize,
}

/// Upstream `find_boundary_objects` shape: seed coverage from have roots with
/// stored bitmaps, walk uncovered haves as commit metadata only, find the first
/// have-covered commits reached from wants, and perform object fill-in solely
/// from those boundary tips. Have-side branches that never intersect wants are
/// never expanded into trees/blobs.
fn bitmap_boundary_haves(
    bitmap: &LoadedPackBitmap,
    db: &impl ObjectReader,
    format: ObjectFormat,
    want_roots: &[ObjectId],
    have_roots: &[ObjectId],
    include_objects: bool,
) -> Result<(BitmapWalkResult, BitmapBoundaryStats)> {
    let mut base = BitmapWalkResult {
        words: vec![0; bitmap.word_count()],
        extended: Vec::new(),
        pseudo_merges_satisfied: 0,
        pseudo_merges_cascades: 0,
    };
    let mut stats = BitmapBoundaryStats::default();
    let mut have_commits = HashSet::new();
    let mut pending = have_roots.to_vec();
    while let Some(oid) = pending.pop() {
        if bitmap_result_contains(&base, bitmap, &oid) || !have_commits.insert(oid) {
            continue;
        }
        let object = db.read_object(&oid)?;
        if object.object_type != ObjectType::Commit {
            // The boundary optimization is commit-specific. Preserve exact
            // semantics for tag/tree/blob negative roots via classic fill.
            return Ok((
                bitmap_reachable(bitmap, db, format, have_roots, include_objects)?,
                stats,
            ));
        }
        if bitmap.bitmap_for_commit(&oid).is_some() {
            let covered = bitmap_reachable(bitmap, db, format, &[oid], include_objects)?;
            base.union(&covered);
            continue;
        }
        stats.have_commits_walked += 1;
        let commit = Commit::parse_ref(format, &object.body)?;
        pending.extend(grafted_parents(db, &oid, commit.parents));
    }

    let mut boundary = Vec::new();
    let mut seen_wants = HashSet::new();
    let mut pending = want_roots.to_vec();
    while let Some(oid) = pending.pop() {
        if !seen_wants.insert(oid) {
            continue;
        }
        if have_commits.contains(&oid) || bitmap_result_contains(&base, bitmap, &oid) {
            boundary.push(oid);
            continue;
        }
        let object = db.read_object(&oid)?;
        if object.object_type != ObjectType::Commit {
            return Ok((
                bitmap_reachable(bitmap, db, format, have_roots, include_objects)?,
                stats,
            ));
        }
        stats.want_commits_walked += 1;
        let commit = Commit::parse_ref(format, &object.body)?;
        pending.extend(grafted_parents(db, &oid, commit.parents));
    }

    boundary.sort_by(|left, right| left.as_bytes().cmp(right.as_bytes()));
    boundary.dedup();
    boundary.retain(|oid| !bitmap_result_contains(&base, bitmap, oid));
    stats.boundary_tips_filled = boundary.len();
    if !boundary.is_empty() {
        let fill = bitmap_reachable(bitmap, db, format, &boundary, include_objects)?;
        base.union(&fill);
    }
    Ok((base, stats))
}

fn bitmap_result_contains(
    result: &BitmapWalkResult,
    bitmap: &LoadedPackBitmap,
    oid: &ObjectId,
) -> bool {
    match bitmap.pack_position(oid) {
        Some(position) => bitset_get(&result.words, position),
        None => result
            .extended
            .iter()
            .any(|(candidate, _)| candidate == oid),
    }
}

#[cfg(test)]
mod bitmap_boundary_tests {
    use super::*;

    #[test]
    fn boundary_haves_match_classic_while_filling_only_intersection_tip() {
        for format in [ObjectFormat::Sha1, ObjectFormat::Sha256] {
            let root = unique_temp_path(&env::temp_dir());
            let db = FileObjectDatabase::new(root.join("objects"), format);
            let tree = db
                .write_object(EncodedObject::new(ObjectType::Tree, Vec::new()))
                .expect("write tree");
            let base = write_commit(&db, format, tree, &[], b"base\n");
            let shared = write_commit(&db, format, tree, &[base], b"shared\n");
            let want = write_commit(&db, format, tree, &[shared], b"want\n");
            let unrelated_have = write_commit(&db, format, tree, &[shared], b"have\n");
            let bitmap = empty_loaded_bitmap();

            let classic = bitmap_reachable_excluding_haves(
                &bitmap,
                &db,
                format,
                &[want],
                &[unrelated_have],
                true,
                BitmapHaveTraversal::Classic,
            )
            .expect("classic have traversal");
            let boundary = bitmap_reachable_excluding_haves(
                &bitmap,
                &db,
                format,
                &[want],
                &[unrelated_have],
                true,
                BitmapHaveTraversal::Boundary,
            )
            .expect("boundary have traversal");
            assert_eq!(object_set(&classic), object_set(&boundary));
            assert_eq!(object_set(&boundary), HashSet::from([want]));

            let (boundary_haves, stats) =
                bitmap_boundary_haves(&bitmap, &db, format, &[want], &[unrelated_have], true)
                    .expect("boundary have set");
            assert_eq!(stats.have_commits_walked, 3);
            assert_eq!(stats.want_commits_walked, 1);
            assert_eq!(stats.boundary_tips_filled, 1);
            let covered = object_set(&boundary_haves);
            assert!(covered.contains(&shared));
            assert!(covered.contains(&base));
            assert!(!covered.contains(&unrelated_have));
            fs::remove_dir_all(root).expect("remove test repository");
        }
    }

    fn write_commit(
        db: &FileObjectDatabase,
        format: ObjectFormat,
        tree: ObjectId,
        parents: &[ObjectId],
        message: &[u8],
    ) -> ObjectId {
        db.write_object(EncodedObject::new(
            ObjectType::Commit,
            Commit {
                tree,
                parents: parents.to_vec(),
                author: b"A <a@example.com> 1 +0000".to_vec(),
                committer: b"A <a@example.com> 1 +0000".to_vec(),
                encoding: None,
                message: message.to_vec(),
            }
            .write(),
        ))
        .unwrap_or_else(|error| panic!("write {format:?} commit: {error}"))
    }

    fn empty_loaded_bitmap() -> LoadedPackBitmap {
        LoadedPackBitmap {
            object_count: 0,
            oid_to_pack: HashMap::new(),
            pack_to_oid: Vec::new(),
            commit_words: HashMap::new(),
            pseudo_merges: Vec::new(),
            commits: Vec::new(),
            trees: Vec::new(),
            blobs: Vec::new(),
            tags: Vec::new(),
        }
    }

    fn object_set(result: &BitmapWalkResult) -> HashSet<ObjectId> {
        result.extended.iter().map(|(oid, _)| *oid).collect()
    }
}

fn bitmap_reachable_fill(
    bitmap: &LoadedPackBitmap,
    db: &impl ObjectReader,
    format: ObjectFormat,
    roots: &[ObjectId],
    include_objects: bool,
) -> Result<BitmapWalkResult> {
    let mut walk = BitmapFillWalk {
        bitmap,
        words: vec![0u64; bitmap.word_count()],
        extended: Vec::new(),
        extended_seen: HashSet::new(),
    };
    let mut commit_stack = Vec::new();

    for root in roots {
        let mut oid = *root;
        // Peel tag chains, marking each tag object on the way.
        loop {
            let object = db.read_object(&oid)?;
            match object.object_type {
                ObjectType::Tag => {
                    walk.mark(&oid, ObjectType::Tag);
                    let tag = Tag::parse_ref(format, &object.body)?;
                    oid = tag.object;
                }
                ObjectType::Commit => {
                    commit_stack.push(oid);
                    break;
                }
                ObjectType::Tree => {
                    walk.mark_tree_closure(db, format, &oid)?;
                    break;
                }
                ObjectType::Blob => {
                    walk.mark(&oid, ObjectType::Blob);
                    break;
                }
            }
        }
    }

    while let Some(oid) = commit_stack.pop() {
        if let Some(position) = bitmap.pack_position(&oid) {
            if bitset_get(&walk.words, position) {
                continue;
            }
            if let Some(stored) = bitmap.bitmap_for_commit(&oid) {
                bitset_or(&mut walk.words, stored);
                continue;
            }
            bitset_set(&mut walk.words, position);
        } else {
            if walk.extended_seen.contains(&oid) {
                continue;
            }
            walk.extended_seen.insert(oid);
            walk.extended.push((oid, ObjectType::Commit));
        }
        let object = db.read_object(&oid)?;
        let commit = Commit::parse_ref(format, &object.body)?;
        commit_stack.extend(grafted_parents(db, &oid, commit.parents));
        if include_objects {
            walk.mark_tree_closure(db, format, &commit.tree)?;
        }
    }

    let (pseudo_merges_satisfied, pseudo_merges_cascades) =
        bitmap_cascade_pseudo_merges(bitmap, &mut walk.words);

    Ok(BitmapWalkResult {
        words: walk.words,
        extended: walk.extended,
        pseudo_merges_satisfied,
        pseudo_merges_cascades,
    })
}

fn bitmap_cascade_pseudo_merges(bitmap: &LoadedPackBitmap, words: &mut [u64]) -> (usize, usize) {
    if bitmap.pseudo_merges.is_empty() {
        return (0, 0);
    }
    let mut satisfied = vec![false; bitmap.pseudo_merges.len()];
    let mut total = 0usize;
    loop {
        let mut any = false;
        for (index, merge) in bitmap.pseudo_merges.iter().enumerate() {
            if satisfied[index] || !bitset_is_subset(merge.commits.as_slice(), words) {
                continue;
            }
            bitset_or(words, merge.bitmap.as_slice());
            satisfied[index] = true;
            any = true;
            total += 1;
        }
        if !any {
            break;
        }
    }
    (total, usize::from(total > 0))
}

struct BitmapFillWalk<'a> {
    bitmap: &'a LoadedPackBitmap,
    words: Vec<u64>,
    extended: Vec<(ObjectId, ObjectType)>,
    extended_seen: HashSet<ObjectId>,
}

impl BitmapFillWalk<'_> {
    /// Marks one object; returns false when it was already marked.
    fn mark(&mut self, oid: &ObjectId, object_type: ObjectType) -> bool {
        if let Some(position) = self.bitmap.pack_position(oid) {
            if bitset_get(&self.words, position) {
                return false;
            }
            bitset_set(&mut self.words, position);
            true
        } else {
            if !self.extended_seen.insert(*oid) {
                return false;
            }
            self.extended.push((*oid, object_type));
            true
        }
    }

    /// Marks `tree` and everything below it, skipping subtrees already marked
    /// (a set in-pack bit means its closure is covered: either it came from a
    /// stored — closed — bitmap, or this walk already expanded it).
    fn mark_tree_closure(
        &mut self,
        db: &impl ObjectReader,
        format: ObjectFormat,
        tree: &ObjectId,
    ) -> Result<()> {
        if !self.mark(tree, ObjectType::Tree) {
            return Ok(());
        }
        let object = db.read_object(tree)?;
        for entry in TreeEntries::new(format, &object.body) {
            let entry = entry?;
            if entry.is_gitlink() {
                continue;
            }
            if entry.is_tree() {
                self.mark_tree_closure(db, format, &entry.oid)?;
            } else {
                self.mark(&entry.oid, ObjectType::Blob);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod bitmap_name_hash_tests {
    use super::pack_name_hash;

    #[test]
    fn v1_name_hash_matches_upstream_stability_vectors() {
        assert_eq!(pack_name_hash(b"first"), 2_582_249_472);
        assert_eq!(pack_name_hash(b"second"), 2_289_942_528);
        assert_eq!(pack_name_hash(b"third"), 2_300_837_888);
        assert_eq!(
            pack_name_hash(b"a/one-long-enough-for-collisions"),
            2_544_516_325
        );
    }
}

#[cfg(test)]
mod reachable_pack_staging_tests {
    use super::*;

    #[derive(Default)]
    struct MapReader {
        objects: HashMap<ObjectId, Arc<EncodedObject>>,
    }

    impl ObjectReader for MapReader {
        fn read_object(&self, oid: &ObjectId) -> Result<Arc<EncodedObject>> {
            self.objects
                .get(oid)
                .cloned()
                .ok_or_else(|| GitError::object_not_found_in(*oid, MissingObjectContext::Read))
        }
    }

    fn blob_reader(count: usize) -> (MapReader, Vec<ObjectId>) {
        let format = ObjectFormat::Sha1;
        let mut reader = MapReader::default();
        let mut starts = Vec::new();
        for index in 0..count {
            let object = Arc::new(EncodedObject::new(
                ObjectType::Blob,
                format!("blob-{index}").into_bytes(),
            ));
            let oid = object.object_id(format).expect("blob object id");
            reader.objects.insert(oid, object);
            starts.push(oid);
        }
        (reader, starts)
    }

    fn insert_object(reader: &mut MapReader, object: EncodedObject) -> ObjectId {
        let object = Arc::new(object);
        let oid = object.object_id(ObjectFormat::Sha1).expect("object id");
        reader.objects.insert(oid, object);
        oid
    }

    fn one_entry_tree(name: &[u8], oid: ObjectId) -> EncodedObject {
        let mut body = b"100644 ".to_vec();
        body.extend_from_slice(name);
        body.push(0);
        body.extend_from_slice(oid.as_bytes());
        EncodedObject::new(ObjectType::Tree, body)
    }

    fn commit_for_tree(tree: ObjectId, message: &str) -> EncodedObject {
        EncodedObject::new(
            ObjectType::Commit,
            format!(
                "tree {}\nauthor A <a@example.com> 1 +0000\ncommitter A <a@example.com> 1 +0000\n\n{message}\n",
                tree.to_hex()
            )
            .into_bytes(),
        )
    }

    #[test]
    fn natural_and_repack_traversal_select_their_established_first_path() {
        let mut reader = MapReader::default();
        let shared = insert_object(
            &mut reader,
            EncodedObject::new(ObjectType::Blob, b"shared".to_vec()),
        );
        let first_tree = insert_object(&mut reader, one_entry_tree(b"first", shared));
        let second_tree = insert_object(&mut reader, one_entry_tree(b"second", shared));
        let first = insert_object(&mut reader, commit_for_tree(first_tree, "first"));
        let second = insert_object(&mut reader, commit_for_tree(second_tree, "second"));

        let natural = collect_reachable_pack_objects_for_write_with_order(
            &reader,
            ObjectFormat::Sha1,
            [first, second],
            &HashSet::new(),
            false,
            ReachablePackTraversal::Natural,
        )
        .expect("natural traversal");
        let legacy = collect_reachable_pack_objects_for_write_with_order(
            &reader,
            ObjectFormat::Sha1,
            [first, second],
            &HashSet::new(),
            false,
            ReachablePackTraversal::RepackLegacy,
        )
        .expect("legacy traversal");

        let ReachablePackObjectsForWrite::Buffered {
            objects: natural_objects,
            name_hashes: natural_hashes,
        } = natural
        else {
            panic!("small natural traversal must stay buffered");
        };
        let ReachablePackObjectsForWrite::Buffered {
            objects: legacy_objects,
            name_hashes: legacy_hashes,
        } = legacy
        else {
            panic!("small legacy traversal must stay buffered");
        };
        assert_eq!(
            natural_objects
                .iter()
                .map(|entry| entry.oid)
                .collect::<Vec<_>>(),
            vec![first, first_tree, shared, second, second_tree]
        );
        assert_eq!(
            legacy_objects
                .iter()
                .map(|entry| entry.oid)
                .collect::<Vec<_>>(),
            vec![second, second_tree, shared, first, first_tree]
        );
        assert_eq!(natural_hashes[&shared], pack_name_hash(b"first"));
        assert_eq!(legacy_hashes[&shared], pack_name_hash(b"second"));
    }

    #[test]
    fn reachable_pack_streaming_threshold_is_exact_and_canonical() {
        assert_eq!(REACHABLE_PACK_STREAMING_MIN_OBJECTS, 32);
        let (reader, starts) = blob_reader(REACHABLE_PACK_STREAMING_MIN_OBJECTS - 1);
        let buffered = collect_reachable_pack_objects_for_write(
            &reader,
            ObjectFormat::Sha1,
            starts,
            &HashSet::new(),
        )
        .expect("collect buffered objects");
        assert!(matches!(
            buffered,
            ReachablePackObjectsForWrite::Buffered { objects, .. }
                if objects.len() == REACHABLE_PACK_STREAMING_MIN_OBJECTS - 1
        ));

        let (reader, starts) = blob_reader(REACHABLE_PACK_STREAMING_MIN_OBJECTS);
        let traversal_order = starts.clone();
        let streaming = collect_reachable_pack_objects_for_write(
            &reader,
            ObjectFormat::Sha1,
            starts.iter().copied(),
            &HashSet::new(),
        )
        .expect("collect streaming metadata");
        assert!(matches!(
            streaming,
            ReachablePackObjectsForWrite::Streaming(metadata)
                if metadata.len() == REACHABLE_PACK_STREAMING_MIN_OBJECTS
        ));

        let mut pack = Vec::new();
        write_reachable_pack_to_writer_with_options_and_cancel(
            &reader,
            ObjectFormat::Sha1,
            starts,
            &HashSet::new(),
            &PackWriteOptions::new().with_reorder(false),
            &mut pack,
            CancelFlag::never(),
        )
        .expect("write traversal-ordered pack")
        .expect("non-empty traversal-ordered pack");
        let parsed = PackFile::parse(&pack, ObjectFormat::Sha1).expect("parse traversal pack");
        assert_eq!(
            parsed
                .entries
                .iter()
                .map(|entry| entry.entry.oid)
                .collect::<Vec<_>>(),
            traversal_order,
            "disabling reorder must preserve traversal order across the streaming threshold"
        );

        let oid = |suffix: &str| {
            ObjectId::from_hex(
                ObjectFormat::Sha1,
                &format!("000000000000000000000000000000000000000{suffix}"),
            )
            .expect("planning object id")
        };
        let mut metadata = vec![
            ReachablePackObjectMeta {
                oid: oid("4"),
                object_type: ObjectType::Commit,
                size: 1,
                name_hash: 0,
            },
            ReachablePackObjectMeta {
                oid: oid("3"),
                object_type: ObjectType::Tree,
                size: 1,
                name_hash: 0,
            },
            ReachablePackObjectMeta {
                oid: oid("2"),
                object_type: ObjectType::Blob,
                size: 1,
                name_hash: 0,
            },
            ReachablePackObjectMeta {
                oid: oid("1"),
                object_type: ObjectType::Tag,
                size: 1,
                name_hash: 0,
            },
        ];
        sort_reachable_pack_metadata(&mut metadata);
        assert_eq!(
            metadata
                .iter()
                .map(|entry| entry.object_type)
                .collect::<Vec<_>>(),
            vec![
                ObjectType::Tag,
                ObjectType::Blob,
                ObjectType::Tree,
                ObjectType::Commit,
            ]
        );
    }

    #[test]
    fn staged_reachable_pack_preserves_target_on_empty_and_failure() {
        let format = ObjectFormat::Sha1;
        let root = unique_temp_path(&env::temp_dir());
        let database = FileObjectDatabase::new(root.join("objects"), format);
        let pack_dir = root.join("prepared");
        fs::create_dir_all(&pack_dir).expect("create prepared directory");
        let target = pack_dir.join("target.pack");
        fs::write(&target, b"previous-pack").expect("write existing target");

        let empty = build_reachable_pack_file(
            &database,
            format,
            std::iter::empty(),
            &HashSet::new(),
            &target,
        )
        .expect("empty walk");
        assert!(empty.is_none());
        assert_eq!(fs::read(&target).expect("read target"), b"previous-pack");

        let missing_tree = ObjectId::from_hex(format, "ffffffffffffffffffffffffffffffffffffffff")
            .expect("missing tree id");
        let commit = database
            .write_object(EncodedObject::new(
                ObjectType::Commit,
                Commit {
                    tree: missing_tree,
                    parents: Vec::new(),
                    author: b"A <a@example.com> 1 +0000".to_vec(),
                    committer: b"A <a@example.com> 1 +0000".to_vec(),
                    encoding: None,
                    message: b"missing tree\n".to_vec(),
                }
                .write(),
            ))
            .expect("write commit");
        build_reachable_pack_file(&database, format, [commit], &HashSet::new(), &target)
            .expect_err("missing tree must abort staging");
        assert_eq!(fs::read(&target).expect("read target"), b"previous-pack");
        assert!(
            fs::read_dir(&pack_dir)
                .expect("list prepared directory")
                .filter_map(std::result::Result::ok)
                .all(|entry| !entry.file_name().to_string_lossy().starts_with("tmp_obj_")),
            "failed and empty builds must remove temporary packs"
        );

        let blob = database
            .write_object(EncodedObject::new(
                ObjectType::Blob,
                b"replacement".to_vec(),
            ))
            .expect("write replacement blob");
        let prepared =
            build_reachable_pack_file(&database, format, [blob], &HashSet::new(), &target)
                .expect("stage replacement")
                .expect("non-empty replacement");
        let bytes = fs::read(&target).expect("read prepared pack");
        let parsed = PackFile::parse(&bytes, format).expect("parse prepared pack");
        assert_eq!(prepared.pack_size, bytes.len() as u64);
        assert_eq!(prepared.checksum, parsed.checksum);
        assert_eq!(prepared.object_count, 1);
        fs::remove_dir_all(root).expect("remove staging fixture");
    }
}
