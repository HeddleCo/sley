# Sley 0.13.1 release notes

## Reftable reference-transaction hooks (#278)

`sley-refs` now calls the `prepared` hook with the reftable stack locked
and the update staged. A hook veto discards the staged table and releases
the lock before calling `aborted`. A successful publish calls `committed`.
Empty reftable transactions report the same phases as Git.

- `sley-refs` reftable list locks now deny delete and rename by other processes while held on Windows.
