//! Count only this fixture's pack descriptors, independently of other tests.
#![cfg(target_os = "linux")]

use sley_core::{GitError, ObjectFormat};
use sley_object::{EncodedObject, ObjectType};
use sley_odb::{FileObjectDatabase, ObjectReader};
use sley_pack::{MultiPackIndex, MultiPackIndexEntry, PackFile};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Barrier;

const FORMAT: ObjectFormat = ObjectFormat::Sha1;

fn handles(dir: &Path) -> Vec<PathBuf> {
    fs::read_dir("/proc/self/fd")
        .expect("list descriptors")
        .filter_map(|fd| match fs::read_link(fd.expect("descriptor").path()) {
            Ok(path) => Some(path),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
            Err(err) => panic!("read descriptor: {err}"),
        })
        .filter(|path| {
            path.parent() == Some(dir) && path.extension().is_some_and(|ext| ext == "pack")
        })
        .collect()
}

fn check(db: &FileObjectDatabase, object: &EncodedObject) {
    let oid = object.object_id(FORMAT).expect("hash blob");
    assert_eq!(
        db.read_object_header(&oid).expect("packed header"),
        Some((ObjectType::Blob, object.body.len() as u64))
    );
    assert_eq!(db.read_object(&oid).expect("packed body").as_ref(), object);
}

#[test]
fn cloned_odb_bounds_idle_pack_handles_across_registry_and_midx() {
    let root = std::env::temp_dir().join(format!("sley-reader-lifetime-{}", std::process::id()));
    fs::create_dir(&root).expect("private store");
    let root = root.canonicalize().expect("absolute descriptor paths");
    let dir = root.join("objects/pack");
    fs::create_dir_all(&dir).expect("pack directory");
    let mut blobs = Vec::new();
    let mut paths = Vec::new();
    let mut names = Vec::new();
    let mut entries = Vec::new();
    for i in 0..12 {
        let objects = (0..5)
            .map(|round| {
                let body = format!("pack-{i:02}-round-{round}").repeat(4096);
                EncodedObject::new(ObjectType::Blob, body.into_bytes())
            })
            .collect::<Vec<_>>();
        let pack = PackFile::write_undeltified_sha1(&objects).expect("write pack");
        let path = dir.join(format!("pack-{}.pack", pack.checksum));
        fs::write(&path, pack.pack).expect("install pack");
        if i % 2 == 0 {
            fs::write(path.with_extension("idx"), pack.index).expect("registry sidecar");
        } else {
            // No sidecar, so this half of the rotation must use MIDX offsets.
            let pack_int_id = names.len() as u32;
            names.push(format!("pack-{}.idx", pack.checksum));
            entries.extend(pack.entries.into_iter().map(|entry| MultiPackIndexEntry {
                oid: entry.oid,
                offset: entry.offset,
                pack_int_id,
                force_large_offset: false,
            }));
        }
        paths.push(path);
        blobs.push(objects);
    }
    fs::write(
        dir.join("multi-pack-index"),
        MultiPackIndex::write(FORMAT, 2, &names, &entries).expect("MIDX"),
    )
    .expect("install MIDX");
    let info = root.join("alternate/objects/info");
    fs::create_dir_all(&info).expect("alternate directory");
    fs::write(
        info.join("alternates"),
        root.join("objects").as_os_str().as_encoded_bytes(),
    )
    .expect("alternate path");
    let alt = FileObjectDatabase::from_git_dir(root.join("alternate"), FORMAT);
    for objects in &blobs {
        check(&alt, &objects[1]);
    }
    assert!(
        handles(&dir).is_empty(),
        "alternate retained fixture handles"
    );
    drop(alt);

    let db = FileObjectDatabase::from_git_dir(&root, FORMAT);
    let clone = db.clone();
    for (i, objects) in blobs.iter().enumerate() {
        check(if i % 2 == 0 { &db } else { &clone }, &objects[1]);
        let idle = handles(&dir).len();
        eprintln!("visited={} idle={idle}", i + 1);
        assert!(
            idle <= 8,
            "retained {idle} idle pack handles after {} packs",
            i + 1
        );
    }

    // Each worker reads a fresh blob. Sample in-flight handles separately.
    // A caller can still own a reader after it leaves the idle set.
    let start = Barrier::new(blobs.len() + 1);
    std::thread::scope(|scope| {
        let workers = blobs
            .iter()
            .map(|objects| {
                let db = db.clone();
                let start = &start;
                scope.spawn(move || {
                    start.wait();
                    check(&db, &objects[2]);
                })
            })
            .collect::<Vec<_>>();
        start.wait();
        let mut peak = 0;
        while workers.iter().any(|worker| !worker.is_finished()) {
            peak = peak.max(handles(&dir).len());
            std::thread::yield_now();
        }
        eprintln!("during concurrent reads sampled handles={peak}");
    });
    let after_workers = handles(&dir).len();
    eprintln!("after workers idle={after_workers}");
    assert!(after_workers <= 8);
    for objects in &blobs {
        check(&clone, &objects[3]);
    }
    drop(db);
    let idle = handles(&dir);
    assert!(idle.len() <= 8);
    // Replace a closed pack with another valid pack at the same path. Its
    // offsets must never be interpreted using the original index or memo.
    let i = paths
        .iter()
        .position(|path| !idle.contains(path))
        .expect("a closed pack");
    let replacement = root.join("replacement");
    fs::copy(&paths[(i + 1) % paths.len()], &replacement).expect("stage replacement");
    fs::rename(replacement, &paths[i]).expect("replace pack");
    // Entry zero starts at byte 12 in both packs. A stale offset therefore
    // decodes a valid (wrong) header instead of failing incidentally.
    let oid = blobs[i][0]
        .object_id(FORMAT)
        .expect("replacement probe oid");
    assert!(matches!(
        clone.read_object_header(&oid),
        Err(GitError::InvalidFormat(_))
    ));
    assert!(matches!(
        clone.read_object(&oid),
        Err(GitError::InvalidFormat(_))
    ));
    check(&clone, &blobs[(i + 1) % blobs.len()][4]);
    drop(clone);
    assert!(
        handles(&dir).is_empty(),
        "last ODB drop must release readers"
    );
    eprintln!("after last drop handles=0");
    fs::remove_dir_all(root).expect("remove fixture");
}
