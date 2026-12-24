//! `info/exclude` gets one more line and keeps everything else, checked with the
//! `git` on `PATH`.

use std::fs;
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::process::Command;

use sley_formats::{add_info_exclude_line, has_info_exclude_line};

const LINE: &[u8] = b".cache/";

fn git(root: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .arg("-C")
        .arg(root)
        .args(args)
        .output()
        .expect("run git");
    assert!(output.status.success(), "git {args:?}: {output:?}");
    String::from_utf8(output.stdout).expect("text")
}

/// A repository without `info`, as an empty template leaves it.
fn repository() -> (tempfile::TempDir, PathBuf) {
    let temp = tempfile::tempdir().expect("temporary directory");
    git(temp.path(), &["init", "-q", "--template="]);
    let git_dir = temp.path().join(".git");
    (temp, git_dir)
}

fn exclude(git_dir: &Path, bytes: &[u8]) -> PathBuf {
    fs::create_dir_all(git_dir.join("info")).expect("info");
    let path = git_dir.join("info/exclude");
    fs::write(&path, bytes).expect("exclude");
    path
}

fn kind(result: sley_core::Result<()>) -> Option<ErrorKind> {
    result.expect_err("refused").io_kind()
}

/// Retry while the file is locked. A child that another test has just started can
/// also hold the lock for a moment, until it runs its own program.
fn add_when_free(git_dir: &Path, line: &[u8]) {
    while let Err(error) = add_info_exclude_line(git_dir, line) {
        assert_eq!(error.io_kind(), Some(ErrorKind::WouldBlock), "{error}");
        std::thread::yield_now();
    }
}

#[test]
fn git_reads_the_line_and_every_earlier_one() {
    let cases: [(&[u8], &[u8]); 9] = [
        (b"", b".cache/\n"),
        (b"old\n", b"old\n.cache/\n"),
        (b"old", b"old\n.cache/\n"),
        (b"old\r\n", b"old\r\n.cache/\r\n"),
        (b"# text\r\nold", b"# text\r\nold\r\n.cache/\r\n"),
        (b"# text\r\nold\r", b"# text\r\nold\r\n.cache/\r\n"),
        (b"old\r", b"old\r\n.cache/\n"),
        (b"old\n/.cache/x\n", b"old\n/.cache/x\n.cache/\n"),
        (b"old\n#.cache/\n", b"old\n#.cache/\n.cache/\n"),
    ];
    for (before, after) in cases {
        let (temp, git_dir) = repository();
        let root = temp.path();
        for path in [".cache/a", "below/.cache/a", "old", "seen"] {
            let path = root.join(path);
            fs::create_dir_all(path.parent().expect("parent")).expect("folder");
            fs::write(path, "text").expect("file");
        }
        let path = exclude(&git_dir, before);
        assert!(!has_info_exclude_line(&git_dir, LINE).expect("read"));

        add_when_free(&git_dir, LINE);

        assert_eq!(fs::read(&path).expect("exclude"), after);
        assert!(has_info_exclude_line(&git_dir, LINE).expect("read"));
        let untracked = git(root, &["status", "--porcelain", "-uall"]);
        let expected = if before.is_empty() {
            "?? old\n?? seen\n"
        } else {
            "?? seen\n"
        };
        assert_eq!(untracked, expected, "{before:?}");

        add_when_free(&git_dir, LINE);
        assert_eq!(fs::read(&path).expect("exclude"), after);
    }
}

#[test]
fn a_missing_file_or_directory_is_created() {
    let (temp, git_dir) = repository();
    assert!(!git_dir.join("info").exists());
    assert!(!has_info_exclude_line(&git_dir, LINE).expect("read"));
    assert!(!git_dir.join("info").exists());

    add_when_free(&git_dir, LINE);

    assert_eq!(
        fs::read(git_dir.join("info/exclude")).expect("exclude"),
        b".cache/\n"
    );
    fs::create_dir(temp.path().join(".cache")).expect("folder");
    fs::write(temp.path().join(".cache/a"), "text").expect("file");
    assert_eq!(git(temp.path(), &["status", "--porcelain"]), "");
    let gone = git_dir.join("gone");
    assert_eq!(
        kind(add_info_exclude_line(&gone, LINE)),
        Some(ErrorKind::NotFound)
    );
    assert!(!gone.exists());
}

#[test]
fn a_crlf_line_is_found() {
    let (_temp, git_dir) = repository();
    let path = exclude(&git_dir, b"old\r\n.cache/\r\nlast");
    assert!(has_info_exclude_line(&git_dir, LINE).expect("read"));
    add_when_free(&git_dir, LINE);
    assert_eq!(fs::read(path).expect("exclude"), b"old\r\n.cache/\r\nlast");
}

/// A writer that dies right before its last LF leaves such an ending.
#[test]
fn a_last_line_with_only_a_cr_stays_when_another_is_added() {
    let (_temp, git_dir) = repository();
    let path = exclude(&git_dir, b"old\r\n.cache/\r");
    add_when_free(&git_dir, LINE);
    assert_eq!(fs::read(&path).expect("exclude"), b"old\r\n.cache/\r");
    add_when_free(&git_dir, b"other/");
    assert!(has_info_exclude_line(&git_dir, LINE).expect("read"));
    assert_eq!(
        fs::read(&path).expect("exclude"),
        b"old\r\n.cache/\r\nother/\r\n"
    );
}

#[test]
fn callers_that_find_the_line_do_not_block_each_other() {
    let (_temp, git_dir) = repository();
    let path = exclude(&git_dir, b".cache/\n");
    let other = fs::File::open(&path).expect("open");
    other.lock_shared().expect("lock");
    add_info_exclude_line(&git_dir, LINE).expect("the line is there");
    assert_eq!(
        kind(add_info_exclude_line(&git_dir, b"new/")),
        Some(ErrorKind::WouldBlock)
    );
    assert_eq!(fs::read(&path).expect("exclude"), b".cache/\n");
}

#[test]
fn a_locked_file_is_left_alone_and_can_be_retried() {
    let (_temp, git_dir) = repository();
    let path = exclude(&git_dir, b"old\n");
    let holder = fs::File::open(&path).expect("open");
    holder.lock().expect("lock");
    assert_eq!(
        kind(add_info_exclude_line(&git_dir, LINE)),
        Some(ErrorKind::WouldBlock)
    );
    assert_eq!(fs::read(&path).expect("exclude"), b"old\n");
    drop(holder);
    add_when_free(&git_dir, LINE);
    assert_eq!(fs::read(&path).expect("exclude"), b"old\n.cache/\n");
}

#[test]
fn writers_at_the_same_time_add_each_line_once() {
    let (_temp, git_dir) = repository();
    let lines: Vec<_> = (0..100).map(|n| format!("line-{n}/")).collect();
    let start = std::sync::Barrier::new(8);
    std::thread::scope(|scope| {
        for _ in 0..8 {
            scope.spawn(|| {
                for line in &lines {
                    start.wait();
                    add_when_free(&git_dir, line.as_bytes());
                }
            });
        }
    });
    let text = fs::read_to_string(git_dir.join("info/exclude")).expect("exclude");
    assert_eq!(text.lines().collect::<Vec<_>>(), lines);
}

/// The writer that waits looks at the file, and only then gets the lock.
#[test]
fn a_line_that_the_last_writer_added_is_not_added_again() {
    let (_temp, git_dir) = repository();
    for round in 0..60 {
        let path = exclude(&git_dir, b"old\n");
        let mut holder = (fs::OpenOptions::new().append(true))
            .open(&path)
            .expect("open");
        holder.lock().expect("lock");
        let refused = std::sync::Barrier::new(2);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                let first = add_info_exclude_line(&git_dir, LINE);
                refused.wait();
                assert_eq!(kind(first), Some(ErrorKind::WouldBlock));
                add_when_free(&git_dir, LINE);
            });
            refused.wait();
            // Meet the waiting writer at a different point each time.
            for _ in 0..round * 170 {
                std::hint::spin_loop();
            }
            holder.write_all(b".cache/\n").expect("write");
            drop(holder);
        });
        assert_eq!(fs::read(&path).expect("exclude"), b"old\n.cache/\n");
    }
}

/// The test plays a writer whose line end didn't fit any more. Until it has cut its
/// piece off, the file reads as if the line were there.
#[test]
fn a_line_that_can_still_be_cut_off_does_not_count() {
    let (_temp, git_dir) = repository();
    // A long file, so that the cut falls between the first look and the lock.
    let before = b"old\n".repeat(1 << 18);
    for round in 0..5 {
        let path = exclude(&git_dir, &before);
        let mut writer = (fs::OpenOptions::new().append(true))
            .open(&path)
            .expect("open");
        writer.lock().expect("lock");
        writer.write_all(LINE).expect("write");
        assert!(has_info_exclude_line(&git_dir, LINE).expect("read"));
        assert_eq!(
            kind(add_info_exclude_line(&git_dir, LINE)),
            Some(ErrorKind::WouldBlock)
        );
        let waiting = std::sync::Barrier::new(2);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                waiting.wait();
                add_when_free(&git_dir, LINE);
            });
            waiting.wait();
            std::thread::sleep(std::time::Duration::from_millis(round * 5));
            writer.set_len(before.len() as u64).expect("cut off");
            drop(writer);
        });
        let after = [&before[..], b".cache/\n"].concat();
        assert!(fs::read(&path).expect("exclude") == after, "round {round}");
    }
}

#[test]
fn only_one_whole_line_is_accepted() {
    let (_temp, git_dir) = repository();
    for line in [&b"a\nb"[..], b"a\r"] {
        assert!(add_info_exclude_line(&git_dir, line).is_err(), "{line:?}");
    }
    assert!(!git_dir.join("info/exclude").exists());
}

#[cfg(unix)]
mod unix {
    use super::*;
    use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};

    #[test]
    fn the_file_keeps_its_mode_and_links() {
        let (temp, git_dir) = repository();
        let path = exclude(&git_dir, b"old\n");
        fs::set_permissions(&path, fs::Permissions::from_mode(0o640)).expect("mode");
        fs::hard_link(&path, temp.path().join("second")).expect("link");
        let before = fs::metadata(&path).expect("metadata");

        add_when_free(&git_dir, LINE);

        let after = fs::metadata(&path).expect("metadata");
        assert_eq!(
            (before.ino(), before.mode(), before.nlink()),
            (after.ino(), after.mode(), after.nlink())
        );
        let names: Vec<_> = fs::read_dir(git_dir.join("info"))
            .expect("info")
            .map(|entry| entry.expect("entry").file_name())
            .collect();
        assert_eq!(names, ["exclude"]);
    }

    #[test]
    fn a_symlink_is_read_and_never_written() {
        let (temp, git_dir) = repository();
        let outside = temp.path().join("outside");
        fs::create_dir(&outside).expect("folder");
        let target = outside.join("exclude");
        fs::write(&target, "old\n").expect("target");

        let info = git_dir.join("info");
        fs::create_dir(&info).expect("info");
        symlink(&target, info.join("exclude")).expect("link");
        assert!(add_info_exclude_line(&git_dir, LINE).is_err());
        assert_eq!(fs::read(&target).expect("target"), b"old\n");

        fs::remove_dir_all(&info).expect("remove");
        symlink(&outside, &info).expect("link");
        assert!(add_info_exclude_line(&git_dir, LINE).is_err());
        assert_eq!(fs::read(&target).expect("target"), b"old\n");

        // A link to a missing file isn't followed to create it.
        fs::remove_file(&info).expect("remove");
        fs::create_dir(&info).expect("info");
        symlink(outside.join("new"), info.join("exclude")).expect("link");
        assert!(add_info_exclude_line(&git_dir, LINE).is_err());
        assert!(!outside.join("new").exists());

        // Git follows the link, so a line in its target counts.
        fs::remove_file(info.join("exclude")).expect("remove");
        fs::write(&target, ".cache/\n").expect("target");
        symlink(&target, info.join("exclude")).expect("link");
        assert!(has_info_exclude_line(&git_dir, LINE).expect("read"));
        add_when_free(&git_dir, LINE);
        assert_eq!(fs::read(&target).expect("target"), b".cache/\n");
    }

    #[test]
    fn something_else_at_the_path_is_refused_without_waiting() {
        let (_temp, git_dir) = repository();
        let path = exclude(&git_dir, b"");
        fs::remove_file(&path).expect("remove");
        let made = Command::new("mkfifo").arg(&path).status().expect("mkfifo");
        assert!(made.success());
        assert!(!has_info_exclude_line(&git_dir, LINE).expect("read"));
        assert!(add_info_exclude_line(&git_dir, LINE).is_err());

        fs::remove_file(&path).expect("remove");
        fs::create_dir(&path).expect("folder");
        assert!(!has_info_exclude_line(&git_dir, LINE).expect("read"));
        assert!(add_info_exclude_line(&git_dir, LINE).is_err());
    }

    /// A file size limit cuts the write short, as a full disk can.
    #[test]
    fn a_write_that_is_cut_short_leaves_the_file_as_it_was() {
        const NAME: &str = "unix::a_write_that_is_cut_short_leaves_the_file_as_it_was";
        if let Some(git_dir) = std::env::var_os("LIMITED_WRITER") {
            assert!(add_info_exclude_line(Path::new(&git_dir), LINE).is_err());
            return;
        }
        // The limit is 512 bytes, so 4 bytes fit after the first text. After the
        // second only the CR does, which would change the last rule to `old\r`.
        let short = [b"#".repeat(503), b"\nold\n".to_vec()].concat();
        let crlf = [b"#".repeat(506), b"\r\nold".to_vec()].concat();
        for before in [short, crlf] {
            let (_temp, git_dir) = repository();
            let path = exclude(&git_dir, &before);
            let output = Command::new("sh")
                .args([
                    "-c",
                    "trap '' XFSZ; ulimit -f 1; exec \"$0\" --exact \"$1\"",
                ])
                .arg(std::env::current_exe().expect("this program"))
                .arg(NAME)
                .env("LIMITED_WRITER", &git_dir)
                .output()
                .expect("run the limited writer");
            assert!(output.status.success(), "{output:?}");
            let text = String::from_utf8_lossy(&output.stdout);
            assert!(text.contains("1 passed"), "{text}");
            assert_eq!(fs::read(&path).expect("exclude"), before);
            add_when_free(&git_dir, LINE);
            assert!(has_info_exclude_line(&git_dir, LINE).expect("read"));
        }
    }

    #[test]
    fn a_read_only_file_with_the_line_is_enough() {
        let (_temp, git_dir) = repository();
        let path = exclude(&git_dir, b".cache/\n");
        fs::set_permissions(&path, fs::Permissions::from_mode(0o444)).expect("mode");
        add_when_free(&git_dir, LINE);
        assert_eq!(fs::read(&path).expect("exclude"), b".cache/\n");
    }
}
