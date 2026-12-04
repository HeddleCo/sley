use super::*;
use crate::ObjectReader;
use sley_object::{EncodedObject, ObjectType};
use sley_pack::{PackFile, PackWriteOptions};

const FORMAT: ObjectFormat = ObjectFormat::Sha1;
const BUDGET: usize = 10_000;

#[test]
fn retained_alternates_share_cache_budgets() {
    // Both configured budgets are read once per process.
    const CHILD: &str = "SLEY_ODB_CACHE_BUDGET_TEST_CHILD";
    if env::var_os(CHILD).is_none() {
        let output = std::process::Command::new(env::current_exe().expect("test executable"))
            .args([
                "--exact",
                "registry::cache_budget_tests::retained_alternates_share_cache_budgets",
            ])
            .env(CHILD, "1")
            .env("SLEY_OBJECT_CACHE_BYTES", BUDGET.to_string())
            .env("SLEY_DELTA_BASE_CACHE_BYTES", BUDGET.to_string())
            .env_remove("GIT_ALTERNATE_OBJECT_DIRECTORIES")
            .output()
            .expect("run cache budget test in a fresh process");
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("1 passed"),
            "{stdout}\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }

    let root = crate::unique_temp_path(&env::temp_dir());
    let local = root.join("local");
    let alternates = [root.join("a"), root.join("b"), root.join("c")];
    fs::create_dir_all(local.join("info")).expect("create info directory");
    let paths: String = alternates
        .iter()
        .map(|dir| format!("{}\n", dir.display()))
        .collect();
    fs::write(local.join("info/alternates"), paths).expect("configure three alternates");

    let (local_oid, local_object) = install_delta_pack(&local, b'l');
    let reader = FileObjectDatabase::new(&local, FORMAT);
    assert_eq!(
        *reader.read_object(&local_oid).expect("read local pack"),
        local_object
    );

    let alternate_objects = alternates
        .iter()
        .zip(b"abc")
        .map(|(dir, &byte)| install_delta_pack(dir, byte))
        .collect::<Vec<_>>();
    // The alternate packs appeared after the reader opened. Read each through
    // a clone of that same reader, concurrently, and verify its decoded bytes.
    std::thread::scope(|scope| {
        for (oid, expected) in alternate_objects {
            let reader = reader.clone();
            scope.spawn(move || {
                assert_eq!(
                    *reader.read_object(&oid).expect("read alternate delta"),
                    expected
                );
            });
        }
    });

    let mut decoded = HashMap::new();
    let mut delta_bases = HashMap::new();
    let retained = reader.alternate_stores();
    assert_eq!(retained.len(), alternates.len());
    for store in std::iter::once(&reader).chain(retained) {
        let cache = store.decoded.lock().expect("decoded cache");
        decoded.insert(std::ptr::from_ref(&*cache), cache.used_bytes());
        drop(cache);
        for pack in &store
            .pack_snapshot(false)
            .expect("read pack snapshot")
            .packs
        {
            let cache = pack.delta_cache.lock().expect("delta cache");
            delta_bases.insert(std::ptr::from_ref(&*cache), cache.used_bytes());
        }
    }
    drop(reader);
    fs::remove_dir_all(root).expect("remove cache test fixture");

    for (name, bytes, caches) in [
        (
            "delta-base",
            delta_bases.values().sum::<usize>(),
            delta_bases.len(),
        ),
        (
            "decoded-object",
            decoded.values().sum::<usize>(),
            decoded.len(),
        ),
    ] {
        assert!(
            (1..=BUDGET).contains(&bytes),
            "{name} caches retained {bytes} bytes with a budget of {BUDGET}"
        );
        assert_eq!(
            caches, 1,
            "the reader and its alternates share one {name} cache"
        );
    }
}

fn install_delta_pack(dir: &Path, byte: u8) -> (ObjectId, EncodedObject) {
    let base = EncodedObject::new(ObjectType::Blob, vec![byte; 4096]);
    let mut target = base.clone();
    target.body.push(b'!');
    let pack = PackFile::write_packed_with_options(
        &[base, target.clone()],
        FORMAT,
        &PackWriteOptions::new()
            .with_reorder(false)
            .with_prefer_ofs_delta(true),
    )
    .expect("write pack containing a delta");
    assert_eq!(pack.delta_count, 1);
    FileObjectDatabase::without_alternates(dir, FORMAT)
        .install_pack(&pack)
        .expect("install delta pack");
    (target.object_id(FORMAT).expect("target oid"), target)
}
