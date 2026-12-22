//! Relocate an embedded submodule repository before removing its checkout.
use super::*;
use sley_core::diagnostic;
use sley_submodule::SubmoduleConfigSet;

fn refuse(message: std::fmt::Arguments<'_>) -> GitError {
    diagnostic!(Stderr, true, "fatal: {message}");
    GitError::Rejected(sley_core::RejectionKind::Refused)
}

fn destination(git_dir: &Path, root: &Path, path: &str, name: Option<&str>) -> Result<PathBuf> {
    let name = name
        .filter(|name| {
            sley_submodule::check_submodule_name(name)
                && !Path::new(name).is_absolute()
                && Path::new(name)
                    .components()
                    .all(|c| matches!(c, std::path::Component::Normal(_)))
        })
        .ok_or_else(|| refuse(format_args!("could not lookup name for submodule '{path}'")))?;
    let modules = git_dir.join("modules");
    let dest = modules.join(name);
    let display = dest.strip_prefix(root).unwrap_or(&dest).display();
    check_destination(&dest, &modules, root, &dest)?;
    let parent = dest
        .parent()
        .ok_or_else(|| GitError::InvalidPath(name.into()))?;
    fs::create_dir_all(parent)
        .map_err(|_| refuse(format_args!("could not create directory '{display}'")))?;
    // Git follows destination symlinks and uses the resolved location both for
    // rename and for the relative paths in the gitfile and core.worktree.
    let real = match fs::canonicalize(&dest) {
        Ok(real) => real,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            let leaf = if dest.is_symlink() {
                parent.join(fs::read_link(&dest)?)
            } else {
                dest.clone()
            };
            let parent = leaf
                .parent()
                .ok_or_else(|| GitError::InvalidPath(name.into()))?;
            fs::canonicalize(parent)?.join(
                leaf.file_name()
                    .ok_or_else(|| GitError::InvalidPath(name.into()))?,
            )
        }
        Err(e) => return Err(e.into()),
    };
    // A symlink can also point below another submodule's Git directory,
    // hiding that ancestor from the lexical check.
    let real_modules = fs::canonicalize(&modules)?;
    if real != dest && real.starts_with(&real_modules) {
        check_destination(&real, &real_modules, root, &dest)?;
    }
    Ok(real)
}

fn check_destination(dest: &Path, modules: &Path, root: &Path, requested: &Path) -> Result<()> {
    let display = requested.strip_prefix(root).unwrap_or(requested).display();
    for ancestor in dest.ancestors().skip(1).take_while(|p| *p != modules) {
        if is_git_dir(ancestor) {
            let parent = ancestor.strip_prefix(root).unwrap_or(ancestor).display();
            diagnostic!(
                Stderr,
                true,
                "error: submodule git dir '{display}' is inside git dir '{parent}'"
            );
            diagnostic!(
                Stderr,
                true,
                "hint: enabling extensions.submodulePathConfig might fix the following error, if it's not already enabled."
            );
            return Err(refuse(format_args!(
                "refusing to create/use '{display}' in another submodule's  git dir."
            )));
        }
    }
    Ok(())
}

/// Absorb a gitlink and its indexed children. A missing mapping is fatal only
/// when a directory needs moving or a stale gitfile needs reconnecting.
pub fn absorb_git_dir_into_superproject(
    git_dir: &Path,
    root: &Path,
    path: &str,
    name: Option<&str>,
    super_prefix: &str,
    quiet: bool,
) -> Result<()> {
    let sub = root.join(path);
    if sley_submodule::submodule_path_has_symlink_parent(root, Path::new(path))? || sub.is_symlink()
    {
        diagnostic!(
            Stderr,
            true,
            "error: expected submodule path '{path}' not to be a symbolic link"
        );
        return Err(GitError::Rejected(sley_core::RejectionKind::Refused));
    }
    let dot = sub.join(".git");
    let metadata = match fs::symlink_metadata(&dot) {
        Ok(meta) => meta,
        Err(e)
            if matches!(
                e.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
            ) =>
        {
            return Ok(());
        }
        Err(e) => return Err(e.into()),
    };
    let display = format!("{super_prefix}{path}");
    let sub = fs::canonicalize(sub)?;
    let mut reconnect = false;
    let child_dir = if metadata.is_dir() {
        let from = fs::canonicalize(&dot)?;
        let common = fs::canonicalize(sley_formats::common_git_dir_for_git_dir(git_dir)?)?;
        if from.starts_with(common) {
            from
        } else {
            if !admin::WorktreeAdminSnapshot::scan(&from)?
                .linked()
                .is_empty()
            {
                return Err(refuse(format_args!(
                    "relocate_gitdir for submodule '{path}' with more than one worktree not supported"
                )));
            }
            let to = destination(git_dir, root, path, name)?;
            if !quiet {
                diagnostic!(Stderr, true, "Migrating git directory of '{display}' from");
                diagnostic!(Stderr, true, "'{}' to", from.display());
                diagnostic!(Stderr, true, "'{}'", to.display());
            }
            if from == to {
                return Err(refuse(format_args!(
                    "could not open '{path}/.git' for writing: Is a directory"
                )));
            }
            // One rename, never a copy/delete fallback (including on EXDEV).
            fs::rename(&from, &to).map_err(|err| {
                let message = err.to_string();
                let reason = message.split(" (os error ").next().unwrap_or(&message);
                refuse(format_args!(
                    "could not migrate git directory from '{}' to '{}': {reason}",
                    from.display(),
                    to.display()
                ))
            })?;
            reconnect = true;
            to
        }
    } else if metadata.is_file() {
        if let Some(target) = read_gitdir_link(&dot)?.filter(|target| is_git_dir(target)) {
            fs::canonicalize(target)?
        } else {
            reconnect = true;
            destination(git_dir, root, path, name)?
        }
    } else {
        return Ok(());
    };
    if reconnect {
        apply_moved_gitlink_gitdirs(&[GitlinkGitdirMove {
            git_dir: child_dir.clone(),
            destination_root: sub.clone(),
        }])?;
    }
    absorb_children(&child_dir, &sub, &display, quiet)
        .map_err(|_| refuse(format_args!("could not recurse into submodule '{display}'")))
}

fn absorb_children(git_dir: &Path, root: &Path, display: &str, quiet: bool) -> Result<()> {
    // Read this repository's own index, independent of the parent's GIT_INDEX_FILE.
    let index = git_dir.join("index");
    if !index.try_exists()? {
        return Ok(());
    }
    let format = sley_config::read_repo_config_file_only(git_dir)?.repository_object_format()?;
    let index = sley_index::read_index_file_expanded(&index, git_dir, format)?;
    let mut seen = BTreeSet::new();
    let modules = load_superproject_submodules(root);
    for entry in &index.entries {
        if !sley_index::is_gitlink(entry.mode) || !seen.insert(entry.path.as_bytes()) {
            continue;
        }
        let path = std::str::from_utf8(entry.path.as_bytes())
            .map_err(|e| GitError::InvalidPath(e.to_string()))?;
        let name = modules
            .as_ref()
            .and_then(|set| set.from_path(path))
            .map(|sm| sm.name.as_str());
        absorb_git_dir_into_superproject(git_dir, root, path, name, &format!("{display}/"), quiet)?;
    }
    Ok(())
}

pub(crate) fn rm_absorb_gitlinks(
    git_dir: &Path,
    root: &Path,
    paths: &[Vec<u8>],
    db: &FileObjectDatabase,
    fallback: Option<&ObjectId>,
) -> Result<()> {
    // An absent worktree file may still have an index or HEAD mapping.
    let config = match fs::read(root.join(".gitmodules")) {
        Ok(bytes) => GitConfig::parse(&bytes)?,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => match fallback {
            Some(oid) => GitConfig::parse(&db.read_object(oid)?.body)?,
            None => GitConfig::default(),
        },
        Err(err) => return Err(err.into()),
    };
    let modules = SubmoduleConfigSet::parse(&config);
    // Git warns once per variable, not once per section.
    for section in &config.sections {
        if section.name == "submodule"
            && let Some(name) = &section.subsection
            && !sley_submodule::check_submodule_name(name)
        {
            for _ in &section.entries {
                diagnostic!(
                    Stderr,
                    true,
                    "warning: ignoring suspicious submodule name: {name}"
                );
            }
        }
    }
    for path in paths {
        let path = std::str::from_utf8(path).map_err(|e| GitError::InvalidPath(e.to_string()))?;
        let name = modules.from_path(path).map(|sm| sm.name.as_str());
        absorb_git_dir_into_superproject(git_dir, root, path, name, "", false)?;
    }
    Ok(())
}

/// Remove a recursive checkout using its pre-transition .gitmodules mapping.
pub fn remove_submodule_worktree(
    original_cwd: Option<&std::path::Path>,
    worktree_root: &Path,
    git_dir: &Path,
    path: &[u8],
    modules: Option<&SubmoduleConfigSet>,
    config: &GitConfig,
) -> Result<()> {
    if safe_worktree_path(worktree_root, path).is_none() {
        return Ok(());
    }
    clear_submodule_worktree(original_cwd, worktree_root, git_dir, path, modules, config)?;
    remove_worktree_path(original_cwd, worktree_root, path)
}

/// Clear the tracked contents of an active submodule. Hard reset already
/// removes the directory in its normal pass over deleted index paths.
pub fn clear_submodule_worktree(
    original_cwd: Option<&Path>,
    worktree_root: &Path,
    git_dir: &Path,
    path: &[u8],
    modules: Option<&SubmoduleConfigSet>,
    config: &GitConfig,
) -> Result<()> {
    let Some(sub_root) = safe_worktree_path(worktree_root, path) else {
        return Ok(());
    };
    let path_str = String::from_utf8_lossy(path);
    let Some(sm) = modules.and_then(|set| set.from_path(&path_str)) else {
        return Ok(());
    };
    if !crate::unpack_worktree::is_submodule_active(config, &sm.name, &path_str) {
        return Ok(());
    }
    absorb_git_dir_into_superproject(git_dir, worktree_root, &path_str, Some(&sm.name), "", false)?;
    if let Some(dir) = sley_diff_merge::gitlink_git_dir(&sub_root) {
        // A relative gitfile stops resolving once we remove the checkout.
        let dir = fs::canonicalize(dir)?;
        clear_tracked_checkout(original_cwd, &sub_root, &dir)?;
    }
    Ok(())
}

// The recursive unpack transition is a read-tree to the empty tree. Leave
// untracked files and inactive children alone, including their repositories.
fn clear_tracked_checkout(original_cwd: Option<&Path>, root: &Path, git_dir: &Path) -> Result<()> {
    let format = sley_config::read_repo_config_file_only(git_dir)?.repository_object_format()?;
    // Resolve activation afresh in this repository. The effective reader includes
    // command overrides, without inheriting the parent's local config.
    let config = sley_config::read_effective_worktree_config(git_dir, None)?;
    let modules = load_superproject_submodules(root);
    let index_path = git_dir.join("index");
    if index_path.try_exists()? {
        let mut lock = sley_core::atomic::LockFile::acquire(&index_path)?;
        let index = sley_index::read_index_file_expanded(&index_path, git_dir, format)?;
        for entry in &index.entries {
            let path = entry.path.as_bytes();
            if sley_index::is_gitlink(entry.mode) {
                remove_submodule_worktree(
                    original_cwd,
                    root,
                    git_dir,
                    path,
                    modules.as_ref(),
                    &config,
                )?;
            } else {
                remove_worktree_path(original_cwd, root, path)?;
            }
        }
        lock.write_all(&empty_index().write(format)?)?;
        lock.persist()?;
    }
    set_gitlink_worktree(git_dir, None)?;
    fs::remove_file(root.join(".git"))?;
    Ok(())
}
