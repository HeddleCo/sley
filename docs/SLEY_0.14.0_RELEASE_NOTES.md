# Sley 0.14.0 release notes

0.14.0 is a breaking release. On 0.x the minor version is the compatibility
boundary, so this bump is semver-major in effect.

## Breaking changes

- `sley_core::ResourceLimitKind` is now `#[non_exhaustive]`. Downstream
  exhaustive matches need a wildcard arm.
- `ResourceLimitKind` gains `ResolveObjects`, `ResolveObjectBytes`,
  `ResolveTotalDecoded`, `ResolveInFlight` and `ResolveOps`. Handle these
  variants explicitly if your application reports pack resolution limits by kind.

## Bounded pack resolution (#268)

- `sley_pack::resolve_pack` and `resolve_pack_with_metrics` resolve objects
  from a self-contained pack and hand them to a visitor. They support both
  OFS and REF deltas.
- `ResolveLimits` bounds object count and size, delta depth, total decoded
  bytes, in-flight workspace and resolution operations. Resolution stops
  cooperatively on cancellation.
- An explicit finite resolve limit selects bounded resolution. An unresolved
  REF delta returns `ResolveError::ExternalBaseUnsupported` with the base
  object ID that witnessed the refusal. Complete thin packs before passing
  them to bounded resolution. Legacy trusted index and parsing paths still
  support caller-supplied external bases.

## Thin-pack fetch (#302, #305)

- Local fetch over a path or `file://` completes thin packs before installing
  them. It offers the writer only thin bases that the receiver actually stores.
- Protocol v2 network fetch and range bundles use the same completion path
  when indexing encounters an external REF delta base. Range bundles validate
  prerequisites first. Completion reads bases without replacement refs and
  installs a self-contained pack. If a required base is missing, installation
  fails and cleans up the input spool.

## Stock Git interoperability (#263, #264)

- Receive-pack accepts the spaces stock Git sends in capability lists and
  reads through the pack trailer so it can report status while the connection
  stays open. CI exercises mixed Sley and stock Git 2.56.0 pairs.
- Split commit-graph layers write corrected-date offsets based on the
  generations Git reads from their bases. `sley add -N` writes the empty blob
  before recording the intent-to-add entry.
- Protocol v0 upload-pack advertises shallow support, peels annotated tags,
  and advertises filtering when enabled. Smart HTTP v0 stateless requests
  skip the advertisement during the RPC.
- Protocol v2 accepts capability lines before `command=bundle-uri`, omits
  empty bundle config values, and rejects a valueless `promisor-remote`.
- The SSH client can request an advertised filter, fetch missing checkout
  blobs, and look up missing promisor objects for `cat-file -s`, `-t` and
  `-e`. Custom upload-pack commands work with `ls-remote --upload-pack`
  and `clone -u` on `file://` URLs.

## Dependency refresh (#270, #276)

- Restored stable Rust 1.100 CI and updated `rustls-webpki`, `webpki-root-certs`,
  `webpki-roots` and `rustix` for audit findings.
- Refreshed dependencies, including the move to `parking_lot` 0.13, and
  replaced deprecated timestamp calls with file-handle APIs. The minimum Rust
  version remains 1.98.

## Tests, benchmarks and lockfile fixes

- Ordered launcher copies and credential helper writes against subprocess
  launches in the tests to prevent `ETXTBSY` (#294, #296).
- Fixed a pipe deadlock in the batch `cat-file` benchmark and added a case
  spanning three packed alternate stores (#308).
- Replaced yanked `pin-project-lite` and Serde versions and updated
  `serde_json` to 1.0.157 for two advisories (#297, #314, #313).
