#![cfg(windows)]

use std::cell::RefCell;
use std::fs;
use std::io::Write as _;
use std::os::windows::ffi::OsStrExt as _;
use std::os::windows::fs::OpenOptionsExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use sley_core::{GitError, ObjectFormat, ObjectId, Result};
use sley_refs::{
    FileRefStore, RefPrecondition, RefTarget, RefTransactionHookUpdate, RefTransactionPhase,
    ReferenceTransactionHook,
};
use windows_sys::Win32::Storage::FileSystem::{FILE_SHARE_READ, FILE_SHARE_WRITE};

const REF: &str = "refs/tags/windows-lock-test";
const FOREIGN_CONTENT: &str = "foreign-writer-lock-content";
const ERROR_ACCESS_DENIED: i32 = 5;
const ERROR_SHARING_VIOLATION: i32 = 32;

fn sley_binary() -> &'static Path {
    static SLEY: OnceLock<PathBuf> = OnceLock::new();
    SLEY.get_or_init(|| {
        // Cargo's single-package test command does not build the CLI. Build it
        // once to exercise the production hook runner through update-ref.
        let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
        let test_exe = std::env::current_exe().expect("locate the integration test executable");
        let build_dir = test_exe.with_file_name("sley-refs-windows-cli");
        command_succeeded(
            Command::new(env!("CARGO"))
                .current_dir(manifest_dir.join("../.."))
                .env_remove("CARGO_BUILD_TARGET")
                .env("CARGO_PROFILE_DEV_DEBUG", "0")
                .args(["build", "--locked", "-p", "sley-cli", "--bin", "sley"])
                .arg("--target-dir")
                .arg(&build_dir)
                .output()
                .expect("build the Sley CLI"),
        );

        build_dir.join("debug/sley.exe")
    })
}

struct Repo(PathBuf);

impl Repo {
    fn new() -> Self {
        static NEXT_REPO: AtomicUsize = AtomicUsize::new(0);
        let sequence = NEXT_REPO.fetch_add(1, Ordering::Relaxed);
        let timestamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock is after Unix epoch")
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "sley-refs-win-{}-{timestamp}-{sequence}",
            std::process::id()
        ));
        fs::create_dir(&path).expect("create isolated test repository");
        let repo = Self(path);
        command_succeeded(repo.sley(
            &[
                "init",
                "--template=",
                "--object-format=sha1",
                "--ref-format=reftable",
            ],
            b"",
        ));
        repo
    }

    fn git_dir(&self) -> PathBuf {
        self.0.join(".git")
    }

    fn store(&self) -> FileRefStore {
        FileRefStore::new_without_reference_backend_env(self.git_dir(), ObjectFormat::Sha1)
            .with_reftable_lock_timeout_millis(Some(0))
    }

    fn sley(&self, args: &[&str], input: &[u8]) -> Output {
        let mut child = Command::new(sley_binary())
            .current_dir(&self.0)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", self.0.join("unused-global-config"))
            // Observe the table this transaction publishes before any compaction.
            .env("GIT_TEST_REFTABLE_AUTOCOMPACTION", "false")
            .env_remove("GIT_CONFIG_COUNT")
            .env_remove("GIT_CONFIG_PARAMETERS")
            .env_remove("GIT_DIR")
            .env_remove("GIT_COMMON_DIR")
            .env_remove("GIT_WORK_TREE")
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("launch Sley");
        child
            .stdin
            .take()
            .expect("Sley stdin is piped")
            .write_all(input)
            .expect("write Sley input");
        child.wait_with_output().expect("wait for Sley")
    }

    fn blob(&self, content: &[u8]) -> ObjectId {
        let oid = command_succeeded(self.sley(&["hash-object", "-w", "--stdin"], content));
        ObjectId::from_hex(ObjectFormat::Sha1, oid.trim()).expect("Sley returned a SHA-1 object ID")
    }

    fn seed(&self) -> (ObjectId, ObjectId) {
        let old = self.blob(b"old");
        let new = self.blob(b"new");
        let store = self.store();
        let mut tx = store.transaction();
        tx.update_to(
            REF,
            RefTarget::Direct(old),
            RefPrecondition::MustNotExist,
            None,
        );
        tx.commit().expect("seed a reftable tag");
        (old, new)
    }

    fn update_with_hook(&self, old: ObjectId, new: ObjectId) -> Output {
        self.sley(
            &["update-ref", REF, &new.to_string(), &old.to_string()],
            b"",
        )
    }

    fn reftable_dir(&self) -> PathBuf {
        self.git_dir().join("reftable")
    }

    fn list(&self) -> String {
        fs::read_to_string(self.reftable_dir().join("tables.list")).expect("read tables.list")
    }

    fn table_names(&self) -> Vec<String> {
        let mut names: Vec<_> = fs::read_dir(self.reftable_dir())
            .expect("read reftable directory")
            .map(|entry| {
                entry
                    .expect("read directory entry")
                    .file_name()
                    .into_string()
                    .expect("reftable file name is UTF-8")
            })
            .filter(|name| name.ends_with(".ref"))
            .collect();
        names.sort();
        names
    }

    fn assert_published(&self, before: &str, new: ObjectId) {
        let after = self.list();
        let appended = after
            .strip_prefix(before)
            .expect("publish preserves the existing tables.list entries");
        let name = appended
            .strip_suffix('\n')
            .expect("publish appends a newline-terminated table name");
        assert!(
            name.ends_with(".ref") && !name.contains(['\n', '\r', '/', '\\']),
            "expected one new table name, got {appended:?}"
        );
        assert!(
            !before.lines().any(|existing| existing == name),
            "publish reused table name {name}"
        );
        assert!(
            self.reftable_dir().join(name).is_file(),
            "missing table {name}"
        );
        self.assert_ref(new);
    }

    fn assert_ref(&self, expected: ObjectId) {
        assert_eq!(
            self.store().read_ref(REF).expect("read reftable tag"),
            Some(RefTarget::Direct(expected))
        );
    }

    fn assert_unlocked(&self) {
        let lock = self.reftable_dir().join("tables.list.lock");
        assert!(
            !lock.try_exists().expect("check for stale tables.list.lock"),
            "tables.list.lock was left behind"
        );
    }

    fn install_hook(&self, action: &str, veto: bool) {
        let hooks = self.git_dir().join("hooks");
        fs::create_dir_all(&hooks).expect("create the traditional hook directory");
        // The runner discovers the extensionless path. Windows Command can
        // resolve the corresponding .exe; both names contain the same program.
        let executable = hooks.join("reference-transaction.exe");
        let source =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/reftable_windows_hook.rs");
        let rustc = std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
        command_succeeded(
            Command::new(rustc)
                .args(["--edition", "2024"])
                .arg(source)
                .arg("-o")
                .arg(&executable)
                .output()
                .expect("build the native hook fixture"),
        );
        fs::copy(executable, hooks.join("reference-transaction"))
            .expect("install the extensionless hook the runner looks up");
        self.set_hook_action(action, veto);
    }

    fn set_hook_action(&self, action: &str, veto: bool) {
        fs::write(
            self.git_dir().join("hook-action"),
            format!("{action}\n{}\n", u8::from(veto)),
        )
        .expect("set the prepared hook action and exit code");
    }

    fn assert_trace(&self, expected: &[&str]) {
        let trace = fs::read_to_string(self.git_dir().join("hook-trace"))
            .expect("the real reference-transaction hook recorded its invocations");
        assert_eq!(trace.lines().collect::<Vec<_>>(), expected);
    }

    fn assert_hook_completions(&self, expected: &[&str]) {
        let completed = fs::read_to_string(self.git_dir().join("hook-completions"))
            .expect("the hook recorded its completed invocations");
        assert_eq!(completed.lines().collect::<Vec<_>>(), expected);
    }

    fn assert_denied(&self, operations: &[&str]) {
        let errors = fs::read_to_string(self.git_dir().join("hook-errors"))
            .expect("the prepared hook recorded the results of its operations");
        let attempts: Vec<_> = errors.lines().collect();
        assert_eq!(attempts.len(), operations.len(), "hook results {errors:?}");
        for (attempt, expected) in attempts.iter().zip(operations) {
            let (operation, result) = attempt.split_once(' ').expect("operation and OS code");
            assert_eq!(operation, *expected);
            // A denied DELETE open can surface as a sharing violation. Windows
            // file operations can also report access denied for a blocked rename.
            assert!(
                matches!(
                    result.parse(),
                    Ok(ERROR_SHARING_VIOLATION | ERROR_ACCESS_DENIED)
                ),
                "expected sharing violation (32) or access denied (5), got {attempt:?}"
            );
        }
    }
}

impl Drop for Repo {
    fn drop(&mut self) {
        if let Err(err) = fs::remove_dir_all(&self.0) {
            let message = format!("remove Windows test repository {}: {err}", self.0.display());
            if std::thread::panicking() {
                eprintln!("{message}");
            } else {
                panic!("{message}");
            }
        }
    }
}

fn command_succeeded(output: Output) -> String {
    assert!(
        output.status.success(),
        "command failed with {}\n{}\n{}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).expect("command stdout is UTF-8")
}

fn assert_prepared_veto(output: Output) {
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !output.status.success()
            && stderr
                .contains("in 'prepared' phase, update aborted by the reference-transaction hook"),
        "expected a prepared veto, got {}\n{stderr}",
        output.status
    );
}

#[test]
fn no_hook_publishes_the_new_table() {
    let repo = Repo::new();
    let (old, new) = repo.seed();
    let before = repo.list();
    let store = repo.store();
    let mut tx = store.transaction();
    tx.update_to(
        REF,
        RefTarget::Direct(new),
        RefPrecondition::MustExistAndMatch(RefTarget::Direct(old)),
        None,
    );
    tx.commit()
        .expect("publish with no reference-transaction hook");
    repo.assert_published(&before, new);
    repo.assert_unlocked();
}

#[test]
fn update_ref_publishes_tables_list_beyond_max_path() {
    let shallow = Repo::new();
    let (old, new) = shallow.seed();
    let repo = Repo(shallow.0.join("a".repeat(120)).join("b".repeat(120)));
    fs::create_dir_all(&repo.0).expect("create the deep checkout");
    let git_dir = repo.git_dir();
    fs::rename(shallow.git_dir(), &git_dir).expect("move the seeded repository into the checkout");
    let list = repo.reftable_dir().join("tables.list");
    assert!(list.as_os_str().encode_wide().count() > 260);
    let before = repo.list();

    // Keep the child process's working directory short while targeting the deep checkout.
    command_succeeded(shallow.sley(
        &[
            "--git-dir",
            git_dir.to_str().expect("test git directory is UTF-8"),
            "--work-tree",
            repo.0.to_str().expect("test worktree is UTF-8"),
            "update-ref",
            REF,
            &new.to_string(),
            &old.to_string(),
        ],
        b"",
    ));
    repo.assert_published(&before, new);
    repo.assert_unlocked();
}

struct ObserveHook<F>(F);

impl<F: Fn(RefTransactionPhase)> ReferenceTransactionHook for ObserveHook<F> {
    fn run(&self, phase: RefTransactionPhase, _: &[RefTransactionHookUpdate]) -> Result<bool> {
        (self.0)(phase);
        Ok(false)
    }
}

#[test]
fn publish_replaces_existing_list_with_the_exact_staged_list() {
    let repo = Repo::new();
    let (old, new) = repo.seed();
    let before = repo.list();
    let lock = repo.reftable_dir().join("tables.list.lock");
    let replacement = repo.reftable_dir().join("foreign.lock");
    fs::write(&replacement, FOREIGN_CONTENT).expect("stage another writer's list");
    let expected_list = RefCell::new(None);
    let block_path_rename = RefCell::new(None);
    let hook = ObserveHook(|phase| {
        if phase != RefTransactionPhase::Prepared {
            return;
        }
        let staged = repo.table_names();
        let mut added = staged
            .iter()
            .filter(|name| !before.lines().any(|old| old == *name));
        let name = added.next().expect("transaction staged a table");
        assert!(
            added.next().is_none(),
            "transaction staged exactly one table"
        );
        expected_list.replace(Some(format!("{before}{name}\n")));

        // A write-only lock handle (as in d402fe38) lets this reader open
        // without sharing DELETE. Hold it through publish to make the old
        // close-then-path-rename fail even if no writer wins the race.
        match fs::OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .open(&lock)
        {
            Ok(reader) => {
                block_path_rename.replace(Some(reader));
            }
            Err(err) => assert_eq!(err.raw_os_error(), Some(ERROR_SHARING_VIOLATION)),
        }
        let err = fs::rename(&replacement, &lock).expect_err("held lock denies replacement");
        assert!(matches!(
            err.raw_os_error(),
            Some(ERROR_SHARING_VIOLATION | ERROR_ACCESS_DENIED)
        ));
    });
    let store = repo.store();
    let mut tx = store.transaction().with_hook(&hook);
    tx.update_to(
        REF,
        RefTarget::Direct(new),
        RefPrecondition::MustExistAndMatch(RefTarget::Direct(old)),
        None,
    );
    let result = tx.commit();
    drop(block_path_rename.into_inner());
    assert_eq!(
        repo.list(),
        expected_list
            .into_inner()
            .expect("prepared built the expected list"),
        "publish must replace the old list with exactly its own staged bytes: {result:?}"
    );
    result.expect("publish succeeds while the deny-share handle is live");
    assert_eq!(
        fs::read_to_string(replacement).expect("read foreign list"),
        FOREIGN_CONTENT
    );
    repo.assert_ref(new);
    repo.assert_unlocked();
}

#[test]
fn failed_handle_rename_removes_the_lock_without_commit_or_abort() {
    use RefTransactionPhase::{Prepared, Preparing};

    let repo = Repo::new();
    let (old, new) = repo.seed();
    let list = repo.reftable_dir().join("tables.list");
    let saved = list.with_file_name("tables.saved");
    let before = repo.list();
    let tables = repo.table_names();
    let trace = RefCell::new(Vec::new());
    let hook = ObserveHook(|phase| {
        trace.borrow_mut().push(phase);
        if phase == Prepared {
            fs::rename(&list, &saved).expect("move the original list aside");
            fs::create_dir(&list).expect("block the rename destination");
            fs::write(list.join("sentinel"), b"occupies the directory").expect("block replacement");
        }
    });
    let store = repo.store();
    let mut tx = store.transaction().with_hook(&hook);
    tx.update_to(
        REF,
        RefTarget::Direct(new),
        RefPrecondition::MustExistAndMatch(RefTarget::Direct(old)),
        None,
    );
    let error = tx
        .commit()
        .expect_err("a file cannot replace the destination directory");
    assert!(matches!(error, GitError::IoKind { .. }), "{error:?}");
    assert_eq!(*trace.borrow(), [Preparing, Prepared]);
    repo.assert_unlocked();
    assert_eq!(repo.table_names(), tables);
    assert!(list.join("sentinel").is_file());
    fs::remove_dir_all(&list).expect("unblock the rename destination");
    fs::rename(saved, &list).expect("restore the original list");
    assert_eq!(repo.list(), before);
    repo.assert_ref(old);
}

#[test]
fn prepared_hook_cannot_delete_or_rename_the_lock_and_publishes_on_zero() {
    check_lock_attempt("delete-and-rename", &["delete", "rename"], false);
}

#[test]
fn prepared_hook_cannot_delete_or_rename_the_lock_and_vetoes_on_one() {
    check_lock_attempt("delete-and-rename", &["delete", "rename"], true);
}

#[test]
fn prepared_veto_releases_the_lock_for_the_next_transaction() {
    let repo = Repo::new();
    let (old, new) = repo.seed();
    let before = repo.list();
    repo.install_hook("none", true);

    assert_prepared_veto(repo.update_with_hook(old, new));
    repo.assert_trace(&["preparing", "prepared", "aborted"]);
    repo.assert_hook_completions(&["preparing 0", "prepared 1", "aborted 0"]);
    repo.assert_unlocked();
    assert_eq!(repo.list(), before);
    repo.assert_ref(old);

    repo.set_hook_action("none", false);
    command_succeeded(repo.update_with_hook(old, new));
    repo.assert_published(&before, new);
    repo.assert_trace(&[
        "preparing",
        "prepared",
        "aborted",
        "preparing",
        "prepared",
        "committed",
    ]);
    repo.assert_hook_completions(&[
        "preparing 0",
        "prepared 1",
        "aborted 0",
        "preparing 0",
        "prepared 0",
        "committed 0",
    ]);
    repo.assert_unlocked();
}

#[test]
fn prepared_hook_cannot_replace_the_lock_and_publishes_on_zero() {
    check_lock_attempt("replace", &["replace"], false);
}

#[test]
fn prepared_hook_cannot_replace_the_lock_and_vetoes_on_one() {
    check_lock_attempt("replace", &["replace"], true);
}

fn check_lock_attempt(action: &str, operations: &[&str], veto: bool) {
    let repo = Repo::new();
    let (old, new) = repo.seed();
    let before = repo.list();
    repo.install_hook(action, veto);
    let foreign = repo.git_dir().join("foreign.lock");
    if action == "replace" {
        fs::write(&foreign, FOREIGN_CONTENT).expect("stage another writer's replacement file");
    }

    let output = repo.update_with_hook(old, new);
    repo.assert_denied(operations);
    if veto {
        assert_prepared_veto(output);
        assert_eq!(repo.list(), before);
        repo.assert_ref(old);
        repo.assert_trace(&["preparing", "prepared", "aborted"]);
    } else {
        command_succeeded(output);
        repo.assert_published(&before, new);
        repo.assert_trace(&["preparing", "prepared", "committed"]);
    }
    repo.assert_unlocked();
    if action == "replace" {
        assert!(!repo.list().contains(FOREIGN_CONTENT));
        assert_eq!(
            fs::read_to_string(foreign).expect("replacement stays put"),
            FOREIGN_CONTENT
        );
    }
}
