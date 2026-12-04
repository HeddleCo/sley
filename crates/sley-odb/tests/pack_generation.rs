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
            .expect("publish pack generation by rename");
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
fn generation_rename_reselects_before_caching() {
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
fn generation_header_memo_hit_needs_no_source() {
    let store = Store::new("generation-header-memo");
    let memoized = blob("memoized header");
    let switch = blob("evict the open source");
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
        .expect("switch the source");
    fs::remove_file(store.pack_dir.join("pack-A.pack")).expect("remove evicted payload");

    assert_eq!(
        store
            .db
            .read_object_header(&oid)
            .expect("use memo without opening payload"),
        expected
    );
}

#[test]
fn generation_cold_header_reselects_after_rename() {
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
            .expect("retry header lookup"),
        Some((ObjectType::Blob, target.body.len() as u64)),
    );
}
