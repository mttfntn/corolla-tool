# AGENTS.md: Corolla

Tauri 2 tray app for Windows and macOS: Ctrl+drag (Cmd+drag on macOS) files, a wheel of
circles appears, dropping on one converts/compresses/resizes with bundled or installed engines.
Rust in `src-tauri/src`, plain HTML/CSS/JS in `src` (no build step, no libraries).
People-oriented detail: [HANDOVER.md](HANDOVER.md).

## Commands (repo root)

```bash
npm ci                                                     # Tauri CLI
bash scripts/fetch-engines.sh                              # macOS engines -> src-tauri/binaries/macos
powershell -NoProfile -ExecutionPolicy Bypass -File scripts/fetch-engines.ps1   # Windows engines
cargo test --manifest-path src-tauri/Cargo.toml            # unit tests (no engines needed)
cargo clippy --manifest-path src-tauri/Cargo.toml --all-targets -- -D warnings
cargo test --manifest-path src-tauri/Cargo.toml -- --ignored --nocapture        # engine tests
COROLLA_TEST_WITHOUT=ffmpeg,magick cargo test --manifest-path src-tauri/Cargo.toml every_pair -- --ignored --nocapture
COROLLA_PROBE_OUT=/tmp/probe.txt cargo test --manifest-path src-tauri/Cargo.toml behaviour_probe -- --ignored
npm run dev                                                # run from source
npm run build                                              # NSIS (Windows) / DMG (macOS)
bash scripts/release-mac.sh                                # on the tagged commit: DMG + extras zip -> release
DRY_RUN=1 "macos/Install Corolla Extras.command"           # what the Mac extras installer would run
python3 tools/check_package.py <dmg or setup.exe>          # engines, licenses, signature, digest
```

Unit tests need `src-tauri/binaries/<os>` to exist (empty is fine): the bundle config lists it.

## Architecture

- `main.rs`: setup; gesture thread polls `gesture::sample()` (25 ms, 8 ms while pressed) into
  `gesture::Detector` → `Signal`s → `wheel::Controller::on_signal`.
- `wheel.rs`: the one overlay window ("wheel"). `Arm` puts it invisible under the cursor; the
  OS drag-and-drop then reports paths (`DragDrop::Enter`) → `items_for` → `ring()` →
  `wheel:open` event → `on_drop` → `queue.enqueue`. Lock rule: no window calls while holding
  `phase`.
- `tools.rs`: circles per drag (conversions from `formats.json`, `CMPRSS`, `RSZ`, `ICO`, `PDF`,
  presets), ordered/hidden per Settings.
- `wheel.rs` after the drop: `on_pointer` (every gesture poll) lets clicks reach the window only
  over the stop button (`busy`) or the pinned `INFO` panel (`Phase::Info`), and handles Esc.
- `mcp.rs`: `corolla --mcp`, an MCP server over stdio, hand-written JSON-RPC, no Tauri. Calls
  `engines::convert` directly, not the queue. Nothing else may print to stdout; child processes
  need `stdin(Stdio::null())`, or they inherit the protocol's input.
- `updates.rs`: "Check for updates" (`tauri-plugin-updater`). One manifest per system in the
  latest GitHub release, `update-{{target}}-{{arch}}.json`, written by `tools/update_manifest.py`.
  Waits for the queue before installing, since installing quits the app.
- `queue.rs`: workers (cores − 1, 1..8) → `engines::convert`.
- `engines/mod.rs`: `Tools::locate` (bundled dir, then PATH, then on macOS
  `/opt/homebrew/bin` and `/usr/local/bin`, then known install paths); `ffmpeg_encoders`
  (asked once at startup); `can_convert` / `can_process` / `can_combine` decide what is
  offered; `convert` reserves the output name (`output.rs`), converts in a `WorkDir` temp
  folder via `dispatch`, checks with `signature::check_file`, then moves it beside the source.
- Per family: `images.rs` (ImageMagick, or on macOS `sips` + FFmpeg: `native_raster_to`,
  `native_process`), `media.rs` (FFmpeg), `pdf*.rs` (PDFium, own writer), `archives.rs`
  (7-Zip, `rar`), `mesh3d.rs` (Assimp or Blender; `has_geometry` rejects empty models),
  `step.rs` (Mayo on Windows, FreeCAD on macOS, then Assimp), `fonts.rs` (own WOFF/WOFF2,
  FontForge for TTF↔OTF), `inspect.rs` (ffprobe, for `INFO` and MCP), `subtitles.rs`, `textpages.rs`, `docx.rs`.
- Front end: `src/wheel*.js` draws the wheel from events; `src/settings.js` calls the Tauri
  commands in `settings.rs` (`get_settings`, `save_settings`, `catalog`, `ring_for`, …).

## Rules and pitfalls

- An engine's exit code isn't proof: check the output (`signature.rs`; for 3D `has_geometry`).
- `encoders_needed` (engines/mod.rs) must list every non-built-in FFmpeg encoder that
  `media.rs` and `images.rs` use for a target; otherwise the wheel offers a target that fails.
- `picture_ok` (engines/mod.rs) must follow `images.rs`'s engine choice: ImageMagick for all;
  without it, sips for `SIPS_FORMATS` pairs, FFmpeg otherwise; PDF pages are JPEGs; SVG is drawn
  to PNG first.
- Drag positions: on macOS Tauri's `PhysicalPosition` really holds points (wry), so `wheel.rs`
  doesn't divide it by the scale (`DRAG_IN_POINTS`); `monitor_from_point` also takes points
  there. Recheck both when updating Tauri: wrong units pick the wrong circle on Retina.
- macOS GUI apps don't get the shell's PATH; keep Homebrew dirs in `EXTRA_DIRS`.
- Every bundled engine: license copied into `binaries/<os>/licenses` by its fetch script, a row
  in `THIRD-PARTY-NOTICES.md`, a name in `tools/check_package.py`.
- `build-cache` is shared; the macOS script uses `*-mac` folders (the Windows one empties
  `7zip`, `pdfium`, `assimp` before unpacking).
- macOS minimum 13.0 (PDFium); Assimp is built with `CMAKE_OSX_DEPLOYMENT_TARGET=13.0`. Engines
  are arm64 only.
- The Mac app must be signed as a whole (`signingIdentity: "-"` in `tauri.macos.conf.json`), or
  a downloaded copy is "damaged".
- Updates: keep `pubkey` and its private key (`~/.tauri/corolla.key`; in CI the secret
  `TAURI_SIGNING_PRIVATE_KEY`): with another key, installed copies refuse every later version.
  Never commit or print the private key. Signing is only in `tauri.release.conf.json`, so a
  normal build needs no key. The repository must stay public.
- `src-tauri/windows/installer.nsh`: the dictionary must stay larger than ffmpeg.exe (106 MB)
  and at most 120: at 128 makensis (32-bit) fails with "deflateInit() failed".
- Version lives in `package.json`, `package-lock.json`, `src-tauri/Cargo.toml`,
  `src-tauri/tauri.conf.json`; `every_file_states_the_same_version` checks them.
- Engine tests that need ImageMagick/FontForge/FreeCAD fail on their first line without them;
  that's expected on a bare Mac. Use `COROLLA_TEST_WITHOUT` for setup-specific matrix runs.
- Don't add docstrings that the UI shows; there are none of those in this project (Rust doc
  comments aren't shown to users).
- `tests.rs` and Rust sources must stay plain text: write bytes as `\0`, not raw NULs.
- `fetch-engines.ps1`: FontForge's uninstaller can hang on CI; it gets 2 minutes. CI caches
  `src-tauri/binaries/windows` keyed on the script, notices and license; the license step keeps
  existing copies when `build-cache` is absent.
- The Mac extras installer must be shipped zipped (`release-mac.sh` does it): a plain
  download loses the executable bit.

## Verification done for 0.3.0 (macOS 26.6, Apple silicon; Homebrew FFmpeg 9.0.2)

- Unit tests: 114 at the baseline commit, 122 now, all passing; clippy clean with `-D warnings`.
- Matrix: with Homebrew FFmpeg 204 passed / 0 failed (baseline: 204 passed / 52 failed: 23
  encoder errors, 29 unmakeable samples); with `COROLLA_TEST_WITHOUT=ffmpeg,magick` 90 passed /
  0 failed (62 before the `picture_ok` fix).
- Hostile input (`abuse_tests.rs`): 5/5; the broken-files test fails on the baseline's
  `mesh3d.rs` (garbage OBJ → empty STL claimed as success).
- Behaviour probe vs baseline (`5af7067`): 288 pairs, 263 identical (34 noisy formats by size,
  gzip by outcome; proven by two runs of the same code), 25 different, all intended
  (23 → hidden for missing encoders, 2 → hidden without a sample).
- FFmpeg encoder query at startup: 0.02 s (median of 5). Idle CPU: about 0.2% (3 runs of 20 s,
  debug build).
- DMG built and checked (`tools/check_package.py`: 13.7 MB, engines and licenses present,
  minimum 13.0, signature sealed); the app copied out of it, started with an empty HOME and the
  Finder's PATH, found its engines and Homebrew's FFmpeg.
- Not verified here: the Windows build and engines (CI runs them), the macOS gesture by hand,
  FreeCAD on macOS.

Since then, 0.3.1: 123 unit tests; the wheel's hover tried by hand on a Retina Mac.
0.4.0, on Windows only: 135 unit and 23 engine tests; `INFO`, the stop button and Esc tried with
real drags; the MCP server with a test client. On macOS, 0.4.0 is neither built nor tried.

0.5.0: the smaller installer (435 → 106 MB: WebView2 is no longer inside, ffprobe is
compressed against ffmpeg) and updates. On Windows: 138 unit tests; a real update between two test
builds from a local server, keeping settings and restarting; a wrong signature, an old file
announced as new and a missing manifest all refused; an update while `--mcp` was running. Not
tried: updating on macOS, waiting for a running conversion, a PC without WebView2.

## Release checklist

1. Bump the version in the four files above (`npm install --package-lock-only` for the lock).
2. On a Mac, run the unit tests and clippy (CI tests only Windows on push); push to `main`;
   CI green (`unit`).
3. `git tag -a vX.Y.Z -m "Corolla X.Y.Z" -m "- notes"` and `git push origin vX.Y.Z`.
4. CI builds `Corolla-X.Y.Z-windows-x64-setup.exe` and adds it to the release from the
   `windows` job itself (no artifacts: the account's artifact quota is too small), with
   `update-windows-x86_64.json`. It needs the secret `TAURI_SIGNING_PRIVATE_KEY`. If a tag's
   run failed for a reason fixed later in the workflow, run the workflow by hand on `main` with
   `release_tag: vX.Y.Z` (`gh workflow run tests.yml -f release_tag=vX.Y.Z`).
5. On a Mac at the tag: `bash scripts/release-mac.sh` adds `Corolla-X.Y.Z-macos-arm64.dmg`
   and `Corolla-X.Y.Z-macos-extras.zip`, plus the `.app.tar.gz` and `update-darwin-aarch64.json`
   for updates (key in `~/.tauri/corolla.key`). Either side may create the release first.
6. Update the static release badge in the README. Download the files and run
   `tools/check_package.py` on them.

## Git setup

- Only `main`; small commits with messages that say what changed and how it was checked; a fix
  goes in a commit before the tests that check it.
- Author: Matteo Fontana, with the commit email linked to the GitHub account. End commit
  messages with the Co-Authored-By line if an assistant helped.
- Remote: `origin` = https://github.com/mttfntn/corolla-tool (public, and
  must stay so for updates; badges are static; CI tests only Windows per push). The first commit
  (`5af7067`) is the code as it came from the Windows PC: the baseline for comparisons.
- Never commit `src-tauri/binaries`, `build-cache`, `src-tauri/target`, `node_modules`, or
  local assistant/editor setup (`.claude/`, `.mcp.json`, `.vscode/`, `.idea/`).
