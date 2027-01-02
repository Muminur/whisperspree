# Vendored: tinyasr

| | |
|---|---|
| Upstream | https://github.com/dkaraush/tinyasr |
| Commit | `c2e03f26442ab2e4b9e14c3919a85eede2f86d84` (library API version 10) |
| Vendored on | 2026-12-29 |
| Licence | Apache-2.0 (see `LICENSE`) |
| Changes | none: the 25 upstream files are unmodified |

## What is here

The crate's own package set (`include = ["src/**", "include/**", "Cargo.toml",
"README.md", "LICENSE"]`): 25 files, 788,873 bytes. `VENDORED.md` and
`.gitattributes` are the only files added; `.gitattributes` (`* -text`) keeps git
from rewriting line endings so the committed bytes equal upstream's.

The app uses it as a path dependency (`src-tauri/Cargo.toml`). It has no
dependencies of its own and needs Rust 1.85 or newer (edition 2024).

## How it was verified

Each file was hashed with SHA-256 against a manifest taken from the upstream
commit, after copying and again from the git index (`git show :<path> |
sha256sum`), with all 25 matching. To re-check, compare this directory with a
checkout of the commit above:

```sh
git clone https://github.com/dkaraush/tinyasr && cd tinyasr
git checkout c2e03f26442ab2e4b9e14c3919a85eede2f86d84
diff -r --exclude=VENDORED.md --exclude=.gitattributes --exclude=.git \
  . <whisperspree>/src-tauri/vendor/tinyasr   # only upstream files outside the package set differ
```

## Do not substitute the crates.io release

`tinyasr 0.1.0` on crates.io is a different build: GPL-3.0 and an older API. It
must not replace this directory. Update only by vendoring a reviewed upstream
commit whose licence is still Apache-2.0, and record the new commit here.

## Rules

- Do not edit these sources, not even to silence the one `dead_code` warning
  (`src/model.rs`); cargo does not show warnings of a dependency, and clippy and
  rustfmt of the app do not touch it.
- The library reads these environment variables: `TINYASR_KERNEL`,
  `TINYASR_INT8`, `TINYASR_X86`, `TINYASR_INT_X86`, `INT8_DOT`, `TINYASR_NOTRIM`,
  `TINYASR_LAG`, `MAX_SYMBOLS`. The app sets none of them.
