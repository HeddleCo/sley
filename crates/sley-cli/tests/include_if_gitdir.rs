use sley_testkit::engine_parity::HermeticRepo;
use sley_testkit::{apply_standard_git_identity_env, hermetic_git_command, oracle_git, sley_bin};
use std::fs;
use std::path::Path;
use std::process::{Command, Output};

fn command(program: &str, cwd: &Path, home: &Path) -> Command {
    let mut command = hermetic_git_command(program);
    command
        .current_dir(cwd)
        .env("HOME", home)
        .env("LC_ALL", "C")
        .env_remove("GIT_DIR")
        .env_remove("GIT_COMMON_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_TEMPLATE_DIR")
        .env_remove("GIT_TRACE2")
        .env_remove("GIT_TRACE2_CONFIG_PARAMS")
        .env_remove("GIT_TRACE2_ENV_VARS")
        .env_remove("GIT_TRACE2_EVENT")
        .env_remove("GIT_TRACE2_PERF");
    command
}

fn run(command: &mut Command, args: &[&str]) -> Output {
    command.args(args).output().expect("run Git or sley")
}

fn assert_success(output: &Output, program: &str, args: &[&str]) {
    assert!(
        output.status.success(),
        "{program} {args:?} exited {}\nstdout:\n{}\nstderr:\n{}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn include_if_gitdir_uses_the_linked_worktree_git_dir() {
    let fixture = HermeticRepo::new("include-if-gitdir");
    let home = fixture.mkdir("home");
    let main = fixture.mkdir("main");
    let linked = fixture.path().join("linked");
    let bare = fixture.mkdir("bare.git");
    let git = oracle_git();
    let git_ok = |cwd: &Path, args: &[&str]| {
        let output = run(
            apply_standard_git_identity_env(&mut command(git, cwd, &home)),
            args,
        );
        assert_success(&output, "Git", args);
        String::from_utf8(output.stdout).expect("Git stdout")
    };

    git_ok(&main, &["init", "--quiet"]);
    git_ok(
        &main,
        &[
            "commit",
            "--quiet",
            "--allow-empty",
            "-m",
            "worktree fixture",
        ],
    );
    git_ok(
        &main,
        &[
            "worktree",
            "add",
            "--quiet",
            "--detach",
            linked.to_str().expect("linked worktree path"),
        ],
    );
    git_ok(&bare, &["init", "--quiet", "--bare"]);

    let common = git_ok(&main, &["rev-parse", "--absolute-git-dir"]);
    let linked_git_dir = git_ok(&linked, &["rev-parse", "--absolute-git-dir"]);
    let bare_git_dir = git_ok(&bare, &["rev-parse", "--absolute-git-dir"]);
    git_ok(
        &main,
        &[
            "config",
            &format!("includeIf.gitdir:{}/worktrees/.path", common.trim_end()),
            "linked.inc",
        ],
    );
    fixture.write_file(
        "main/.git/linked.inc",
        b"[alias]\n\tgitdir-probe = rev-parse --absolute-git-dir\n\
          [parity]\n\trepo = ../linked\n\
          [hook \"linked-probe\"]\n\tevent = pre-commit\n\tcommand = true\n\
          [completion]\n\tcommands = gitdir-probe\n",
    );
    for (cwd, git_dir) in [(&main, &common), (&bare, &bare_git_dir)] {
        git_ok(
            cwd,
            &[
                "config",
                &format!("includeIf.gitdir:{}.path", git_dir.trim_end()),
                "local.inc",
            ],
        );
    }
    let local_alias = b"[alias]\n\tgitdir-probe = rev-parse --is-bare-repository\n";
    fixture.write_file("main/.git/local.inc", local_alias);
    fixture.write_file("bare.git/local.inc", local_alias);

    let assert_parity = |cwd: &Path, args: &[&str], expected: &str| {
        let oracle = run(&mut command(git, cwd, &home), args);
        assert_success(&oracle, "Git", args);
        assert_eq!(
            String::from_utf8_lossy(&oracle.stdout),
            expected,
            "Git {args:?}"
        );
        let sley = run(&mut command(sley_bin!(), cwd, &home), args);
        assert_success(&sley, "sley", args);
        assert_eq!(
            String::from_utf8_lossy(&sley.stdout),
            String::from_utf8_lossy(&oracle.stdout),
            "stdout for {args:?} in {}",
            cwd.display()
        );
        assert_eq!(sley.stderr, oracle.stderr, "stderr for {args:?}");
    };

    assert_parity(&linked, &["gitdir-probe"], &linked_git_dir);
    assert_parity(&main, &["gitdir-probe"], "false\n");
    assert_parity(&bare, &["gitdir-probe"], "true\n");
    assert_parity(
        &linked,
        &["--git-dir", linked_git_dir.trim_end(), "gitdir-probe"],
        &linked_git_dir,
    );
    assert_parity(
        &linked,
        &[
            "for-each-repo",
            "--config=parity.repo",
            "rev-parse",
            "--absolute-git-dir",
        ],
        &linked_git_dir,
    );
    assert_parity(&linked, &["hook", "list", "pre-commit"], "linked-probe\n");
    assert_parity(&linked, &["--list-cmds=config"], "gitdir-probe\n");

    for (program, trace) in [(git, "git.trace"), (sley_bin!(), "sley.trace")] {
        let trace = fixture.path().join(trace);
        let args = ["rev-parse", "--absolute-git-dir"];
        let output = run(
            command(program, &linked, &home)
                .env("GIT_TRACE2", &trace)
                .env("GIT_TRACE2_CONFIG_PARAMS", "parity.repo"),
            &args,
        );
        assert_success(&output, program, &args);
        let trace = fs::read_to_string(trace).expect("read Trace2 output");
        assert!(
            trace.lines().any(|line| {
                line.contains("def_param ") && line.ends_with("parity.repo=../linked")
            }),
            "{program} Trace2 output is missing the conditionally included parity.repo"
        );
    }
}

fn assert_gitdir_path_parity(condition: &str, symlink_home: bool) {
    let fixture = HermeticRepo::new("include-if-gitdir-path");
    let physical_home = fixture.mkdir("home").canonicalize().expect("physical home");
    let project = fixture
        .mkdir("home/project")
        .canonicalize()
        .expect("physical checkout");
    let home = if symlink_home {
        #[cfg(unix)]
        {
            let link = fixture.path().join("home-link");
            std::os::unix::fs::symlink(&physical_home, &link).expect("symlink home");
            link
        }
        #[cfg(not(unix))]
        unreachable!("symlinked home tests require Unix")
    } else {
        physical_home
    };

    let git = oracle_git();
    let init = ["init", "--quiet"];
    assert_success(
        &run(&mut command(git, &project, &home), &init),
        "Git",
        &init,
    );
    let conditions = format!("[includeIf \"{condition}\"]\n\tpath = included\n");
    fixture.write_file("home/project/conditions", conditions.as_bytes());
    fixture.write_file("home/project/included", b"[parity]\n\tincluded = yes\n");

    let args = [
        "config",
        "--includes",
        "--file",
        "conditions",
        "--get",
        "parity.included",
    ];
    let oracle = run(&mut command(git, &project, &home), &args);
    assert_success(&oracle, "Git", &args);
    assert_eq!(oracle.stdout, b"yes\n");
    assert!(oracle.stderr.is_empty());

    let sley = run(&mut command(sley_bin!(), &project, &home), &args);
    assert_eq!(sley, oracle, "CLI parity for {condition}");
}

#[test]
fn include_if_gitdir_dot_relative() {
    assert_gitdir_path_parity("gitdir:./.git", false);
}

#[test]
fn include_if_gitdir_icase_dot_relative() {
    assert_gitdir_path_parity("gitdir/i:./.GIT", false);
}

#[cfg(unix)]
#[test]
fn include_if_gitdir_symlinked_home() {
    assert_gitdir_path_parity("gitdir:~/project/.git", true);
}

#[cfg(unix)]
#[test]
fn include_if_gitdir_icase_symlinked_home() {
    assert_gitdir_path_parity("gitdir/i:~/PROJECT/.GIT", true);
}
