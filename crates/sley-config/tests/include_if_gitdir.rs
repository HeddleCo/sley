use sley_config::{ConfigIncludeContext, ConfigScope, ConfigStack, load_config_with_includes};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{SystemTime, UNIX_EPOCH};

struct TestDir(PathBuf);

impl TestDir {
    fn new() -> Self {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system clock is after the epoch")
            .as_nanos();
        let path = std::env::temp_dir().join(format!("sley-gitdir-{}-{nonce}", std::process::id()));
        fs::create_dir(&path).expect("create Git parity fixture");
        Self(path)
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn git(cwd: &Path, home: &Path) -> Command {
    let mut command = Command::new("git");
    command
        .current_dir(cwd)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_COMMON_DIR")
        .env_remove("GIT_CONFIG")
        .env_remove("GIT_CONFIG_COUNT")
        .env_remove("GIT_CONFIG_PARAMETERS")
        .env_remove("GIT_TEMPLATE_DIR")
        .env("HOME", home)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", cwd.join("missing-global-config"));
    command
}

fn git_output(command: &mut Command) -> Output {
    command
        .output()
        .expect("Git is required for includeIf.gitdir parity tests. Install it and put it on PATH")
}

fn git_ok(command: &mut Command) -> Output {
    let output = git_output(command);
    assert!(
        output.status.success(),
        "Git setup failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    output
}

fn absolute_git_dir(command: &mut Command) -> PathBuf {
    let output = git_ok(command.args(["rev-parse", "--absolute-git-dir"]));
    PathBuf::from(
        String::from_utf8(output.stdout)
            .expect("UTF-8 Git directory")
            .trim_end(),
    )
}

#[test]
fn include_if_gitdir_matches_git() {
    let fixture = TestDir::new();
    let home = fixture.0.join("home");
    fs::create_dir(&home).expect("create isolated Git home");
    let git = |cwd: &Path| git(cwd, &home);
    let repo = fixture.0.join("Repo");
    git_ok(git(&fixture.0).args(["init", "--quiet"]).arg(&repo));
    let git_dir = absolute_git_dir(&mut git(&repo));
    let git_dir_pattern = git_dir.to_str().expect("UTF-8 Git directory");
    let repo_pattern = git_dir_pattern
        .strip_suffix("/.git")
        .expect("normal Git directory");
    let mixed_git_dir = format!(
        "{}/rEPO/.gIT",
        repo_pattern.rsplit_once('/').expect("repo parent").0
    );
    let mixed_repo = mixed_git_dir
        .strip_suffix("/.gIT")
        .expect("mixed-case Git directory");

    git_ok(git(&repo).args([
        "-c",
        "user.name=Parity Test",
        "-c",
        "user.email=parity@example.invalid",
        "commit",
        "--quiet",
        "--allow-empty",
        "--no-gpg-sign",
        "-m",
        "worktree fixture",
    ]));
    let worktree = fixture.0.join("linked");
    git_ok(
        git(&repo)
            .args(["worktree", "add", "--quiet", "--detach"])
            .arg(&worktree),
    );
    let worktree_git_dir = absolute_git_dir(&mut git(&worktree));
    let worktree_pattern = worktree_git_dir
        .to_str()
        .expect("UTF-8 worktree Git directory");

    let config = Path::new(repo_pattern)
        .parent()
        .expect("fixture root")
        .join("conditions");
    fs::write(
        config.with_file_name("included"),
        "[parity]\n\tincluded = yes\n",
    )
    .expect("write included config");

    let mut mismatches = Vec::new();
    let mut check = |repo: &Path, git_dir: &Path, conditions: &[&str]| {
        for &condition in conditions {
            fs::write(
                &config,
                format!("[includeIf \"{condition}\"]\n\tpath = included\n"),
            )
            .expect("write conditional config");
            // Pass the gitdir explicitly so Git can see the symlink spelling in those rows.
            let output = git_output(
                git(repo)
                    .arg("--git-dir")
                    .arg(git_dir)
                    .args(["config", "--includes", "--file"])
                    .arg(&config)
                    .args(["--get", "parity.included"]),
            );
            let git_included = match output.status.code() {
                Some(0) if output.stdout == b"yes\n" => true,
                Some(1) if output.stdout.is_empty() && output.stderr.is_empty() => false,
                _ => panic!("{condition}: unexpected Git result: {output:?}"),
            };
            let context = ConfigIncludeContext::new(Some(git_dir.to_owned()), None);
            let loaded = load_config_with_includes(&config, &context).expect("read sley config");
            let mut stack = ConfigStack::new();
            stack
                .push_file(&config, ConfigScope::Local, true, &context)
                .expect("read sley config stack");
            let loaded_included = loaded.get("parity", None, "included") == Some("yes");
            let stack_included = stack
                .get("parity", None, "included")
                .and_then(|entry| entry.value.as_deref())
                == Some("yes");
            let result = format!(
                "{condition}: git={git_included}, sley={loaded_included}, stack={stack_included}"
            );
            println!("{result}");
            if (loaded_included, stack_included) != (git_included, git_included) {
                mismatches.push(result);
            }
        }
    };

    check(
        &repo,
        &git_dir,
        &[
            &format!("gitdir:{git_dir_pattern}/"),
            &format!("gitdir:{git_dir_pattern}"),
            &format!("gitdir:{repo_pattern}/"),
            &format!("gitdir/i:{mixed_git_dir}/"),
            &format!("gitdir/i:{mixed_git_dir}"),
            &format!("gitdir/i:{mixed_repo}/"),
            "gitdir:./Repo/.git/",
            "gitdir:./Repo/",
            "gitdir:/",
        ],
    );
    check(
        &worktree,
        &worktree_git_dir,
        &[
            &format!("gitdir:{worktree_pattern}/"),
            &format!("gitdir:{git_dir_pattern}/worktrees/"),
        ],
    );
    #[cfg(unix)]
    {
        let alias = fixture.0.join("alias");
        std::os::unix::fs::symlink(&repo, &alias).expect("symlink to repo");
        let alias_git_dir = alias.join(".git");
        let alias_pattern = alias_git_dir.to_str().expect("UTF-8 alias Git directory");
        check(
            &alias,
            &alias_git_dir,
            &[
                &format!("gitdir:{alias_pattern}/"),
                &format!("gitdir:{alias_pattern}"),
                &format!("gitdir:{git_dir_pattern}"),
            ],
        );
    }

    assert!(
        mismatches.is_empty(),
        "include decisions differ from Git:\n{}",
        mismatches.join("\n")
    );
}
