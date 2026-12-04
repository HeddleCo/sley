//! Order executable fixture writes against subprocess launches in this test
//! binary. A fork can inherit a live write fd until exec, making the helper
//! fail to exec with ETXTBSY even after the writer in the parent closes it.

use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::sync::{PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard};

use sley_config::GitConfig;
use sley_core::Result;

use super::super::super::{credential_do_with_options, credential_fill_with_options};
use super::{GitCredential, HelperExecOptions};

static LAUNCH_LOCK: RwLock<()> = RwLock::new(());

pub(super) struct HelperWritePermit {
    _guard: RwLockWriteGuard<'static, ()>,
}

impl HelperWritePermit {
    pub(super) fn acquire() -> Self {
        Self {
            _guard: LAUNCH_LOCK.write().unwrap_or_else(PoisonError::into_inner),
        }
    }

    pub(super) fn write_helper(&self, directory: &Path, name: &str, body: &str) -> PathBuf {
        let helper = directory.join(format!("git-credential-{name}"));
        fs::write(&helper, format!("#!/bin/sh\n{body}\n")).expect("write helper");
        let mut permissions = fs::metadata(&helper)
            .expect("helper metadata")
            .permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(&helper, permissions).expect("make helper executable");
        helper
    }

    // The Linux mechanism test deliberately passes the write fd to a child.
    // These launches run under the exclusive permit, excluding siblings.
    #[cfg(target_os = "linux")]
    fn spawn_fd_holder(&self, writer: fs::File) -> std::io::Result<std::process::Child> {
        use std::process::{Command, Stdio};

        Command::new("/bin/sh")
            .args(["-c", "read line || :"])
            .stdin(Stdio::piped())
            .stdout(Stdio::from(writer))
            .spawn()
    }

    #[cfg(target_os = "linux")]
    fn helper_status(&self, helper: &Path) -> std::io::Result<std::process::ExitStatus> {
        std::process::Command::new(helper).status()
    }
}

/// The test entry points for production helper launches. The private field
/// makes acquisition mandatory for these methods, and no raw command escapes.
/// A new test that directly calls a spawning API could bypass this fence.
pub(super) struct LaunchPermit {
    _guard: RwLockReadGuard<'static, ()>,
}

impl LaunchPermit {
    pub(super) fn acquire() -> Self {
        Self {
            _guard: LAUNCH_LOCK.read().unwrap_or_else(PoisonError::into_inner),
        }
    }

    pub(super) fn fill(
        &self,
        config: &GitConfig,
        credential: &mut GitCredential,
        options: &HelperExecOptions,
    ) -> Result<()> {
        credential_fill_with_options(Some(config), None, credential, true, options)
    }

    pub(super) fn run(
        &self,
        credential: &mut GitCredential,
        helper: &str,
        operation: &str,
        want_output: bool,
        options: &HelperExecOptions,
    ) -> Result<()> {
        credential_do_with_options(credential, helper, operation, want_output, options)
    }
}

#[test]
fn helper_writes_and_launches_exclude_each_other() {
    use std::sync::TryLockError;

    let writer = HelperWritePermit::acquire();
    assert!(
        matches!(LAUNCH_LOCK.try_read(), Err(TryLockError::WouldBlock)),
        "a launch could acquire its guard while a helper write permit was held"
    );
    drop(writer);

    let launch = LaunchPermit::acquire();
    assert!(
        matches!(LAUNCH_LOCK.try_write(), Err(TryLockError::WouldBlock)),
        "a helper writer could acquire its guard while a launch permit was held"
    );
    drop(launch);
}

#[cfg(target_os = "linux")]
#[test]
fn helper_is_text_file_busy_while_another_process_holds_its_write_fd() -> std::io::Result<()> {
    use std::io;

    let temp = super::TempDir::new();
    let permit = HelperWritePermit::acquire();
    let helper = permit.write_helper(&temp.path, "held-fd", "exit 0");
    let writer = fs::OpenOptions::new().write(true).open(&helper)?;
    let mut holder = permit.spawn_fd_holder(writer)?;

    // The parent has closed its copy. The child's stdout still holds the fd
    // until we close its stdin and reap it, regardless of scheduling.
    let busy = permit.helper_status(&helper);
    drop(holder.stdin.take());
    assert!(holder.wait()?.success());

    let error = busy.expect_err("the helper must fail to exec while the child holds its write fd");
    assert_eq!(error.raw_os_error(), Some(26));
    assert_eq!(error.kind(), io::ErrorKind::ExecutableFileBusy);
    assert!(permit.helper_status(&helper)?.success());
    Ok(())
}
