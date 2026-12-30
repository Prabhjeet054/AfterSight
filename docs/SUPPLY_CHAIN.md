# Supply chain

What gates a release, what ships with it, and what is still taken on trust.
Decision record: [ADR 0020](adr/0020-release-signing-and-updates.md).

## Gates

All run in CI's `security` job (`.github/workflows/ci.yml`) on every push and
pull request, and the release workflow runs that whole workflow first, so a
release cannot be built past a failing gate.

| Tool | Checks | Config |
| --- | --- | --- |
| `cargo deny check` (root and `apps/desktop/src-tauri`) | advisories, licenses (allow-list), banned crates, sources (crates.io only, no git deps) | `deny.toml`, `apps/desktop/src-tauri/deny.toml` |
| `cargo audit` (both lockfiles) | RustSec advisories; fails on a vulnerability, warns on unmaintained/yanked | defaults |
| `cargo vet --locked` | every crate in the root workspace is audited by us or an imported auditor, or explicitly exempted | `supply-chain/` |
| `bun install --frozen-lockfile` | the frontend installs exactly the locked versions | `apps/desktop/bun.lock` |
| `gitleaks` (checksum-verified download) | no secret committed | CI |

Not yet gated: JavaScript advisories (`bun audit` or `osv-scanner` on
`bun.lock`). The frontend's 52 production packages are listed in its SBOM;
adding an advisory gate is a follow-up.

State on 2026-12-11: `cargo deny` clean for both workspaces (duplicate-version
warnings only, in the desktop tree). `cargo audit`: no vulnerabilities; two
allowed "unmaintained" warnings, RUSTSEC-2026-0441 `pin-utils` (through axum)
and RUSTSEC-2026-0543 `chrono` (through tauri), neither reachable with
untrusted input in our use.

## cargo vet

Imported audit sets: Bytecode Alliance, Embark Studios, Google, ISRG, Mozilla,
ZcashFoundation (`supply-chain/config.toml`). Exemptions fell from 346 to 239
after the imports.

```
Vetting Succeeded (112 fully audited, 4 partially audited, 301 exempted)
```

Phase 1 Prompt 04 (`aftersight-models`) added the HTTPS download stack:
`reqwest`, `h2`, `hyper-rustls`, `tokio-rustls`, `rustls`, `rustls-webpki`,
`rustls-pki-types`, `rustls-platform-verifier`, `ring`, `url`/`idna` and the
ICU4X crates under it, `ed25519-dalek` 3 and `curve25519-dalek` 5, plus
Windows, Android (`jni`), and Wasm crates that are in the lockfile but never
built for macOS. The audit imports were refreshed first (unvetted fell from 76
to 66); the rest are exempted. Why they are not audited now: `ring` and
`rustls` are each tens of thousands of lines and are among the most reviewed
crates in the ecosystem; the manifest's integrity does not rest on TLS (every
file is checked against a SHA-256 in an Ed25519-signed manifest) and
`ed25519-dalek` is the one crate here whose bug would weaken that. It is first
in the backlog below.

The model tests added `aftersight-models-testkit` (a dev-dependency only) with
`rcgen` and its x509/`time` dependencies, plus `trybuild` for compile-fail
tests. The testkit has `[policy] criteria = "safe-to-run"`, so those crates
are exempted as `safe-to-run`, never `safe-to-deploy`: none of them is built
into a shipped binary.

```
Vetting Succeeded (119 fully audited, 4 partially audited, 317 exempted)
```

Phase 1 Prompt 05 (`aftersight-audio`) added `rubato` 5 (resampling) and its
`audioadapter*`, `audio-codec-algorithms`, and `windowfunctions` crates, all
shipped, so exempted as `safe-to-deploy`. `autocfg` and `num-integer` moved
from `safe-to-run` to `safe-to-deploy` because rubato now ships them. Pure
DSP code with no I/O; it runs on the capture thread, never in the OS callback.

```
Vetting Succeeded (120 fully audited, 4 partially audited, 323 exempted)
```

Phase 1 Prompt 06 (`aftersight-audio-macos`, microphone) added
`objc2-audio-toolbox`, `objc2-core-audio`, and `objc2-core-audio-types`,
exempted as `safe-to-deploy`, and `objc2-av-foundation`, which an imported
audit already covers. All four are generated bindings from the `objc2`
project the screen backend already ships; no build scripts. The choice over
cpal and `coreaudio-sys` is [ADR 0029](adr/0029-microphone-capture-via-auhal.md).

Phase 1 Prompt 07 (system audio) added no crates: only more features of
`objc2-core-audio` (`objc2`, `objc2-foundation`), `objc2-core-foundation`
(`CFArray`, `CFDictionary`, `CFNumber`), and `objc2-foundation` (`NSArray`,
`NSProcessInfo`, `NSValue`). See
[ADR 0030](adr/0030-system-audio-via-process-taps.md).

```
Vetting Succeeded (121 fully audited, 4 partially audited, 326 exempted)
```

Phase 1 Prompt 08 (VAD and audio persistence) added two native libraries,
both behind safe Rust wrappers ([ADR 0031](adr/0031-vad-runtime-and-opus-storage.md)):

- **ONNX Runtime**: `ort` and `ort-sys` 2.0.0-rc.15, pinned with `=` because
  they are release candidates, plus `ndarray`, `matrixmultiply`, `num-complex`
  and `rawpointer`. These are shipped and exempted as `safe-to-deploy`.
  - The build script of `ort-sys` downloads pyke's static build of ONNX
    Runtime 1.31.0 from `cdn.pyke.io`. Its URL and SHA-256 are pinned in the
    crate's `dist.tsv`. These are pyke's binaries, not Microsoft's.
  - The downloader is build-only: `ureq`, `ureq-proto`, `native-tls`,
    `openssl` (Linux only), `lzma-rust2`, `hmac-sha256`, `der`,
    `pem-rfc7468`, `base64ct`, `utf8-zero` and `tempfile`. It is exempted
    too, because it runs on the build machine.
  - `webpki-root-certs`, Mozilla's CA bundle under CDLA-Permissive-2.0, comes
    in through `ureq`. It is allowed for that crate alone in `deny.toml`.
- **libopus**: `opus` 0.4 and `opusic-sys` 0.7, which bundles the libopus
  source and builds it with `cmake` (also exempted). Builds therefore need
  `cmake`; CI checks for it.
- **Ogg**: `ogg` 0.9, pure Rust, plus `byteorder`.

In the audit backlog, `ort-sys`'s build script (what it downloads and how it
verifies it) comes right after `ed25519-dalek`.

```
Vetting Succeeded (122 fully audited, 5 partially audited, 348 exempted)
```

Testing Prompt 08 added `notify` 8 with `notify-types`, plus `kqueue`,
`kqueue-sys`, `inotify` and `inotify-sys`, the backends for other platforms.
`notify` is a dev-dependency of `aftersight-audio`: it watches `data_dir`
during the storage tests. These crates are exempted as `safe-to-run` only;
none of them is built into a shipped binary.

```
Vetting Succeeded (122 fully audited, 5 partially audited, 354 exempted)
```

Phase 1 Prompt 09 (speech to text) added whisper.cpp:

- `whisper-rs` =0.16.0 and `whisper-rs-sys` 0.15.0, the safe bindings and the build of whisper.cpp and ggml from the source bundled in `whisper-rs-sys` (MIT). CMake builds it, as for libopus. The `metal` feature is enabled on macOS only; the Metal shader library is embedded in the binary.
- `.cargo/config.toml` sets `GGML_NATIVE=OFF` and `GGML_CCACHE=OFF`. ggml otherwise compiles with `-mcpu=native`, so a release built on a newer chip could crash with an illegal instruction on an M1, and a local compiler cache would leak into builds.
- The bindings are published under the Unlicense, a public-domain dedication. `deny.toml` allows it for these two crates only.
- Build-time only: `bindgen` regenerates the bindings with libclang at build time (`clang-sys`, `libloading`, `prettyplease`, `cexpr`, `minimal-lexical`, `itertools`, `rustc-hash`, `glob`, `either`), and `fs_extra` copies the source tree. `glob` and `either` were already exempted as `safe-to-run` and are now `safe-to-deploy`.

Parakeet needs nothing new: it runs on the ONNX Runtime added by Prompt 08.

```
Vetting Succeeded (123 fully audited, 6 partially audited, 362 exempted)
```

Coverage of the dependency trees that matter most (crates reachable from each;
some overlap):

| Scope | Crates | Audited (own or imported) | Exempted |
| --- | --- | --- | --- |
| crypto: `aftersight-crypto`, `aftersight-secrets`, `aftersight-db` (SQLCipher) | 65 | 19 | 46 |
| capture: `aftersight-capture`, `aftersight-capture-macos` | 109 | 31 | 78 |
| api: `aftersight-api`, `aftersight-daemon` | 146 | 38 | 108 |

**Exempted is not audited.** The core crypto crates are still exempted:
`chacha20poly1305`, `chacha20`, `poly1305`, `aead`, `hkdf`, `zeroize`,
`getrandom`, `rand`, `digest`, `security-framework-sys`, `rusqlite`,
`libsqlite3-sys` (SQLCipher), `openssl-sys`. The RustCrypto crates are widely
reviewed and the versions are pinned, but nobody in this project has read them.

### Audit backlog, in order

Small diffs against versions an imported auditor already certified come first,
then full inspections of the crypto and capture core:

0. Inspect: `ed25519-dalek` 3.0.0 and the `curve25519-dalek` 5.1.0 verification path (`aftersight-models` manifest signatures).
0a. Inspect: `ort-sys` 2.0.0-rc.15 `build/download` (the pinned `dist.tsv`, the hash check, where the archive is unpacked) and `opusic-sys` 0.7's build script.
1. Diffs: `crypto-common` 0.1.6→0.1.7, `zeroize` 1.9.1→1.9.2, `rand` 0.9.4→0.9.5, `sha1`, `cpufeatures`.
2. Inspect (lines): `chacha20poly1305` 0.9.0 (1,185), `hkdf` 0.12.4 (1,410), `aead`, `poly1305`, `chacha20` (2,422).
3. Inspect: `security-framework-sys` (2,599), `objc2-screen-capture-kit` (2,998), `jpeg-encoder`.
4. Inspect: `axum-core`, `hyper-util`, `tower` (the local API surface).
5. `openssl-sys` (11,776; build glue for vendored OpenSSL used only by SQLCipher).
6. Inspect: `sqlite-vec` 0.1.9 `sqlite-vec.c` (about 10,000 lines of C, compiled into the capture database's process; Prompt 16).

Record each with `cargo vet certify <crate> <version>` (criteria
`safe-to-deploy`), which removes its exemption. `cargo vet suggest` prints the
current list (run it without `--locked`; with it, cargo-vet 0.10.4 panics).

A new dependency fails `cargo vet --locked` until it is audited or exempted; an
exemption added for a crypto, capture, or API crate needs a line in the pull
request saying why it cannot be audited now.

The desktop workspace (`apps/desktop/src-tauri`, about 500 crates, mostly Tauri
and WebKit bindings) is gated by deny and audit but not yet by vet.


Phase 1 Prompt 15 (`aftersight-embed`) added Hugging Face `tokenizers`
0.22.2 with no default features (no `onig` C regex, no `esaxx` C++ build,
no `hf-hub` network client, no progress bar; `fancy-regex` only), and its
pure-Rust dependencies: `fancy-regex`, `spm_precompiled`,
`unicode-normalization-alignments`, `unicode_categories`,
`unicode-segmentation`, `esaxx-rs` (its Rust suffix array; the C++ feature is
off), `monostate`, `compact_str`, `castaway`, `dary_heap`, `derive_builder`
and `darling` 0.20 (build-time macros), `macro_rules_attribute`, `paste`,
`itertools`, `rayon` (linked, never started: texts are tokenized one at a
time), `ahash`, `base64` 0.13, and `bit-set`/`bit-vec`. Imported audits cover
`itertools`, `static_assertions`, `base64`, `rayon-core`, `bit-set`,
`bit-vec`, `darling_macro`, `macro_rules_attribute`, `paste`, and
`unicode-segmentation`; the other 22 are exempted as `safe-to-deploy`, and
`ahash` moved from `safe-to-run` to `safe-to-deploy` because it now ships.
The tokenizer parses `tokenizer.json`, which comes only from a
`VerifiedModelPath` (threat T37). `tokenizers` is first in the audit backlog
among these. [ADR 0036](adr/0036-embedding-engine.md).

Phase 1 Prompt 16 added `sqlite-vec` 0.1.9, pinned exactly with `=0.1.9`. It
ships the C source of the `vec0` extension (`sqlite-vec.c`, about 10,000
lines). Its build script compiles that source with `cc` and `SQLITE_CORE`, so
it links against the bundled SQLCipher and loads nothing at run time. It has
no Rust dependencies. The source was read for file, network, process, and
dynamic-loading calls. The only one is `fopen` in `vec_npy_file`, which reads
a NumPy file from any path. `aftersight-db` replaces that function with one
that always fails right after registration (`vec_ext.rs`, tested). It is
exempted as `safe-to-deploy`, and is next in the audit backlog after
`tokenizers`. Why this version: [ADR
0024](adr/0024-vector-index-in-sqlcipher.md#implementation-prompt-16).

```
Vetting Succeeded (129 fully audited, 9 partially audited, 383 exempted)
```

Phase 2 Prompts 05–09 (Windows and Linux platform and capture) added the
platform crates, all exempted as `safe-to-deploy` with `cargo vet regenerate
exemptions` after the audit imports were refreshed:

- **Windows** ([ADR 0042](adr/0042-windows-keystore.md) onward): the `windows`
  0.6x family (`windows-core`, `-implement`, `-interface`, `-result`,
  `-strings`, `-collections`, `-future`, `-numerics`, `-threading`, `-time`,
  `-reference`, `-link`, `-sys`). These are Microsoft's generated bindings.
- **Linux secrets and D-Bus** ([ADR 0043](adr/0043-linux-keystore-and-passphrase-mode.md)): `oo7`
  and its crypto (`aes`, `cbc`, `cipher`, `hkdf`, `hmac`, `pbkdf2`, `md-5`,
  `num-bigint-dig`); `argon2` and `blake2` for passphrase mode; `zbus` 5 and 6
  with `zvariant`, `zbus_names` and the smol `async-*` runtime crates they use.
- **Linux capture** ([ADR 0045](adr/0045-linux-capture-wayland-x11.md)): `ashpd`,
  `atspi*`, `pipewire`/`libspa` (+ `-sys`), `wayland-*`, `x11rb`,
  `tesseract-plumbing`/`-sys`, `leptonica-plumbing`/`-sys` and `zune-jpeg`.
  The build-time crates are `system-deps`, `cfg-expr`, `version-compare` and
  `target-lexicon` (allowed in `deny.toml` by a scoped license exception).

`hermit-abi`, `num-bigint` and `proc-macro-crate` moved from `safe-to-run` to
`safe-to-deploy`, because the Linux build now ships them. The FFI crates go
first in the audit backlog: `pipewire`/`libspa`, `tesseract-sys`/`leptonica-sys`
and `x11rb`. Each binding takes data from a system library, never from the
network.

```
Vetting Succeeded (138 fully audited, 11 partially audited, 500 exempted)
```

Phase 2 Prompt 15 (the lens host, [ADR 0050](adr/0050-lens-runtime-wasmtime-wit.md))
added `wasmtime` `=52.0.1`, pinned exactly, with default features off and only
`component-model`, `cranelift`, `pooling-allocator`, `runtime` and `std`. No
`wasmtime-wasi`, no `wasmtime-cache`, no async, profiling or debugger hooks.
Its tree is Bytecode Alliance crates (`wasmtime-internal-*`, `wasmtime-environ`,
`cranelift-*` 0.139.1, `pulley-*`, `regalloc2`, `wasmparser`, `wasm-encoder`,
`wit-parser`, `wit-component` 0.264), all covered by the imported
`bytecode-alliance` audits after the imports were refreshed, plus:

- **Trusted publishers** (`supply-chain/audits.toml`, `safe-to-deploy`, the
  same publishers the Bytecode Alliance, Mozilla and ISRG trust): `anyhow`
  (dtolnay), `termcolor` (BurntSushi), `id-arena` (fitzgen), `addr2line` and
  `object` (philipc), `rustc-demangle` (rust-lang-owner), `mach2`
  (trusted publishing from `JohnTitor/mach2`). The old `object` 0.39.1
  `safe-to-run` exemption was pruned: the trust covers it.
- **Exempted** `safe-to-deploy`: `cpp_demangle` 0.5.1, `memfd` 0.6.6 (Linux),
  `postcard` 1.2.0, and `crc32fast` 1.5.6, which moves up from `safe-to-run`
  because wasmtime now links it into the daemon.
- `bumpalo` moved from 3.20.3 to 3.20.4 (wasmtime's minimum); it is covered
  by the Bytecode Alliance wildcard audit.
- `wat` 1 is a dev-dependency of `aftersight-lens` only: the tests write their
  components in the text format.
- Licence: wasmtime, Cranelift, Pulley and wasm-tools are
  `Apache-2.0 WITH LLVM-exception`, now on the `deny.toml` allow-list. The
  exception only removes obligations.

In the audit backlog, wasmtime's own `unsafe` is covered by the Bytecode
Alliance's audits and fuzzing; the one `unsafe` call in our code is
`Component::deserialize` in `crates/aftersight-lens/src/cache.rs`, reviewed in
ADR 0050 "As built".

```
Vetting Succeeded (189 fully audited, 12 partially audited, 502 exempted)
```

Phase 2 Prompt 16 (lens packages, [ADR 0051](adr/0051-lens-signing-and-capabilities.md))
adds no new crate. `aftersight-lens` now uses `ed25519-dalek` 3, `toml` 1,
`semver` 1, `serde`/`serde_json` and `png` 0.18.1, all already in the tree.
`png` decodes the publisher's `icon.png` on install (1 MiB decoder limit,
at most 256×256, re-encoded as RGBA8), so the inflate stack now ships in the
daemon and handles untrusted input. Its exemptions move from `safe-to-run`
to `safe-to-deploy`: `png` 0.18.1, `flate2` 1.1.11, `simd-adler32` 0.3.10 and
`zlib-rs` 0.6.9, plus a new `safe-to-deploy` exemption for `miniz_oxide`
0.9.1 (flate2's backend for png). They join the audit backlog at the same
priority as the other parsers of untrusted bytes. The `lens_package` fuzz
target exercises them.

```
Vetting Succeeded (188 fully audited, 12 partially audited, 503 exempted)
```

## SBOMs

`scripts/release/sbom.sh` writes CycloneDX 1.5 JSON for each shipped binary
and the frontend:

| File | Source | Components (0.1.0 build) |
| --- | --- | --- |
| `aftersightd.cdx.json` | `cargo cyclonedx`, `aftersight-daemon` | 183 |
| `aftersight-cli.cdx.json` | `cargo cyclonedx`, `aftersight-cli` | 200 |
| `aftersight-desktop.cdx.json` | `cargo cyclonedx`, src-tauri | 357 |
| `aftersight-frontend.cdx.json` | `scripts/release/js_sbom.py`: production dependency closure from `bun.lock` | 52 |
| `aftersight-models.cdx.json` | `scripts/release/models_sbom.py`: manifest id, version, SHA-256, licence | one component per model |

They are attached to every GitHub release with `SHA256SUMS`, which covers the
DMG, the updater tarball and signature, `latest.json`, and the SBOMs.

## Pinning

- Rust: `Cargo.lock` committed for both workspaces; every build uses `--locked`.
  The updater path is pinned exactly (`tauri-plugin-updater = "=2.14.1"`,
  `minisign-verify = "=0.3.2"`), so changing it is a reviewed manifest change,
  not a lockfile refresh. The RustCrypto crates use caret ranges
  (`chacha20poly1305 = "0.10"`, `hkdf = "0.12"`); the lockfile and `cargo vet`
  catch any version change.
- The lens runtime is pinned exactly (`wasmtime = "=52.0.1"`) and upgraded only
  for a security release or with an ADR 0050 update (S10).
- Frontend: `bun.lock`, `--frozen-lockfile`.
- Actions: every `uses:` is pinned to a commit SHA, updated by Dependabot.
- Toolchain: `rust-toolchain.toml`.
