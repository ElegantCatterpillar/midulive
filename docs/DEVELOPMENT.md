# Development

Requires macOS 14 or later and stable Rust.

```sh
cargo run --release          # run
cargo test                   # tests, including UI tests in a headless window (run them in debug)
./scripts/bundle.sh          # build dist/Midulive.app, sign it and install it in /Applications
./scripts/make-icon.py       # regenerate the pixel-art icon (resources/AppIcon.icns)
./scripts/licenses.sh        # regenerate THIRD_PARTY_LICENSES.md after changing dependencies
./scripts/release.sh 0.2.0   # publish a release (see below)
```

`bundle.sh` signs with the **Developer ID Application** certificate in your keychain, or else the first code-signing identity (or `MIDULIVE_SIGN_IDENTITY`), so macOS keeps camera, mic and screen permissions between builds. If Midulive is open, the new build is installed as soon as you quit it.

## Platform credentials

Twitch and YouTube sign-in need OAuth apps of your own. They are not in the code, so a fork can't present itself as this app. Put them in `.env.local` (ignored by git); `build.rs` embeds them at compile time:

```sh
MIDULIVE_TWITCH_CLIENT_ID=...
MIDULIVE_YOUTUBE_CLIENT_ID=...
MIDULIVE_YOUTUBE_CLIENT_SECRET=...
```

Environment variables with the same names work too, at build time or at run time. If you create `.env.local` after a build, `touch build.rs`.

A build without them asks for them in Settings → Stream: paste the Twitch Client ID or the YouTube OAuth client in the destination's details.

- **Twitch**: register an app at [dev.twitch.tv/console/apps](https://dev.twitch.tv/console/apps) with client type **Public** (`http://localhost` works as redirect URL). Sign-in uses the OAuth device code flow.
- **YouTube**: create an OAuth client of type **Desktop app** in [Google Cloud Console](https://console.cloud.google.com/apis/credentials), enable **YouTube Data API v3** and add your account as a test user. The secret of a desktop client is not confidential. It can also be set in **Settings → Stream**. The live chat is polled (5 quota units per request, 10,000 a day by default): every 4 s while busy, up to 12 s when quiet.

## Releases

```sh
./scripts/release.sh 0.2.0       # build, sign, notarize and publish v0.2.0
./scripts/release.sh --dry-run   # only build and zip the current version in dist/
```

Releases are built and signed on the maintainer's Mac. No signing certificate or notarization key is stored on GitHub, and no CI builds releases.

`release.sh` commits `chore(release): v0.2.0` and runs `scripts/package.sh`, which signs the app with the hardened runtime, notarizes it and staples the ticket. It then pushes the commit with the tag `v0.2.0` and creates the GitHub release with `Midulive-X.Y.Z-macos-arm64.zip`, its SHA-256 and notes grouped from the conventional commits since the previous tag. Last, it points the Homebrew cask in [midudev/homebrew-tap](https://github.com/midudev/homebrew-tap) (`Casks/midulive.rb`) to the new version and its SHA-256. If anything fails before the push, it undoes the release commit.

It needs, on that Mac:

- The **Developer ID Application** certificate, with its private key, in the login keychain.
- notarytool credentials in the keychain, saved once from an App Store Connect API key of the same team (the `.p8` can be deleted afterwards):

  ```sh
  xcrun notarytool store-credentials midulive --key AuthKey_XXXXXXXXXX.p8 --key-id XXXXXXXXXX --issuer <issuer-id>
  ```

  To use another profile name, set `MIDULIVE_NOTARY_PROFILE`.
- `MIDULIVE_TWITCH_CLIENT_ID` in `.env.local` (see above), and `gh` signed in with push access to `midudev/homebrew-tap`.

Without the certificate or the profile, `--dry-run` still builds an ad-hoc signed app, but `release.sh` refuses to publish it.

### Windows

```powershell
.\scripts\package.ps1
```

builds the current version and writes `dist\Midulive-X.Y.Z-windows-x64.zip` with its `.sha256`. Upload both to the GitHub release. `scripts/install.ps1` installs from the latest release that has them; set `MIDULIVE_REPO` (`owner/name`) to install from a fork. Set `MIDULIVE_TWITCH_CLIENT_ID` before packaging, or users have to paste their own Client ID in Settings.

To sign `midulive.exe`, set `MIDULIVE_SIGN_THUMBPRINT` to the SHA-1 thumbprint of a code signing certificate in your user certificate store; the script signs it with `signtool` and a timestamp, and checks the signature. Then put the certificate's subject in `$publisher` at the top of `scripts/install.ps1` and in `WINDOWS_PUBLISHER` in `src/update.rs`, so the installer and the in-app updater refuse an executable or library that certificate didn't sign. Without a thumbprint the package goes unsigned, the installer relies on the checksum alone, and the app doesn't update itself.

### How the app updates

The installed app asks GitHub for the latest release when it opens and every 6 hours (**Settings → General → Check for updates**, or **Midulive → Check for Updates…**). If it's newer, an **Update** button shows up in the title bar. Clicking it (never while streaming or recording) downloads the zip, checks its SHA-256 and requires the app inside to be signed by the same Developer ID team and notarized by Apple, so neither GitHub nor the network can slip in another app. The app then quits and relaunches itself with `--finish-update`, which waits for it to close, swaps the new bundle into place in one atomic step (`renamex_np`) and opens it. The swap happens only after the app quits because macOS revokes the permissions of a running app whose bundle changes on disk. If the app can't be replaced from where it is (translocated or not writable), the button opens the release page instead.

On Windows the app updates itself only when `WINDOWS_PUBLISHER` is set and it was installed by `scripts/install.ps1` (its folder holds `uninstall.ps1`); otherwise it never checks, and you update by running the installer again. The zip has to pass the same SHA-256 check, and then every `.exe` and `.dll` in it needs a valid Authenticode signature (`Get-AuthenticodeSignature`) whose subject is exactly `WINDOWS_PUBLISHER`, with `midulive.exe` reporting the new version. The finisher runs from a copy of the new `midulive.exe` in the staging folder, outside the app folder. Windows has no atomic swap of two folders, so it renames them in three steps, undoes the finished steps if one fails, and retries for 10 seconds while a file in the folder is still open. It then copies `uninstall.ps1` over, updates the version shown in **Settings → Apps** and opens the new app.

The profile remembers the last version that opened it (`last_version`). When a newer one opens it, the app reads the notes of every release in between from GitHub and shows them as a timeline, so skipping versions loses nothing. Profiles saved before that field existed count as coming from 0.4.0. Without network, it tries again the next time.

The download and verification have a network test (`cargo test -- --ignored downloads_and_verifies_the_latest_release`), and `MIDULIVE_UPDATE_FROM` (see Diagnostics) rehearses the whole update against the latest release.

## Website

[`web/`](../web) is the site at [midu.live](https://midu.live): plain HTML, CSS and JS, served by a static-assets Cloudflare Worker ([`web/cloudflare.config.ts`](../web/cloudflare.config.ts)). Cloudflare's Git integration (Workers Builds) publishes it on every push to `main` that touches `web/`. Preview it with any static server and publish it by hand with:

```sh
cd web && npx cf deploy .   # set CLOUDFLARE_ACCOUNT_ID if your login has several accounts
```

## Diagnostics

The app logs to `~/Library/Logs/Midulive/midulive.log` (`MIDULIVE_LOG_DIR` to change it): streams starting and stopping, every destination's connections and reconnections, adaptive bitrate changes, devices and captures that reopen, and the exact thread and location of a crash. `MIDULIVE_CONFIG_DIR` uses an alternative settings folder.

`MIDULIVE_UPDATE_FROM=0.1.0` makes the app look for updates as if it were that version, to rehearse an update against the latest release.

`MIDULIVE_FAULTS` simulates failures to rehearse recovery (seconds after each capture starts; each happens once): `screen-stop`, `camera-stall`, `mic-stall`.

```sh
open -n -a /Applications/Midulive.app --env MIDULIVE_FAULTS=screen-stop=15,camera-stall=20,mic-stall=25
```

End-to-end test without the UI (composites, encodes, records and streams):

```sh
cargo run -- --selftest --secs 5 rtmp://127.0.0.1:1935/live
cargo run -- --selftest --list    # detected displays, windows, cameras and microphones
MIDULIVE_FRAME_TIMINGS=1 cargo run --release -- --selftest --1080p60 --secs 10   # per-frame timings
```

Selftest options: `--hevc`, `--software`, `--flv`, `--camera`, `--mic`, `--display`, `--window <id>`, `--video <path>`, `--browser <url>`, `--effects`, `--remove-bg`, `--vertical`, `--late-vertical`, `--preview-vertical`, `--transition`, `--snapshot <file.png>`.

Long-running tests:

```sh
cargo test --locked day_long_recording -- --ignored                        # 26 h of accelerated recording index
cargo test --locked repeated_publications_release_native_sessions -- --ignored   # 50 stream/record start-stops
cargo test --release ui_frame_costs -- --ignored --nocapture               # CPU per window repaint
```

## How it stays light

- Capture, compositing, preview and encoding share the same IOSurface buffers: video never goes through the CPU. The Metal compositor writes NV12, the format the encoder takes.
- An unchanged scene isn't recomposited; a still web page doesn't count as a change.
- Expensive work only exists while used: the vertical encoder, person segmentation and each web page. With no preview, stream or recording, screen capture drops to 1 fps and the camera eventually stops.
- The preview renders at its on-screen size and pauses when the window is hidden. Window panels are cached views, so neither preview frames nor meters rebuild them (`vendor/gpui-pre` carries two GPUI performance patches, see its `MIDULIVE.md`).
- Text, countdowns and chat messages are rasterized with CoreGraphics, off the compositing thread.
- Own RTMP/RTMPS client and MP4/FLV muxers, no ffmpeg. Each destination writes straight from the shared packet buffer.
- Chat clients and dropped destinations sleep until there is something to do.

## Architecture

```
src/
  config.rs            persistent settings (scenes, sources, destinations, output)
  i18n.rs              English / Spanish UI text
  engine/
    core.rs            compositing thread (two canvases, transitions), encoding, adaptive bitrate, stats
    compositor.rs      Metal → NV12 compositing (masks, borders, shadows, person cutout)
    segment.rs         background removal with Vision
    browser.rs         browser source (offscreen WKWebView)
    devices.rs         ScreenCaptureKit (screen, window, audio) and AVFoundation (camera, mic)
    video_encoder.rs   VideoToolbox (H.264 / HEVC)
    enhanced.rs        Twitch Enhanced Broadcasting (multitrack Enhanced RTMP)
    audio.rs           mixer and AAC (AudioToolbox)
    rtmp.rs, flv.rs    RTMP(S) client, FLV / AMF0
    output.rs          multistream fan-out with reconnection
    recorder.rs        MP4 / FLV recording
  twitch/              OAuth (device code), Helix API, IRC chat, chat commands
  youtube/             OAuth (PKCE, local port), Data API, chat polling
  ui/                  GPUI interface
vendor/gpui-pre/       GPUI 0.3.12 with performance patches (see its MIDULIVE.md)
crates/platform/       safe wrappers over macOS frameworks: all `unsafe` FFI lives here
```

The app crate has no `unsafe` code: `src/main.rs` declares `#![forbid(unsafe_code)]`. Everything that needs it (C calls, Objective-C methods `objc2` doesn't cover yet, delegates, `CVPixelBuffer` memory) lives in `crates/platform`, with a `SAFETY` comment on every block (`cargo clippy -p midulive-platform -- -W clippy::undocumented_unsafe_blocks`).

## Translations

Every visible string carries both languages next to the code that uses it: `tr("Escenas", "Scenes")` for fixed text and `trf!("{n} fuentes", "{n} sources")` for formatted text. Tests run in Spanish. Logs and the `--selftest` / `--import-obs` command-line output are not translated.

## Third-party licenses

[`THIRD_PARTY_LICENSES.md`](../THIRD_PARTY_LICENSES.md) lists the licenses of every Rust crate in the app, the Lucide icons (ISC) and the trademark notice for platform logos; `bundle.sh` copies it into the app. Regenerate it with `./scripts/licenses.sh` (needs `cargo install --locked cargo-about --features cli`). `vendor/gpui-pre` is a copy of GPUI (Apache-2.0) with the changes described in its `MIDULIVE.md`.
