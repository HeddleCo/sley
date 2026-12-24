//! A repack finishes its pack under a temporary name and renames it. A handle
//! that loaded the index under the old name must read the pack list again once,
//! not search the raw index files for every object.
#![cfg(unix)]

use sley_core::{GitError, ObjectFormat, ObjectId};
use sley_object::{EncodedObject, ObjectType};
use sley_odb::{FileObjectDatabase, ObjectReader, ObjectWriter};
use sley_pack::{MultiPackIndex, MultiPackIndexEntry, PackFile};
use std::{fs, os::unix::fs::PermissionsExt, path::Path};

const FORMAT: ObjectFormat = ObjectFormat::Sha1;
type Read = fn(&FileObjectDatabase, &ObjectId) -> bool;

/// Read under the temporary name, let other packs push that pack out of the open
/// ones, and rename the pair as a repack does. After one read, remove both files:
/// only a handle that opened the renamed index and pack once and kept them can
/// still read the others. Each lookup in a borrowed folder starts with a new
/// handle, so there the files stay.
fn read_across_rename(name: &str, borrowed: bool, read: Read) {
    let root = std::env::temp_dir().join(format!("sley-renamed-{name}-{}", std::process::id()));
    let (git, lender) = (root.join("repo/.git"), root.join("lender/.git"));
    fs::create_dir_all(git.join("objects/info")).expect("objects folder");
    fs::create_dir_all(lender.join("objects")).expect("lender objects folder");
    let objects: Vec<_> = (0..20)
        .map(|n| EncodedObject::new(ObjectType::Blob, format!("object {n}\n").into_bytes()))
        .collect();
    let ids: Vec<_> = objects
        .iter()
        .map(|object| object.object_id(FORMAT).expect("id"))
        .collect();
    let owner = if borrowed { &lender } else { &git };
    let pack = PackFile::write_undeltified_sha1(&objects).expect("pack");
    let writer = FileObjectDatabase::from_git_dir(owner, FORMAT);
    let installed = writer.install_pack(&pack).expect("install");
    let others: Vec<_> = (0..12)
        .map(|n| {
            let object = EncodedObject::new(ObjectType::Blob, format!("other {n}\n").into_bytes());
            let pack = PackFile::write_undeltified_sha1(std::slice::from_ref(&object));
            writer
                .install_pack(&pack.expect("other pack"))
                .expect("install other");
            object.object_id(FORMAT).expect("other id")
        })
        .collect();
    if borrowed {
        let line = format!("{}\n", lender.join("objects").display());
        fs::write(git.join("objects/info/alternates"), line).expect("alternates");
    }
    let temporary = |path: &Path| {
        let file = path.file_name().expect("name").to_string_lossy();
        path.with_file_name(format!(".tmp-1-{file}"))
    };
    let pair = [&installed.pack_path, &installed.index_path];
    for path in pair {
        fs::rename(path, temporary(path)).expect("temporary name");
    }
    let db = FileObjectDatabase::from_git_dir(&git, FORMAT);
    assert!(read(&db, &ids[0]), "read under the temporary name");
    assert!(
        others.iter().all(|id| read(&db, id)),
        "reads from other packs"
    );
    for path in pair {
        fs::rename(temporary(path), path).expect("final name");
    }
    assert!(read(&db, &ids[1]), "first read after the rename");
    if !borrowed {
        for path in pair {
            fs::remove_file(path).expect("remove renamed file");
        }
    }
    let missing = ids[2..].iter().filter(|id| !read(&db, id)).count();
    fs::remove_dir_all(&root).expect("clean up");
    assert_eq!(missing, 0, "objects that opened a file again");
}

#[test]
fn object_reads() {
    read_across_rename("object", false, |db, id| db.read_object(id).is_ok());
}

#[test]
fn header_reads() {
    read_across_rename("header", false, |db, id| {
        matches!(db.read_object_header_without_replacement(id), Ok(Some(_)))
    });
}

#[test]
fn borrowed_object_reads() {
    read_across_rename("borrowed-object", true, |db, id| db.read_object(id).is_ok());
}

#[test]
fn borrowed_header_reads() {
    read_across_rename("borrowed-header", true, |db, id| {
        matches!(db.read_object_header_without_replacement(id), Ok(Some(_)))
    });
}

/// A pack that is there but cannot be opened stays an error, not a missing
/// object: damaged, without read rights, and with a folder in its place, which
/// fails to open for every user, root included.
#[test]
fn unreadable_pack_is_reported() {
    let root = std::env::temp_dir().join(format!("sley-unreadable-pack-{}", std::process::id()));
    fs::create_dir_all(root.join(".git/objects")).expect("objects folder");
    let object = EncodedObject::new(ObjectType::Blob, b"unreadable\n".to_vec());
    let id = object.object_id(FORMAT).expect("id");
    let pack = PackFile::write_undeltified_sha1(std::slice::from_ref(&object)).expect("pack");
    let db = FileObjectDatabase::from_git_dir(root.join(".git"), FORMAT);
    let path = db.install_pack(&pack).expect("install").pack_path;
    let check = |state: &str| {
        let db = FileObjectDatabase::from_git_dir(root.join(".git"), FORMAT);
        assert!(db.contains(&id).expect("the index still lists the object"));
        for error in [
            db.read_object(&id).map(|_| ()).expect_err(state),
            db.read_object_header_without_replacement(&id)
                .map(|_| ())
                .expect_err(state),
        ] {
            let missing = match &error {
                GitError::NotFound(_) => true,
                GitError::IoKind { kind, .. } => *kind == std::io::ErrorKind::NotFound,
                _ => false,
            };
            assert!(!missing, "{state}: {error}");
        }
    };
    fs::remove_file(&path).expect("remove good pack");
    fs::write(&path, b"PACK").expect("damaged pack");
    check("damaged pack");
    fs::set_permissions(&path, fs::Permissions::from_mode(0o000)).expect("take the rights away");
    check("pack without read rights");
    fs::remove_file(&path).expect("remove damaged pack");
    fs::create_dir(&path).expect("folder in place of the pack");
    check("pack that cannot be opened");
    fs::remove_dir_all(&root).expect("clean up");
}

fn blob(text: &str) -> (EncodedObject, ObjectId) {
    let object = EncodedObject::new(ObjectType::Blob, text.as_bytes().to_vec());
    let id = object.object_id(FORMAT).expect("id");
    (object, id)
}

/// A multi-pack-index in memory still names a pack that is gone. Its objects are
/// found in their new pack or loose, and one that is nowhere is missing. The new
/// pack is opened once and kept: its files are removed before the last reads.
#[test]
fn multi_pack_index_names_a_gone_pack() {
    let root = std::env::temp_dir().join(format!("sley-gone-midx-{}", std::process::id()));
    let git = root.join(".git");
    fs::create_dir_all(git.join("objects")).expect("objects folder");
    let open = || FileObjectDatabase::from_git_dir(&git, FORMAT);
    let [moved, later, loose, lost] = ["moved", "later", "loose", "lost"].map(blob);
    let all = [&moved, &later, &loose, &lost].map(|(object, _)| object.clone());
    let pack = PackFile::write_undeltified_sha1(&all).expect("pack");
    let old = open().install_pack(&pack).expect("install");
    let entries: Vec<_> = (pack.entries.iter())
        .map(|entry| MultiPackIndexEntry {
            oid: entry.oid,
            pack_int_id: 0,
            offset: entry.offset,
            force_large_offset: false,
        })
        .collect();
    let names = [format!("{}.idx", old.pack_name)];
    let bytes = MultiPackIndex::write(FORMAT, 1, &names, &entries).expect("multi-pack-index");
    fs::write(git.join("objects/pack/multi-pack-index"), bytes).expect("write multi-pack-index");

    let db = open();
    // Loads the multi-pack-index without opening the pack.
    assert!(db.contains(&moved.1).expect("listed"));
    for path in [&old.pack_path, &old.index_path] {
        fs::remove_file(path).expect("remove old pack");
    }
    let pack = PackFile::write_undeltified_sha1(&all[..2]).expect("new pack");
    let new = open().install_pack(&pack).expect("install new pack");
    fs::remove_file(git.join("objects/pack/multi-pack-index")).expect("remove multi-pack-index");
    open().write_object(loose.0.clone()).expect("loose copy");

    let check = |(object, id): &(EncodedObject, ObjectId)| {
        let header = db.read_object_header_without_replacement(id);
        let expected = (ObjectType::Blob, object.body.len() as u64);
        assert_eq!(header.expect("header"), Some(expected));
        assert_eq!(db.read_object(id).expect("object").as_ref(), object);
    };
    check(&moved);
    assert!(
        db.object_storage_info(&later.1)
            .expect("storage info from the new pack")
            .is_some()
    );
    check(&loose);
    let header = db.read_object_header_without_replacement(&lost.1);
    assert_eq!(header.expect("header of a missing object"), None);
    let error = db.read_object(&lost.1).expect_err("missing object");
    assert!(matches!(error, GitError::NotFound(_)), "{error}");
    for path in [&new.pack_path, &new.index_path] {
        fs::remove_file(path).expect("remove new pack");
    }
    check(&later);
    fs::remove_dir_all(&root).expect("clean up");
}

/// The pack is gone and its folder cannot be listed again: the loose copy is
/// still read.
#[test]
fn gone_pack_in_an_unlistable_folder() {
    let root = std::env::temp_dir().join(format!("sley-unlistable-{}", std::process::id()));
    let (git, folder) = (root.join(".git"), root.join(".git/objects/pack"));
    fs::create_dir_all(git.join("objects")).expect("objects folder");
    let open = || FileObjectDatabase::from_git_dir(&git, FORMAT);
    let (object, id) = blob("loose");
    let pack = PackFile::write_undeltified_sha1(std::slice::from_ref(&object)).expect("pack");
    let installed = open().install_pack(&pack).expect("install");
    let db = open();
    assert!(db.contains(&id).expect("listed"));
    for path in [&installed.pack_path, &installed.index_path] {
        fs::remove_file(path).expect("remove pack");
    }
    open().write_object(object.clone()).expect("loose copy");
    let mode = |mode| fs::set_permissions(&folder, fs::Permissions::from_mode(mode));
    mode(0o300).expect("take the right to list away");
    // Root may list it all the same; then this is the ordinary case.
    let (header, body) = (
        db.read_object_header_without_replacement(&id),
        db.read_object(&id),
    );
    mode(0o700).expect("give the right back");
    assert!(header.expect("header").is_some());
    assert_eq!(body.expect("object").as_ref(), &object);
    fs::remove_dir_all(&root).expect("clean up");
}
