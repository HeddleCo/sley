# Sley 0.13.2 release notes

## File-backed pack reads (#288)

`sley-odb` uses bounded file-backed windows for object and header lookups
in installed packs, including lookups through alternate stores and
multi-pack indexes. An installed-object walk can keep its database open
without retaining a whole-pack mapping or heap buffer for those lookups.
Each loaded pack keeps an open file descriptor with its index. Reads and
reuse copies continue on that descriptor if a concurrent Git repack replaces
or removes the pack. In-flight reads keep their descriptors across a store
refresh.

If a pack or its index cannot be opened, loading the pack store fails with a
typed `PackOpenError`. It identifies the pack and the file that could not be
opened, reports how many packs had loaded, preserves the operating system
error, and suggests running `git repack` to consolidate packs.
Loading also refuses a pack with a typed `PackOpenError` if its trailer checksum disagrees with its index, or, for a pack served only through a multi-pack index, with its filename.

Pack and index formats remain compatible with existing repositories.
