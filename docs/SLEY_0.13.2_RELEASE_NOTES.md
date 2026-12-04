# Sley 0.13.2 release notes

## File-backed pack reads (#288)

`sley-odb` reads installed pack payloads in bounded file-backed windows.
An object walk can keep its database open without retaining a whole-pack
mapping or heap buffer. Full reads and header lookups still use the same
repository lookup and delta resolution rules, including alternate stores
and multi-pack indexes. Pack and index formats remain compatible with
existing repositories.
