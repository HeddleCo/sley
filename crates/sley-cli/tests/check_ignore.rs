use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::mpsc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

fn unique_temp_dir(name: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system time before unix epoch")
        .as_nanos();
    std::env::temp_dir().join(format!("sley-{name}-{}-{nanos}", std::process::id()))
}

fn run(program: &str, cwd: &Path, args: &[&str]) {
    let output = run_output(program, cwd, args, None);
    assert!(
        output.status.success(),
        "{program} {args:?} failed with status {:?}\nstdout:\n{}\nstderr:\n{}",
        output.status.code(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

fn run_output(program: &str, cwd: &Path, args: &[&str], stdin: Option<&[u8]>) -> Output {
    let mut command = Command::new(program);
    command
        .current_dir(cwd)
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if stdin.is_some() {
        command.stdin(Stdio::piped());
    }
    let mut child = command
        .spawn()
        .unwrap_or_else(|err| panic!("failed to run {program} {args:?}: {err}"));
    if let Some(stdin) = stdin {
        sley_testkit::write_stdin_tolerating_early_exit(
            child.stdin.as_mut().expect("stdin pipe"),
            stdin,
        );
    }
    child
        .wait_with_output()
        .unwrap_or_else(|err| panic!("failed to wait for {program} {args:?}: {err}"))
}

fn sley(cwd: &Path, args: &[&str], stdin: Option<&[u8]>) -> Output {
    run_output(sley_testkit::sley_bin!(), cwd, args, stdin)
}

fn git(cwd: &Path, args: &[&str], stdin: Option<&[u8]>) -> Output {
    run_output(sley_testkit::oracle_git(), cwd, args, stdin)
}

fn assert_same_output(actual: Output, expected: Output, args: &[&str]) {
    assert_eq!(
        actual.status.code(),
        expected.status.code(),
        "status differed for {args:?}"
    );
    assert_eq!(
        actual.stdout, expected.stdout,
        "stdout differed for {args:?}"
    );
    assert_eq!(
        actual.stderr, expected.stderr,
        "stderr differed for {args:?}"
    );
}

fn assert_responses_before_stdin_eof(cwd: &Path, args: &[&str], exchanges: &[(&[u8], &[u8])]) {
    let mut child = Command::new(sley_testkit::sley_bin!())
        .current_dir(cwd)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap_or_else(|err| panic!("failed to run sley {args:?}: {err}"));
    let mut stdin = child.stdin.take().expect("stdin pipe");
    let mut stdout = child.stdout.take().expect("stdout pipe");
    let response_lengths = exchanges
        .iter()
        .map(|(_, response)| response.len())
        .collect::<Vec<_>>();
    let (response_tx, response_rx) = mpsc::channel();
    let reader = std::thread::spawn(move || {
        for response_len in response_lengths {
            let mut response = vec![0; response_len];
            let result = stdout.read_exact(&mut response).map(|()| response);
            let stop = result.is_err();
            if response_tx.send(result).is_err() || stop {
                break;
            }
        }
    });

    for (input_record, expected_response) in exchanges {
        stdin
            .write_all(input_record)
            .expect("write one input record");
        stdin.flush().expect("flush one input record");
        let response = match response_rx.recv_timeout(Duration::from_secs(5)) {
            Ok(Ok(response)) => response,
            Ok(Err(err)) => {
                let _ = child.kill();
                drop(stdin);
                let _ = child.wait();
                reader.join().expect("join stdout reader");
                panic!("sley {args:?} closed stdout before responding: {err}");
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                let _ = child.kill();
                drop(stdin);
                let _ = child.wait();
                reader.join().expect("join stdout reader");
                panic!("sley {args:?} did not respond while stdin remained open");
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                let _ = child.kill();
                drop(stdin);
                let _ = child.wait();
                reader.join().expect("join stdout reader");
                panic!("stdout reader for sley {args:?} disconnected");
            }
        };
        assert_eq!(
            response, *expected_response,
            "response differed for {args:?}"
        );
    }

    drop(stdin);
    assert!(
        child.wait().expect("wait for streaming command").success(),
        "sley {args:?} failed after stdin EOF"
    );
    reader.join().expect("join stdout reader");
}

fn fixture(root: &Path) {
    run(
        sley_testkit::oracle_git(),
        root,
        &["init", "-q", "-b", "main"],
    );
    write_fixture_contents(root);
}

fn sha256_fixture(root: &Path) {
    run(
        sley_testkit::oracle_git(),
        root,
        &["init", "-q", "--object-format=sha256", "-b", "main"],
    );
    write_fixture_contents(root);
}

fn write_fixture_contents(root: &Path) {
    fs::write(root.join(".gitignore"), b"*.log\n!important.log\ndir/\n").expect("write gitignore");
    fs::write(root.join(".git/info/exclude"), b"*.cache\n").expect("write info exclude");
    fs::write(root.join("global-excludes"), b"*.global\n").expect("write global excludes");
    run(
        sley_testkit::oracle_git(),
        root,
        &["config", "core.excludesFile", "global-excludes"],
    );
    fs::write(root.join("ignored.log"), b"ignored\n").expect("write ignored file");
    fs::write(root.join("important.log"), b"visible\n").expect("write negated file");
    fs::write(root.join("ignored.cache"), b"ignored\n").expect("write info ignored file");
    fs::write(root.join("ignored.global"), b"ignored\n").expect("write global ignored file");
    fs::write(root.join("tracked.log"), b"tracked\n").expect("write tracked ignored file");
    fs::write(root.join("visible.txt"), b"visible\n").expect("write visible file");
    fs::create_dir_all(root.join("dir")).expect("create ignored dir");
    fs::write(root.join("dir/a.txt"), b"ignored\n").expect("write ignored dir file");
    run(
        sley_testkit::oracle_git(),
        root,
        &["add", "-f", "tracked.log"],
    );
}

#[test]
fn stdin_path_protocols_respond_before_eof() {
    let root = unique_temp_dir("stdin-path-streaming");
    fs::create_dir_all(&root).expect("create temp repo");
    {
        fixture(&root);
        fs::write(root.join(".gitattributes"), b"*.txt text\n").expect("write attributes fixture");

        assert_responses_before_stdin_eof(
            &root,
            &["check-ignore", "--stdin"],
            &[
                (b"ignored.log\n".as_slice(), b"ignored.log\n".as_slice()),
                (b"ignored.cache\n".as_slice(), b"ignored.cache\n".as_slice()),
            ],
        );
        assert_responses_before_stdin_eof(
            &root,
            &["check-attr", "--stdin", "text"],
            &[
                (
                    b"visible.txt\n".as_slice(),
                    b"visible.txt: text: set\n".as_slice(),
                ),
                (
                    b"important.log\n".as_slice(),
                    b"important.log: text: unspecified\n".as_slice(),
                ),
            ],
        );

        let visible_hash = git(&root, &["hash-object", "visible.txt"], None).stdout;
        let ignored_hash = git(&root, &["hash-object", "ignored.log"], None).stdout;
        assert_responses_before_stdin_eof(
            &root,
            &["hash-object", "--stdin-paths"],
            &[
                (b"visible.txt\n".as_slice(), visible_hash.as_slice()),
                (b"ignored.log\n".as_slice(), ignored_hash.as_slice()),
            ],
        );
    }
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn check_ignore_matches_upstream_git() {
    let root = unique_temp_dir("check-ignore");
    let upstream = root.join("upstream");
    let rust = root.join("rust");
    fs::create_dir_all(&upstream).expect("create upstream repo");
    fs::create_dir_all(&rust).expect("create rust repo");
    {
        fixture(&upstream);
        fixture(&rust);

        for (args, stdin) in [
            (
                vec![
                    "check-ignore",
                    "ignored.log",
                    "important.log",
                    "dir",
                    "dir/a.txt",
                    "ignored.cache",
                    "ignored.global",
                    "missing.log",
                    "tracked.log",
                    "visible.txt",
                ],
                None,
            ),
            (
                vec!["check-ignore", "--no-index", "tracked.log", "visible.txt"],
                None,
            ),
            (
                vec![
                    "check-ignore",
                    "-vn",
                    "ignored.log",
                    "important.log",
                    "visible.txt",
                    "missing.log",
                ],
                None,
            ),
            (
                vec![
                    "check-ignore",
                    "-nv",
                    "ignored.log",
                    "important.log",
                    "visible.txt",
                ],
                None,
            ),
            (vec!["check-ignore", "-qv", "ignored.log"], None),
            (vec!["check-ignore", "-vq", "ignored.log"], None),
            (vec!["check-ignore", "-qn", "ignored.log"], None),
            (vec!["check-ignore", "-vz", "ignored.log"], None),
            (
                vec!["check-ignore", "-q", "--no-quiet", "ignored.log"],
                None,
            ),
            (
                vec!["check-ignore", "-v", "--no-verbose", "ignored.log"],
                None,
            ),
            (
                vec![
                    "check-ignore",
                    "-n",
                    "--no-non-matching",
                    "-v",
                    "visible.txt",
                ],
                None,
            ),
            (
                vec!["check-ignore", "--stdin", "--no-stdin", "ignored.log"],
                Some(&b"ignored.cache\n"[..]),
            ),
            (
                vec![
                    "check-ignore",
                    "--no-index",
                    "--index",
                    "tracked.log",
                    "ignored.log",
                ],
                None,
            ),
            (vec!["check-ignore", "-n", "ignored.log"], None),
            (vec!["check-ignore", "-v", "-n", "visible.txt"], None),
            (
                vec![
                    "check-ignore",
                    "-v",
                    "ignored.log",
                    "important.log",
                    "dir",
                    "dir/a.txt",
                    "ignored.cache",
                    "ignored.global",
                    "missing.log",
                    "tracked.log",
                    "visible.txt",
                ],
                None,
            ),
            (vec!["check-ignore", "-q", "ignored.log"], None),
            (vec!["check-ignore", "-q", "visible.txt"], None),
            (
                vec!["check-ignore", "--stdin"],
                Some(&b"ignored.log\nimportant.log\ndir/a.txt\ntracked.log\nvisible.txt\n"[..]),
            ),
            (
                vec!["check-ignore", "--stdin", "--no-index"],
                Some(&b"tracked.log\nvisible.txt\n"[..]),
            ),
            (
                vec!["check-ignore", "--stdin", "-z"],
                Some(&b"ignored.log\0important.log\0dir/a.txt\0visible.txt\0"[..]),
            ),
            (
                vec!["check-ignore", "--stdin", "-z", "-v"],
                Some(&b"ignored.log\0important.log\0dir/a.txt\0visible.txt\0"[..]),
            ),
            (
                vec!["check-ignore", "--stdin", "-z", "-v", "-n"],
                Some(&b"ignored.log\0important.log\0visible.txt\0"[..]),
            ),
            (
                vec!["check-ignore", "-z", "ignored.log", "visible.txt"],
                None,
            ),
        ] {
            let expected = git(&upstream, &args, stdin);
            let actual = sley(&rust, &args, stdin);
            assert_same_output(actual, expected, &args);
        }
    };
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn check_ignore_sha256_tracked_paths_match_upstream_git() {
    let root = unique_temp_dir("check-ignore-sha256");
    let upstream = root.join("upstream");
    let rust = root.join("rust");
    fs::create_dir_all(&upstream).expect("create upstream repo");
    fs::create_dir_all(&rust).expect("create rust repo");
    {
        sha256_fixture(&upstream);
        sha256_fixture(&rust);

        for (args, stdin) in [
            (
                vec![
                    "check-ignore",
                    "ignored.log",
                    "important.log",
                    "tracked.log",
                    "visible.txt",
                ],
                None,
            ),
            (
                vec!["check-ignore", "--no-index", "tracked.log", "visible.txt"],
                None,
            ),
            (
                vec!["check-ignore", "--stdin"],
                Some(&b"ignored.log\ntracked.log\nvisible.txt\n"[..]),
            ),
        ] {
            let expected = git(&upstream, &args, stdin);
            let actual = sley(&rust, &args, stdin);
            assert_same_output(actual, expected, &args);
        }
    };
    let _ = fs::remove_dir_all(&root);
}

fn run_isolated_output(
    program: &str,
    cwd: &Path,
    env_root: &Path,
    args: &[&str],
    stdin: Option<&[u8]>,
) -> Output {
    let home = env_root.join("home");
    let xdg = env_root.join("xdg");
    let global_config = env_root.join("gitconfig");
    let mut command = Command::new(program);
    command
        .current_dir(cwd)
        .args(args)
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", &xdg)
        .env("GIT_CONFIG_GLOBAL", &global_config)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env_remove("GIT_CONFIG_SYSTEM")
        .env_remove("GIT_CONFIG_PARAMETERS")
        .env_remove("GIT_CONFIG_COUNT")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if stdin.is_some() {
        command.stdin(Stdio::piped());
    }
    let mut child = command
        .spawn()
        .unwrap_or_else(|err| panic!("failed to run {program} {args:?}: {err}"));
    if let Some(stdin) = stdin {
        sley_testkit::write_stdin_tolerating_early_exit(
            child.stdin.as_mut().expect("stdin pipe"),
            stdin,
        );
    }
    child
        .wait_with_output()
        .unwrap_or_else(|err| panic!("failed to wait for {program} {args:?}: {err}"))
}

#[test]
fn check_ignore_honors_core_ignorecase_like_upstream_git() {
    let root = unique_temp_dir("check-ignore-ignorecase");
    let env_root = root.join("env");
    let repo = root.join("repo");
    fs::create_dir_all(env_root.join("home")).expect("create isolated HOME");
    fs::create_dir_all(env_root.join("xdg")).expect("create isolated XDG_CONFIG_HOME");
    fs::write(env_root.join("gitconfig"), b"").expect("create isolated GIT_CONFIG_GLOBAL");
    fs::create_dir_all(&repo).expect("create temp repo");

    let run_git = |args: &[&str], stdin: Option<&[u8]>| -> Output {
        run_isolated_output(sley_testkit::oracle_git(), &repo, &env_root, args, stdin)
    };
    let run_sley = |args: &[&str], stdin: Option<&[u8]>| -> Output {
        run_isolated_output(sley_testkit::sley_bin!(), &repo, &env_root, args, stdin)
    };

    assert!(
        run_git(&["init", "-q", "-b", "main"], None)
            .status
            .success()
    );
    let excludes_file = root.join("global-excludes");
    fs::write(&excludes_file, b"globitem\n").expect("write global excludes");
    assert!(
        run_git(
            &[
                "config",
                "core.excludesFile",
                excludes_file.to_str().expect("utf8 path"),
            ],
            None,
        )
        .status
        .success()
    );

    fs::write(
        repo.join(".gitignore"),
        b"foo\ndir/bar\nign-dir/\n*.log\n!KEEP.LOG\n**/deep/leaf\npre*\n*suf\na/*/b\nc[a-c].txt\n\\Baz\n",
    )
    .expect("write root gitignore");
    fs::create_dir_all(repo.join("sub")).expect("create sub dir");
    fs::write(repo.join("sub/.gitignore"), b"nested\n").expect("write sub gitignore");
    fs::write(repo.join(".git/info/exclude"), b"infoitem\n").expect("write info/exclude");

    for rel in [
        "FOO",
        "DIR/BAR",
        "DIR/other",
        "IGN-DIR/a.txt",
        "OTHER.LOG",
        "keep.log",
        "KEEP.LOG",
        "x/DEEP/LEAF",
        "PRE1",
        "1SUF",
        "A/mid/B",
        "CA.TXT",
        "baz",
        "Baz",
        "BAZ",
        "sub/NESTED",
        "INFOITEM",
        "GLOBITEM",
        "TRACKED.LOG",
        "visible.txt",
    ] {
        let full = repo.join(rel);
        if let Some(parent) = full.parent() {
            fs::create_dir_all(parent).expect("create fixture parent");
        }
        fs::write(&full, b"x\n").expect("write fixture file");
    }
    assert!(
        run_git(&["add", "-f", "TRACKED.LOG"], None)
            .status
            .success()
    );

    let paths = [
        "FOO",
        "DIR/BAR",
        "DIR/other",
        "IGN-DIR",
        "IGN-DIR/a.txt",
        "OTHER.LOG",
        "keep.log",
        "KEEP.LOG",
        "x/DEEP/LEAF",
        "PRE1",
        "1SUF",
        "A/mid/B",
        "CA.TXT",
        "baz",
        "Baz",
        "BAZ",
        "sub/NESTED",
        "SUB/NESTED",
        "INFOITEM",
        "GLOBITEM",
        "TRACKED.LOG",
        "visible.txt",
    ];
    let stdin_payload = format!("{}\n", paths.join("\n")).into_bytes();

    for setting in [None, Some("false"), Some("true")] {
        match setting {
            None => {
                let _ = run_git(&["config", "--unset", "core.ignorecase"], None);
            }
            Some(value) => {
                assert!(
                    run_git(&["config", "core.ignorecase", value], None)
                        .status
                        .success()
                );
            }
        }
        let mut plain = vec!["check-ignore"];
        plain.extend_from_slice(&paths);
        let mut verbose = vec!["check-ignore", "-v"];
        verbose.extend_from_slice(&paths);
        let mut verbose_non_matching = vec!["check-ignore", "-v", "-n"];
        verbose_non_matching.extend_from_slice(&paths);

        for (args, stdin) in [
            (plain, None),
            (verbose, None),
            (verbose_non_matching, None),
            (
                vec!["check-ignore", "--no-index", "-v", "TRACKED.LOG"],
                None,
            ),
            (
                vec!["check-ignore", "--stdin", "-v"],
                Some(stdin_payload.as_slice()),
            ),
        ] {
            let expected = run_git(&args, stdin);
            let actual = run_sley(&args, stdin);
            assert_same_output(actual, expected, &args);
        }
    }

    for override_val in ["false", "true"] {
        let cfg = format!("core.ignorecase={override_val}");
        let args = ["-c", cfg.as_str(), "check-ignore", "-v", "FOO", "DIR/BAR"];
        let expected = run_git(&args, None);
        let actual = run_sley(&args, None);
        assert_same_output(actual, expected, &args);
    }

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn check_ignore_reads_core_ignorecase_once_per_command() {
    let root = unique_temp_dir("check-ignore-icase-once");
    let env_root = root.join("env");
    let repo = root.join("repo");
    fs::create_dir_all(env_root.join("home")).expect("create isolated HOME");
    fs::create_dir_all(env_root.join("xdg")).expect("create isolated XDG_CONFIG_HOME");
    fs::write(env_root.join("gitconfig"), b"").expect("create isolated GIT_CONFIG_GLOBAL");
    fs::create_dir_all(&repo).expect("create temp repo");

    assert!(
        run_isolated_output(
            sley_testkit::oracle_git(),
            &repo,
            &env_root,
            &["init", "-q", "-b", "main"],
            None,
        )
        .status
        .success()
    );
    assert!(
        run_isolated_output(
            sley_testkit::oracle_git(),
            &repo,
            &env_root,
            &["config", "core.ignorecase", "true"],
            None,
        )
        .status
        .success()
    );
    fs::write(repo.join(".gitignore"), b"foo\n*.log\n").expect("write gitignore");
    fs::write(repo.join("FOO"), b"x\n").expect("write FOO");
    fs::write(repo.join("OTHER.LOG"), b"x\n").expect("write OTHER.LOG");

    let home = env_root.join("home");
    let xdg = env_root.join("xdg");
    let global_config = env_root.join("gitconfig");
    let mut child = Command::new(sley_testkit::sley_bin!())
        .current_dir(&repo)
        .args(["check-ignore", "--stdin"])
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", &xdg)
        .env("GIT_CONFIG_GLOBAL", &global_config)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env_remove("GIT_CONFIG_SYSTEM")
        .env_remove("GIT_CONFIG_PARAMETERS")
        .env_remove("GIT_CONFIG_COUNT")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn sley check-ignore --stdin");

    let mut stdin = child.stdin.take().expect("stdin pipe");
    let mut stdout = child.stdout.take().expect("stdout pipe");
    let (tx, rx) = mpsc::channel();
    let reader = std::thread::spawn(move || {
        for expected_len in [b"FOO\n".len(), b"OTHER.LOG\n".len()] {
            let mut buf = vec![0u8; expected_len];
            let res = stdout.read_exact(&mut buf).map(|()| buf);
            let stop = res.is_err();
            if tx.send(res).is_err() || stop {
                break;
            }
        }
    });

    stdin.write_all(b"FOO\n").expect("write first path");
    stdin.flush().expect("flush first path");
    let first = match rx.recv_timeout(Duration::from_secs(5)) {
        Ok(Ok(bytes)) => bytes,
        other => {
            let _ = child.kill();
            drop(stdin);
            let _ = child.wait();
            reader.join().expect("join reader");
            let _ = fs::remove_dir_all(&root);
            panic!("first check-ignore --stdin response failed: {other:?}");
        }
    };
    assert_eq!(first, b"FOO\n");

    // Flip core.ignorecase to false on disk while check-ignore is still running.
    // Because the setting must be read once per command (not per path), the
    // second path must still match under core.ignorecase=true.
    assert!(
        run_isolated_output(
            sley_testkit::oracle_git(),
            &repo,
            &env_root,
            &["config", "core.ignorecase", "false"],
            None,
        )
        .status
        .success()
    );

    stdin.write_all(b"OTHER.LOG\n").expect("write second path");
    stdin.flush().expect("flush second path");
    let second = match rx.recv_timeout(Duration::from_secs(5)) {
        Ok(Ok(bytes)) => bytes,
        other => {
            let _ = child.kill();
            drop(stdin);
            let _ = child.wait();
            reader.join().expect("join reader");
            let _ = fs::remove_dir_all(&root);
            panic!("second check-ignore --stdin response failed: {other:?}");
        }
    };
    assert_eq!(second, b"OTHER.LOG\n");

    drop(stdin);
    assert!(
        child.wait().expect("wait for sley check-ignore").success(),
        "sley check-ignore --stdin should exit 0"
    );
    reader.join().expect("join reader");
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn check_ignore_linked_worktree_honors_core_ignorecase_like_upstream_git() {
    let root = unique_temp_dir("check-ignore-linked-wt-ignorecase");
    let env_root = root.join("env");
    let main_repo = root.join("main");
    let linked = root.join("linked");
    fs::create_dir_all(env_root.join("home")).expect("create isolated HOME");
    fs::create_dir_all(env_root.join("xdg")).expect("create isolated XDG_CONFIG_HOME");
    fs::write(env_root.join("gitconfig"), b"").expect("create isolated GIT_CONFIG_GLOBAL");
    fs::create_dir_all(&main_repo).expect("create main repo");

    let run_git = |cwd: &Path, args: &[&str]| -> Output {
        run_isolated_output(sley_testkit::oracle_git(), cwd, &env_root, args, None)
    };
    let run_sley = |cwd: &Path, args: &[&str]| -> Output {
        run_isolated_output(sley_testkit::sley_bin!(), cwd, &env_root, args, None)
    };

    assert!(
        run_git(&main_repo, &["init", "-q", "-b", "main"])
            .status
            .success()
    );
    assert!(
        run_git(&main_repo, &["config", "user.name", "Example User"])
            .status
            .success()
    );
    assert!(
        run_git(
            &main_repo,
            &["config", "user.email", "example@example.invalid"],
        )
        .status
        .success()
    );
    fs::write(main_repo.join("base.txt"), b"base\n").expect("write base");
    assert!(run_git(&main_repo, &["add", "base.txt"]).status.success());
    assert!(
        run_git(&main_repo, &["commit", "-q", "-m", "base"])
            .status
            .success()
    );

    let excludes_file = root.join("global-excludes");
    fs::write(&excludes_file, b"globitem\n").expect("write global excludes");
    assert!(
        run_git(&main_repo, &["config", "core.ignorecase", "true"])
            .status
            .success()
    );
    assert!(
        run_git(
            &main_repo,
            &[
                "config",
                "core.excludesFile",
                excludes_file.to_str().expect("utf8 path"),
            ],
        )
        .status
        .success()
    );
    fs::write(main_repo.join(".git/info/exclude"), b"infoitem\n").expect("write info/exclude");

    assert!(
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
        .status
        .success()
    );
    fs::write(linked.join(".gitignore"), b"foo\n").expect("write linked gitignore");
    for rel in ["FOO", "INFOITEM", "GLOBITEM", "visible.txt"] {
        fs::write(linked.join(rel), b"x\n").expect("write linked file");
    }

    for args in [
        vec!["check-ignore", "FOO", "INFOITEM", "GLOBITEM", "visible.txt"],
        vec![
            "check-ignore",
            "-v",
            "FOO",
            "INFOITEM",
            "GLOBITEM",
            "visible.txt",
        ],
    ] {
        let expected = run_git(&linked, &args);
        let actual = run_sley(&linked, &args);
        assert_same_output(actual, expected, &args);
    }

    let _ = fs::remove_dir_all(&root);
}

#[cfg(unix)]
#[test]
fn check_ignore_tracked_paths_skip_symlinked_gitignore_like_upstream_git() {
    use std::os::unix::fs::symlink;

    let root = unique_temp_dir("check-ignore-symlink-gitignore");
    let env_root = root.join("env");
    let repo = root.join("repo");
    fs::create_dir_all(env_root.join("home")).expect("create isolated HOME");
    fs::create_dir_all(env_root.join("xdg")).expect("create isolated XDG_CONFIG_HOME");
    fs::write(env_root.join("gitconfig"), b"").expect("create isolated GIT_CONFIG_GLOBAL");
    fs::create_dir_all(&repo).expect("create temp repo");

    let run_git = |args: &[&str]| -> Output {
        run_isolated_output(sley_testkit::oracle_git(), &repo, &env_root, args, None)
    };
    let run_sley = |args: &[&str]| -> Output {
        run_isolated_output(sley_testkit::sley_bin!(), &repo, &env_root, args, None)
    };

    assert!(run_git(&["init", "-q", "-b", "main"]).status.success());
    fs::write(repo.join("tracked.txt"), b"tracked\n").expect("write tracked file");
    assert!(run_git(&["add", "tracked.txt"]).status.success());

    let outside = root.join("outside-gitignore");
    fs::write(&outside, b"tracked.txt\n").expect("write outside gitignore");
    symlink(&outside, repo.join(".gitignore")).expect("symlink .gitignore");

    // Without --no-index, tracked paths are filtered out before ignore files are
    // loaded, so a symlinked .gitignore must not be accessed.
    for args in [
        vec!["check-ignore", "tracked.txt"],
        vec!["check-ignore", "-v", "-n", "tracked.txt"],
    ] {
        let expected = run_git(&args);
        let actual = run_sley(&args);
        assert_same_output(actual, expected, &args);
    }

    // With --no-index, the index is bypassed and .gitignore is consulted, so
    // both Git and sley report an access diagnostic on stderr and exit 1.
    let no_index_args = ["check-ignore", "--no-index", "tracked.txt"];
    let expected = run_git(&no_index_args);
    let actual = run_sley(&no_index_args);
    assert_eq!(actual.status.code(), expected.status.code());
    assert_eq!(actual.stdout, expected.stdout);
    assert!(
        String::from_utf8_lossy(&expected.stderr).contains("unable to access"),
        "expected git stderr to report symlinked .gitignore: {}",
        String::from_utf8_lossy(&expected.stderr)
    );
    assert!(
        String::from_utf8_lossy(&actual.stderr).contains("unable to access"),
        "expected sley stderr to report symlinked .gitignore: {}",
        String::from_utf8_lossy(&actual.stderr)
    );

    let _ = fs::remove_dir_all(&root);
}
