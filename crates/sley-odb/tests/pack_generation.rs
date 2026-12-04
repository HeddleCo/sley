use sley_core::ObjectFormat;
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

    store.write("pack-A", &original);
    store.write("pack-B", &undeltified(&[&switch]));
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
            .spawn(|| store.rename("staged", "pack-A"))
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
    store.write("pack-A", &undeltified(&[&memoized]));
    store.write("pack-B", &undeltified(&[&switch]));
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
    fs::remove_file(store.pack_dir.join("pack-A.pack")).expect("unlink the first pack");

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

    store.write("pack-A", &undeltified(&[&warm, &target]));
    store.write("pack-B", &undeltified(&[&switch]));
    for warmup in [warm.clone(), switch] {
        store
            .db
            .read_object_header(&warmup.object_id(FORMAT).expect("warmup id"))
            .expect("warm the source");
    }
    store.write("staged", &undeltified(&[&warm, &unrelated, &target]));
    store.rename("staged", "pack-A");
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
    store.write("pack-switch", &undeltified(&[&switch]));
    assert_eq!(*store.db.read_object(&warm_oid).expect("read warm A"), warm);
    store
        .db
        .read_object(&switch.object_id(FORMAT).expect("switch id"))
        .expect("read standalone pack");

    let replacement = undeltified(&[&target, &warm]);
    assert_ne!(replacement.checksum, original.checksum);
    store.write(
        &format!("pack-{}", replacement.checksum.to_hex()),
        &replacement,
    );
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
