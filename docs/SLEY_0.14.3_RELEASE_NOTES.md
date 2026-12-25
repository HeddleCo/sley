# Sley 0.14.3 release notes

**sley no longer sends your login to a different server when it's redirected.
Please update.** If your `Cargo.toml` pins an exact version, change it, keeping
the features you use:

```toml
sley = { version = "=0.14.3", default-features = false, features = ["remote"] }
```

Do the same for every other sley crate you list there. If you don't pin an exact
version, run `cargo update`. If you built the `sley` program from this
repository, fetch the repository and build it again.

**If you use your own `HttpClient`, updating isn't enough.** The protection is in
sley's built-in client. Your client must not send logins on to another server.

0.14.3 is a compatible patch release for the 0.14 series. It adds public
functions and changes or removes none. On-disk formats are unchanged.

## Redirects

- When a server redirects a request to another scheme, host or port, only
  headers that describe the request go along. Logins, cookies and all other
  headers stay behind, and so does the body of a request.
- A repository that has moved to a new address keeps working for clone, fetch
  and push. sley prints `warning: redirecting to …` and then talks to the new
  server directly. The address saved for the remote stays as it is.
- If the new server wants a login, `fetch`, `push` and `ls-remote` ask your
  credential helper, or you, for one for the new address. As before,
  `clone` doesn't ask when a server refuses its first request.
- If a redirect leads from `https` to unencrypted `http`, sley doesn't ask for
  or send a login after that, and it doesn't push.
- Error messages and `GIT_TRACE_CURL` no longer show logins. The trace shows
  the names of headers that may hold one, but not their values.
- Code with its own `HttpClient` keeps working. To support repositories that
  have moved, implement `HttpClient::get_discovery` and use
  `http_service_advertisements_with_target` or
  `http_discover_upload_pack_with_target`.

## Also in this release

- [#328](https://github.com/HeddleCo/sley/pull/328): removing a submodule's
  checkout no longer deletes its Git directory.
- [#330](https://github.com/HeddleCo/sley/pull/330): the new functions
  `add_info_exclude_line` and `has_info_exclude_line` add one line to
  `info/exclude`, or look for it, without replacing the file.
- [#331](https://github.com/HeddleCo/sley/pull/331): if a pack is renamed or
  removed during a repack, sley reads the pack list again and finds the objects
  in the new pack.
- [#332](https://github.com/HeddleCo/sley/pull/332): this repository now pins
  the Rust version its checks use. This doesn't change the published crates.
