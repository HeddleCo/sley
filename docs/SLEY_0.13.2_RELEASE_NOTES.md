# Sley 0.13.2 release notes

## File-backed pack reads (#288)

`sley-odb` uses bounded file-backed windows for object and header lookups
in installed packs, including lookups through alternate stores and
multi-pack indexes. An installed-object walk can keep its database open
without retaining a whole-pack mapping or heap buffer for those lookups.
Reads bind index offsets to the pack generation they describe, so a
concurrent Git repack can replace a pack while an object walk is in progress.
Pack and index formats remain compatible with existing repositories.
