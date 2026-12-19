# Sley 0.14.2 release notes

0.14.2 is a compatible patch release for the 0.14 series. It includes two
fixes to the wildmatch port:
[the `[:space:]` class](https://github.com/HeddleCo/sley/pull/322) and
[escaped characters under ignorecase](https://github.com/HeddleCo/sley/pull/324).
Public APIs and on-disk formats are unchanged.

Both fixes are in `sley_pathspec::wildmatch`. They reach every caller of that
function, which includes ignore and pathspec matching and the CLI's ref and
path filters.

## `[:space:]` class

- `[[:space:]]` now matches tab, newline, carriage return and space only,
  the same bytes as git's `sane_ctype` table. It used
  `u8::is_ascii_whitespace`, which also matches form feed (0x0c), so a
  pattern such as `[[:space:]]sp` matched a name that git does not match.
- A new test copies git's `ctype.c` table byte for byte. It checks every POSIX
  class, positive and negated, against every byte from 1 to 255, with and
  without `WM_CASEFOLD`. git 2.55 `check-ignore` gives the same result as
  the fixed port for every class and every byte that can appear in a path.

## Escaped characters under ignorecase

- Under `WM_CASEFOLD` (`core.ignorecase=true`), a backslash-escaped pattern
  byte is now compared exactly as written, as git's `dowild` does. The port
  also case-folded the escaped byte, so `\B` or `/\Rakefile` matched `b`, `B`,
  `Rakefile` and `rakefile`. git matches none of them, because it lowers the
  text byte but not the escaped pattern byte.
- New tests run every t3070 row whose pattern contains a backslash in all four
  modes. They also run the same rows with escaped upper-case letters, with
  expected results taken from git 2.55.0's `test-tool wildmatch`.
