# Sley 0.14.1 release notes

0.14.1 is a compatible patch release for the 0.14 series. It includes
[bounded repository pack reads](https://github.com/HeddleCo/sley/pull/319).
The FileObjectDatabase API and on-disk formats are unchanged.

## Repository reads

- FileObjectDatabase reads pack payloads through bounded file windows.
  The mmap feature still applies to pack indexes and transfer reuse inputs.
- A database and its clones share up to eight idle pack readers across
  ordinary indexes and multi-pack indexes. Active reads keep their own
  handles until they finish. The idle limit does not cap concurrent reads.
- On reopening a pack, the reader checks the file length and trailer,
  plus device and inode on Unix, before reusing cached offsets. A changed
  generation follows the existing invalid-format recovery path.

## Pack decoder API

BoundedPackDecoder adds five methods for the primary source.
`read_entry_at` inflates a single entry and leaves delta resolution to the
caller. `read_header_at` resolves type and size using the caller's header
cache and REF resolver. `entry_delta_base`, `entry_end_at` and
`trailer_offset` expose entry and trailer metadata.

## Performance

The repository lookup measurements in #319 showed lower pack residency.
CLI batch and batch-check reads took longer in both measured steps, from
0.14.0 to the initial reader and from that reader to the final correction.
[Issue #309](https://github.com/HeddleCo/sley/issues/309) tracks CLI performance.
