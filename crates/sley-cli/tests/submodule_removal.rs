//! Compare both commands at the same absolute path, including gitfiles and diagnostics.
use sley_testkit::{hermetic_git_command_with_identity, oracle_git, sley_bin};
use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Output;

fn run(program: &str, root: &Path, args: &[&str]) -> Output {
    run_with_global(program, root, args, None)
}

fn run_with_global(program: &str, root: &Path, args: &[&str], global: Option<&Path>) -> Output {
    let mut command = hermetic_git_command_with_identity(program);
    if let Some(global) = global {
        command.env("GIT_CONFIG_GLOBAL", global);
    }
    command
        .env("LC_ALL", "C")
        .current_dir(root)
        .args(args)
        .output()
        .expect("run command")
}

fn git(root: &Path, args: &[&str]) -> Vec<u8> {
    let out = run(oracle_git(), root, args);
    assert!(out.status.success(), "{args:?}: {out:?}");
    out.stdout
}

fn commit(root: &Path) {
    git(root, &["add", "."]);
    git(root, &["commit", "-qm", "local only"]);
}

fn init(root: &Path) {
    fs::create_dir_all(root).expect("create repo");
    git(root, &["init", "-qb", "main"]);
    fs::write(root.join("file"), "unpublished\n").expect("write file");
    commit(root);
}

fn child(root: &Path, name: &str) {
    embedded_at(root, "child", name);
}

fn embedded_at(root: &Path, path: &str, name: &str) {
    let sub = root.join(path);
    init(&sub);
    fs::write(sub.join(".git/unknown"), b"opaque\0data").expect("write opaque data");
    let mut modules = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(root.join(".gitmodules"))
        .expect("open .gitmodules");
    writeln!(
        modules,
        "[submodule \"{name}\"]\n\tpath = {path}\n\turl = ./local"
    )
    .expect("write .gitmodules");
    commit(root);
}

type Tree = BTreeMap<PathBuf, Vec<u8>>;

fn snapshot(root: &Path, dir: &Path, tree: &mut Tree) {
    for entry in fs::read_dir(dir).expect("read directory") {
        let path = entry.expect("read entry").path();
        let key = path.strip_prefix(root).expect("fixture path");
        let data = if path.is_symlink() {
            fs::read_link(&path)
                .expect("read symlink")
                .as_os_str()
                .as_encoded_bytes()
                .to_vec()
        } else if path.is_dir() {
            snapshot(root, &path, tree);
            b"directory".to_vec()
        } else if key.starts_with("repo/.git/objects") {
            // The two implementations use different loose-object compression levels.
            let oid = key
                .strip_prefix("repo/.git/objects")
                .expect("object path")
                .to_string_lossy()
                .replace(std::path::MAIN_SEPARATOR, "");
            git(&root.join("repo"), &["cat-file", "-p", &oid])
        } else if key == Path::new("repo/.git/logs/HEAD") {
            // Superproject branch-switch reflog bookkeeping is independent of
            // submodule removal. Compare every submodule reflog byte for byte.
            Vec::new()
        } else if path.ends_with("index")
            && path.parent().expect("index parent").join("HEAD").is_file()
        {
            // Ignore filesystem-dependent stat fields and index extensions.
            git(
                root,
                &[
                    &format!(
                        "--git-dir={}",
                        path.parent().expect("index parent").display()
                    ),
                    "--work-tree=.",
                    "ls-files",
                    "--stage",
                ],
            )
        } else {
            fs::read(&path).expect("read fixture file")
        };
        tree.insert(key.to_owned(), data);
    }
}

fn compare(setup: impl Fn(&Path), cwd: &str, args: &[&str]) {
    compare_with_global(setup, cwd, args, None);
}

fn compare_with_global(setup: impl Fn(&Path), cwd: &str, args: &[&str], global: Option<&str>) {
    compare_commands(args, |program, repo| {
        setup(repo);
        let config = global.map(|contents| {
            let file = repo.with_file_name("global.gitconfig");
            fs::write(&file, contents).expect("write isolated config fixture");
            file
        });
        let out = run_with_global(program, &repo.join(cwd), args, config.as_deref());
        vec![(out, fixture_tree(repo))]
    });
}

fn fixture_tree(repo: &Path) -> Tree {
    let root = repo.parent().expect("fixture root");
    let mut tree = Tree::new();
    snapshot(root, root, &mut tree);
    tree
}

fn compare_commands(args: &[&str], commands: impl Fn(&str, &Path) -> Vec<(Output, Tree)>) {
    let root = std::env::temp_dir().join(format!(
        "sley-remove-{}-{}",
        std::process::id(),
        std::thread::current().name().expect("test name")
    ));
    let case = |program| {
        fs::create_dir(&root).expect("create fixture");
        let repo = root.join("repo");
        init(&repo);
        let results = commands(program, &repo);
        // A removed worktree cannot be chdir'd into. Supply a worktree explicitly.
        let moved = repo.join(".git/modules/child");
        if moved.join("refs/stash").is_file() {
            for (rev, expected) in [
                ("HEAD:file", "unpublished\n"),
                ("refs/stash:file", "stashed\n"),
            ] {
                assert_eq!(
                    git(
                        &repo,
                        &["--git-dir=.git/modules/child", "--work-tree=.", "show", rev]
                    ),
                    expected.as_bytes()
                );
            }
        }
        fs::remove_dir_all(&root).expect("remove fixture");
        results
    };
    let expected = case(oracle_git());
    let actual = case(sley_bin!());
    assert_eq!(actual.len(), expected.len());
    for ((out, got), (want_out, want)) in actual.into_iter().zip(expected) {
        for path in want.keys().chain(got.keys()) {
            assert_eq!(
                got.get(path),
                want.get(path),
                "{args:?} at {}",
                path.display()
            );
        }
        assert_eq!(out, want_out, "{args:?}");
    }
}

fn embedded(repo: &Path) {
    child(repo, "child");
}

#[test]
fn rm_keeps_unpublished_history_stash_and_unknown_files() {
    compare(
        |repo| {
            embedded(repo);
            let sub = repo.join("child");
            fs::write(sub.join("file"), "stashed\n").expect("write stash contents");
            git(&sub, &["stash", "push", "-qm", "private"]);
        },
        "",
        &["rm", "child"],
    );
}

#[test]
fn rm_force_uses_configured_name() {
    compare(|repo| child(repo, "lib/other"), "", &["rm", "-f", "child"]);
}

#[test]
fn rm_cached_leaves_embedded_directory() {
    compare(embedded, "", &["rm", "--cached", "child"]);
}

fn nested(repo: &Path) {
    embedded(repo);
    embedded(&repo.join("child"));
    commit(repo);
}

#[test]
fn rm_nested() {
    compare(nested, "", &["rm", "child"]);
}

#[test]
fn rm_reconnects_nested_gitfile() {
    compare(
        |repo| {
            nested(repo);
            git(&repo.join("child"), &["submodule", "absorbgitdirs"]);
        },
        "",
        &["rm", "-n", "child"],
    );
}

#[test]
fn rm_already_absorbed() {
    compare(
        |repo| {
            embedded(repo);
            git(repo, &["submodule", "absorbgitdirs"]);
        },
        "",
        &["rm", "child"],
    );
}

#[test]
fn rm_failed_rename_preserves_whole_source() {
    compare(
        |repo| {
            embedded(repo);
            let dest = repo.join(".git/modules/child");
            fs::create_dir_all(&dest).expect("create destination");
            fs::write(dest.join("occupied"), "here").expect("occupy destination");
        },
        "",
        &["rm", "-f", "child"],
    );
}

#[test]
fn rm_second_destination_occupied_preserves_checkouts_and_allows_retry() {
    let args = &["rm", "first", "second"];
    compare_commands(args, |program, repo| {
        embedded_at(repo, "first", "first");
        embedded_at(repo, "second", "second");
        let index = fs::read(repo.join(".git/index")).expect("original index");
        let dest = repo.join(".git/modules/second");
        fs::create_dir_all(&dest).expect("create second destination");
        fs::write(dest.join("occupied"), "here").expect("occupy destination");

        let refused = run(program, repo, args);
        assert!(!refused.status.success(), "{refused:?}");
        assert_eq!(fs::read(repo.join(".git/index")).expect("index"), index);
        for path in ["first", "second"] {
            assert_eq!(
                fs::read(repo.join(path).join("file")).expect("checkout"),
                b"unpublished\n"
            );
        }
        assert!(repo.join("first/.git").is_file());
        assert!(repo.join("second/.git").is_dir());
        assert_eq!(
            fs::read(repo.join(".git/modules/first/unknown")).expect("opaque data"),
            b"opaque\0data"
        );
        assert_eq!(
            git(repo, &["--git-dir=.git/modules/first", "show", "HEAD:file"]),
            b"unpublished\n"
        );
        let after_refusal = fixture_tree(repo);

        fs::remove_file(dest.join("occupied")).expect("unblock second destination");
        let retry = run(program, repo, args);
        assert!(retry.status.success(), "{retry:?}");
        assert!(!repo.join("first").exists() && !repo.join("second").exists());
        vec![(refused, after_refusal), (retry, fixture_tree(repo))]
    });
}

#[test]
fn rm_missing_mapping() {
    compare(
        |repo| {
            init(&repo.join("child"));
            commit(repo);
        },
        "",
        &["rm", "child"],
    );
}

#[test]
fn rm_linked_child() {
    compare(
        |repo| {
            embedded(repo);
            git(
                &repo.join("child"),
                &["worktree", "add", "-q", "--detach", "../../other"],
            );
        },
        "",
        &["rm", "-f", "child"],
    );
}

#[test]
fn rm_from_inside_child() {
    compare(
        embedded,
        "child",
        &["--git-dir=../.git", "--work-tree=..", "rm", "."],
    );
}

#[test]
fn rm_unsafe_name() {
    compare(|repo| child(repo, "../../evil"), "", &["rm", "child"]);
}

#[test]
fn rm_inside_another_git_dir() {
    compare(
        |repo| {
            child(repo, "outer/inner");
            git(repo, &["init", "-q", "--bare", ".git/modules/outer"]);
        },
        "",
        &["rm", "child"],
    );
}

#[cfg(unix)]
#[test]
fn rm_follows_destination_symlink() {
    compare(
        |repo| {
            child(repo, "outer/inner");
            fs::create_dir(repo.join(".git/modules")).expect("create modules");
            fs::create_dir(repo.join("../elsewhere")).expect("create symlink target");
            std::os::unix::fs::symlink("../../../elsewhere", repo.join(".git/modules/outer"))
                .expect("link destination");
        },
        "",
        &["rm", "child"],
    );
}

fn linked(repo: &Path) {
    git(repo, &["worktree", "add", "-q", "--detach", "../linked"]);
}

fn populated(repo: &Path) {
    linked(repo);
    embedded(&repo.join("../linked"));
}

#[test]
fn rm_in_linked_superproject() {
    compare(populated, "../linked", &["rm", "child"]);
}

#[test]
fn worktree_remove_populated() {
    compare(populated, "", &["worktree", "remove", "../linked"]);
}

#[test]
fn worktree_remove_modules() {
    for empty in [true, false] {
        compare(
            |repo| {
                linked(repo);
                let modules = repo.join(".git/worktrees/linked/modules");
                fs::create_dir(&modules).expect("create modules");
                if !empty {
                    fs::write(modules.join("saved"), "data").expect("write saved data");
                }
            },
            "",
            &["worktree", "remove", "../linked"],
        );
    }
}

#[test]
fn worktree_remove_force_deletes() {
    compare(
        populated,
        "",
        &["worktree", "remove", "--force", "../linked"],
    );
}

#[test]
fn clean_double_force_deletes() {
    compare(|repo| init(&repo.join("child")), "", &["clean", "-ffd"]);
}

#[test]
fn checkout_force_to_file_deletes() {
    compare(
        |repo| {
            fs::write(repo.join("child"), "plain").expect("write plain file");
            commit(repo);
            git(repo, &["branch", "plain"]);
            fs::remove_file(repo.join("child")).expect("remove plain file");
            git(repo, &["rm", "--cached", "child"]);
            embedded(repo);
        },
        "",
        &["checkout", "-f", "plain"],
    );
}

#[test]
fn deinit_nested() {
    compare(nested, "", &["submodule", "deinit", "-f", "child"]);
}

#[test]
fn checkout_recursive_removal() {
    compare(
        |repo| {
            git(repo, &["branch", "prior"]);
            child(repo, "different");
            git(repo, &["submodule", "init"]);
        },
        "",
        &["checkout", "--recurse-submodules", "prior"],
    );
}

#[test]
fn rm_second_rename_failure_keeps_both_repositories() {
    compare(
        |repo| {
            nested(repo);
            let dest = repo.join("child/.git/modules/child");
            fs::create_dir_all(&dest).expect("create nested destination");
            fs::write(dest.join("occupied"), "here").expect("occupy nested destination");
        },
        "",
        &["rm", "-f", "child"],
    );
}

#[test]
fn rm_config_lock_after_rename() {
    compare(
        |repo| {
            embedded(repo);
            fs::write(repo.join("child/.git/config.lock"), "locked").expect("lock config");
        },
        "",
        &["rm", "-f", "child"],
    );
}

#[test]
fn rm_absolute_name_is_unmapped() {
    // Absolute names must never select an arbitrary filesystem destination.
    let root = std::env::temp_dir().join(format!("sley-absolute-name-{}", std::process::id()));
    init(&root);
    child(&root, root.join("outside").to_str().expect("absolute name"));
    let out = run(sley_bin!(), &root, &["rm", "-f", "child"]);
    assert_eq!(out.status.code(), Some(128));
    assert_eq!(
        out.stderr,
        b"fatal: could not lookup name for submodule 'child'\n"
    );
    assert!(root.join("child/.git/unknown").is_file());
    assert!(!root.join("outside").exists());
    assert!(git(&root, &["status", "--porcelain"]).is_empty());
    fs::remove_dir_all(root).expect("remove fixture");
}

#[test]
fn checkout_recursive_inactive() {
    compare(
        |repo| {
            git(repo, &["branch", "prior"]);
            embedded(repo);
        },
        "",
        &["checkout", "--recurse-submodules", "prior"],
    );
}

#[test]
fn checkout_recursive_nested() {
    compare(
        |repo| {
            git(repo, &["branch", "prior"]);
            nested(repo);
            git(repo, &["submodule", "init"]);
        },
        "",
        &["checkout", "--recurse-submodules", "prior"],
    );
}

#[test]
fn read_tree_recursive_collision() {
    compare(
        |repo| {
            git(repo, &["branch", "prior"]);
            embedded(repo);
            git(repo, &["submodule", "init"]);
            git(repo, &["init", "-q", "--bare", ".git/modules/child"]);
        },
        "",
        &["read-tree", "--recurse-submodules", "-um", "HEAD", "prior"],
    );
}

#[test]
fn mv_force_cannot_overwrite_checkout() {
    compare(
        |repo| {
            embedded(repo);
            fs::create_dir(repo.join("source")).expect("create source");
            fs::write(repo.join("source/child"), "file").expect("prepare collision");
            commit(repo);
        },
        "",
        &["mv", "-f", "source/child", "."],
    );
}

#[test]
fn rm_missing_worktree_gitmodules() {
    compare(
        |repo| {
            embedded(repo);
            fs::remove_file(repo.join(".gitmodules")).expect("hide worktree mapping");
        },
        "",
        &["rm", "child"],
    );
}

#[cfg(unix)]
#[test]
fn rm_destination_symlink_to_missing_leaf() {
    compare(
        |repo| {
            embedded(repo);
            fs::create_dir(repo.join(".git/modules")).expect("create modules");
            std::os::unix::fs::symlink("../../../elsewhere", repo.join(".git/modules/child"))
                .expect("link destination");
        },
        "",
        &["rm", "child"],
    );
}

#[cfg(unix)]
#[test]
fn rm_rename_permission_denied() {
    use std::os::unix::fs::PermissionsExt;
    compare(
        |repo| {
            embedded(repo);
            let modules = repo.join(".git/modules");
            fs::create_dir(&modules).expect("create modules");
            fs::set_permissions(modules, fs::Permissions::from_mode(0o555))
                .expect("protect modules");
        },
        "",
        &["rm", "-f", "child"],
    );
}

#[test]
fn rm_dirty_checkout_preserves_gitfile() {
    compare(
        |repo| {
            embedded(repo);
            fs::write(repo.join("child/file"), "dirty").expect("dirty child");
        },
        "",
        &["rm", "child"],
    );
}

#[test]
fn mv_sparse_keeps_populated_source() {
    compare(
        |repo| {
            embedded(repo);
            fs::create_dir(repo.join("drop")).expect("create directory outside cone");
            fs::write(repo.join("drop/file"), "file").expect("populate directory");
            commit(repo);
            git(repo, &["sparse-checkout", "set", "keep"]);
        },
        "",
        &["mv", "--sparse", "child", "drop/child"],
    );
}

#[test]
fn rm_nested_split_index_from_library() {
    let root = std::env::temp_dir().join(format!("sley-library-rm-{}", std::process::id()));
    init(&root);
    nested(&root);
    git(&root.join("child"), &["update-index", "--split-index"]);
    sley_worktree::remove_index_and_worktree_paths(
        None,
        &root,
        root.join(".git"),
        sley_core::ObjectFormat::Sha1,
        &[root.join("child")],
        sley_worktree::RemoveOptions {
            recursive: false,
            cached: false,
            force: true,
            dry_run: false,
            ignore_unmatch: false,
            sparse: false,
        },
        None,
    )
    .expect("remove via library");
    let outer = root.join(".git/modules/child");
    for dir in [&outer, &outer.join("modules/child")] {
        assert_eq!(
            fs::read(dir.join("unknown")).expect("opaque data"),
            b"opaque\0data"
        );
    }
    assert!(!root.join("child").exists());
    fs::remove_dir_all(root).expect("remove fixture");
}

#[cfg(unix)]
#[test]
fn rm_symlink_back_into_checkout() {
    for args in [&["rm", "child"][..], &["rm", "-f", "child"][..]] {
        compare(
            |repo| {
                child(repo, "outer/inner");
                fs::create_dir(repo.join(".git/modules")).expect("create modules");
                std::os::unix::fs::symlink("../../child", repo.join(".git/modules/outer"))
                    .expect("link back to checkout");
            },
            "",
            args,
        );
    }
}

// Keep the names distinct so submodule.child.active only selects the outer repository.
fn activation_fixture(repo: &Path) {
    git(repo, &["branch", "prior"]);
    embedded(repo);
    embedded_at(&repo.join("child"), "grand", "grand");
    commit(repo);
}

const CHECKOUT: &[&str] = &["checkout", "--recurse-submodules", "prior"];
const READ_TREE: &[&str] = &[
    "read-tree",
    "-u",
    "--recurse-submodules",
    "-m",
    "HEAD",
    "prior",
];
const RESET: &[&str] = &["reset", "--hard", "--recurse-submodules", "prior"];
const GLOBAL_ACTIVE: &str = "[submodule]\n\tactive = .\n";

fn activation_override(command: &[&str], setting: &str) {
    let args = [&["-c", setting][..], command].concat();
    compare(activation_fixture, "", &args);
}

#[test]
fn activation_checkout_all() {
    activation_override(CHECKOUT, "submodule.active=.");
}

#[test]
fn activation_checkout_global() {
    compare_with_global(activation_fixture, "", CHECKOUT, Some(GLOBAL_ACTIVE));
}

#[test]
fn activation_checkout_child_only() {
    activation_override(CHECKOUT, "submodule.child.active=true");
}

#[test]
fn activation_checkout_superproject_config_is_local() {
    compare(
        |repo| {
            activation_fixture(repo);
            git(repo, &["config", "submodule.active", "."]);
        },
        "",
        CHECKOUT,
    );
}

#[test]
fn activation_read_tree_all() {
    activation_override(READ_TREE, "submodule.active=.");
}

#[test]
fn activation_read_tree_child_only() {
    activation_override(READ_TREE, "submodule.child.active=true");
}

#[test]
fn activation_reset_all() {
    activation_override(RESET, "submodule.active=.");
}

#[test]
fn activation_reset_child_only() {
    activation_override(RESET, "submodule.child.active=true");
}

#[test]
fn activation_read_tree_global() {
    compare_with_global(activation_fixture, "", READ_TREE, Some(GLOBAL_ACTIVE));
}

#[test]
fn activation_reset_global() {
    compare_with_global(activation_fixture, "", RESET, Some(GLOBAL_ACTIVE));
}

#[test]
fn activation_checkout_child_worktree_config() {
    compare(
        |repo| {
            activation_fixture(repo);
            let child = repo.join("child");
            git(&child, &["config", "extensions.worktreeConfig", "true"]);
            git(&child, &["config", "--worktree", "submodule.active", "."]);
        },
        "",
        &[
            "-c",
            "submodule.child.active=true",
            "checkout",
            "--recurse-submodules",
            "prior",
        ],
    );
}

#[test]
fn activation_deinit_does_not_persist_overrides() {
    compare(
        activation_fixture,
        "",
        &[
            "-c",
            "submodule.active=.",
            "submodule",
            "deinit",
            "-f",
            "child",
        ],
    );
}
