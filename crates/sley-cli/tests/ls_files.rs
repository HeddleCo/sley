use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};

fn unique_temp_dir(name: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system time before unix epoch")
        .as_nanos();
    std::env::temp_dir().join(format!("sley-{name}-{}-{nanos}", std::process::id()))
}

#[test]
fn ls_files_expands_only_sparse_directories_relevant_to_pathspec() {
    let root = unique_temp_dir("ls-files-selective-sparse-expansion");
    fs::create_dir_all(root.join("deep/deeper1")).expect("create in-cone directory");
    fs::create_dir_all(root.join("outside")).expect("create out-of-cone directory");
    git(&root, &["init", "-q", "-b", "main"]);
    fs::write(root.join("deep/deeper1/file"), b"inside\n").expect("write in-cone file");
    fs::write(root.join("outside/file"), b"outside\n").expect("write out-of-cone file");
    git(&root, &["add", "."]);
    git(
        &root,
        &[
            "-c",
            "user.name=Example User",
            "-c",
            "user.email=example@example.invalid",
            "commit",
            "-m",
            "base",
            "-q",
        ],
    );
    git(
        &root,
        &["sparse-checkout", "init", "--cone", "--sparse-index"],
    );
    git(&root, &["sparse-checkout", "set", "deep"]);
    assert_eq!(
        git(&root, &["ls-files", "--sparse"]),
        b"deep/deeper1/file\noutside/\n"
    );

    let in_cone_trace = root.join("in-cone-trace.json");
    let expected = git(&root, &["ls-files", "deep/deeper1"]);
    let actual = run_with_trace(
        sley_testkit::sley_bin!(),
        &root,
        &["ls-files", "deep/deeper1"],
        &in_cone_trace,
    );
    assert_eq!(actual, expected);
    assert!(
        !fs::read_to_string(&in_cone_trace)
            .expect("read in-cone trace")
            .contains("ensure_full_index"),
        "an in-cone pathspec must not expand unrelated sparse directories"
    );

    let outside_trace = root.join("outside-trace.json");
    let expected = git(&root, &["ls-files", "outside/file"]);
    let actual = run_with_trace(
        sley_testkit::sley_bin!(),
        &root,
        &["ls-files", "outside/file"],
        &outside_trace,
    );
    assert_eq!(actual, expected);
    assert!(
        fs::read_to_string(&outside_trace)
            .expect("read outside trace")
            .contains("ensure_full_index"),
        "an out-of-cone pathspec must expand its sparse directory"
    );

    let _ = fs::remove_dir_all(root);
}

#[test]
fn ls_files_modified_expands_materialized_sparse_directory() {
    let root = unique_temp_dir("ls-files-modified-materialized-sparse-directory");
    fs::create_dir_all(root.join("inside")).expect("create in-cone directory");
    fs::create_dir_all(root.join("outside")).expect("create out-of-cone directory");
    git(&root, &["init", "-q", "-b", "main"]);
    fs::write(root.join("inside/file"), b"inside\n").expect("write in-cone file");
    fs::write(root.join("outside/file"), b"outside\n").expect("write out-of-cone file");
    git(&root, &["add", "."]);
    git(
        &root,
        &[
            "-c",
            "user.name=Example User",
            "-c",
            "user.email=example@example.invalid",
            "commit",
            "-m",
            "base",
            "-q",
        ],
    );
    git(
        &root,
        &["sparse-checkout", "init", "--cone", "--sparse-index"],
    );
    git(&root, &["sparse-checkout", "set", "inside"]);
    fs::create_dir_all(root.join("outside")).expect("materialize out-of-cone directory");
    fs::write(root.join("outside/file"), b"modified outside\n").expect("modify out-of-cone file");

    for args in [
        ["ls-files", "--modified"].as_slice(),
        ["ls-files", "--stage", "--modified"].as_slice(),
    ] {
        assert_eq!(sley(&root, args), git(&root, args), "mismatch for {args:?}");
    }

    let _ = fs::remove_dir_all(root);
}

fn run(program: &str, cwd: &Path, args: &[&str]) -> Vec<u8> {
    let output = Command::new(program)
        .current_dir(cwd)
        .args(args)
        .output()
        .unwrap_or_else(|err| panic!("failed to run {program} {args:?}: {err}"));
    assert!(
        output.status.success(),
        "{program} {args:?} failed with status {:?}\nstdout:\n{}\nstderr:\n{}",
        output.status.code(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    output.stdout
}

fn run_with_global_env(
    program: &str,
    cwd: &Path,
    args: &[&str],
    home: &Path,
    xdg_config_home: Option<&Path>,
) -> Vec<u8> {
    let mut command = Command::new(program);
    command
        .current_dir(cwd)
        .args(args)
        .env("HOME", home)
        .env("GIT_CONFIG_NOSYSTEM", "1");
    if let Some(xdg_config_home) = xdg_config_home {
        command.env("XDG_CONFIG_HOME", xdg_config_home);
    } else {
        command.env_remove("XDG_CONFIG_HOME");
    }
    let output = command
        .output()
        .unwrap_or_else(|err| panic!("failed to run {program} {args:?}: {err}"));
    assert!(
        output.status.success(),
        "{program} {args:?} failed with status {:?}\nstdout:\n{}\nstderr:\n{}",
        output.status.code(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    output.stdout
}

fn run_with_stdin(program: &str, cwd: &Path, args: &[&str], stdin: &[u8]) -> Vec<u8> {
    let mut child = Command::new(program)
        .current_dir(cwd)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap_or_else(|err| panic!("failed to run {program} {args:?}: {err}"));
    sley_testkit::write_stdin_tolerating_early_exit(
        child.stdin.as_mut().expect("stdin pipe"),
        stdin,
    );
    let output = child
        .wait_with_output()
        .unwrap_or_else(|err| panic!("failed to wait for {program} {args:?}: {err}"));
    assert!(
        output.status.success(),
        "{program} {args:?} failed with status {:?}\nstdout:\n{}\nstderr:\n{}",
        output.status.code(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    output.stdout
}

fn run_status(program: &str, cwd: &Path, args: &[&str]) -> (i32, Vec<u8>, Vec<u8>) {
    let output = Command::new(program)
        .current_dir(cwd)
        .args(args)
        .output()
        .unwrap_or_else(|err| panic!("failed to run {program} {args:?}: {err}"));
    (
        output.status.code().unwrap_or(-1),
        output.stdout,
        output.stderr,
    )
}

fn sley(cwd: &Path, args: &[&str]) -> Vec<u8> {
    run(sley_testkit::sley_bin!(), cwd, args)
}

fn git(cwd: &Path, args: &[&str]) -> Vec<u8> {
    run(sley_testkit::oracle_git(), cwd, args)
}

fn run_with_trace(program: &str, cwd: &Path, args: &[&str], trace: &Path) -> Vec<u8> {
    let output = Command::new(program)
        .current_dir(cwd)
        .args(args)
        .env("GIT_TRACE2_EVENT", trace)
        .output()
        .unwrap_or_else(|err| panic!("failed to run traced {program} {args:?}: {err}"));
    assert!(
        output.status.success(),
        "{program} {args:?} failed with status {:?}\nstdout:\n{}\nstderr:\n{}",
        output.status.code(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    output.stdout
}

fn prepare_unmerged_index(root: &Path) {
    git(root, &["init", "-q", "-b", "main"]);
    let one = String::from_utf8(run_with_stdin(
        sley_testkit::oracle_git(),
        root,
        &["hash-object", "-w", "--stdin"],
        b"one",
    ))
    .expect("first blob oid utf8")
    .trim()
    .to_string();
    let two = String::from_utf8(run_with_stdin(
        sley_testkit::oracle_git(),
        root,
        &["hash-object", "-w", "--stdin"],
        b"two",
    ))
    .expect("second blob oid utf8")
    .trim()
    .to_string();
    let input = format!(
        "0 0000000000000000000000000000000000000000\tconflict\n100644 {one} 1\tconflict\n100644 {two} 2\tconflict\n100644 {one}\tnormal\n"
    );
    run_with_stdin(
        sley_testkit::oracle_git(),
        root,
        &["update-index", "--index-info"],
        input.as_bytes(),
    );
}

fn prepare_ignored_fixture(root: &Path) {
    git(root, &["init", "-q", "-b", "main"]);
    fs::write(
        root.join(".gitignore"),
        b"\\#ignored.hash\n\\!ignored.bang\n\\*.literal\nliteral-\\?.tmp\nliteral-\\[ab\\].tmp\ntrailing.log   \nliteral-space\\ \nclass-[ab].tmp\nrange-[0-2].tmp\nnegclass-[!z].tmp\nslash/*.tmp\nslash/**/*.deep\nslash/**/wild.tmp\n*.log\n!important.log\nignored-dir/\n",
    )
    .expect("write gitignore");
    fs::write(
        root.join(".git/info/exclude"),
        b"*.cache\n!important.cache\ninfo-dir/\n",
    )
    .expect("write exclude");
    fs::write(
        root.join("global-excludes"),
        b"*.global\n!important.global\n",
    )
    .expect("write configured excludes");
    git(root, &["config", "core.excludesFile", "global-excludes"]);
    fs::write(root.join("ignored.log"), b"ignored\n").expect("write ignored fixture");
    fs::write(root.join("ignored.cache"), b"ignored\n").expect("write info ignored fixture");
    fs::write(root.join("ignored.global"), b"ignored\n").expect("write global ignored fixture");
    fs::write(root.join("#ignored.hash"), b"ignored\n").expect("write escaped hash fixture");
    fs::write(root.join("!ignored.bang"), b"ignored\n").expect("write escaped bang fixture");
    fs::write(root.join("*.literal"), b"ignored\n").expect("write escaped star fixture");
    fs::write(root.join("wild.literal"), b"visible\n").expect("write escaped star visible fixture");
    fs::write(root.join("literal-?.tmp"), b"ignored\n").expect("write escaped question fixture");
    fs::write(root.join("literal-a.tmp"), b"visible\n")
        .expect("write escaped question visible fixture");
    fs::write(root.join("literal-[ab].tmp"), b"ignored\n").expect("write escaped class fixture");
    fs::write(root.join("trailing.log"), b"ignored\n").expect("write trailing-space fixture");
    fs::write(root.join("literal-space "), b"ignored\n").expect("write literal-space fixture");
    fs::write(root.join("class-a.tmp"), b"ignored\n").expect("write class fixture");
    fs::write(root.join("class-c.tmp"), b"visible\n").expect("write class visible fixture");
    fs::write(root.join("range-1.tmp"), b"ignored\n").expect("write range fixture");
    fs::write(root.join("range-9.tmp"), b"visible\n").expect("write range visible fixture");
    fs::write(root.join("negclass-a.tmp"), b"ignored\n").expect("write negated class fixture");
    fs::write(root.join("negclass-z.tmp"), b"visible\n")
        .expect("write negated class visible fixture");
    fs::create_dir_all(root.join("slash/deep")).expect("create slash wildcard fixture");
    fs::write(root.join("slash/file.tmp"), b"ignored\n").expect("write slash star fixture");
    fs::write(root.join("slash/deep/file.tmp"), b"visible\n")
        .expect("write slash star visible fixture");
    fs::write(root.join("slash/file.deep"), b"ignored\n").expect("write double-star fixture");
    fs::write(root.join("slash/deep/file.deep"), b"ignored\n")
        .expect("write nested double-star fixture");
    fs::write(root.join("slash/wild.tmp"), b"ignored\n").expect("write direct double-star fixture");
    fs::write(root.join("slash/deep/wild.tmp"), b"ignored\n")
        .expect("write nested wildcard fixture");
    fs::write(root.join("important.log"), b"visible\n").expect("write negated fixture");
    fs::write(root.join("important.cache"), b"visible\n").expect("write info negated fixture");
    fs::write(root.join("important.global"), b"visible\n").expect("write global negated fixture");
    fs::write(root.join("tracked.log"), b"tracked\n").expect("write tracked ignored fixture");
    fs::write(root.join("tracked.global"), b"tracked\n").expect("write tracked global fixture");
    fs::write(root.join("visible.tmp"), b"visible\n").expect("write visible fixture");
    fs::write(root.join("excludes.txt"), b"*.log\n").expect("write exclude file");
    fs::create_dir_all(root.join("ignored-dir")).expect("create ignored dir");
    fs::write(root.join("ignored-dir/file.txt"), b"ignored\n").expect("write ignored dir file");
    fs::create_dir_all(root.join("info-dir")).expect("create info ignored dir");
    fs::write(root.join("info-dir/file.txt"), b"ignored\n").expect("write info ignored file");
    fs::create_dir_all(root.join("local")).expect("create local ignore dir");
    fs::write(
        root.join("local/.gitignore"),
        b"*.local\n!important.local\n",
    )
    .expect("write local gitignore");
    fs::write(root.join("local/hidden.local"), b"ignored\n").expect("write local ignored file");
    fs::write(root.join("local/important.local"), b"visible\n").expect("write local negated file");
    fs::write(root.join("local/tracked.local"), b"tracked\n").expect("write local tracked file");
    git(
        root,
        &[
            "add",
            "-f",
            "tracked.log",
            "tracked.global",
            "local/tracked.local",
        ],
    );
}

fn prepare_default_global_excludes_fixture(root: &Path) {
    git(root, &["init", "-q", "-b", "main"]);
    fs::write(root.join("ignored.global"), b"ignored\n").expect("write xdg ignored fixture");
    fs::write(root.join("important.global"), b"visible\n").expect("write xdg negated fixture");
    fs::write(root.join("home-only.home"), b"visible\n").expect("write home-only fixture");
    fs::write(root.join("visible.tmp"), b"visible\n").expect("write visible fixture");
    fs::create_dir_all(root.join("global-dir")).expect("create global ignored dir");
    fs::write(root.join("global-dir/file.txt"), b"ignored\n").expect("write global ignored file");
}

fn prepare_per_directory_exclude_fixture(root: &Path) {
    git(root, &["init", "-q", "-b", "main"]);
    fs::write(root.join(".ignore"), b"*.root\n").expect("write root exclude");
    fs::write(root.join("hidden.root"), b"ignored\n").expect("write root ignored fixture");
    fs::write(root.join("tracked.root"), b"tracked\n").expect("write root tracked fixture");
    fs::write(root.join("keep.tmp"), b"visible\n").expect("write visible fixture");
    fs::create_dir_all(root.join("nested")).expect("create nested dir");
    fs::write(root.join("nested/.ignore"), b"*.tmp\n").expect("write nested exclude");
    fs::write(root.join("nested/hidden.tmp"), b"ignored\n").expect("write nested ignored fixture");
    fs::write(root.join("nested/tracked.tmp"), b"tracked\n").expect("write nested tracked fixture");
    fs::write(root.join("nested/keep.log"), b"visible\n").expect("write nested visible fixture");
    git(root, &["add", "-f", "tracked.root", "nested/tracked.tmp"]);
}

#[test]
fn ls_files_short_option_aliases_match_upstream_git() {
    let root = unique_temp_dir("ls-files-short-options");
    fs::create_dir_all(&root).expect("create temp repo");
    {
        git(&root, &["init", "-q", "-b", "main"]);
        fs::write(root.join("delete.txt"), b"delete\n").expect("write delete");
        fs::write(root.join("--dash.txt"), b"dash\n").expect("write dash path");
        fs::write(root.join("modify.txt"), b"before\n").expect("write modify");
        fs::write(root.join("tracked.txt"), b"tracked\n").expect("write tracked");
        git(
            &root,
            &[
                "add",
                "--",
                "--dash.txt",
                "delete.txt",
                "modify.txt",
                "tracked.txt",
            ],
        );
        git(
            &root,
            &[
                "-c",
                "user.name=Example User",
                "-c",
                "user.email=example@example.invalid",
                "commit",
                "-m",
                "base",
                "-q",
            ],
        );
        fs::remove_file(root.join("delete.txt")).expect("delete tracked file");
        fs::write(root.join("modify.txt"), b"after\n").expect("modify tracked file");
        fs::write(root.join("other.txt"), b"other\n").expect("write untracked");

        for args in [
            vec!["ls-files", "-s"],
            vec!["ls-files", "--stage", "--no-stage"],
            vec!["ls-files", "--no-stage"],
            vec!["ls-files", "-s", "-z"],
            vec!["ls-files", "-c"],
            vec!["ls-files", "--cached", "--no-cached"],
            vec!["ls-files", "--no-cached", "--cached"],
            vec!["ls-files", "-c", "-z"],
            vec!["ls-files", "-o"],
            vec!["ls-files", "--others", "--no-others"],
            vec!["ls-files", "--no-others", "--others"],
            vec!["ls-files", "-o", "-z"],
            vec!["ls-files", "-d"],
            vec!["ls-files", "--deleted", "--no-deleted"],
            vec!["ls-files", "--no-deleted", "--deleted"],
            vec!["ls-files", "-d", "-z"],
            vec!["ls-files", "-m"],
            vec!["ls-files", "--modified", "--no-modified"],
            vec!["ls-files", "--no-modified", "--modified"],
            vec!["ls-files", "-m", "-z"],
            vec!["ls-files", "-s", "-d"],
            vec!["ls-files", "-s", "-m"],
            vec!["ls-files", "--deduplicate", "--no-deduplicate"],
            vec!["ls-files", "--no-deduplicate", "--deduplicate"],
            vec!["ls-files", "--recurse-submodules"],
            vec!["ls-files", "--no-recurse-submodules"],
            vec!["ls-files", "--sparse"],
            vec!["ls-files", "--no-sparse"],
            vec!["ls-files", "--no-eol"],
            vec!["ls-files", "--no-ignored"],
            vec!["ls-files", "--no-killed"],
            vec!["ls-files", "--no-resolve-undo"],
            vec!["ls-files", "--no-debug"],
            vec!["ls-files", "-s", "--abbrev"],
            vec!["ls-files", "-s", "--abbrev=12"],
            vec!["ls-files", "-s", "--abbrev=1"],
            vec!["ls-files", "-s", "--abbrev=0"],
            vec!["ls-files", "--no-abbrev"],
            vec!["ls-files", "--", "tracked.txt"],
            vec!["ls-files", "--", "--dash.txt"],
            vec!["ls-files", "-s", "--", "--dash.txt"],
            vec!["ls-files", "-z", "--", "--dash.txt"],
        ] {
            let expected = git(&root, &args);
            let actual = sley(&root, &args);
            assert_eq!(actual, expected, "sley output differed for {args:?}");
        }
    };
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn ls_files_sha256_stage_cached_and_modified_match_upstream_git() {
    let root = unique_temp_dir("ls-files-sha256");
    fs::create_dir_all(&root).expect("create temp repo");
    {
        git(
            &root,
            &["init", "-q", "--object-format=sha256", "-b", "main"],
        );
        fs::write(root.join("modify.txt"), b"before\n").expect("write modify fixture");
        fs::write(root.join("tracked.txt"), b"tracked\n").expect("write tracked fixture");
        git(&root, &["add", "modify.txt", "tracked.txt"]);
        fs::write(root.join("modify.txt"), b"after\n").expect("modify tracked fixture");

        for args in [
            vec!["ls-files", "--stage"],
            vec!["ls-files", "--stage", "--abbrev"],
            vec!["ls-files", "--stage", "--abbrev=12"],
            vec!["ls-files", "--stage", "--abbrev=1"],
            vec!["ls-files", "--stage", "--abbrev=0"],
            vec!["ls-files", "--stage", "--no-abbrev"],
            vec!["ls-files", "--cached"],
            vec!["ls-files", "--modified"],
            vec!["ls-files", "--stage", "--modified"],
        ] {
            let expected = git(&root, &args);
            let actual = sley(&root, &args);
            assert_eq!(actual, expected, "sley output differed for {args:?}");
        }
    };
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn ls_files_unmerged_matches_upstream_git() {
    let root = unique_temp_dir("ls-files-unmerged");
    let expected = root.join("expected");
    let actual = root.join("actual");
    fs::create_dir_all(&expected).expect("create expected repo");
    fs::create_dir_all(&actual).expect("create actual repo");
    {
        prepare_unmerged_index(&expected);
        prepare_unmerged_index(&actual);

        for args in [
            vec!["ls-files", "--unmerged"],
            vec!["ls-files", "--unmerged", "--no-unmerged"],
            vec!["ls-files", "--no-unmerged", "--unmerged"],
            vec!["ls-files", "-u"],
            vec!["ls-files", "-u", "-z"],
            vec!["ls-files", "-u", "conflict"],
            vec!["ls-files", "-u", "normal"],
        ] {
            let expected_output = git(&expected, &args);
            let actual_output = sley(&actual, &args);
            assert_eq!(
                actual_output, expected_output,
                "sley output differed for {args:?}"
            );
        }
    };
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn ls_files_killed_matches_upstream_git() {
    let root = unique_temp_dir("ls-files-killed");
    let expected = root.join("expected");
    let actual = root.join("actual");
    fs::create_dir_all(&expected).expect("create expected repo");
    fs::create_dir_all(&actual).expect("create actual repo");
    {
        for repo in [&expected, &actual] {
            git(repo, &["init", "-q", "-b", "main"]);
            fs::write(repo.join("path0"), b"path0\n").expect("write tracked file");
            fs::create_dir_all(repo.join("path2")).expect("create tracked dir");
            fs::write(repo.join("path2").join("file2"), b"path2\n")
                .expect("write tracked file below dir");
            fs::create_dir_all(repo.join("pathx")).expect("create pathx dir");
            fs::write(repo.join("pathx").join("ju"), b"ju\n").expect("write tracked file");
            git(repo, &["add", "path0", "path2/file2", "pathx/ju"]);

            fs::remove_file(repo.join("path0")).expect("remove tracked file");
            fs::remove_dir_all(repo.join("path2")).expect("remove tracked dir");
            fs::remove_file(repo.join("pathx").join("ju")).expect("remove tracked file");

            fs::create_dir_all(repo.join("path0")).expect("create blocker dir");
            fs::write(repo.join("path0").join("file0"), b"killed\n").expect("write killed leaf");
            fs::write(repo.join("path2"), b"killed\n").expect("write killed file");
            fs::create_dir_all(repo.join("pathx").join("ju")).expect("create blocker dir");
            fs::write(repo.join("pathx").join("ju").join("nk"), b"killed\n")
                .expect("write killed leaf");
            fs::create_dir_all(repo.join("unrelated")).expect("create unrelated dir");
            fs::write(repo.join("unrelated").join("file"), b"untracked\n")
                .expect("write unrelated file");
        }

        for args in [
            vec!["ls-files", "-k"],
            vec!["ls-files", "--killed"],
            vec!["-c", "core.ignorecase=true", "ls-files", "-k"],
        ] {
            let expected_output = git(&expected, &args);
            let actual_output = sley(&actual, &args);
            assert_eq!(
                actual_output, expected_output,
                "sley output differed for {args:?}"
            );
        }
    };
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn ls_files_directory_matches_upstream_git() {
    let root = unique_temp_dir("ls-files-directory");
    let expected = root.join("expected");
    let actual = root.join("actual");
    fs::create_dir_all(&expected).expect("create expected repo");
    fs::create_dir_all(&actual).expect("create actual repo");
    {
        for repo in [&expected, &actual] {
            git(repo, &["init", "-q", "-b", "main"]);
            fs::create_dir_all(repo.join("dir").join("sub")).expect("create untracked dir");
            fs::create_dir_all(repo.join("empty")).expect("create empty dir");
            fs::create_dir_all(repo.join("tracked-dir")).expect("create tracked dir");
            fs::write(repo.join("dir").join("a"), b"a").expect("write nested file");
            fs::write(repo.join("dir").join("sub").join("b"), b"b").expect("write nested file");
            fs::write(repo.join("file"), b"file").expect("write file");
            fs::write(repo.join("tracked-dir").join("tracked"), b"tracked")
                .expect("write tracked file");
            fs::write(repo.join("tracked-dir").join("untracked"), b"untracked")
                .expect("write untracked file below tracked dir");
            git(repo, &["add", "tracked-dir/tracked"]);
        }

        for args in [
            vec!["ls-files", "--others", "--directory"],
            vec!["ls-files", "--others", "--directory", "--no-directory"],
            vec!["ls-files", "--others", "--directory", "-z"],
            vec![
                "ls-files",
                "--others",
                "--directory",
                "--no-empty-directory",
            ],
            vec![
                "ls-files",
                "--others",
                "--directory",
                "--no-empty-directory",
                "--empty-directory",
            ],
            vec!["ls-files", "--others", "--directory", "dir"],
            vec!["ls-files", "--others", "--directory", "tracked-dir"],
        ] {
            let expected_output = git(&expected, &args);
            let actual_output = sley(&actual, &args);
            assert_eq!(
                actual_output, expected_output,
                "sley output differed for {args:?}"
            );
        }
    };
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn ls_files_ignored_and_exclude_standard_match_upstream_git() {
    let root = unique_temp_dir("ls-files-ignored");
    let upstream = root.join("upstream");
    let rust = root.join("rust");
    fs::create_dir_all(&upstream).expect("create upstream repo");
    fs::create_dir_all(&rust).expect("create rust repo");
    {
        prepare_ignored_fixture(&upstream);
        prepare_ignored_fixture(&rust);

        for args in [
            vec!["ls-files", "--others", "--exclude-standard"],
            vec!["ls-files", "--others", "--ignored", "--exclude-standard"],
            vec!["ls-files", "-o", "-i", "--exclude-standard", "-z"],
            vec![
                "ls-files",
                "--others",
                "--ignored",
                "--exclude-standard",
                "--directory",
            ],
            vec![
                "ls-files",
                "--others",
                "--ignored",
                "--no-ignored",
                "--exclude-standard",
            ],
            vec!["ls-files", "--cached", "--ignored", "--exclude-standard"],
            vec!["ls-files", "--others", "--exclude=*.log"],
            vec!["ls-files", "--others", "--exclude", "*.log"],
            vec!["ls-files", "--others", "--ignored", "--exclude=*.log"],
            vec!["ls-files", "--others", "-i", "-x", "*.log", "-z"],
            vec!["ls-files", "--others", "--exclude-from=excludes.txt"],
            vec!["ls-files", "--others", "--exclude-from", "excludes.txt"],
            vec![
                "ls-files",
                "--others",
                "--ignored",
                "--exclude-from=excludes.txt",
            ],
            vec!["ls-files", "-o", "-i", "-X", "excludes.txt", "-z"],
            vec![
                "ls-files",
                "--others",
                "--ignored",
                "--exclude",
                "ignored-dir/",
                "--directory",
            ],
            vec!["ls-files", "--cached", "--ignored", "--exclude=*.log"],
        ] {
            let expected = git(&upstream, &args);
            let actual = sley(&rust, &args);
            assert_eq!(actual, expected, "sley output differed for {args:?}");
        }

        let args = ["ls-files", "--others", "--exclude-from=missing.txt"];
        let expected = run_status(sley_testkit::oracle_git(), &upstream, &args);
        let actual = run_status(sley_testkit::sley_bin!(), &rust, &args);
        assert_eq!(actual, expected, "sley status/output differed for {args:?}");
    };
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn ls_files_default_global_excludes_match_upstream_git() {
    let root = unique_temp_dir("ls-files-default-global-excludes");
    let upstream = root.join("upstream");
    let rust = root.join("rust");
    let home = root.join("home");
    let xdg = root.join("xdg");
    fs::create_dir_all(&upstream).expect("create upstream repo");
    fs::create_dir_all(&rust).expect("create rust repo");
    fs::create_dir_all(home.join(".config/git")).expect("create home git config");
    fs::create_dir_all(xdg.join("git")).expect("create xdg git config");
    {
        fs::write(home.join(".config/git/ignore"), b"*.home\nhome-dir/\n")
            .expect("write home fallback excludes");
        fs::write(
            xdg.join("git/ignore"),
            b"*.global\n!important.global\nglobal-dir/\n",
        )
        .expect("write xdg excludes");
        prepare_default_global_excludes_fixture(&upstream);
        prepare_default_global_excludes_fixture(&rust);

        for args in [
            vec!["ls-files", "--others", "--exclude-standard"],
            vec!["ls-files", "--others", "--ignored", "--exclude-standard"],
            vec![
                "ls-files",
                "--others",
                "--ignored",
                "--exclude-standard",
                "--directory",
            ],
            vec!["ls-files", "-o", "-i", "--exclude-standard", "-z"],
        ] {
            let expected_output = run_with_global_env(
                sley_testkit::oracle_git(),
                &upstream,
                &args,
                &home,
                Some(&xdg),
            );
            let actual_output =
                run_with_global_env(sley_testkit::sley_bin!(), &rust, &args, &home, Some(&xdg));
            assert_eq!(
                actual_output, expected_output,
                "sley XDG global excludes output differed for {args:?}"
            );
        }

        git(&upstream, &["config", "core.excludesFile", "repo-excludes"]);
        git(&rust, &["config", "core.excludesFile", "repo-excludes"]);
        fs::write(upstream.join("repo-excludes"), b"*.tmp\n").expect("write upstream excludes");
        fs::write(rust.join("repo-excludes"), b"*.tmp\n").expect("write rust excludes");
        let args = ["ls-files", "--others", "--exclude-standard"];
        let expected_output = run_with_global_env(
            sley_testkit::oracle_git(),
            &upstream,
            &args,
            &home,
            Some(&xdg),
        );
        let actual_output =
            run_with_global_env(sley_testkit::sley_bin!(), &rust, &args, &home, Some(&xdg));
        assert_eq!(
            actual_output, expected_output,
            "sley core.excludesFile override differed"
        );

        let fallback_root = root.join("home-fallback");
        let fallback_upstream = fallback_root.join("upstream");
        let fallback_rust = fallback_root.join("rust");
        fs::create_dir_all(&fallback_upstream).expect("create fallback upstream repo");
        fs::create_dir_all(&fallback_rust).expect("create fallback rust repo");
        prepare_default_global_excludes_fixture(&fallback_upstream);
        prepare_default_global_excludes_fixture(&fallback_rust);
        let args = ["ls-files", "--others", "--exclude-standard"];
        let expected_output = run_with_global_env(
            sley_testkit::oracle_git(),
            &fallback_upstream,
            &args,
            &home,
            None,
        );
        let actual_output = run_with_global_env(
            sley_testkit::sley_bin!(),
            &fallback_rust,
            &args,
            &home,
            None,
        );
        assert_eq!(
            actual_output, expected_output,
            "sley HOME fallback global excludes output differed"
        );
    };
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn ls_files_exclude_per_directory_matches_upstream_git() {
    let root = unique_temp_dir("ls-files-exclude-per-directory");
    let upstream = root.join("upstream");
    let rust = root.join("rust");
    fs::create_dir_all(&upstream).expect("create upstream repo");
    fs::create_dir_all(&rust).expect("create rust repo");
    {
        prepare_per_directory_exclude_fixture(&upstream);
        prepare_per_directory_exclude_fixture(&rust);

        for args in [
            vec!["ls-files", "--others", "--exclude-per-directory=.ignore"],
            vec!["ls-files", "--others", "--exclude-per-directory", ".ignore"],
            vec![
                "ls-files",
                "--others",
                "--ignored",
                "--exclude-per-directory=.ignore",
            ],
            vec![
                "ls-files",
                "--others",
                "--ignored",
                "--exclude-per-directory=.ignore",
                "--directory",
            ],
            vec![
                "ls-files",
                "--cached",
                "--ignored",
                "--exclude-per-directory=.ignore",
            ],
            vec![
                "ls-files",
                "--cached",
                "--ignored",
                "--exclude-per-directory=.ignore",
                "--no-exclude-per-directory",
                "--exclude=*.root",
            ],
            vec![
                "ls-files",
                "--others",
                "--exclude-per-directory=.ignore",
                "--no-exclude-per-directory",
            ],
        ] {
            let expected = git(&upstream, &args);
            let actual = sley(&rust, &args);
            assert_eq!(actual, expected, "sley output differed for {args:?}");
        }
    };
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn ls_files_quoted_paths_match_upstream_git() {
    let root = unique_temp_dir("ls-files-quoted-paths");
    fs::create_dir_all(&root).expect("create temp root");
    for (case, path) in [
        ("space", "space name.txt"),
        ("quote", "quote\"name.txt"),
        ("tab", "tab\tname.txt"),
    ] {
        let repo = root.join(case);
        fs::create_dir_all(&repo).expect("create case repo");
        git(&repo, &["init", "-q", "-b", "main"]);
        let deleted = format!("deleted-{path}");
        let untracked = format!("untracked-{path}");
        fs::write(repo.join(path), b"base\n").expect("write tracked fixture");
        fs::write(repo.join(&deleted), b"delete\n").expect("write deleted fixture");
        git(&repo, &["add", path, deleted.as_str()]);
        git(
            &repo,
            &[
                "-c",
                "user.name=Example User",
                "-c",
                "user.email=example@example.invalid",
                "commit",
                "-m",
                "base",
                "-q",
            ],
        );
        fs::write(repo.join(path), b"modified\n").expect("modify tracked fixture");
        fs::remove_file(repo.join(&deleted)).expect("remove deleted fixture");
        fs::write(repo.join(&untracked), b"untracked\n").expect("write untracked fixture");

        for args in [
            vec!["ls-files"],
            vec!["ls-files", "-s"],
            vec!["ls-files", "--cached"],
            vec!["ls-files", "--modified"],
            vec!["ls-files", "--deleted"],
            vec!["ls-files", "--others"],
            vec!["ls-files", "-z"],
            vec!["ls-files", "-s", "-z"],
            vec!["ls-files", "--modified", "-z"],
            vec!["ls-files", "--deleted", "-z"],
            vec!["ls-files", "--others", "-z"],
        ] {
            let expected = git(&repo, &args);
            let actual = sley(&repo, &args);
            assert_eq!(
                actual, expected,
                "sley output differed for {args:?} path {path:?}"
            );
        }
    }
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn ls_files_others_symlink_matches_upstream_git() {
    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;

        let root = unique_temp_dir("ls-files-symlink");
        let upstream = root.join("upstream");
        let rust = root.join("rust");
        fs::create_dir_all(&upstream).expect("create upstream repo");
        fs::create_dir_all(&rust).expect("create rust repo");
        for repo in [&upstream, &rust] {
            git(repo, &["init", "-q", "-b", "main"]);
            fs::write(repo.join("target.txt"), b"target\n").expect("write target");
            symlink(repo.join("target.txt"), repo.join("path1")).expect("create symlink");
        }

        for args in [vec!["ls-files", "--others"], vec!["ls-files", "-o", "-z"]] {
            let expected = git(&upstream, &args);
            let actual = sley(&rust, &args);
            assert_eq!(actual, expected, "sley output differed for {args:?}");
        }
        let _ = fs::remove_dir_all(&root);
    }
}

#[test]
fn ls_files_others_nested_git_matches_upstream_git() {
    let root = unique_temp_dir("ls-files-nested-git");
    let upstream = root.join("upstream");
    let rust = root.join("rust");
    fs::create_dir_all(&upstream).expect("create upstream repo");
    fs::create_dir_all(&rust).expect("create rust repo");
    for repo in [&upstream, &rust] {
        git(repo, &["init", "-q", "-b", "main"]);
        fs::create_dir_all(repo.join("not-a-submodule")).expect("create nested dir");
        fs::write(repo.join("not-a-submodule").join("file.txt"), b"inside\n")
            .expect("write nested file");
        git(&repo.join("not-a-submodule"), &["init", "-q", "-b", "main"]);
    }

    for args in [
        vec!["ls-files", "--others"],
        vec!["ls-files", "--others", "not-a-submodule"],
        vec!["ls-files", "-o", "-z", "not-a-submodule"],
    ] {
        let expected = git(&upstream, &args);
        let actual = sley(&rust, &args);
        assert_eq!(actual, expected, "sley output differed for {args:?}");
    }
    let _ = fs::remove_dir_all(&root);
}

fn prepare_upstream_ls_files_others_fixture(repo: &Path) {
    fs::write(repo.join("path0"), b"path0\n").expect("write path0");
    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        symlink("xyzzy", repo.join("path1")).expect("create path1 symlink");
    }
    #[cfg(not(unix))]
    {
        fs::write(repo.join("path1"), b"path1\n").expect("write path1");
    }
    fs::create_dir_all(repo.join("path2")).expect("create path2");
    fs::create_dir_all(repo.join("path3")).expect("create path3");
    fs::create_dir_all(repo.join("path4")).expect("create path4");
    fs::write(repo.join("path2").join("file2"), b"file2\n").expect("write file2");
    fs::write(repo.join("path2-junk"), b"junk\n").expect("write path2-junk");
    fs::write(repo.join("path3").join("file3"), b"file3\n").expect("write file3");
    fs::write(repo.join("path3-junk"), b"junk\n").expect("write path3-junk");
    git(
        repo,
        &["update-index", "--add", "path3-junk", "path3/file3"],
    );
}

fn prepare_upstream_nested_pathspec_fixture(repo: &Path) {
    git(repo, &["init", "-q", "-b", "main"]);
    fs::create_dir_all(repo.join("partially_tracked/untracked_dir")).expect("create tracked dir");
    fs::write(repo.join("partially_tracked/content"), b"content\n").expect("write tracked content");
    fs::write(repo.join("partially_tracked/untracked_dir/file"), b"file\n")
        .expect("write untracked dir file");
    fs::create_dir_all(repo.join("untracked/deep")).expect("create untracked deep dir");
    fs::write(repo.join("untracked/deep/path"), b"path\n").expect("write deep path");
    fs::write(repo.join("untracked/deep/foo.c"), b"foo\n").expect("write deep foo.c");
    git(repo, &["add", "partially_tracked/content"]);
}

#[test]
fn ls_files_others_basic_matches_upstream_git() {
    let root = unique_temp_dir("ls-files-others-basic");
    let upstream = root.join("upstream");
    let rust = root.join("rust");
    fs::create_dir_all(&upstream).expect("create upstream repo");
    fs::create_dir_all(&rust).expect("create rust repo");
    git(&upstream, &["init", "-q", "-b", "main"]);
    git(&rust, &["init", "-q", "-b", "main"]);
    prepare_upstream_ls_files_others_fixture(&upstream);
    prepare_upstream_ls_files_others_fixture(&rust);

    for args in [
        vec!["ls-files", "--others"],
        vec!["ls-files", "--others", "--directory"],
        vec![
            "ls-files",
            "--others",
            "--directory",
            "--no-empty-directory",
        ],
    ] {
        let expected = git(&upstream, &args);
        let actual = sley(&rust, &args);
        assert_eq!(actual, expected, "sley output differed for {args:?}");
    }
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn ls_files_others_non_submodule_git_file_matches_upstream_git() {
    let root = unique_temp_dir("ls-files-others-git-file");
    let upstream = root.join("upstream");
    let rust = root.join("rust");
    fs::create_dir_all(&upstream).expect("create upstream repo");
    fs::create_dir_all(&rust).expect("create rust repo");
    git(&upstream, &["init", "-q", "-b", "main"]);
    git(&rust, &["init", "-q", "-b", "main"]);
    prepare_upstream_ls_files_others_fixture(&upstream);
    prepare_upstream_ls_files_others_fixture(&rust);
    fs::create_dir_all(upstream.join("not-a-submodule")).expect("create upstream nested dir");
    fs::create_dir_all(rust.join("not-a-submodule")).expect("create rust nested dir");
    fs::write(upstream.join("not-a-submodule/.git"), b"foo\n").expect("write upstream .git file");
    fs::write(rust.join("not-a-submodule/.git"), b"foo\n").expect("write rust .git file");

    let args = ["ls-files", "--others"];
    let expected = git(&upstream, &args);
    let actual = sley(&rust, &args);
    assert_eq!(actual, expected, "sley output differed for {args:?}");
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn ls_files_others_directory_pathspec_matches_upstream_git() {
    let root = unique_temp_dir("ls-files-others-directory-pathspec");
    let upstream = root.join("upstream");
    let rust = root.join("rust");
    fs::create_dir_all(&upstream).expect("create upstream repo");
    fs::create_dir_all(&rust).expect("create rust repo");
    prepare_upstream_nested_pathspec_fixture(&upstream);
    prepare_upstream_nested_pathspec_fixture(&rust);

    for args in [
        vec!["ls-files", "-o", "--directory", "untracked/deep/"],
        vec![
            "ls-files",
            "-o",
            "--directory",
            "partially_tracked/",
            "untracked/",
        ],
        vec![
            "ls-files",
            "-o",
            "--directory",
            "partially_tracked/",
            "untracked/deep/path",
        ],
        vec![
            "ls-files",
            "--others",
            "--directory",
            "partially_tracked",
            "untracked/*.c",
        ],
        vec![
            "ls-files",
            "--others",
            "--directory",
            "partially_tracked/",
            "untracked/?*",
        ],
        vec!["ls-files", "--others", "--directory", "untracked/*.c"],
        vec!["ls-files", "--others", "--directory", "untracked/?*"],
        vec!["ls-files", "--others", "untracked/*.c"],
    ] {
        let expected = git(&upstream, &args);
        let actual = sley(&rust, &args);
        assert_eq!(actual, expected, "sley output differed for {args:?}");
    }

    let nested_empty_upstream = upstream.join("untracked/deep/empty");
    let nested_empty_rust = rust.join("untracked/deep/empty");
    fs::create_dir_all(&nested_empty_upstream).expect("create nested empty gitdir");
    fs::create_dir_all(&nested_empty_rust).expect("create nested empty gitdir");
    git(&nested_empty_upstream, &["init", "-q", "-b", "main"]);
    git(&nested_empty_rust, &["init", "-q", "-b", "main"]);
    let args = ["ls-files", "--others", "untracked/*.c"];
    let expected = git(&upstream, &args);
    let actual = sley(&rust, &args);
    assert_eq!(
        actual, expected,
        "sley output differed for nested gitdir case"
    );
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn checkout_b_on_fresh_init_matches_upstream_git() {
    let root = unique_temp_dir("checkout-fresh-init");
    let upstream = root.join("upstream");
    let rust = root.join("rust");
    fs::create_dir_all(&upstream).expect("create upstream repo");
    fs::create_dir_all(&rust).expect("create rust repo");
    git(&upstream, &["init", "-q", "-b", "main"]);
    sley(&rust, &["init", "-q", "-b", "main"]);

    for args in [
        vec!["checkout", "-B", "main"],
        vec!["checkout", "-b", "feature"],
        vec!["checkout", "-q", "--orphan", "orphan"],
    ] {
        let expected = run_status(sley_testkit::oracle_git(), &upstream, &args);
        let actual = run_status(sley_testkit::sley_bin!(), &rust, &args);
        assert_eq!(
            actual, expected,
            "sley status/stdout/stderr differed for {args:?}"
        );
    }
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn ls_files_error_unmatch_matches_upstream_git() {
    let root = unique_temp_dir("ls-files-error-unmatch");
    fs::create_dir_all(&root).expect("create temp repo");
    {
        git(&root, &["init", "-q", "-b", "main"]);
        fs::write(root.join("tracked.txt"), b"tracked\n").expect("write tracked");
        fs::write(root.join("delete.txt"), b"delete\n").expect("write delete");
        fs::write(root.join("--dash.txt"), b"dash\n").expect("write dash path");
        git(
            &root,
            &["add", "--", "tracked.txt", "delete.txt", "--dash.txt"],
        );
        fs::remove_file(root.join("delete.txt")).expect("delete tracked file");
        fs::write(root.join("other.txt"), b"other\n").expect("write untracked");

        for args in [
            vec!["ls-files", "--error-unmatch", "tracked.txt"],
            vec![
                "ls-files",
                "--error-unmatch",
                "--no-error-unmatch",
                "missing",
            ],
            vec![
                "ls-files",
                "--no-error-unmatch",
                "--error-unmatch",
                "missing",
            ],
            vec!["ls-files", "--error-unmatch", "tracked.txt", "missing"],
            vec!["ls-files", "--error-unmatch", "a", "tracked.txt", "b"],
            vec![
                "ls-files",
                "-z",
                "--error-unmatch",
                "tracked.txt",
                "missing",
            ],
            vec!["ls-files", "-d", "--error-unmatch", "delete.txt"],
            vec!["ls-files", "-o", "--error-unmatch", "other.txt"],
            vec!["ls-files", "-o", "--error-unmatch", "tracked.txt"],
            vec!["ls-files", "--error-unmatch", "--", "--dash.txt"],
        ] {
            let expected = run_status(sley_testkit::oracle_git(), &root, &args);
            let actual = run_status(sley_testkit::sley_bin!(), &root, &args);
            assert_eq!(
                actual, expected,
                "sley status/stdout/stderr differed for {args:?}"
            );
        }
    };
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn ls_files_linked_worktree_honors_core_ignorecase_like_upstream_git() {
    let root = unique_temp_dir("ls-files-linked-wt-ignorecase");
    let env_root = root.join("env");
    let main_repo = root.join("main");
    let linked = root.join("linked");
    fs::create_dir_all(env_root.join("home")).expect("create isolated HOME");
    fs::create_dir_all(env_root.join("xdg")).expect("create isolated XDG_CONFIG_HOME");
    fs::write(env_root.join("gitconfig"), b"").expect("create isolated GIT_CONFIG_GLOBAL");
    fs::create_dir_all(&main_repo).expect("create main repo");

    let run_isolated = |program: &str, cwd: &Path, args: &[&str]| {
        let output = Command::new(program)
            .current_dir(cwd)
            .args(args)
            .env("HOME", env_root.join("home"))
            .env("XDG_CONFIG_HOME", env_root.join("xdg"))
            .env("GIT_CONFIG_GLOBAL", env_root.join("gitconfig"))
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env_remove("GIT_CONFIG_SYSTEM")
            .env_remove("GIT_CONFIG_PARAMETERS")
            .env_remove("GIT_CONFIG_COUNT")
            .output()
            .unwrap_or_else(|err| panic!("failed to run {program} {args:?}: {err}"));
        (output.status.code(), output.stdout, output.stderr)
    };
    let run_git = |cwd: &Path, args: &[&str]| run_isolated(sley_testkit::oracle_git(), cwd, args);
    let run_sley = |cwd: &Path, args: &[&str]| run_isolated(sley_testkit::sley_bin!(), cwd, args);

    assert_eq!(
        run_git(&main_repo, &["init", "-q", "-b", "main"]).0,
        Some(0)
    );
    assert_eq!(
        run_git(&main_repo, &["config", "user.name", "Example User"]).0,
        Some(0)
    );
    assert_eq!(
        run_git(
            &main_repo,
            &["config", "user.email", "example@example.invalid"],
        )
        .0,
        Some(0)
    );
    fs::write(main_repo.join("base.txt"), b"base\n").expect("write base");
    assert_eq!(run_git(&main_repo, &["add", "base.txt"]).0, Some(0));
    assert_eq!(
        run_git(&main_repo, &["commit", "-q", "-m", "base"]).0,
        Some(0)
    );

    let excludes_file = root.join("global-excludes");
    fs::write(&excludes_file, b"globitem\n").expect("write global excludes");
    assert_eq!(
        run_git(&main_repo, &["config", "core.ignorecase", "true"]).0,
        Some(0)
    );
    assert_eq!(
        run_git(
            &main_repo,
            &[
                "config",
                "core.excludesFile",
                excludes_file.to_str().expect("utf8 path"),
            ],
        )
        .0,
        Some(0)
    );
    fs::write(main_repo.join(".git/info/exclude"), b"infoitem\n").expect("write info/exclude");

    assert_eq!(
        run_git(
            &main_repo,
            &[
                "worktree",
                "add",
                "-q",
                linked.to_str().expect("utf8 path"),
                "-b",
                "linked-branch",
            ],
        )
        .0,
        Some(0)
    );
    fs::write(linked.join(".gitignore"), b"foo\n").expect("write linked gitignore");
    for rel in ["FOO", "INFOITEM", "GLOBITEM", "visible.txt"] {
        fs::write(linked.join(rel), b"x\n").expect("write linked file");
    }

    for args in [
        vec!["ls-files", "-o", "--exclude-standard"],
        vec!["ls-files", "-o", "-i", "--exclude-standard"],
    ] {
        let expected = run_git(&linked, &args);
        let actual = run_sley(&linked, &args);
        assert_eq!(
            actual, expected,
            "sley linked-worktree ls-files differed for {args:?}"
        );
    }

    let _ = fs::remove_dir_all(&root);
}
