#![cfg(unix)]

use std::cell::RefCell;
use std::fs;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};

use sley_core::{ObjectFormat, ObjectId, Result};
use sley_refs::{
    FileRefStore, RefPrecondition, RefTarget, RefTransactionHookUpdate, RefTransactionPhase,
    ReferenceTransactionHook,
};

const EXISTING: &str = "refs/tags/z-existing";
const NEW: &str = "refs/tags/a-new";

struct Repo(PathBuf);

impl Repo {
    fn new(backend: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock is after Unix epoch")
            .as_nanos();
        let path =
            std::env::temp_dir().join(format!("sley-refs-hook-{}-{nanos}", std::process::id()));
        fs::create_dir(&path).expect("create isolated test repo");
        let repo = Self(path);
        assert_git_success(repo.git(
            &[
                "init",
                "--template=",
                "--object-format=sha1",
                &format!("--ref-format={backend}"),
            ],
            "",
        ));
        assert_git_success(repo.git(&["config", "reftable.lockTimeout", "0"], ""));
        repo
    }

    fn git(&self, args: &[&str], stdin: &str) -> Output {
        let mut git = Command::new("git")
            .current_dir(&self.0)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("LC_ALL", "C")
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn Git oracle");
        git.stdin
            .take()
            .expect("Git stdin is piped")
            .write_all(stdin.as_bytes())
            .expect("write Git oracle input");
        git.wait_with_output().expect("wait for Git oracle")
    }

    fn seed(&self) -> (ObjectId, ObjectId) {
        let hash = |blob| {
            let oid = assert_git_success(self.git(&["hash-object", "-w", "--stdin"], blob));
            ObjectId::from_hex(ObjectFormat::Sha1, oid.trim()).expect("hash-object returned an OID")
        };
        let old = hash("old");
        let new = hash("new");
        assert_git_success(self.git(&["update-ref", EXISTING, &old.to_string()], ""));
        (old, new)
    }

    fn store(&self) -> FileRefStore {
        FileRefStore::new_without_reference_backend_env(self.0.join(".git"), ObjectFormat::Sha1)
    }

    fn tables_list(&self) -> PathBuf {
        self.0.join(".git/reftable/tables.list")
    }

    fn record_git_hook(&self, veto: Option<RefTransactionPhase>) {
        let hook = self.0.join(".git/hooks/reference-transaction");
        fs::create_dir_all(hook.parent().expect("hooks directory"))
            .expect("create hooks directory");
        fs::write(
            &hook,
            format!(
                "#!/bin/sh\n{{ printf '%s\\n' \"$1\"; cat; }} >> .git/hook-trace\ntest \"$1\" != '{}'\n",
                veto.map_or("", RefTransactionPhase::as_str)
            ),
        )
        .expect("write Git recording hook");
        fs::set_permissions(hook, fs::Permissions::from_mode(0o755)).expect("make hook executable");
    }
}

impl Drop for Repo {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn assert_git_success(output: Output) -> String {
    assert!(
        output.status.success(),
        "Git failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).expect("Git output is UTF-8")
}

#[derive(Default)]
struct Recorder<'a> {
    trace: RefCell<String>,
    veto: Option<RefTransactionPhase>,
    observe: Option<&'a dyn Fn(RefTransactionPhase)>,
}

impl ReferenceTransactionHook for Recorder<'_> {
    fn run(
        &self,
        phase: RefTransactionPhase,
        updates: &[RefTransactionHookUpdate],
    ) -> Result<bool> {
        use std::fmt::Write as _;

        let mut trace = self.trace.borrow_mut();
        writeln!(trace, "{}", phase.as_str()).expect("write to String");
        for update in updates {
            writeln!(
                trace,
                "{} {} {}",
                update.old_value, update.new_value, update.refname
            )
            .expect("write to String");
        }
        if let Some(observe) = self.observe {
            observe(phase);
        }
        Ok(self.veto == Some(phase))
    }
}

fn update_refs(
    store: &FileRefStore,
    hook: &Recorder<'_>,
    old: ObjectId,
    new: ObjectId,
) -> Result<()> {
    let mut tx = store.transaction().with_hook(hook);
    tx.update_to(
        EXISTING,
        RefTarget::Direct(new),
        RefPrecondition::MustExistAndMatch(RefTarget::Direct(old)),
        None,
    );
    tx.update_to(
        NEW,
        RefTarget::Direct(old),
        RefPrecondition::MustNotExist,
        None,
    );
    tx.commit()
}

fn git_update(repo: &Repo, old: ObjectId, new: ObjectId) -> Output {
    repo.git(
        &["update-ref", "--stdin"],
        &format!("start\nupdate {EXISTING} {new} {old}\ncreate {NEW} {old}\nprepare\ncommit\n"),
    )
}

fn table_files(list: &Path) -> Vec<PathBuf> {
    let mut files: Vec<_> = fs::read_dir(list.parent().expect("reftable directory"))
        .expect("read reftable directory")
        .map(|entry| entry.expect("directory entry").path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "ref"))
        .collect();
    files.sort();
    files
}

fn assert_update_parity(backend: &str, veto: Option<RefTransactionPhase>) {
    let git = Repo::new(backend);
    let sley = Repo::new(backend);
    let (old, new) = git.seed();
    assert_eq!(sley.seed(), (old, new));
    git.record_git_hook(veto);
    let oracle = git_update(&git, old, new);
    let git_trace = fs::read_to_string(git.0.join(".git/hook-trace")).expect("Git ran the hook");

    let list = sley.tables_list();
    let lock = list.with_extension("list.lock");
    let before = (backend == "reftable").then(|| {
        (
            fs::read(&list).expect("read original tables.list"),
            table_files(&list),
        )
    });
    let observe = |phase| {
        if let Some((original_list, original_tables)) = &before {
            match phase {
                RefTransactionPhase::Prepared => {
                    assert!(lock.is_file(), "Prepared must hold tables.list.lock");
                    assert_eq!(fs::read(&list).expect("read tables.list"), *original_list);
                    assert_eq!(table_files(&list).len(), original_tables.len() + 1);
                }
                RefTransactionPhase::Committed => {
                    assert!(!lock.exists(), "Committed must release tables.list.lock");
                    assert_ne!(fs::read(&list).expect("read tables.list"), *original_list);
                }
                RefTransactionPhase::Aborted => {
                    assert!(!lock.exists(), "Aborted must release tables.list.lock");
                    assert_eq!(fs::read(&list).expect("read tables.list"), *original_list);
                    assert_eq!(table_files(&list), *original_tables);
                    if veto == Some(RefTransactionPhase::Prepared) {
                        println!(
                            "Prepared veto: tables.list unchanged, staged table and lock removed"
                        );
                    }
                }
                RefTransactionPhase::Preparing => assert!(!lock.exists()),
            }
        }
    };
    let hook = Recorder {
        veto,
        observe: Some(&observe),
        ..Recorder::default()
    };
    let store = sley.store();
    let result = update_refs(&store, &hook, old, new);
    assert_eq!(*hook.trace.borrow(), git_trace, "{backend} hook trace");
    assert_eq!(result.is_ok(), oracle.status.success());
    if let Some(phase) = veto {
        let expected = format!(
            "in '{}' phase, update aborted by the reference-transaction hook",
            phase.as_str()
        );
        assert!(String::from_utf8_lossy(&oracle.stderr).contains(&expected));
        assert!(
            result
                .expect_err("veto must fail")
                .to_string()
                .contains(&expected)
        );
        assert_eq!(
            store.read_ref(EXISTING).expect("read old ref"),
            Some(RefTarget::Direct(old))
        );
        assert_eq!(store.read_ref(NEW).expect("read absent ref"), None);
    } else {
        assert_eq!(
            store.read_ref(EXISTING).expect("read updated ref"),
            Some(RefTarget::Direct(new))
        );
        assert_eq!(
            store.read_ref(NEW).expect("read created ref"),
            Some(RefTarget::Direct(old))
        );
    }
}

#[test]
fn reftable_commit_matches_git() {
    assert_update_parity("reftable", None);
}

#[test]
fn reftable_prepared_abort_matches_git() {
    assert_update_parity("reftable", Some(RefTransactionPhase::Prepared));
}

#[test]
fn reftable_preparing_abort_matches_git() {
    assert_update_parity("reftable", Some(RefTransactionPhase::Preparing));
}

#[test]
fn loose_commit_matches_git() {
    assert_update_parity("files", None);
}

#[test]
fn loose_prepared_veto_keeps_existing_behavior() {
    let repo = Repo::new("files");
    let (old, new) = repo.seed();
    let hook = Recorder {
        veto: Some(RefTransactionPhase::Prepared),
        ..Recorder::default()
    };
    let store = repo.store();
    let error = update_refs(&store, &hook, old, new).expect_err("prepared veto must fail");
    assert!(error.to_string().contains("in 'prepared' phase"));
    let trace = hook.trace.borrow();
    let phases: Vec<_> = trace.lines().filter(|line| !line.contains(' ')).collect();
    assert_eq!(phases, ["preparing", "prepared"]);
    assert_eq!(
        store.read_ref(EXISTING).expect("read old ref"),
        Some(RefTarget::Direct(old))
    );
    assert_eq!(store.read_ref(NEW).expect("read absent ref"), None);
    for name in [EXISTING, NEW] {
        assert!(!repo.0.join(format!(".git/{name}.lock")).exists());
    }
}

#[test]
fn reftable_empty_commit_matches_git() {
    let repo = Repo::new("reftable");
    repo.record_git_hook(None);
    assert_git_success(repo.git(&["update-ref", "--stdin"], "start\nprepare\ncommit\n"));
    let trace = fs::read_to_string(repo.0.join(".git/hook-trace")).expect("Git ran the hook");
    let list = repo.tables_list();
    let before = fs::read(&list).expect("read original tables.list");
    let hook = Recorder::default();
    repo.store()
        .transaction()
        .with_hook(&hook)
        .commit()
        .expect("empty transaction commits");
    assert_eq!(*hook.trace.borrow(), trace);
    assert_eq!(fs::read(&list).expect("read tables.list"), before);
    assert!(!list.with_extension("list.lock").exists());
}

#[test]
fn reftable_busy_writer_keeps_its_lock() {
    let repo = Repo::new("reftable");
    let (old, new) = repo.seed();
    let list = repo.tables_list();
    let before = fs::read(&list).expect("read original tables.list");
    let lock = list.with_extension("list.lock");
    let mut writer = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&lock)
        .expect("other writer acquires lock");
    writer
        .write_all(b"other writer")
        .expect("write other writer's lock");

    repo.record_git_hook(None);
    let oracle = git_update(&repo, old, new);
    assert!(String::from_utf8_lossy(&oracle.stderr).contains("cannot lock references"));
    let trace = fs::read_to_string(repo.0.join(".git/hook-trace")).expect("Git ran the hook");

    let hook = Recorder::default();
    let error =
        update_refs(&repo.store(), &hook, old, new).expect_err("other writer holds the lock");
    assert!(error.to_string().contains("cannot lock references"));
    assert_eq!(*hook.trace.borrow(), trace);
    assert_eq!(
        fs::read(&lock).expect("other writer still owns lock"),
        b"other writer"
    );
    assert_eq!(fs::read(&list).expect("read tables.list"), before);
}

#[test]
fn reftable_publish_failure_aborts_after_cleanup() {
    let repo = Repo::new("reftable");
    let (old, new) = repo.seed();
    let list = repo.tables_list();
    let lock = list.with_extension("list.lock");
    let before = fs::read(&list).expect("read original tables.list");
    let tables = table_files(&list);
    let observe = |phase| match phase {
        RefTransactionPhase::Prepared => {
            // Make the final rename fail after staging succeeds.
            fs::remove_file(&lock).expect("remove the staged list lock");
        }
        RefTransactionPhase::Aborted => {
            assert!(!lock.exists());
            assert_eq!(fs::read(&list).expect("read tables.list"), before);
            assert_eq!(table_files(&list), tables);
        }
        _ => {}
    };
    let hook = Recorder {
        observe: Some(&observe),
        ..Recorder::default()
    };
    update_refs(&repo.store(), &hook, old, new).expect_err("publish must fail");
    let trace = hook.trace.borrow();
    let phases: Vec<_> = trace.lines().filter(|line| !line.contains(' ')).collect();
    assert_eq!(phases, ["preparing", "prepared", "aborted"]);
}

#[test]
fn reftable_linked_worktree_veto_rolls_back_both_stacks() {
    let repo = Repo::new("reftable");
    let (old, new) = repo.seed();
    assert_git_success(repo.git(
        &[
            "-c",
            "user.name=Hook Test",
            "-c",
            "user.email=hook@example.invalid",
            "commit",
            "--allow-empty",
            "-m",
            "base",
        ],
        "",
    ));
    assert_git_success(repo.git(&["worktree", "add", "--detach", "linked"], ""));
    let linked_git_dir = repo.0.join(".git/worktrees/linked");
    let lists = [
        repo.tables_list(),
        linked_git_dir.join("reftable/tables.list"),
    ];
    let before = lists
        .each_ref()
        .map(|list| fs::read(list).expect("read tables.list"));
    let observe = |phase| {
        for (list, original) in lists.iter().zip(&before) {
            assert_eq!(fs::read(list).expect("read tables.list"), *original);
            assert_eq!(
                list.with_extension("list.lock").exists(),
                phase == RefTransactionPhase::Prepared,
                "lock state for {} at {phase:?}",
                list.display(),
            );
        }
    };
    let hook = Recorder {
        veto: Some(RefTransactionPhase::Prepared),
        observe: Some(&observe),
        ..Recorder::default()
    };
    let store = FileRefStore::new_without_reference_backend_env(linked_git_dir, ObjectFormat::Sha1);
    let mut tx = store.transaction().with_hook(&hook);
    tx.update_to(EXISTING, RefTarget::Direct(new), RefPrecondition::Any, None);
    let local = "refs/worktree/local";
    tx.update_to(
        local,
        RefTarget::Direct(old),
        RefPrecondition::MustNotExist,
        None,
    );
    assert!(
        tx.commit()
            .expect_err("veto must fail")
            .to_string()
            .contains("in 'prepared' phase")
    );
    let trace = hook.trace.borrow();
    let phases: Vec<_> = trace.lines().filter(|line| !line.contains(' ')).collect();
    assert_eq!(phases, ["preparing", "prepared", "aborted"]);
    assert_eq!(
        store.read_ref(EXISTING).expect("read shared ref"),
        Some(RefTarget::Direct(old))
    );
    assert_eq!(store.read_ref(local).expect("read worktree ref"), None);
}
