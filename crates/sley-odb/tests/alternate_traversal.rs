//! Lookups across ordered alternates (ruling c-7411775224, sley#289).
//!
//! Alternate A lists an unrelated pack that cannot be bound; alternate B holds
//! the requested object. Every lookup entry must read past A to B. When no
//! alternate supplies the object, the first bind error is reported; a pack that
//! vanished at open (a concurrent repack) is skipped like git does.
#![cfg(unix)]

use sley_core::diagnostics::{DiagnosticSink, DiagnosticStream, Diagnostics};
use sley_core::{GitError, ObjectFormat, ObjectId};
use sley_object::{EncodedObject, ObjectType};
use sley_odb::{FileObjectDatabase, ObjectReader, ObjectWriter, PackOpenError};
use sley_pack::{MultiPackIndex, MultiPackIndexEntry, PackFile, PackWrite};
use std::collections::HashSet;
use std::error::Error;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};
use std::{fs, io};

const FORMAT: ObjectFormat = ObjectFormat::Sha1;

/// Alternate A's pack-set corruptions. The first five are bind failures
/// (`InvalidData`): a dangling `.pack` link is present, so it is refused.
/// `VanishedPack` is a payload gone with its `.idx` left behind: absence.
#[derive(Clone, Copy, Debug)]
enum Corruption {
    TruncatedIdx,
    TruncatedIdxWithMidx,
    IdxTrailerMismatch,
    MidxOnlyNameMismatch,
    DanglingPack,
    VanishedPack,
}

const CORRUPTIONS: [Corruption; 6] = [
    Corruption::TruncatedIdx,
    Corruption::TruncatedIdxWithMidx,
    Corruption::IdxTrailerMismatch,
    Corruption::MidxOnlyNameMismatch,
    Corruption::DanglingPack,
    Corruption::VanishedPack,
];

struct Root(PathBuf);

impl Root {
    fn new(label: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "sley-alternate-traversal-{label}-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&path);
        Self(path)
    }
}

impl Drop for Root {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn blob(body: &str) -> EncodedObject {
    EncodedObject::new(ObjectType::Blob, body.as_bytes().to_vec())
}

fn undeltified(object: &EncodedObject) -> PackWrite {
    PackFile::write_undeltified(&[object], FORMAT).expect("write fixture pack")
}

/// An alternate store whose only pack holds an unrelated object, damaged as
/// `corruption` says. Returns the objects directory and the damaged pack path.
fn broken_alternate(dir: &Path, corruption: Corruption, label: &str) -> PathBuf {
    let store = FileObjectDatabase::new(dir, FORMAT);
    let unrelated = undeltified(&blob(&format!("unrelated object in {label}")));
    let installed = store.install_pack(&unrelated).expect("install pack");
    if matches!(
        corruption,
        Corruption::TruncatedIdxWithMidx | Corruption::MidxOnlyNameMismatch
    ) {
        let entry = &unrelated.entries[0];
        let midx = MultiPackIndex::write(
            FORMAT,
            1,
            &[format!("{}.idx", installed.pack_name)],
            &[MultiPackIndexEntry {
                oid: entry.oid,
                pack_int_id: 0,
                offset: entry.offset,
                force_large_offset: false,
            }],
        )
        .expect("write MIDX");
        fs::write(dir.join("pack/multi-pack-index"), midx).expect("install MIDX");
    }
    let other = undeltified(&blob(&format!("another unrelated object in {label}")));
    match corruption {
        Corruption::TruncatedIdx | Corruption::TruncatedIdxWithMidx => {
            fs::OpenOptions::new()
                .write(true)
                .open(&installed.index_path)
                .and_then(|index| index.set_len(4))
                .expect("truncate index");
        }
        Corruption::IdxTrailerMismatch => {
            fs::write(&installed.index_path, other.index).expect("install mismatched index");
        }
        Corruption::MidxOnlyNameMismatch => {
            fs::remove_file(&installed.index_path).expect("remove sidecar");
            fs::write(&installed.pack_path, other.pack).expect("replace pack under old name");
        }
        Corruption::DanglingPack => {
            fs::remove_file(&installed.pack_path).expect("remove payload");
            symlink(dir.join("pack/missing"), &installed.pack_path).expect("break pack open");
        }
        Corruption::VanishedPack => {
            fs::remove_file(&installed.pack_path).expect("remove payload");
        }
    }
    installed.pack_path
}

fn configure_alternates(local: &Path, alternates: &[&Path]) {
    fs::create_dir_all(local.join("info")).expect("create local info directory");
    let listed: String = alternates
        .iter()
        .map(|path| format!("{}\n", path.display()))
        .collect();
    fs::write(local.join("info/alternates"), listed).expect("configure ordered alternates");
}

/// The `PackOpenError` behind `error`, if any.
fn pack_open_error(error: &GitError) -> Option<&PackOpenError> {
    let mut source = error.source();
    while let Some(cause) = source {
        if let Some(open) = cause.downcast_ref::<PackOpenError>() {
            return Some(open);
        }
        source = cause.source();
    }
    None
}

/// The lookup entries under test, each on a fresh handle so no call warms
/// another's caches. `Ok(true)` means the entry found the object.
const ENTRIES: [&str; 7] = [
    "contains",
    "object_storage_info",
    "read_object_header",
    "presence_checker",
    "presence_checker_without_refresh",
    "write_object",
    "read_object",
];

fn run_entry(
    entry: &str,
    local: &Path,
    target: &EncodedObject,
    oid: &ObjectId,
) -> sley_core::Result<bool> {
    let db = FileObjectDatabase::new(local, FORMAT);
    match entry {
        "contains" => db.contains(oid),
        "object_storage_info" => db.object_storage_info(oid).map(|info| info.is_some()),
        "read_object_header" => db
            .read_object_header(oid)
            .map(|header| header == Some((target.object_type, target.body.len() as u64))),
        "presence_checker" => db.presence_checker().contains(oid),
        "presence_checker_without_refresh" => db.presence_checker().contains_without_refresh(oid),
        // `write_object` freshens an existing copy instead of writing a new one.
        "write_object" => db.write_object(target.clone()).map(|written| {
            assert_eq!(written, *oid);
            !db.loose()
                .object_path(oid)
                .expect("loose object path")
                .exists()
        }),
        "read_object" => db.read_object(oid).map(|object| object.body == target.body),
        _ => unreachable!("unknown entry"),
    }
}

#[test]
fn a_broken_earlier_alternate_never_hides_a_later_one() {
    let root = Root::new("read-past");
    let mut failures = Vec::new();
    let mut cells = 0;
    for corruption in CORRUPTIONS {
        let case = root.0.join(format!("{corruption:?}"));
        broken_alternate(&case.join("a"), corruption, "A");
        let b = FileObjectDatabase::new(case.join("b"), FORMAT);
        let target = blob(&format!("requested object only in B ({corruption:?})"));
        let target_pack = undeltified(&target);
        let oid = target_pack.entries[0].oid;
        let b_pack = b.install_pack(&target_pack).expect("install B's pack");
        let local = case.join("local");
        configure_alternates(&local, &[&case.join("a"), &case.join("b")]);

        for entry in ENTRIES {
            cells += 1;
            let pack = fs::File::open(&b_pack.pack_path).expect("open B's pack");
            pack.set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(1))
                .expect("backdate B's pack");
            let outcome = run_entry(entry, &local, &target, &oid);
            let freshened = || {
                pack.metadata()
                    .and_then(|metadata| metadata.modified())
                    .expect("read B's mtime")
                    > SystemTime::UNIX_EPOCH + Duration::from_secs(1)
            };
            let verdict = match outcome {
                Ok(true) if entry != "write_object" || freshened() => "OK".to_owned(),
                Ok(_) => "MISS".to_owned(),
                Err(error) => format!("ERROR {error}"),
            };
            println!("cell {corruption:?} {entry} {verdict}");
            if verdict != "OK" {
                failures.push(format!("{corruption:?} {entry}: {verdict}"));
            }
        }
    }
    println!(
        "cells: {} OK, {} failed",
        cells - failures.len(),
        failures.len()
    );
    assert!(failures.is_empty(), "{failures:#?}");
}

#[test]
fn with_no_supplier_the_first_bind_error_is_reported() {
    let root = Root::new("first-error");
    let a_pack = broken_alternate(&root.0.join("a"), Corruption::TruncatedIdx, "A");
    let b_pack = broken_alternate(&root.0.join("b"), Corruption::IdxTrailerMismatch, "B");
    let local = root.0.join("local");
    configure_alternates(&local, &[&root.0.join("a"), &root.0.join("b")]);
    let target = blob("object in no store");
    let oid = target.object_id(FORMAT).expect("object id");

    // `write_object` answers no lookup: it writes (see the r9 write test).
    for entry in ENTRIES.into_iter().filter(|entry| *entry != "write_object") {
        let error = run_entry(entry, &local, &target, &oid).expect_err(&format!(
            "{entry}: a failed alternate and no supplier is an error"
        ));
        let open = pack_open_error(&error)
            .unwrap_or_else(|| panic!("{entry}: expected A's PackOpenError, got {error:?}"));
        assert_eq!(open.pack_path, a_pack, "{entry}: first error wins");
        assert_ne!(open.pack_path, b_pack);
        assert_eq!(open.source.kind(), io::ErrorKind::InvalidData, "{entry}");
    }
}

#[test]
fn a_vanished_pack_is_skipped_and_a_later_bind_error_is_reported() {
    let root = Root::new("vanished-then-broken");
    broken_alternate(&root.0.join("a"), Corruption::VanishedPack, "A");
    let b_pack = broken_alternate(&root.0.join("b"), Corruption::MidxOnlyNameMismatch, "B");
    let local = root.0.join("local");
    configure_alternates(&local, &[&root.0.join("a"), &root.0.join("b")]);
    let target = blob("object in no store");
    let oid = target.object_id(FORMAT).expect("object id");

    // `write_object` answers no lookup: it writes (see the r9 write test).
    for entry in ENTRIES.into_iter().filter(|entry| *entry != "write_object") {
        let error = run_entry(entry, &local, &target, &oid)
            .expect_err(&format!("{entry}: B's bind error must be reported"));
        let open = pack_open_error(&error)
            .unwrap_or_else(|| panic!("{entry}: expected B's PackOpenError, got {error:?}"));
        assert_eq!(open.pack_path, b_pack, "{entry}");
        assert_eq!(open.source.kind(), io::ErrorKind::InvalidData, "{entry}");
    }
}

#[test]
fn a_vanished_pack_alone_reads_as_absent() {
    let root = Root::new("vanished-only");
    broken_alternate(&root.0.join("a"), Corruption::VanishedPack, "A");
    let local = root.0.join("local");
    configure_alternates(&local, &[&root.0.join("a")]);
    let target = blob("object in no store");
    let oid = target.object_id(FORMAT).expect("object id");
    let open = || FileObjectDatabase::new(&local, FORMAT);

    assert!(
        !open()
            .contains(&oid)
            .expect("contains skips a vanished pack")
    );
    assert!(
        open()
            .object_storage_info(&oid)
            .expect("info skips it")
            .is_none()
    );
    assert!(
        !open()
            .presence_checker()
            .contains(&oid)
            .expect("presence skips it")
    );
    let error = open().read_object(&oid).expect_err("absent object");
    assert!(matches!(error, GitError::NotFound(_)), "{error:?}");
    // With nothing to freshen, the write stores the object locally.
    let db = open();
    assert_eq!(db.write_object(target).expect("write new object"), oid);
    assert!(db.loose().object_path(&oid).expect("path").exists());
}

/// Collects stderr diagnostics, one entry per emitted line.
#[derive(Clone, Default)]
struct Stderr(Arc<Mutex<Vec<String>>>);

impl DiagnosticSink for Stderr {
    fn write(&self, stream: DiagnosticStream, bytes: &[u8]) -> io::Result<()> {
        if stream == DiagnosticStream::Stderr {
            let mut lines = self.0.lock().expect("diagnostic lines");
            lines.extend(String::from_utf8_lossy(bytes).lines().map(str::to_owned));
        }
        Ok(())
    }
}

/// Ruling c-7412212404 (i) and r9 item 3: with a damaged alternate A and the
/// object in no store, `write_object` writes the loose copy and warns once,
/// naming A and the error kind. A vanished pack (absence) warns nothing.
#[test]
fn r9_write_object_writes_locally_past_a_damaged_alternate_and_warns_once() {
    let root = Root::new("write-past");
    for corruption in CORRUPTIONS {
        let case = root.0.join(format!("{corruption:?}"));
        let a = case.join("a");
        broken_alternate(&a, corruption, "A");
        let local = case.join("local");
        configure_alternates(&local, &[&a]);
        let target = blob(&format!("object written past A ({corruption:?})"));
        let oid = target.object_id(FORMAT).expect("object id");

        let stderr = Stderr::default();
        let db = FileObjectDatabase::new(&local, FORMAT);
        let written = Diagnostics::new(stderr.clone()).scope(|| db.write_object(target.clone()));
        assert_eq!(
            written.unwrap_or_else(|error| panic!("{corruption:?}: write failed: {error}")),
            oid
        );
        assert!(
            db.loose().object_path(&oid).expect("path").exists(),
            "{corruption:?}: loose copy written"
        );
        let read = FileObjectDatabase::new(&local, FORMAT)
            .read_object(&oid)
            .expect("the written object reads back");
        assert_eq!(read.body, target.body, "{corruption:?}");

        let lines = stderr.0.lock().expect("lines").clone();
        let warnings: Vec<_> = lines
            .iter()
            .filter(|line| line.starts_with("warning:"))
            .collect();
        if matches!(corruption, Corruption::VanishedPack) {
            assert!(warnings.is_empty(), "absence is not a failure: {lines:#?}");
        } else {
            assert_eq!(warnings.len(), 1, "{corruption:?}: one warning: {lines:#?}");
            let warning = warnings[0];
            assert!(warning.contains(&*a.to_string_lossy()), "{warning}");
            assert!(warning.contains("InvalidData"), "{warning}");
        }
    }
}

/// A pseudo-random body, so its deflate stream is long enough to damage.
fn noisy_blob(label: &str) -> EncodedObject {
    let mut body = label.as_bytes().to_vec();
    body.extend((0u32..4096).map(|i| (i.wrapping_mul(2_654_435_761) >> 13) as u8));
    EncodedObject::new(ObjectType::Blob, body)
}

/// Install `object` in `dir` and damage its packed copy's deflate stream. The
/// index still binds the pack; only reading the entry fails.
fn corrupt_packed_copy(dir: &Path, object: &EncodedObject) {
    use std::io::{Seek, SeekFrom, Write};

    let pack = undeltified(object);
    let installed = FileObjectDatabase::new(dir, FORMAT)
        .install_pack(&pack)
        .expect("install pack");
    let mut file = fs::OpenOptions::new()
        .write(true)
        .open(&installed.pack_path)
        .expect("open pack");
    file.seek(SeekFrom::Start(pack.entries[0].offset + 16))
        .and_then(|_| file.write_all(&[0xff; 64]))
        .expect("damage the packed copy");
}

/// r9 item 4: a corrupt local packed copy enters the redundant stage, which
/// must read past a damaged alternate A to B's copy, and report the copy's own
/// error (not A's) when nothing supplies the object.
#[test]
fn r9_redundant_stage_reads_past_a_damaged_alternate() {
    let root = Root::new("redundant");
    let target = noisy_blob("redundant stage");
    let oid = target.object_id(FORMAT).expect("object id");
    let a = root.0.join("a");
    broken_alternate(&a, Corruption::TruncatedIdx, "A");
    let b = root.0.join("b");
    FileObjectDatabase::new(&b, FORMAT)
        .install_pack(&undeltified(&target))
        .expect("install B's copy");

    let supplied = root.0.join("supplied");
    corrupt_packed_copy(&supplied, &target);
    configure_alternates(&supplied, &[&a, &b]);
    let db = FileObjectDatabase::new(&supplied, FORMAT);
    assert!(
        db.read_object_header(&oid).expect("header").is_some(),
        "the corrupt copy is the registry's pick"
    );
    let read = db
        .read_object(&oid)
        .expect("B supplies past the corrupt copy and A");
    assert_eq!(read.body, target.body);

    let unsupplied = root.0.join("unsupplied");
    corrupt_packed_copy(&unsupplied, &target);
    configure_alternates(&unsupplied, &[&a]);
    let error = FileObjectDatabase::new(&unsupplied, FORMAT)
        .read_object(&oid)
        .expect_err("no good copy anywhere");
    assert!(
        pack_open_error(&error).is_none() && error.not_found_kind().is_none(),
        "the corrupt copy's own error comes first, got {error:?}"
    );
}

/// r9 item 4: the final loose retry's failure surfaces when nothing failed
/// before it, and never replaces an earlier alternate failure.
#[test]
fn r9_a_failing_final_loose_retry_keeps_the_first_error() {
    let root = Root::new("loose-retry");
    let a = root.0.join("a");
    let a_pack = broken_alternate(&a, Corruption::TruncatedIdx, "A");
    let healthy = root.0.join("healthy");
    FileObjectDatabase::new(&healthy, FORMAT)
        .install_pack(&undeltified(&blob("unrelated healthy object")))
        .expect("install healthy alternate");
    let target = blob("object a sibling writes loose, damaged");
    let oid = target.object_id(FORMAT).expect("object id");

    for (label, alternate) in [("damaged", &a), ("healthy", &healthy)] {
        let local = root.0.join(format!("local-{label}"));
        configure_alternates(&local, &[alternate]);
        for entry in ["read_object", "read_object_header"] {
            let db = FileObjectDatabase::new(&local, FORMAT);
            // Warm the loose cache while the object is absent, then let a
            // "sibling" write a damaged copy: only the final retry sees it.
            assert!(!db.loose().exists(&oid).expect("warm the loose cache"));
            let path = db.loose().object_path(&oid).expect("loose path");
            fs::create_dir_all(path.parent().expect("fanout")).expect("fanout dir");
            fs::write(&path, b"not zlib").expect("damaged loose copy");
            let error = match entry {
                "read_object" => db.read_object(&oid).map(|_| ()),
                _ => db.read_object_header(&oid).map(|_| ()),
            }
            .expect_err(&format!("{label} {entry}: the damaged retry is not a hit"));
            let open = pack_open_error(&error);
            if label == "damaged" {
                let open = open.unwrap_or_else(|| {
                    panic!("{entry}: A's error must win over the retry's, got {error:?}")
                });
                assert_eq!(open.pack_path, a_pack, "{entry}");
            } else {
                assert!(
                    open.is_none() && error.not_found_kind().is_none(),
                    "{entry}: the retry's own failure, not a miss, got {error:?}"
                );
            }
            fs::remove_file(&path).expect("reset");
        }
    }
}

/// What sits at the unrelated pack X's `.idx` slot in a reuse-discovery store.
/// Each is present but cannot be bound (r9 item 1).
#[derive(Clone, Copy, Debug)]
enum UnusablePack {
    TruncatedIdx,
    IdxTrailerMismatch,
    DanglingSymlinkIdx,
    NotADirectoryIdx,
    DirectoryIdx,
    FifoIdx,
    /// No `.idx`; the MIDX lists X but X's payload bytes are another pack's.
    MidxOnlyNameMismatch,
}

const UNUSABLE_PACKS: [UnusablePack; 7] = [
    UnusablePack::TruncatedIdx,
    UnusablePack::IdxTrailerMismatch,
    UnusablePack::DanglingSymlinkIdx,
    UnusablePack::NotADirectoryIdx,
    UnusablePack::DirectoryIdx,
    UnusablePack::FifoIdx,
    UnusablePack::MidxOnlyNameMismatch,
];

/// A store holding healthy pack H and unrelated pack X, X made unusable as
/// `unusable` says, optionally under a MIDX over both.
struct ReuseStore {
    dir: PathBuf,
    healthy_oid: ObjectId,
    healthy_pack: PathBuf,
    unusable_oid: ObjectId,
    unusable_pack: PathBuf,
}

fn write_midx(dir: &Path, packs: &[(&str, &PackWrite)]) {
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
    let midx = MultiPackIndex::write(FORMAT, 1, &names, &entries).expect("write MIDX");
    fs::write(dir.join("pack/multi-pack-index"), midx).expect("install MIDX");
}

fn reuse_store(dir: &Path, unusable: UnusablePack, midx: bool) -> ReuseStore {
    let store = FileObjectDatabase::new(dir, FORMAT);
    let healthy = undeltified(&blob(&format!("healthy {unusable:?} {midx}")));
    let broken = undeltified(&blob(&format!("unusable {unusable:?} {midx}")));
    let healthy_installed = store.install_pack(&healthy).expect("install H");
    let x = store.install_pack(&broken).expect("install X");
    if midx || matches!(unusable, UnusablePack::MidxOnlyNameMismatch) {
        write_midx(
            dir,
            &[
                (&healthy_installed.pack_name, &healthy),
                (&x.pack_name, &broken),
            ],
        );
    }
    let other = undeltified(&blob(&format!("another pack {unusable:?} {midx}")));
    let replace_index = |occupy: &dyn Fn(&Path)| {
        fs::remove_file(&x.index_path).expect("remove X's index");
        occupy(&x.index_path);
    };
    match unusable {
        UnusablePack::TruncatedIdx => fs::OpenOptions::new()
            .write(true)
            .open(&x.index_path)
            .and_then(|index| index.set_len(4))
            .expect("truncate index"),
        UnusablePack::IdxTrailerMismatch => {
            // X's own entries with a pack checksum that is not X's trailer.
            let mut index = broken.index.clone();
            let at = index.len() - 2 * FORMAT.raw_len();
            index[at] ^= 0xff;
            fs::write(&x.index_path, index).expect("mismatch the index trailer");
        }
        UnusablePack::DanglingSymlinkIdx => {
            replace_index(&|idx| symlink(dir.join("pack/missing"), idx).expect("dangling link"))
        }
        UnusablePack::NotADirectoryIdx => replace_index(&|idx| {
            let file = dir.join("pack/plain");
            fs::write(&file, b"a file").expect("plain file");
            symlink(file.join("index"), idx).expect("link through a file")
        }),
        UnusablePack::DirectoryIdx => replace_index(&|idx| fs::create_dir(idx).expect("dir")),
        UnusablePack::FifoIdx => replace_index(&|idx| {
            let status = std::process::Command::new("mkfifo")
                .arg(idx)
                .status()
                .expect("run mkfifo");
            assert!(status.success(), "mkfifo failed");
        }),
        UnusablePack::MidxOnlyNameMismatch => {
            replace_index(&|_| {});
            fs::write(&x.pack_path, &other.pack).expect("replace pack under old name");
        }
    }
    ReuseStore {
        dir: dir.to_path_buf(),
        healthy_oid: healthy.entries[0].oid,
        healthy_pack: healthy_installed.pack_path,
        unusable_oid: broken.entries[0].oid,
        unusable_pack: x.pack_path,
    }
}

/// Reuse discovery over `requested`, with the stderr lines it emitted.
fn discover_reuse(
    dir: &Path,
    requested: &[ObjectId],
) -> (sley_core::Result<Vec<PathBuf>>, Vec<String>) {
    let stderr = Stderr::default();
    let db = FileObjectDatabase::new(dir, FORMAT);
    let requested: HashSet<_> = requested.iter().copied().collect();
    let found = Diagnostics::new(stderr.clone()).scope(|| {
        db.reusable_pack_candidates(&requested).map(|candidates| {
            candidates
                .into_iter()
                .map(|candidate| candidate.pack_path.expect("file-backed candidate"))
                .collect()
        })
    });
    let lines = stderr.0.lock().expect("lines").clone();
    (found, lines)
}

/// r10 item 1 (ruling c-7413082293): reuse discovery skips an unrelated pack
/// that cannot be bound, with one warning naming it and the error kind, and
/// still returns the healthy candidate.
#[test]
fn r10_reuse_discovery_skips_an_unusable_unrelated_pack() {
    let root = Root::new("reuse-skip");
    let mut failures = Vec::new();
    for unusable in UNUSABLE_PACKS {
        for midx in [false, true] {
            let label = format!("{unusable:?} midx={midx}");
            let store = reuse_store(&root.0.join(&label), unusable, midx);
            let (found, lines) = discover_reuse(&store.dir, &[store.healthy_oid]);
            let warnings: Vec<_> = lines
                .iter()
                .filter(|line| line.starts_with("warning:"))
                .collect();
            let pack = store.unusable_pack.display().to_string();
            match found {
                Ok(paths) if paths == [store.healthy_pack.clone()] => {}
                other => failures.push(format!("{label}: candidates {other:?}")),
            }
            if warnings.len() != 1
                || !warnings[0].contains(&pack)
                || !warnings[0].contains("InvalidData")
            {
                failures.push(format!("{label}: want one warning naming X: {lines:#?}"));
            }
            println!("cell {label} {warnings:?}");
        }
    }
    assert!(failures.is_empty(), "{failures:#?}");
}

/// r10 item 2: reuse still fails when the unusable pack is the one holding a
/// requested object (its MIDX entry or its own index places it there), and
/// when the pack directory cannot be listed. A symlink to a valid index binds.
#[test]
fn r10_reuse_discovery_fails_for_a_requested_unusable_pack_or_a_listing_failure() {
    let root = Root::new("reuse-fail");
    let mut failures = Vec::new();
    for unusable in UNUSABLE_PACKS {
        for midx in [false, true] {
            let label = format!("{unusable:?} midx={midx}");
            let store = reuse_store(&root.0.join(&label), unusable, midx);
            // Only a MIDX or X's own parseable index can place the object in X.
            let placed = midx
                || matches!(
                    unusable,
                    UnusablePack::IdxTrailerMismatch | UnusablePack::MidxOnlyNameMismatch
                );
            let (found, lines) =
                discover_reuse(&store.dir, &[store.healthy_oid, store.unusable_oid]);
            match (placed, found) {
                (true, Err(error)) => match pack_open_error(&error) {
                    Some(open)
                        if open.pack_path == store.unusable_pack
                            && open.source.kind() == io::ErrorKind::InvalidData => {}
                    _ => failures.push(format!("{label}: wrong error {error:?}")),
                },
                (false, Ok(paths)) if paths == [store.healthy_pack.clone()] => {}
                (_, other) => failures.push(format!("{label}: {other:?} {lines:#?}")),
            }
        }
    }
    // r11 BLOCK 1 (ruling c-7413912188): the whole pack-write operation, not
    // only discovery, fails with X's original error when the requested object
    // lives only in X (truncated `.idx`, no MIDX), in the store itself or in
    // an alternate.
    for alternate in [false, true] {
        let label = format!("operation alternate={alternate}");
        let store = reuse_store(&root.0.join(&label), UnusablePack::TruncatedIdx, false);
        let reader_dir = if alternate {
            let local = root.0.join(format!("{label} local"));
            configure_alternates(&local, &[&store.dir]);
            local
        } else {
            store.dir.clone()
        };
        let db = FileObjectDatabase::new(&reader_dir, FORMAT);
        let mut written = Vec::new();
        let outcome = sley_odb::write_reachable_pack_with_reuse_stats_to_writer(
            &db,
            FORMAT,
            [store.unusable_oid],
            &HashSet::new(),
            &mut written,
        );
        match outcome.as_ref().map_err(pack_open_error) {
            Err(Some(open))
                if open.pack_path == store.unusable_pack
                    && open.failed_path == store.unusable_pack.with_extension("idx")
                    && open.source.kind() == io::ErrorKind::InvalidData => {}
            _ => failures.push(format!(
                "{label}: want X's InvalidData error, got {outcome:?}"
            )),
        }
    }
    assert!(failures.is_empty(), "{failures:#?}");

    // A pack directory that cannot be listed fails discovery.
    let unlisted = root.0.join("unlisted");
    fs::create_dir_all(&unlisted).expect("objects dir");
    fs::write(unlisted.join("pack"), b"not a directory").expect("pack is a file");
    let some_oid = blob("anything").object_id(FORMAT).expect("oid");
    let (found, _) = discover_reuse(&unlisted, &[some_oid]);
    let error = found.expect_err("a listing failure is an error");
    assert!(pack_open_error(&error).is_none(), "{error:?}");

    // A symlink to a valid index is X's sidecar and binds.
    let linked = root.0.join("linked");
    let store = FileObjectDatabase::new(&linked, FORMAT);
    let object = blob("behind a linked index");
    let written = undeltified(&object);
    let installed = store.install_pack(&written).expect("install");
    let real = linked.join("real-index");
    fs::rename(&installed.index_path, &real).expect("move index aside");
    symlink(&real, &installed.index_path).expect("link index");
    let (found, lines) = discover_reuse(&linked, &[written.entries[0].oid]);
    assert_eq!(found.expect("linked index binds"), [installed.pack_path]);
    assert!(lines.is_empty(), "{lines:#?}");
}

/// r9 review SHOULD: the write warning names the alternate on one line, with
/// control characters in its path escaped, and the I/O kind only.
#[test]
fn r10_the_write_warning_escapes_control_characters_in_the_alternate_path() {
    let root = Root::new("write-warning-escape");
    let a = root.0.join("alt\rwarning: forged\x1b[31m\x07");
    broken_alternate(&a, Corruption::TruncatedIdx, "A");
    let local = root.0.join("local");
    configure_alternates(&local, &[&a]);
    let target = blob("written past an oddly named alternate");
    let stderr = Stderr::default();
    let db = FileObjectDatabase::new(&local, FORMAT);
    Diagnostics::new(stderr.clone())
        .scope(|| db.write_object(target))
        .expect("write locally");
    let lines = stderr.0.lock().expect("lines").clone();
    assert_eq!(lines.len(), 1, "one record: {lines:#?}");
    let line = &lines[0];
    assert!(!line.chars().any(char::is_control), "{line:?}");
    assert!(
        line.contains("alt\\rwarning: forged\\u{1b}[31m\\u{7}"),
        "{line}"
    );
    assert!(line.contains("(InvalidData)"), "{line}");
    assert!(
        !line.contains("could not load pack"),
        "no error details: {line}"
    );
}
