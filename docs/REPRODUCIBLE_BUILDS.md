# Reproducible builds

Status for 0.1.0: **the inputs are pinned and the build is deterministic
where we control it, but a byte-for-byte rebuild has not been demonstrated.**
This page says what is fixed, what is not, and how to compare a rebuild with a
release.

## What is pinned

| Input | How |
| --- | --- |
| Source | the release tag; the workflow builds the tagged commit only |
| Rust toolchain | `rust-toolchain.toml` |
| Rust dependencies | `Cargo.lock` (both workspaces), `--locked` everywhere, crates.io only (`cargo deny` sources check) |
| Frontend dependencies | `apps/desktop/bun.lock`, `bun install --frozen-lockfile` |
| Timestamps | `SOURCE_DATE_EPOCH` = commit time of the tag; used for `latest.json` `pub_date` |
| Paths | `RUSTFLAGS=--remap-path-prefix=$GITHUB_WORKSPACE=/build --remap-path-prefix=$HOME/.cargo=/cargo`, so panic messages and debug info carry no runner paths |
| Tarball | owner and group 0 (`root:wheel`), `COPYFILE_DISABLE=1` (no AppleDouble files). Entry order and mtimes still follow the build's file system, so the tarball's bytes differ between builds; compare the app inside it |
| Runner | `macos-26` GitHub-hosted image; Xcode, rustc, and bun versions are printed at the start of the build log |

## What is not reproducible, by design

- **Code signatures and notarization tickets.** The Developer ID signature
  includes a secure timestamp from Apple and the stapled ticket is issued per
  submission. Compare the code, not the signature (below).
- **The DMG.** `hdiutil` writes volume UUIDs and timestamps. Compare the app
  inside it.
- **The updater signature** (`.sig`) carries its own timestamp in the trusted
  comment.

## Not yet controlled

- The Xcode / macOS SDK version follows the runner image. A different SDK can
  change the linked binary. Pinning it with `xcode-select` to a fixed Xcode is
  a follow-up.
- `bun` itself is installed at a pinned version, but Vite's output has not
  been checked for byte stability across machines.
- SQLCipher's vendored OpenSSL is built by `openssl-src`'s build script, which
  calls the system C compiler.

## Comparing a rebuild with a release

```sh
git checkout v0.1.0
export SOURCE_DATE_EPOCH="$(git log -1 --format=%ct)"
export RUSTFLAGS="--remap-path-prefix=$PWD=/build --remap-path-prefix=$HOME/.cargo=/cargo"
cd apps/desktop && bun install --frozen-lockfile && bun run app:build -- --bundles app

# Strip signatures from copies of both apps, then compare the Mach-O code.
for app in mine.app release.app; do
  ditto "$app" "/tmp/cmp-$app"
  codesign --remove-signature "/tmp/cmp-$app/Contents/MacOS/aftersightd"
  codesign --remove-signature "/tmp/cmp-$app/Contents/MacOS/aftersight-desktop"
done
shasum -a 256 /tmp/cmp-*/Contents/MacOS/*
diff -r /tmp/cmp-mine.app/Contents/Resources /tmp/cmp-release.app/Contents/Resources
```

Equal hashes after stripping mean the release was built from the tagged source
with the locked dependencies. A difference is not proof of tampering (see "Not
yet controlled") but is worth a report; include both hashes and your Xcode
version.

The SBOMs attached to each release list every Rust and JavaScript component
and version that went into it.
