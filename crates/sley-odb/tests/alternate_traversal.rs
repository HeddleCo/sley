//! Lookups across ordered alternates (ruling c-7411775224, sley#289).
//!
//! Alternate A lists an unrelated pack that cannot be bound; alternate B holds
//! the requested object. Every lookup entry must read past A to B. When no
//! alternate supplies the object, the first bind error is reported; a pack that
//! vanished at open (a concurrent repack) is skipped like git does.
#![cfg(unix)]

use sley_core::{GitError, ObjectFormat, ObjectId};
use sley_object::{EncodedObject, ObjectType};
use sley_odb::{FileObjectDatabase, ObjectReader, ObjectWriter, PackOpenError};
use sley_pack::{MultiPackIndex, MultiPackIndexEntry, PackFile, PackWrite};
use std::error::Error;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};
use std::{fs, io};

const FORMAT: ObjectFormat = ObjectFormat::Sha1;

/// Alternate A's pack-set corruptions. The first four are bind failures
/// (`InvalidData`); `DanglingPack` is a pack enumerated but gone at open.
#[derive(Clone, Copy, Debug)]
enum Corruption {
    TruncatedIdx,
    TruncatedIdxWithMidx,
    IdxTrailerMismatch,
    MidxOnlyNameMismatch,
    DanglingPack,
}

const CORRUPTIONS: [Corruption; 5] = [
    Corruption::TruncatedIdx,
    Corruption::TruncatedIdxWithMidx,
    Corruption::IdxTrailerMismatch,
    Corruption::MidxOnlyNameMismatch,
    Corruption::DanglingPack,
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
const ENTRIES: [&str; 6] = [
    "contains",
    "object_storage_info",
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

    for entry in ENTRIES {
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
    broken_alternate(&root.0.join("a"), Corruption::DanglingPack, "A");
    let b_pack = broken_alternate(&root.0.join("b"), Corruption::MidxOnlyNameMismatch, "B");
    let local = root.0.join("local");
    configure_alternates(&local, &[&root.0.join("a"), &root.0.join("b")]);
    let target = blob("object in no store");
    let oid = target.object_id(FORMAT).expect("object id");

    for entry in ENTRIES {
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
    broken_alternate(&root.0.join("a"), Corruption::DanglingPack, "A");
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
