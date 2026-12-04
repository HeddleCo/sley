//! The one alternates-traversal policy (ruling c-7411775224).
//!
//! Every lookup that walks a store's alternates records their failures here:
//!
//! 1. A pack enumerated but gone at open (a concurrent repack) is skipped, as
//!    git does: it is not remembered. So is a store that reports the
//!    looked-up object itself missing. A dangling `.pack` link is present, so
//!    it is a failure under rule 2, not absence.
//! 2. Any other failure, such as a pack that cannot be bound to its index, is
//!    remembered (first error wins) and the walk continues.
//! 3. A later source that supplies the object wins. Otherwise the remembered
//!    error is returned, never a plain miss.
//! 4. The loose retry after the walk wins if it finds the object; its failure
//!    never replaces a remembered error.
//!
//! A write is the exception to rule 3: the object is written locally anyway,
//! with one warning naming the damaged alternate (`warn_and_write_locally`).
//!
//! Objects are still served only from packs bound to their index: this only
//! decides which failures stop a lookup.

use crate::FileObjectDatabase;
use crate::registry::PackOpenError;
use sley_core::{GitError, NotFoundKind, ObjectId, Result};
use std::io;
use std::path::{Path, PathBuf};

/// Failures seen while a lookup walks its alternates.
#[derive(Debug)]
pub(crate) struct AlternateErrors {
    oid: ObjectId,
    first: Option<GitError>,
    /// The alternate whose failure is `first`, when an alternate supplied it.
    /// Boxed so a lookup's stage stays small.
    failed_store: Option<Box<PathBuf>>,
}

impl AlternateErrors {
    /// Start a lookup of `oid` that may already have a failure from an
    /// earlier source.
    pub(crate) fn after(oid: ObjectId, first: Option<GitError>) -> Self {
        Self {
            oid,
            first,
            failed_store: None,
        }
    }

    /// Record a failure of the alternate at `store`.
    fn record_from(&mut self, store: &Path, error: GitError) {
        if self.first.is_none() && !self.is_absence(&error) {
            self.failed_store = Some(Box::new(store.to_path_buf()));
        }
        self.record(error);
    }

    /// Record one source's failure under rules 1 and 2.
    pub(crate) fn record(&mut self, error: GitError) {
        if !self.is_absence(&error) {
            self.first.get_or_insert(error);
        }
    }

    /// A source that does not hold the object rather than one that is
    /// damaged: it reports this object missing, or a pack listed in its
    /// directory was gone at open. A missing delta base is not absence.
    fn is_absence(&self, error: &GitError) -> bool {
        match error {
            GitError::NotFound(NotFoundKind::Object { oid, .. }) => *oid == self.oid,
            _ => pack_open_error(error)
                .is_some_and(|open| open.source.kind() == io::ErrorKind::NotFound),
        }
    }

    /// The lookup's outcome once every alternate missed and the loose store
    /// was re-probed (rules 3 and 4).
    pub(crate) fn conclude<T>(self, retry: Result<Option<T>>) -> Result<Option<T>> {
        match (retry, self.first) {
            (Ok(Some(found)), _) => Ok(Some(found)),
            (Ok(None), None) => Ok(None),
            (Err(error), None) | (_, Some(error)) => Err(error),
        }
    }

    /// End a write's search once no store holds the object: a damaged
    /// alternate cannot supply it, so the caller writes a local copy. Warns
    /// once, naming that alternate and the error kind.
    pub(crate) fn warn_and_write_locally(self) {
        let Some(error) = self.first else {
            return;
        };
        let store = self
            .failed_store
            .as_deref()
            .map_or_else(String::new, |store| printable_path(store));
        sley_core::diagnostic!(
            Stderr,
            true,
            "warning: alternate object store '{store}' failed ({}); writing the object locally",
            error_kind(&error)
        );
    }
}

/// The pack bind failure behind `error`, if it is one. This classifies every
/// pack failure: `NotFound` is a pack gone at open (absence), anything else a
/// pack that cannot be bound.
pub(crate) fn pack_open_error(error: &GitError) -> Option<&PackOpenError> {
    match error {
        GitError::Callback(callback) => callback.downcast_ref::<PackOpenError>(),
        _ => None,
    }
}

/// The I/O kind of `error` for a one-line diagnostic.
pub(crate) fn error_kind(error: &GitError) -> String {
    pack_open_error(error)
        .map(|open| open.source.kind())
        .or_else(|| error.io_kind())
        .map_or_else(|| "Other".to_owned(), |kind| format!("{kind:?}"))
}

/// `path` for a one-line diagnostic: control characters are escaped, so a
/// file name cannot split the record into several lines.
pub(crate) fn printable_path(path: &Path) -> String {
    let mut printable = String::new();
    for c in path.display().to_string().chars() {
        if c.is_control() {
            printable.extend(c.escape_default());
        } else {
            printable.push(c);
        }
    }
    printable
}

impl FileObjectDatabase {
    /// Walk the alternates in order with `probe` until one supplies the
    /// object, recording each failure in `errors`.
    pub(crate) fn search_alternates<T>(
        &self,
        errors: &mut AlternateErrors,
        mut probe: impl FnMut(&Self) -> Result<Option<T>>,
    ) -> Option<T> {
        for alternate in self.alternate_stores() {
            match probe(alternate) {
                Ok(Some(found)) => return Some(found),
                Ok(None) => {}
                Err(error) => errors.record_from(&alternate.objects_dir, error),
            }
        }
        None
    }

    /// A whole lookup's alternate stage: walk the alternates with `probe`,
    /// then run the loose `retry` and conclude under the policy.
    pub(crate) fn find_in_alternates<T>(
        &self,
        oid: &ObjectId,
        probe: impl FnMut(&Self) -> Result<Option<T>>,
        retry: impl FnOnce() -> Result<Option<T>>,
    ) -> Result<Option<T>> {
        let mut errors = AlternateErrors::after(*oid, None);
        if let Some(found) = self.search_alternates(&mut errors, probe) {
            return Ok(Some(found));
        }
        errors.conclude(retry())
    }
}
