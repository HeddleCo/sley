use sley_core::{GitError, ObjectFormat};
use sley_object::{EncodedObject, ObjectType};
use sley_odb::{FileObjectDatabase, ObjectReader};
use sley_pack::{PackFile, PackWrite};
use std::path::PathBuf;
use std::{fs, thread};

const FORMAT: ObjectFormat = ObjectFormat::Sha1;

struct Store {
    pack_dir: PathBuf,
    db: FileObjectDatabase,
}

impl Store {
    fn new(name: &str) -> Self {
        let objects = std::env::temp_dir().join(format!("sley-{name}-{}", std::process::id()));
        let pack_dir = objects.join("pack");
        fs::create_dir_all(&pack_dir).expect("create pack directory");
        let db = FileObjectDatabase::new(objects, FORMAT);
        Self { pack_dir, db }
    }

    fn write(&self, name: &str, pack: &PackWrite) {
        fs::write(self.pack_dir.join(format!("{name}.pack")), &pack.pack).expect("write pack");
        fs::write(self.pack_dir.join(format!("{name}.idx")), &pack.index).expect("write index");
    }

    fn install(&self, pack: &PackWrite) -> sley_odb::PackInstallResult {
        self.db.install_pack(pack).expect("install fixture pack")
    }

    fn rename(&self, from: &str, to: &str) {
        for extension in ["pack", "idx"] {
            fs::rename(
                self.pack_dir.join(format!("{from}.{extension}")),
                self.pack_dir.join(format!("{to}.{extension}")),
            )
            .expect("publish pack and index by rename");
        }
    }
}

impl Drop for Store {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(self.db.objects_dir());
    }
}

fn blob(body: &str) -> EncodedObject {
    EncodedObject::new(ObjectType::Blob, body.as_bytes().to_vec())
}

fn undeltified(objects: &[&EncodedObject]) -> PackWrite {
    PackFile::write_undeltified(objects, FORMAT).expect("write undeltified fixture")
}

fn assert_pack_binding_error(error: GitError, pack_path: &std::path::Path, extension: &str) {
    use std::error::Error;

    let open = error
        .source()
        .and_then(Error::source)
        .and_then(|source| source.downcast_ref::<sley_odb::PackOpenError>())
        .unwrap_or_else(|| panic!("expected a typed pack binding error, got {error:?}"));
    assert_eq!(open.pack_path, pack_path);
    assert_eq!(open.failed_path, pack_path.with_extension(extension));
    assert_eq!(open.source.kind(), std::io::ErrorKind::InvalidData);
    assert!(error.to_string().contains(&*pack_path.to_string_lossy()));
}

#[test]
fn r6_binding_refuses_a_mismatched_pack_and_index() {
    let store = Store::new("mismatched-pack-index");
    let expected = undeltified(&[&blob("requested object")]);
    let actual = undeltified(&[&blob("different object")]);
    let stem = format!("pack-{}", actual.checksum);
    store.write(&stem, &actual);
    let pack_path = store.pack_dir.join(format!("{stem}.pack"));
    fs::write(pack_path.with_extension("idx"), expected.index).expect("install mismatched index");

    let error = store
        .db
        .read_object(&expected.entries[0].oid)
        .expect_err("refuse the mismatched index instead of serving a different body");
    assert_pack_binding_error(error, &pack_path, "idx");
}

#[test]
fn r6b_binding_loads_a_jgit_named_pack_with_its_own_index() {
    let store = Store::new("jgit-named-pack");
    let first = blob("first jgit object");
    let second = blob("second jgit object");
    let pack = undeltified(&[&first, &second]);
    // JGit and older Git name packs by a hash of the object list, not the trailer.
    let stem = "pack-0123456789abcdef0123456789abcdef01234567";
    assert_ne!(stem, format!("pack-{}", pack.checksum));
    store.write(stem, &pack);

    for (entry, object) in pack.entries.iter().zip([&first, &second]) {
        let read = store
            .db
            .read_object(&entry.oid)
            .expect("serve a pack whose own index binds its trailer");
        assert_eq!(read.object_type, object.object_type);
        assert_eq!(read.body, object.body);
    }
}

#[test]
fn r6_binding_refuses_a_mismatched_pack_named_by_midx_only() {
    use sley_pack::{MultiPackIndex, MultiPackIndexEntry};

    let store = Store::new("mismatched-midx-pack");
    let expected = undeltified(&[&blob("requested object")]);
    let actual = undeltified(&[&blob("different length object")]);
    let stem = format!("pack-{}", expected.checksum);
    let pack_path = store.pack_dir.join(format!("{stem}.pack"));
    fs::write(&pack_path, actual.pack).expect("install pack with the wrong name");
    let entry = &expected.entries[0];
    let midx = MultiPackIndex::write(
        FORMAT,
        1,
        &[format!("{stem}.idx")],
        &[MultiPackIndexEntry {
            oid: entry.oid,
            pack_int_id: 0,
            offset: entry.offset,
            force_large_offset: false,
        }],
    )
    .expect("write MIDX");
    fs::write(store.pack_dir.join("multi-pack-index"), midx).expect("install MIDX");

    let error = store
        .db
        .read_object_header(&entry.oid)
        .expect_err("refuse the mismatched pack name instead of serving a different header");
    assert_pack_binding_error(error, &pack_path, "pack");
}

fn install_binding_fixture(
    store: &Store,
    object: &EncodedObject,
    with_midx: bool,
) -> sley_odb::PackInstallResult {
    use sley_pack::{MultiPackIndex, MultiPackIndexEntry};

    let pack = undeltified(&[object]);
    let installed = store.install(&pack);
    if with_midx {
        let entry = &pack.entries[0];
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
        .expect("write valid MIDX");
        fs::write(store.pack_dir.join("multi-pack-index"), midx).expect("install MIDX");
    }
    installed
}

fn assert_truncated_sidecar_is_refused(with_midx: bool) {
    let store = Store::new(&format!("truncated-index-midx-{with_midx}"));
    let target = blob("packed object with a truncated sidecar");
    let oid = target.object_id(FORMAT).expect("target id");
    let installed = install_binding_fixture(&store, &target, with_midx);
    fs::OpenOptions::new()
        .write(true)
        .open(&installed.index_path)
        .and_then(|index| index.set_len(4))
        .expect("truncate index");

    let error = store
        .db
        .read_object(&oid)
        .expect_err("refuse a pack with a truncated sidecar");
    assert!(
        error
            .to_string()
            .contains(&*installed.index_path.to_string_lossy())
    );
    assert_pack_binding_error(error, &installed.pack_path, "idx");
}

#[test]
fn r7_binding_refuses_a_truncated_sidecar_with_midx() {
    assert_truncated_sidecar_is_refused(true);
}

#[test]
fn r7_binding_refuses_a_truncated_sidecar_without_midx() {
    assert_truncated_sidecar_is_refused(false);
}

#[test]
fn r7_binding_reads_a_midx_pack_with_no_sidecar() {
    let store = Store::new("absent-index-with-midx");
    let target = blob("packed object with no sidecar");
    let oid = target.object_id(FORMAT).expect("target id");
    let installed = install_binding_fixture(&store, &target, true);
    fs::remove_file(installed.index_path).expect("remove sidecar");

    assert_eq!(
        *store.db.read_object(&oid).expect("serve via MIDX offsets"),
        target,
    );
}

/// What occupies a pack's `.idx` slot. Only an empty slot (lstat NotFound) is
/// absent; anything else there is a present sidecar that must bind.
#[cfg(unix)]
#[derive(Clone, Copy, Debug)]
enum IndexSlot {
    DanglingSymlink,
    /// A link whose target runs through a regular file (`NotADirectory`).
    NotADirectoryLink,
    Directory,
    Fifo,
}

#[cfg(unix)]
fn index_open_error(error: &GitError) -> Option<&sley_odb::PackOpenError> {
    use std::error::Error;

    let mut source = error.source();
    while let Some(cause) = source {
        if let Some(open) = cause.downcast_ref::<sley_odb::PackOpenError>() {
            return Some(open);
        }
        source = cause.source();
    }
    None
}

#[cfg(unix)]
fn occupy_index_slot(index_path: &std::path::Path, slot: IndexSlot) {
    fs::remove_file(index_path).expect("remove sidecar");
    match slot {
        IndexSlot::DanglingSymlink => {
            std::os::unix::fs::symlink(index_path.with_extension("gone"), index_path)
                .expect("dangling index link");
        }
        IndexSlot::NotADirectoryLink => {
            let file = index_path.with_extension("plain");
            fs::write(&file, b"not a directory").expect("plain file");
            std::os::unix::fs::symlink(file.join("index"), index_path)
                .expect("index link through a file");
        }
        IndexSlot::Directory => fs::create_dir(index_path).expect("index directory"),
        IndexSlot::Fifo => {
            let status = std::process::Command::new("mkfifo")
                .arg(index_path)
                .status()
                .expect("run mkfifo");
            assert!(status.success(), "mkfifo failed");
        }
    }
}

#[cfg(unix)]
#[test]
fn r9_an_invalid_index_slot_is_refused_never_served_by_midx_or_skipped() {
    let mut failures = Vec::new();
    for slot in [
        IndexSlot::DanglingSymlink,
        IndexSlot::NotADirectoryLink,
        IndexSlot::Directory,
        IndexSlot::Fifo,
    ] {
        for with_midx in [false, true] {
            let store = Store::new(&format!("invalid-index-{slot:?}-midx-{with_midx}"));
            let target = blob(&format!("object behind a {slot:?} index, midx {with_midx}"));
            let oid = target.object_id(FORMAT).expect("target id");
            let installed = install_binding_fixture(&store, &target, with_midx);
            occupy_index_slot(&installed.index_path, slot);
            let fresh = || FileObjectDatabase::new(store.db.objects_dir(), FORMAT);
            let outcomes = [
                ("read_object", fresh().read_object(&oid).map(|_| ())),
                ("contains", fresh().contains(&oid).map(|_| ())),
                (
                    "read_object_header",
                    fresh().read_object_header(&oid).map(|_| ()),
                ),
            ];
            for (entry, outcome) in outcomes {
                let verdict = match outcome {
                    Ok(()) => "served or skipped".to_owned(),
                    Err(error) => match index_open_error(&error) {
                        Some(open)
                            if (&open.pack_path, &open.failed_path)
                                == (&installed.pack_path, &installed.index_path)
                                && open.source.kind() == std::io::ErrorKind::InvalidData =>
                        {
                            continue;
                        }
                        _ => format!("wrong error {error:?}"),
                    },
                };
                failures.push(format!("{slot:?} midx={with_midx} {entry}: {verdict}"));
            }
        }
    }
    assert!(failures.is_empty(), "{failures:#?}");
}

#[cfg(unix)]
#[test]
fn r9_a_symlink_to_a_valid_index_binds_its_pack() {
    for with_midx in [false, true] {
        let store = Store::new(&format!("linked-index-midx-{with_midx}"));
        let target = blob(&format!("object behind a linked index, midx {with_midx}"));
        let oid = target.object_id(FORMAT).expect("target id");
        let installed = install_binding_fixture(&store, &target, with_midx);
        let real = store.pack_dir.join("real-index");
        fs::rename(&installed.index_path, &real).expect("move index aside");
        std::os::unix::fs::symlink(&real, &installed.index_path).expect("link index");
        assert_eq!(*store.db.read_object(&oid).expect("bound via link"), target);
        // The link is the sidecar: a mismatched index behind it is refused.
        let other = undeltified(&[&blob("some other pack")]);
        fs::write(&real, &other.index).expect("swap the linked index");
        let error = FileObjectDatabase::new(store.db.objects_dir(), FORMAT)
            .read_object(&oid)
            .expect_err("a mismatched linked index is refused");
        assert_pack_binding_error(error, &installed.pack_path, "idx");
    }
}

#[cfg(unix)]
#[test]
fn r6_refresh_detects_same_tick_pack_replacement() {
    let store = Store::new("same-tick-repack");
    let original = undeltified(&[&blob("old object")]);
    let target = blob("new object");
    let replacement = undeltified(&[&target]);
    let old = store.db.install_pack(&original).expect("install A");
    let directory = fs::File::open(&store.pack_dir).expect("open pack directory");
    let tick = directory
        .metadata()
        .and_then(|m| m.modified())
        .expect("pack directory mtime");
    store
        .db
        .read_object(&original.entries[0].oid)
        .expect("warm snapshot with A");

    store.db.install_pack(&replacement).expect("install B");
    fs::remove_file(old.pack_path).expect("remove pack A");
    fs::remove_file(old.index_path).expect("remove index A");
    directory
        .set_modified(tick)
        .expect("restore directory mtime");
    assert_eq!(
        directory
            .metadata()
            .and_then(|m| m.modified())
            .expect("pack directory mtime"),
        tick
    );

    let oid = replacement.entries[0].oid;
    assert_eq!(
        *store
            .db
            .read_object(&oid)
            .expect("same-tick repack must discover B's object"),
        target,
    );
}

#[cfg(unix)]
#[test]
fn r6_reuse_ignores_an_unreadable_unused_alternate() {
    use sley_odb::{ObjectWriter, build_reachable_pack_with_reuse_stats};
    use std::collections::HashSet;

    let (store, _alternate, _, _) = store_with_unreadable_alternate("unused");
    let local = blob("local loose object");
    let oid = store
        .db
        .loose()
        .write_object(local.clone())
        .expect("write local blob");
    let build = build_reachable_pack_with_reuse_stats(&store.db, FORMAT, [oid], &HashSet::new())
        .expect("an unused unreadable alternate must not fail the transfer")
        .expect("nonempty transfer");
    assert_eq!(build.reuse.redeltified_entries, 1);
    let parsed = PackFile::parse(&build.pack.pack, FORMAT).expect("read fresh pack");
    assert_eq!(parsed.entries[0].object, local);
}

#[cfg(unix)]
#[test]
fn r8_reuse_reads_a_vanished_required_alternate_pack_as_missing() {
    use sley_core::NotFoundKind;
    use sley_odb::build_reachable_pack_with_reuse_stats;
    use std::collections::HashSet;

    // A pack gone at open is a concurrent repack: skipped, as git does
    // (ruling c-7411775224), so the object is reported missing. The payload
    // slot is emptied: a dangling link there is present, so it is refused.
    let (store, _alternate, installed_path, oid) = store_with_unreadable_alternate("required");
    fs::remove_file(&installed_path).expect("empty the payload slot");
    let error = build_reachable_pack_with_reuse_stats(&store.db, FORMAT, [oid], &HashSet::new())
        .expect_err("a transfer needing the vanished pack must fail");
    assert!(
        matches!(&error, GitError::NotFound(NotFoundKind::Object { oid: missing, .. }) if *missing == oid),
        "{error:?}"
    );
}

#[cfg(unix)]
#[test]
fn r8_reuse_preserves_typed_failure_for_a_required_unbound_alternate() {
    use sley_odb::{PackOpenError, build_reachable_pack_with_reuse_stats};
    use std::{collections::HashSet, error::Error};

    let (store, _alternate, installed_path, oid) = store_with_unreadable_alternate("unbound");
    // Restore the payload, then make its index unparseable: a bind failure.
    let payload = undeltified(&[&blob("object only in the alternate")]);
    fs::remove_file(&installed_path).expect("remove dangling link");
    fs::write(&installed_path, &payload.pack).expect("restore payload");
    fs::OpenOptions::new()
        .write(true)
        .open(installed_path.with_extension("idx"))
        .and_then(|index| index.set_len(4))
        .expect("truncate index");
    let error = build_reachable_pack_with_reuse_stats(&store.db, FORMAT, [oid], &HashSet::new())
        .expect_err("a transfer needing the unbound pack must fail");
    let open = error
        .source()
        .and_then(Error::source)
        .and_then(|source| source.downcast_ref::<PackOpenError>())
        .unwrap_or_else(|| panic!("expected the alternate's PackOpenError, got {error:?}"));
    assert_eq!(open.pack_path, installed_path);
    assert_eq!(open.source.kind(), std::io::ErrorKind::InvalidData);
}

#[cfg(unix)]
#[test]
fn r7_reuse_reads_past_an_unreadable_earlier_alternate() {
    use sley_odb::build_reachable_pack_with_reuse_stats;
    use std::collections::HashSet;

    // Alternate A has an unrelated pack that cannot be opened; B holds the object.
    let (mut store, _broken, _, unrelated) = store_with_unreadable_alternate("ordered");
    let healthy = Store::new("r7-ordered-healthy-alternate");
    let target = blob("object only in the second alternate");
    let oid = target.object_id(FORMAT).expect("target id");
    assert_ne!(oid, unrelated);
    healthy.install(&undeltified(&[&target]));
    let alternates = store.db.objects_dir().join("info").join("alternates");
    let mut listed = fs::read_to_string(&alternates).expect("read alternates");
    listed.push_str(&format!("{}\n", healthy.db.objects_dir().display()));
    fs::write(&alternates, listed).expect("append second alternate");
    store.db = FileObjectDatabase::new(store.db.objects_dir(), FORMAT);

    let build = build_reachable_pack_with_reuse_stats(&store.db, FORMAT, [oid], &HashSet::new())
        .expect("a healthy later alternate must supply the object")
        .expect("nonempty transfer");
    let parsed = PackFile::parse(&build.pack.pack, FORMAT).expect("read transfer pack");
    assert_eq!(parsed.entries.len(), 1);
    assert_eq!(parsed.entries[0].object, target);
}

#[cfg(unix)]
fn store_with_unreadable_alternate(label: &str) -> (Store, Store, PathBuf, sley_core::ObjectId) {
    use std::os::unix::fs::symlink;

    let mut store = Store::new(&format!("r6-{label}-local"));
    let alternate = Store::new(&format!("r6-{label}-alternate"));
    let pack = undeltified(&[&blob("object only in the alternate")]);
    let installed = alternate
        .db
        .install_pack(&pack)
        .expect("install alternate pack");
    fs::remove_file(&installed.pack_path).expect("remove alternate payload");
    symlink(alternate.pack_dir.join("missing"), &installed.pack_path).expect("break pack open");
    let info = store.db.objects_dir().join("info");
    fs::create_dir(&info).expect("create info directory");
    fs::write(
        info.join("alternates"),
        format!("{}\n", alternate.db.objects_dir().display()),
    )
    .expect("configure alternate");
    store.db = FileObjectDatabase::new(store.db.objects_dir(), FORMAT);
    (store, alternate, installed.pack_path, pack.entries[0].oid)
}

#[cfg(unix)]
fn assert_open_failure_rejects_snapshot(extension: &str) {
    use sley_core::NotFoundKind;
    use sley_odb::PackOpenError;
    use std::{error::Error, os::unix::fs::PermissionsExt, time::UNIX_EPOCH};

    let store = Store::new(&format!("pinned-open-{extension}"));
    let healthy = blob("healthy object");
    let oid = healthy.object_id(FORMAT).expect("healthy object ID");
    let healthy_pack = store.install(&undeltified(&[&healthy]));
    let broken_pack = store.install(&undeltified(&[&blob("broken pack object")]));
    let pack_path = broken_pack.pack_path;
    // The healthy pack must be loaded first, even on a coarse-mtime filesystem.
    fs::File::open(&pack_path)
        .and_then(|file| file.set_modified(UNIX_EPOCH))
        .expect("backdate the broken pack");
    let failed_path = pack_path.with_extension(extension);
    // Present but unreadable: not a vanished pack (r9), so the open error
    // still rejects the whole snapshot.
    fs::set_permissions(&failed_path, fs::Permissions::from_mode(0o000))
        .expect("make fixture unreadable");
    let os_error = fs::File::open(&failed_path).expect_err("fixture open must fail");

    let error = store
        .db
        .read_object(&oid)
        .expect_err("a failed open must reject the entire snapshot");
    let open = error
        .source()
        .and_then(Error::source)
        .and_then(|source| source.downcast_ref::<PackOpenError>())
        .unwrap_or_else(|| panic!("expected a typed PackOpenError, got {error:?}"));
    assert_eq!(open.pack_path, pack_path);
    assert_eq!(open.failed_path, failed_path);
    assert_eq!(open.loaded_packs, 1);
    let source = open
        .source()
        .and_then(|source| source.downcast_ref::<std::io::Error>())
        .expect("preserved I/O source");
    assert_eq!(source.kind(), os_error.kind());
    assert_eq!(source.to_string(), os_error.to_string());
    let message = error.to_string();
    assert!(message.contains(&*pack_path.to_string_lossy()), "{message}");
    assert!(message.contains("with 1 already loaded"), "{message}");
    assert!(message.contains(&os_error.to_string()), "{message}");
    assert!(message.contains("git repack"), "{message}");

    for path in [pack_path, broken_pack.index_path, healthy_pack.pack_path] {
        fs::remove_file(path).expect("remove pack fixture");
    }
    let error = store
        .db
        .read_object(&oid)
        .expect_err("a partial snapshot must never be published");
    assert!(
        matches!(error.not_found_kind(), Some(NotFoundKind::Object { oid: missing, .. }) if *missing == oid)
    );
}

#[cfg(unix)]
#[test]
fn pinned_pack_open_failure_rejects_snapshot() {
    assert_open_failure_rejects_snapshot("pack");
}

#[cfg(unix)]
#[test]
fn pinned_index_open_failure_rejects_snapshot() {
    assert_open_failure_rejects_snapshot("idx");
}

#[test]
fn same_path_rename_keeps_original_offset_mapping() {
    let store = Store::new("generation-full");
    let warm = blob("warm A");
    let target = blob("target object");
    let unrelated = blob("different object");
    let switch = blob("warm B");
    let target_oid = target.object_id(FORMAT).expect("target id");
    let unrelated_oid = unrelated.object_id(FORMAT).expect("other id");
    let original = undeltified(&[&warm, &target]);
    let replacement = undeltified(&[&warm, &unrelated, &target]);
    let original_offset = original
        .entries
        .iter()
        .find(|e| e.oid == target_oid)
        .expect("target entry")
        .offset;
    let unrelated_offset = replacement
        .entries
        .iter()
        .find(|e| e.oid == unrelated_oid)
        .expect("other entry")
        .offset;
    assert_eq!(
        original_offset, unrelated_offset,
        "exercise the recycled offset"
    );

    let original = store.install(&original);
    store.install(&undeltified(&[&switch]));
    for warmup in [warm, switch] {
        let oid = warmup.object_id(FORMAT).expect("warmup id");
        assert_eq!(
            *store.db.read_object(&oid).expect("warm the source"),
            warmup
        );
    }
    store.write("staged", &replacement);
    thread::scope(|scope| {
        scope
            .spawn(|| store.rename("staged", &original.pack_name))
            .join()
            .expect("replace A");
    });

    for _ in 0..2 {
        let read = store
            .db
            .read_object(&target_oid)
            .expect("read target after rename");
        assert_eq!(
            *read, target,
            "the old offset must never supply or cache the other object"
        );
    }
}

#[test]
fn pinned_header_memo_survives_unlink() {
    let store = Store::new("generation-header-memo");
    let memoized = blob("memoized header");
    let switch = blob("second pack");
    let original = store.install(&undeltified(&[&memoized]));
    store.install(&undeltified(&[&switch]));
    let oid = memoized.object_id(FORMAT).expect("memoized id");
    let expected = store.db.read_object_header(&oid).expect("memoize header");
    assert_eq!(
        expected,
        Some((ObjectType::Blob, memoized.body.len() as u64))
    );
    store
        .db
        .read_object_header(&switch.object_id(FORMAT).expect("switch id"))
        .expect("read the second pack");
    fs::remove_file(original.pack_path).expect("unlink the first pack");

    assert_eq!(
        store
            .db
            .read_object_header(&oid)
            .expect("read memo from the pinned pack"),
        expected
    );
}

#[test]
fn pinned_cold_header_survives_same_path_rename() {
    let store = Store::new("generation-header-retry");
    let warm = blob("warm A");
    let target = blob("target object");
    let switch = blob("warm B");
    let unrelated = blob("replacement of a different length");
    let target_oid = target.object_id(FORMAT).expect("target id");

    let original = store.install(&undeltified(&[&warm, &target]));
    store.install(&undeltified(&[&switch]));
    for warmup in [warm.clone(), switch] {
        store
            .db
            .read_object_header(&warmup.object_id(FORMAT).expect("warmup id"))
            .expect("warm the source");
    }
    store.write("staged", &undeltified(&[&warm, &unrelated, &target]));
    store.rename("staged", &original.pack_name);
    assert_eq!(
        store
            .db
            .read_object_header(&target_oid)
            .expect("read cold header from the pinned pack"),
        Some((ObjectType::Blob, target.body.len() as u64)),
    );
}

#[cfg(unix)]
#[test]
fn pinned_midx_pack_survives_unlink_after_repack() {
    let store = Store::new("pinned-midx-unlink");
    let warm = blob("warm A");
    let target = blob("cold A");
    let warm_oid = warm.object_id(FORMAT).expect("warm id");
    let target_oid = target.object_id(FORMAT).expect("target id");
    let original = undeltified(&[&warm, &target]);
    let stem = format!("pack-{}", original.checksum.to_hex());
    // Leave A without a sidecar to exercise a pack named only by the MIDX.
    let original_path = store.pack_dir.join(format!("{stem}.pack"));
    fs::write(&original_path, &original.pack).expect("install original pack");
    let midx = sley_pack::MultiPackIndex::write(
        FORMAT,
        1,
        &[format!("{stem}.idx")],
        &original
            .entries
            .iter()
            .map(|entry| sley_pack::MultiPackIndexEntry {
                oid: entry.oid,
                pack_int_id: 0,
                offset: entry.offset,
                force_large_offset: false,
            })
            .collect::<Vec<_>>(),
    )
    .expect("write old MIDX preferring A");
    fs::write(store.pack_dir.join("multi-pack-index"), midx).expect("install MIDX");
    let switch = blob("standalone pack");
    store.install(&undeltified(&[&switch]));
    assert_eq!(*store.db.read_object(&warm_oid).expect("read warm A"), warm);
    store
        .db
        .read_object(&switch.object_id(FORMAT).expect("switch id"))
        .expect("read standalone pack");

    let replacement = undeltified(&[&target, &warm]);
    assert_ne!(replacement.checksum, original.checksum);
    store.install(&replacement);
    fs::remove_file(original_path).expect("unlink repacked A");
    assert_eq!(
        *store
            .db
            .read_object(&target_oid)
            .expect("read cold A after repack"),
        target
    );
    store.db.refresh_read_cache();
    assert_eq!(
        *store
            .db
            .read_object(&target_oid)
            .expect("find B despite old MIDX"),
        target
    );
}

#[cfg(unix)]
#[test]
fn pinned_reuse_survives_repack_between_validation_and_copy() {
    use sley_odb::write_reachable_pack_with_reuse_stats_to_writer;
    use std::{
        collections::HashSet,
        io::{self, Write},
    };

    struct RepackOnFirstWrite<F> {
        repack: Option<F>,
        output: Vec<u8>,
    }
    impl<F: FnOnce()> Write for RepackOnFirstWrite<F> {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            if let Some(repack) = self.repack.take() {
                repack();
            }
            self.output.write(bytes)
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    let store = Store::new("pinned-reuse-repack");
    let target = blob("reused entry");
    let extra = blob("excluded entry");
    let oid = target.object_id(FORMAT).expect("target oid");
    let original = undeltified(&[&target, &extra]);
    let original = store.db.install_pack(&original).expect("install A");
    let mut output = RepackOnFirstWrite {
        repack: Some(|| {
            let replacement = undeltified(&[&extra, &target]);
            let replacement = store.db.install_pack(&replacement).expect("install B");
            assert_ne!(original.pack_path, replacement.pack_path);
            fs::remove_file(&original.pack_path).expect("unlink A after validation");
            fs::remove_file(&original.index_path).expect("unlink A sidecar");
            store.db.refresh_read_cache();
        }),
        output: Vec::new(),
    };
    let result = write_reachable_pack_with_reuse_stats_to_writer(
        &store.db,
        FORMAT,
        [oid],
        &HashSet::new(),
        &mut output,
    )
    .expect("finish streaming after repack")
    .expect("nonempty pack");
    assert!(output.repack.is_none());
    assert_eq!(result.reuse.verbatim_entries, 1);
    assert!(!result.reuse.whole_pack);
    let decoded = PackFile::parse(&output.output, FORMAT).expect("read streamed pack");
    assert_eq!(decoded.checksum, result.summary.checksum);
    assert_eq!(result.summary.object_count, 1);
}
