# Development

The workspace has three crates:

| Crate | Responsibility |
|---|---|
| `adapter-protocol` | Request, resource, usage, streaming and conversion contracts |
| `adapter-runtime` | Authentication, providers, HTTP, model catalogs and history |
| `adapter-app` | CLI, credentials, client configuration and native desktop lifecycle |

Use the exact Rust version in `rust-toolchain.toml`. `Cargo.lock` is committed.
Python/Node are unnecessary to run the product; Python 3 is used by documentation
and license-maintenance tools during development.

## Windows

Install Rust and Visual Studio C++ Build Tools with MSVC, the Windows SDK, x64
tools and ARM64 tools as needed. Use PowerShell 7.

```powershell
.\tools\build-windows.ps1 -Action test -Locked
.\tools\build-windows.ps1 -Action clippy -Locked
cargo +1.98.1 fmt --all -- --check
.\tools\build-windows.ps1 -Action build -Package adapter-app -Release -StaticRuntime -Locked
.\tools\test-native.ps1
```

`-Architecture x64` or `arm64` selects the target. Add the corresponding Rust
target with `rustup target add --toolchain 1.98.1 TARGET`. Cross-architecture
execution requires `-AllowEmulation`; record it as emulation, not native validation.

## macOS

Install the Xcode Command Line Tools and the pinned Rust toolchain. Build and test
on the native Apple Silicon or Intel architecture:

```sh
cargo test --workspace --locked
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo fmt --all -- --check
bash tools/build-macos.sh
bash tools/package-macos.sh --unsigned
```

The package script verifies the app bundle, architecture, version and archive.
The minimum is macOS 13 (`MACOSX_DEPLOYMENT_TARGET=13.0`). Cross-builds still need
native execution on the target architecture.

The macOS tests cover signature acceptance, wrong identity/signer rejection and
unsigned bundles. To verify discovery of an installed official Codex app:

```sh
ADAPTER_TEST_CODEX_BUNDLE="/Applications/ChatGPT.app" \
  cargo test --locked --package adapter-app --lib \
  desktop::macos::tests::installed_codex_bundle_passes_verification_and_discovery \
  -- --ignored --exact
```

Use the actual installed path (`Codex.app` or `ChatGPT.app`). This opt-in check is
read-only; see [receiving-Mac validation](release-readiness.md).

Use `bash tools/package-macos.sh --identity 'Developer ID Application: ...'`
for a Developer ID signed candidate. With an existing notarytool keychain profile,
add `--notary-profile PROFILE` to notarize and staple it before final packaging.
Signing credentials are supplied locally; they are not stored in source.

## Windows packages

Copy the freshly built CLI and host into a new preparation directory so they are
independent files rather than Cargo hard links, then package:

```powershell
New-Item -ItemType Directory .\artifacts\prepare-arm64
Copy-Item -LiteralPath .\target\aarch64-pc-windows-msvc\release\github-adapter.exe -Destination .\artifacts\prepare-arm64\
Copy-Item -LiteralPath .\target\aarch64-pc-windows-msvc\release\github-adapter-host.exe -Destination .\artifacts\prepare-arm64\
.\tools\package-native.ps1 -Architecture arm64 -Source .\artifacts\prepare-arm64\github-adapter.exe -Unsigned
```

Use x64 paths and `-Architecture x64` for Intel Windows. Output paths must be new
directories below `artifacts`. The verifier checks archive contents, payload
hashes, versions, architecture, subsystems and embedded artwork.

## Artwork

The approved Black Cat Cut-out icon lives in `assets/github-adapter-dark.svg` with its
1024-pixel RGBA PNG. Windows resources use generated application/tray ICOs;
Mac uses `app.icns` and a monochrome template PNG.

```powershell
.\tools\generate-icon.ps1 -Check
.\tools\tests\test-icons.ps1
```

The default icon check verifies exact hashes of the approved source and ICOs.
Windows GDI+ can resample pixels differently across systems, so packages use the
committed exports. Fixture checks with explicit source or output paths compare
regeneration on the same machine.

After changing artwork, regenerate platform assets, review the exports, update
the approved hashes in the icon and native qualification tools, and rebuild both
executables.

## Maintenance checks

```sh
python tools/check-docs.py
python tools/update-notices.py --check
```

Run the notice tool without `--check` after changing dependencies. It reads locked
Cargo metadata and copies dependency license texts.

Tests use isolated client profiles and synthetic providers. Native credential
interoperability tests are explicit opt-ins. Do not use real client settings or
send paid inference/image requests as part of the default suite.

## Replay policy: Rust and Rattle

[Rust](../crates/adapter-runtime/src/policy.rs) and [Rattle](../crates/adapter-runtime/replay/src/lib.rt)
compile [one implementation](../crates/adapter-runtime/replay/src/gate.rt).
The Rattle trait adds totality and postconditions. Rust owns the HTTP client,
parser, memory and side effects. Cargo needs no generator, proof tool or foreign
runtime. The native load test includes `gate.rt` in its source identity.

| Decision | What Rust supplies | What the shared rule decides |
|---|---|---|
| [Recovery](../crates/adapter-runtime/src/backend/recovery.rs) | Decoded SSE bytes, observed output, error status | Close permanently on output or excess bytes. Only an open window and 400, 422, 500 or 502 can pass. |
| [Delivery](../crates/adapter-runtime/src/backend/stream.rs) | Validated data frames, excluding comments and protocol trailers | Forward data, hold one terminal, reject data after it. |
| [Retention](../crates/adapter-runtime/src/history.rs) | Current and incoming serialized sizes, byte limit | Allow an exact fit without overflowing a machine integer. |
| [Selection](../crates/adapter-runtime/src/selection.rs) | Ranked candidates from allowed providers | Lower rank wins. In standard auto mode only, MAI wins an equal rank. Freehand supplies personal GitHub only. |

The recovery window starts at 256 KiB plus one so exactly 256 KiB is eligible.
Observe output **before** the Freehand view can hide a tool snapshot. Bound the
encoded prelude separately. Rust also requires [opt-in recovery](configuration.md),
a recognized rejection, replayable input, and an unused retry. The second attempt
consumes the same owned plan and deadline, never another account.

The [stream pipeline](../crates/adapter-runtime/src/backend/pipeline.rs) holds the
terminal until HTTP and decompression finish. It drains the provisional frames
before [committing history](../crates/adapter-runtime/src/backend/publication.rs);
a caller can drop the stream at any yield. Keep these checks separate from the
pure decision about frame order.

Run `cargo test --locked -p adapter-runtime --lib` after changing a rule. It
checks all `u16` statuses, every split at the retry limit, all terminal patterns
through 16 frames, byte limits including `usize::MAX`, catalog orderings and
[loopback cancellation cases](../crates/adapter-runtime/src/backend/tests/publication.rs).

For optional research checks use a trusted, local checkout of
[Anthropic Rattle at `3237c149`](https://github.com/anthropics/rattle/tree/3237c1496bb7566637d2bacf51c67d8c984d4e56).
It is an unmaintained preview. Do not deploy its binaries, share caches or
run it on untrusted code. In a Linux sandbox, set `RATTLE` to the checkout root,
not its `rattle/` subdirectory. Use paths without spaces and the upstream Rust
toolchain for AnTT. From this repository:

```sh
(cd "$RATTLE/antt" && cargo build --locked --release -p antt -p antt-core)
bash tools/check-replay.sh "$RATTLE" model
bash tools/check-replay.sh "$RATTLE" reference
# Only after the upstream x86-64 Linux bootstrap, with Bazelisk as bazel:
bash tools/check-replay.sh "$RATTLE" proof
```

- `model` checks the [AnTT specification](../crates/adapter-runtime/replay/specs/Lib.antt)
  in a fresh cache with both kernels and native natural-number arithmetic.
  `trace_policy` covers any finite retry trace. `publication` requires a valid
  end and exactly one terminal in last position. `capacity` relates the byte
  check to mathematical addition. `strict_priority` and `transitive` characterize
  the ordering. These statements assume the Rust inputs are classified correctly.
- `reference` builds and runs the [Rattle test](../crates/adapter-runtime/replay/check/main.rt)
  with Anthropic's stage-zero compiler and GNU tools, using `qemu-x86_64-static`
  on ARM. This is an execution check, **not** a proof of the implementation.
- `proof` requests a full Bazel verdict for the Rattle library against its
  contracts. [Bootstrapping](https://github.com/anthropics/rattle/blob/3237c1496bb7566637d2bacf51c67d8c984d4e56/rattle/README.md#building-from-source)
  requires x86-64 Linux with AVX2 and 32 GiB. **It has not been run yet**: that the
  shared code meets its contracts rests on the Rust tests. Neither this verdict nor
  the model proves the Rust compiler, HTTP parsing, event classification or the
  rest of the adapter. Keep testing those through the native client fixtures.

## Before a stable release

Complete the native and live-client checks in [release readiness](release-readiness.md).
CI retains [test build artifacts](https://github.com/nemonemonee/github-adapter/actions/workflows/verify.yml).
Review personal testing results before the final release.
