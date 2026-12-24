//! One more line in a repository's private exclude file, `info/exclude`.

use std::fs;
use std::io::{Error, ErrorKind, Read, Write};
use std::path::Path;

use sley_core::{GitError, Result};

/// Whether `info/exclude` has `line`. Symlinks are followed, as Git does.
///
/// This doesn't mean that the line is on disk; [`add_info_exclude_line`] makes
/// sure of that.
pub fn has_info_exclude_line(common_dir: &Path, line: &[u8]) -> Result<bool> {
    let path = common_dir.join("info/exclude");
    match fs::metadata(&path) {
        Ok(found) if found.is_file() => Ok(holds(&fs::read(path)?, line)),
        // Opening a FIFO would wait for its writer.
        Ok(_) => Ok(false),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error.into()),
    }
}

/// Append `line` to `info/exclude` unless it is there. On `Ok` it is on disk.
///
/// The user's file is never replaced. [`ErrorKind::WouldBlock`] means that
/// another process is working on the file, so retry. A symlinked `info` or `exclude`
/// can lead out of the repository and is never written to. `common_dir` is the
/// folder that all worktrees share, see [`crate::common_git_dir_for_git_dir`]:
/// Git doesn't read `info/exclude` in a linked worktree's own folder.
pub fn add_info_exclude_line(common_dir: &Path, line: &[u8]) -> Result<()> {
    let info = common_dir.join("info");
    let path = info.join("exclude");
    let there = has_info_exclude_line(common_dir, line)?;
    let mut options = fs::OpenOptions::new();
    // Windows syncs only a writable handle.
    options.read(true).append(!there || cfg!(windows));
    if !there {
        fs::metadata(common_dir)?;
        fs::create_dir_all(&info)?;
        if line.iter().any(|byte| b"\r\n".contains(byte))
            || !fs::symlink_metadata(&info)?.is_dir()
            || fs::symlink_metadata(&path).is_ok_and(|found| !found.is_file())
        {
            let why = format!("cannot add a line to {}", path.display());
            return Err(GitError::InvalidPath(why));
        }
    }
    let mut file = options.create(!there).open(&path)?;
    // NFS locks a file that is open only for reading only as shared.
    let shared = there.then(|| file.try_lock_shared());
    (shared.unwrap_or_else(|| file.try_lock())).map_err(Error::from)?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    if !holds(&bytes, line) {
        if there {
            // It was cut off again, see below.
            return Err(Error::from(ErrorKind::WouldBlock).into());
        }
        let crlf = bytes.windows(2).any(|pair| pair == b"\r\n");
        let end: &[u8] = if crlf { b"\r\n" } else { b"\n" };
        let ended = bytes.is_empty() || bytes.ends_with(b"\n");
        // Git drops a CR at the end of the file, but only one.
        let gap = if bytes.ends_with(b"\r") { b"\n" } else { end };
        let text = [if ended { b"" } else { gap }, line, end].concat();
        let written = file.write(&text)?;
        if written < text.len() {
            // A piece of a line is a rule too. Cut it off if it is still the end.
            if file.metadata()?.len() == (bytes.len() + written) as u64 {
                file.set_len(bytes.len() as u64)?;
            }
            return Err(Error::from(ErrorKind::WriteZero).into());
        }
    }
    file.sync_all()?;
    #[cfg(unix)]
    for directory in [&info, common_dir] {
        fs::File::open(directory)?.sync_all()?;
    }
    Ok(())
}

/// Git drops one CR before each line end.
fn holds(bytes: &[u8], line: &[u8]) -> bool {
    let mut lines = bytes.split(|byte| *byte == b'\n');
    lines.any(|found| found.strip_suffix(b"\r").unwrap_or(found) == line)
}
