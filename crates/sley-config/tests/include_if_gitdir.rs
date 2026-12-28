use sley_config::{ConfigIncludeContext, ConfigScope, ConfigStack, load_config_with_includes};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{SystemTime, UNIX_EPOCH};

const ISOLATED_ROOT_ENV: &str = "SLEY_GITDIR_PARITY_ROOT";

struct TestDir(PathBuf);

impl TestDir {
    fn new() -> Self {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system clock is after the epoch")
            .as_nanos();
        let path = std::env::temp_dir().join(format!("sley-gitdir-{}-{nonce}", std::process::id()));
        fs::create_dir(&path).expect("create Git parity fixture");
        let canonical = fs::canonicalize(&path).expect("canonicalize Git parity fixture");
        Self(canonical)
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn remove_inherited_git_env(command: &mut Command) {
    for (key, _) in std::env::vars_os() {
        if key.as_encoded_bytes().starts_with(b"GIT_") {
            command.env_remove(key);
        }
    }
}

fn quote_config_subsection(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len());
    for ch in value.chars() {
        if matches!(ch, '\\' | '"') {
            escaped.push('\\');
        }
        escaped.push(ch);
    }
    escaped
}

fn git(cwd: &Path, home: &Path, xdg: &Path, global_config: &Path) -> Command {
    let mut command = Command::new("git");
    remove_inherited_git_env(&mut command);
    command
        .current_dir(cwd)
        .env("HOME", home)
        .env("XDG_CONFIG_HOME", xdg)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", global_config);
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

fn run_parity_matrix(root: &Path) {
    let home = root.join("home");
    let xdg = root.join("xdg");
    let global_config = root.join("missing-global-config");
    let git = |cwd: &Path| git(cwd, &home, &xdg, &global_config);

    let repo = root.join("Repo");
    git_ok(git(root).args(["init", "--quiet"]).arg(&repo));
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
    let worktree = root.join("linked");
    git_ok(
        git(&repo)
            .args(["worktree", "add", "--quiet", "--detach"])
            .arg(&worktree),
    );
    let worktree_git_dir = absolute_git_dir(&mut git(&worktree));
    let worktree_pattern = worktree_git_dir
        .to_str()
        .expect("UTF-8 worktree Git directory");

    let home_work = home.join("work");
    let home_work_sub = home_work.join("sub");
    let home_bare = home.join("bare");
    git_ok(git(root).args(["init", "--quiet"]).arg(&home_work));
    git_ok(git(root).args(["init", "--quiet"]).arg(&home_work_sub));
    git_ok(
        git(root)
            .args(["init", "--quiet", "--bare"])
            .arg(&home_bare),
    );
    let home_work_git_dir = absolute_git_dir(&mut git(&home_work));
    let home_work_sub_git_dir = absolute_git_dir(&mut git(&home_work_sub));
    let home_bare_git_dir = absolute_git_dir(&mut git(&home_bare));

    let config = root.join("conditions");
    fs::write(
        config.with_file_name("included"),
        "[parity]\n\tincluded = yes\n",
    )
    .expect("write included config");

    let mut mismatches = Vec::new();
    let mut check = |repo: &Path, git_dir: &Path, conditions: &[&str]| {
        for &condition in conditions {
            let quoted = quote_config_subsection(condition);
            fs::write(
                &config,
                format!("[includeIf \"{quoted}\"]\n\tpath = included\n"),
            )
            .expect("write conditional config");
            // Pass the gitdir explicitly so Git sees the symlink spelling in symlink rows.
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
            if (loaded_included, stack_included) != (git_included, git_included) {
                mismatches.push(format!(
                    "{condition} (git_dir={}): git={git_included}, sley={loaded_included}, stack={stack_included}",
                    git_dir.display()
                ));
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
            &format!("gitdir:{repo_pattern}"),
            &format!("gitdir/i:{mixed_git_dir}/"),
            &format!("gitdir/i:{mixed_git_dir}"),
            &format!("gitdir/i:{mixed_repo}/"),
            &format!("gitdir/i:{mixed_repo}"),
            &format!("gitdir:{mixed_git_dir}"),
            "gitdir:Repo/.git/",
            "gitdir:Repo/.git",
            "gitdir:Repo/",
            "gitdir:./Repo/.git/",
            "gitdir:./Repo/.git",
            "gitdir:./Repo/",
            "gitdir:/",
        ],
    );
    check(
        &home_work,
        &home_work_git_dir,
        &[
            "gitdir:~/work/",
            "gitdir:~/work",
            "gitdir:~/work/.git/",
            "gitdir:~/work/.git",
            "gitdir/i:~/WORK/",
            "gitdir/i:~/WORK/.GIT/",
        ],
    );
    check(
        &home_work_sub,
        &home_work_sub_git_dir,
        &[
            "gitdir:~/work/",
            "gitdir:~/work",
            "gitdir:~/work/sub/",
            "gitdir:~/work/sub/.git/",
        ],
    );
    check(
        &home_bare,
        &home_bare_git_dir,
        &["gitdir:~/bare/", "gitdir:~/bare"],
    );
    check(
        &worktree,
        &worktree_git_dir,
        &[
            &format!("gitdir:{worktree_pattern}/"),
            &format!("gitdir:{worktree_pattern}"),
            &format!("gitdir:{git_dir_pattern}/worktrees/"),
            &format!("gitdir:{git_dir_pattern}/"),
            &format!("gitdir:{git_dir_pattern}"),
        ],
    );
    #[cfg(unix)]
    {
        let alias = root.join("alias");
        std::os::unix::fs::symlink(&repo, &alias).expect("symlink to repo");
        let alias_git_dir = alias.join(".git");
        let alias_pattern = alias_git_dir.to_str().expect("UTF-8 alias Git directory");
        let alias_root_pattern = alias.to_str().expect("UTF-8 alias directory");
        check(
            &alias,
            &alias_git_dir,
            &[
                &format!("gitdir:{alias_pattern}/"),
                &format!("gitdir:{alias_pattern}"),
                &format!("gitdir:{alias_root_pattern}/"),
                &format!("gitdir:{alias_root_pattern}"),
                &format!("gitdir:{git_dir_pattern}/"),
                &format!("gitdir:{git_dir_pattern}"),
                &format!("gitdir:{repo_pattern}/"),
            ],
        );
    }

    assert!(
        mismatches.is_empty(),
        "include decisions differ from Git ({} mismatches):\n{}",
        mismatches.len(),
        mismatches.join("\n")
    );
}

#[test]
fn include_if_gitdir_matches_git() {
    if let Some(root) = std::env::var_os(ISOLATED_ROOT_ENV) {
        run_parity_matrix(Path::new(&root));
        return;
    }

    let fixture = TestDir::new();
    let home = fixture.0.join("home");
    let xdg = fixture.0.join("xdg");
    fs::create_dir(&home).expect("create isolated HOME");
    fs::create_dir(&xdg).expect("create isolated XDG_CONFIG_HOME");

    let mut child = Command::new(std::env::current_exe().expect("test binary path"));
    remove_inherited_git_env(&mut child);
    let output = child
        .args(["--exact", "include_if_gitdir_matches_git", "--nocapture"])
        .env(ISOLATED_ROOT_ENV, &fixture.0)
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", &xdg)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", fixture.0.join("missing-global-config"))
        .output()
        .expect("re-run includeIf.gitdir parity test with isolated environment");
    assert!(
        output.status.success(),
        "isolated parity test failed ({}):\nstdout:\n{}\nstderr:\n{}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}
