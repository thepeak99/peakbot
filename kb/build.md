# Build and Development Loop

**last_updated:** 2026-12-01
**confidence:** verified
**source_of_truth:** `Makefile`, `Dockerfile.linux`, `Dockerfile.windows`, `Dockerfile.macos`, `Dockerfile.android`, `Dockerfile.mobile-android`, `build.rs`, `web/package.json`

---

## Summary

PeakBot builds as one Rust binary per platform; the web SPA is built by Node and embedded with `rust-embed`. The top-level `Makefile` drives four server cross-builds (Linux, Windows, macOS, Android terminal), the desktop Tauri artifacts, the mobile Android/iOS artifacts, the web bundle, and the hot-reload dev loop. Container builds use BuildKit secrets for the private `perma-crypto` git dependency; no token is ever a build arg. This file covers local/container builds and generated artifacts. Publishing, signing, and release ordering are in `release.md`; the exact test commands are in `testing.md`.

---

## Toolchain and Dockerfiles

| Artifact | Dockerfile | Toolchain | Output |
|---|---|---|---|
| Server, Linux x86_64 | `Dockerfile.linux` | `node:22` web stage → `rust:1.100.0-bookworm`; target `x86_64-unknown-linux-gnu` | `output/peakbot-<v>-linux-amd64` |
| Server, Windows x86_64 | `Dockerfile.windows` | `rust:1.100.0-bookworm` + clang/lld/llvm + `cargo-xwin@0.23.1`; target `x86_64-pc-windows-msvc`; static CRT | `output/peakbot-<v>-windows-amd64.exe` |
| Server, macOS universal2 | `Dockerfile.macos` | `ghcr.io/rust-cross/cargo-zigbuild:0.23.3` + zig + macOS SDK; target `universal2-apple-darwin` | `output/peakbot-<v>-macos-universal2` |
| Server, Android arm64 | `Dockerfile.android` | `rust:1.100.0-bookworm` + NDK **r27c** + `cargo-ndk`; target `aarch64-linux-android`; API 24 | `output/peakbot-<v>-android-arm64` (terminal binary, not an APK) |
| Mobile Android | `Dockerfile.mobile-android` | `eclipse-temurin:17-jdk`; SDK 36+37; build-tools 36.0.0; NDK **r28c** (`28.2.13676358`); Rust 1.100.0; cargo-ndk 4.1.2; Node 22.23.4 | `output/mobile/…apk` or `.aab` |
| Desktop Linux | `Dockerfile.desktop-linux` | Ubuntu 22.04 + webkit2gtk-4.1 + Tauri deps | `output/desktop/PeakBot-Desktop-<v>-linux-x86_64.AppImage` |
| Desktop macOS | `Dockerfile.desktop-macos` | cargo-zigbuild; hand-assembled `.app`, ad-hoc signed | `output/desktop/PeakBot-Desktop-<v>-macos-universal.zip` + `.app.tar.gz` |
| Desktop Windows | `Dockerfile.desktop-windows` | `rust:1.100.0-trixie`; NSIS 3.11; 7zip | portable `.exe` + NSIS `setup.exe` |
| Updater artifacts | `Dockerfile.desktop-updater` | `@tauri-apps/cli@2.12.3`; minisign 0.11 | three `.sig` files + `latest.json` |

**Build mechanics**

- Every server Dockerfile has a `node:22` stage that runs `npm ci` + `npm run build`; the resulting `web/dist/` is copied into the Rust stage for `rust-embed`.
- The dependency cache is primed with a dummy `src/main.rs` and empty workspace-member `src/lib.rs` stubs, then **all** workspace `.rs` files are touched before the real build. `build.rs` and `build/` must be in the COPY set because `build.rs` uses `include_str!("build/stub_index.html")`.
- `vendor/` is copied before the dependency cache: `Cargo.toml` patches `termios` from the vendored path.
- `PERMA_CRYPTO_TOKEN` authenticates the private `perma-crypto` git dependency. It crosses the boundary only as a BuildKit secret (`--secret id=perma_crypto_token,env=PERMA_CRYPTO_TOKEN`); the `insteadOf` rewrite lives in the RUN environment and never lands in a layer.
- Each server Dockerfile ends `FROM scratch`; `ARG` does not cross a `FROM`, so the scratch stage re-declares `TARGET` and `VERSION`. An empty `VERSION` produces the unversioned local artifact name.
- `make build` produces unversioned filenames. `make release-build-*` adds `--build-arg VERSION=$(RELEASE_VERSION)` and therefore writes versioned names.

---

## Make targets

Run `make help` for the authoritative list; `##` comments in `Makefile` are the source.

| Target | What it does |
|---|---|
| `make` / `make build` | Server builds for Linux, Windows, macOS, Android |
| `make build-linux` / `-windows` / `-macos` / `-android` | One server target |
| `make web` | Builds the SPA into `web/dist/` with `npm install` + `npm run build`; requires Node 22+; restores `web/dist/.gitkeep` |
| `make dev` | `cargo watch` backend on `127.0.0.1:8080` + Vite HMR on `:5173`; requires `cargo-watch` and Node 22+; sets `PEAKBOT_NO_OPEN=1` |
| `make clean` | Removes `output/`, both cargo targets, `web/dist`, `web/node_modules`, desktop `gen/`/fonts/sidecar binaries; recreates tracked `.gitkeep` files |
| `make desktop-test` | Desktop core crate tests (no webkit) |
| `make desktop-test-windows` | Static Windows packaging tests |
| `make desktop-fonttest` | Fetches the emoji font and runs the ignored host fontconfig suite |
| `make desktop-dev` | Builds the debug binary, stages the sidecar, runs the Tauri dev loop |
| `make desktop-linux` / `-macos` / `-windows` / `-updater` / `desktop` | Desktop artifacts via `desktop/scripts/build-desktop.sh` |
| `make mobile-android-image` | Builds the Android toolchain image (`toolchain` stage) |
| `make mobile-android` | Builds APK by default; `ANDROID_FORMAT=aab` needs the four keystore secrets |
| `make mobile-ios` | Host-only iOS build (`mobile/scripts/build-ios.sh`); needs Xcode and `APPLE_DEVELOPMENT_TEAM` |
| `make release-*` | Release check, builds, publishing; see `release.md` |
| `make rebuild` / `make docker-build` | `clean + build` / alias for `build` |

`CONTAINER_BUILDER` auto-detects `podman` first, then `docker`. `PRUNE=1` is read only by the release recipe (three builder prunes); it has no effect on `make build`. Build outputs land in `output/`, `output/desktop/`, and `output/mobile/`.

---

## Generated and excluded artifacts

- `web/dist/` is generated. `build.rs` writes a self-explaining stub `index.html` when the directory is empty, so a node-free backend build still compiles and runs; the stub never ships because CI and Docker build the real SPA first.
- Ignored build/runtime paths include `target/`, `output/`, `web/dist/`, `web/node_modules/`, `.peakbot/vectors.db` (plus its reconcile state and merge temp files), `.test/`, `.playwright*`, `sniff-bug.jsonl`, `desktop/target/`, `desktop/src-tauri/gen/`, `desktop/src-tauri/binaries/peakbot-*`, and `desktop/src-tauri/linux/fonts/`.
- `.dockerignore` keeps contexts small: it excludes VCS metadata, cargo targets, most of `output/` (only the staged sidecars and `output/desktop/` are kept), desktop build intermediates, and `desktop/WINDOWS-PLAN.md`.
- Markdown is globally ignored except explicitly re-included documentation paths; the agent knowledge base is re-included narrowly with `!/kb/**/*.md`.

---

## Known Behaviour / Constraints

- There is no `make test` target; use the cargo and static-suite commands in `testing.md`.
- A fresh checker may see a stub `web/dist/index.html`; run `make web` before judging the web UI. `make web` uses `npm install`, while CI uses `npm ci`.
- Docker builds need a working container builder and network access for base images and the private dependency. Native `cargo build` needs Rust 1.100.0; Node 22 is needed only for the real SPA.
- The Windows server asset and the desktop sidecar are the same MSVC build; the desktop pipeline stages that build rather than compiling a second time.
- The macOS server build is a true universal2 fat binary; the desktop `.app` is assembled and ad-hoc signed on Linux by `desktop/DESIGN.md` §5.7.
- `make mobile-android` without keystore secrets produces a debug-signed APK that is never released; an AAB requires all four `ANDROID_KEYSTORE_*` values and has no debug fallback.
- `make clean` deletes generated directories only; it does not touch tracked sources, `Cargo.lock`, or release notes.

---

## Reference Docs

- `Makefile` — targets, artifact names, `CONTAINER_BUILDER`, `PRUNE`, release wiring
- `Dockerfile.linux`, `Dockerfile.windows`, `Dockerfile.macos`, `Dockerfile.android` — server toolchains and export names
- `Dockerfile.mobile-android` — Android toolchain pins (NDK r28c, SDK 36+37, build-tools 36.0.0)
- `Dockerfile.desktop-linux`, `Dockerfile.desktop-macos`, `Dockerfile.desktop-windows`, `Dockerfile.desktop-updater` — desktop packaging
- `build.rs`, `build/` — node-free SPA stub
- `web/package.json` — Vite/React scripts and Node gate
- `.gitignore`, `.dockerignore` — generated/excluded artifacts and build context
- `desktop/scripts/build-desktop.sh`, `mobile/scripts/build-android.sh`, `mobile/scripts/build-ios.sh` — per-artifact orchestration
- `docs/vector-db.md` — vector DB files that must stay untracked
- `Cargo.toml` — workspace members, `default-members`, features

---

## Changelog

- 2026-12-01: Initial creation, verified at `019720f5aee8f8d26b64640b2241714d5d4f4d00` — Dockerfile matrix, Make targets, BuildKit/secret rules, generated artifacts, local dev loop.
