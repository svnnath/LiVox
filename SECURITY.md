# Security policy

## Reporting a vulnerability

Report vulnerabilities privately through
[GitHub private vulnerability reporting](https://github.com/svnnath/LiVox/security/advisories/new).
**Do not open a public issue.**

Please include the LiVox version (or commit), your Windows version, the steps to reproduce and
what an attacker gains. LiVox is maintained on a best-effort basis: the aim is a first answer in
the advisory thread within 14 days, but there is no guaranteed time for a fix.

## Supported versions

Only the latest release receives fixes.

## Scope

LiVox is a local desktop application for Windows. It runs with the privileges of the user who
starts it. A portable copy needs no installation. The optional MSI installs for the current user
under `%LOCALAPPDATA%\Programs\livox`, with a Start menu shortcut and an optional desktop
shortcut.

Settings are read from and written to `%APPDATA%\livox\settings.json`, or a `settings.json`
next to the executable for a portable copy. Stream keys in it are encrypted with Windows DPAPI for
the current user. On the first start without LiVox settings, the settings, profiles and
installed fonts of an existing `%APPDATA%\obs-lite` folder are copied (read only, never changed).
At start-up LiVox repairs the last recording named in `settings.json` if it was cut short: it
reads and rewrites that file, and may shorten it.

Network access:

- **Streaming**: RTMP/RTMPS connections to the servers the user configures.
- **Update check** (Settings › General can turn it off): HTTPS to `api.github.com` for the latest
  LiVox release. An installed copy offers *Update now*: only when the user asks, it downloads the
  release's MSI from `github.com/svnnath/LiVox/releases/download/`, checks its SHA-256
  against the digest in the API response, and runs it after LiVox closes.
- **Font Browser**: the font catalog and the chosen font files, only when the user opens it.
- **Browser sources** and the **TikTok LIVE** sign-in run Microsoft Edge with profiles of their own
  under `%APPDATA%\livox`. The TikTok profile holds the user's TikTok session.
- **Post-record upscale** runs a user-provided `ffmpeg.exe` on the finished recording.

In scope:

- Code in this repository and the release files published on its Releases page.
- A crafted `settings.json`, profile or MP4 that causes memory corruption or code execution.
- Recording or streaming something other than the selected sources, or after it was stopped.
- Writing recordings or settings anywhere other than the configured paths.
- Stream keys or the TikTok session leaking to anything other than the configured service.

Out of scope:

- An attacker who can already run code as the same user or as an administrator.
- That recordings are unencrypted files containing whatever was on screen. That is what the
  program is for.
- Bugs in Windows, Edge, GPU drivers, FFmpeg or third-party crates, unless LiVox uses them
  incorrectly.

## Audit status

LiVox has not been audited. Much of the code was written with an AI coding assistant and has had
no independent review. It uses `unsafe` Rust to call Windows APIs directly (Direct3D 11, Media
Foundation, COM, DPAPI and other Win32 functions), almost all of it in `src/win/`. CI runs the
test suite and Clippy on every push and pull request. The start-up repair of a recording
(`src/mp4.rs`) can be fuzzed locally with cargo-fuzz (`fuzz/`).
