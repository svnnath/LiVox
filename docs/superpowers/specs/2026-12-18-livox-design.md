# LiVox: rebrand, bitrate fix and quality presets

Date: 2026-12-18. Status: waiting for approval.

## Why

The owner wants to release this project under a name of their own, **LiVox**, in a new public
repository (`github.com/svnnath/LiVox`). It should feel light and reliable. The most visible
reliability problem is that the status bar sometimes shows `0 kb/s` while the stream is live.

## Order of work

The request covers four separate pieces. They are done in this order, one at a time:

1. Fix the `0 kb/s` bitrate report (a bug, and the most important for reliability).
2. Add Low / Medium / High / Ultra quality presets.
3. Rebrand RustKam to LiVox, then publish to the new repo.
4. Simplify the UI and reduce resource use. **This piece gets its own design conversation
   before any work starts**, because "clean and minimal" needs agreement on the actual screens.

## 1. Bitrate and connection state

### What happens today

- The bitrate (`BitrateMeter` in `src/rtmp.rs`) is computed only when a packet is sent. When
  nothing is sent, the last value stays on screen, or `0` stays there.
- The state becomes **Live** as soon as the RTMP handshake succeeds. After that, the worker
  sends nothing until it has a keyframe with SPS/PPS. With **Stream Delay** on, nothing is sent
  for the whole delay either. During those times the bar shows "LIVE" with `0 kb/s`.
- When the socket stalls (a full TCP send buffer, a slow network), the write blocks up to the
  I/O timeout. The bar keeps showing the old bitrate, then drops to 0 on reconnect.

The exact cause the user sees is to be confirmed with a local test first: stream to the app's own
RTMP server (`rtmp_ingest`) and log what the meter and the state report over time.

### What it will do

- The meter reports the bytes **actually written to the socket** over the last 2 s, and it is
  read on a timer (each status read), not only when a packet goes out. A stall therefore shows
  as a falling number, not a frozen one.
- The shared status gets a **"last byte sent" time**. The status bar shows one of these:
  - **Connecting / Reconnecting (#n)**: as today.
  - **Starting…**: connected, waiting for the first keyframe or for the stream delay.
  - **LIVE · N kb/s**: data was sent in the last 3 s.
  - **Stalled**: connected, but nothing sent for 3 s or more, shown in amber. `0 kb/s` is never
    shown as healthy while live.
  - **Error**: as today.
- The Stats window shows the same states for each target.
- Unit tests cover each state with a fake clock, and one test streams through the local RTMP
  server end to end.

### Windows 10 vs 11

The streaming code uses plain sockets and SChannel (TLS). No network-interface API is involved,
so the bitrate does not depend on the Windows version. SChannel's TLS 1.3 support does differ:
Windows 10 uses TLS 1.2. That is checked as part of the RTMPS test. Only Windows 11 is available
to test here. Windows 10 cannot be verified on this machine.

## 2. Quality presets

- A **Preset** row at the top of Settings › Output: **Low, Medium, High, Ultra**, plus **Custom**,
  which is shown when a value was changed by hand after a preset was picked.
- A preset sets everything at once:

  | Preset | Output   | FPS | Stream bitrate | Recording quality |
  |--------|----------|-----|----------------|-------------------|
  | Low    | 720p     | 30  | 2,500 kbps     | Low               |
  | Medium | 720p     | 60  | 4,500 kbps     | Medium            |
  | High   | 1080p    | 60  | 6,000 kbps     | Medium            |
  | Ultra  | 1080p    | 60  | 9,000 kbps     | High              |

- With a vertical canvas (TikTok 9:16), the preset leaves the size alone: a vertical canvas has
  its own fixed size today, and Settings already locks the resolution for it. FPS, bitrate and
  recording quality still change.
- The preset is computed from the settings (it is not stored), so existing settings files show
  **Custom** or the matching preset, with no migration needed.
- The new texts are translated into all 12 languages.

## 3. Rebrand

- The name changes everywhere: `livox.exe`, the window title, the tray, About, the installer
  (`installer/livox.wxs`, MSI name), CI and release workflows, docs, the issue templates and all
  12 languages.
- **Data folder:** `%APPDATA%\livox`. On first start, the settings, profiles, fonts and TikTok
  categories are **copied** from `%APPDATA%\rustkam`. The old folder is left as it is. This uses
  the existing `migrate_legacy` path, which already does this from Obs Lite, and adds RustKam as
  a second source. The TikTok browser login profiles are **not** copied, as the Obs Lite
  migration already decided: they are large and may be open. Users sign in to TikTok once again.
- **Updates:** `src/update.rs` points at `svnnath/LiVox` releases.
- **Installer:** gets a **new** UpgradeCode. RustKam and LiVox install side by side, because they
  are now separate products from separate repositories.
- **Credits:** README and About keep "built on RustKam and Obs Lite", with the MIT license and
  copyright lines unchanged, as the license requires.
- **Logo:** a simple placeholder `assets/icon.png` (the letters "LV" on a colored square), until
  the owner supplies a real one. `build.rs` makes every icon size from that one file.
- **Repository:** the finished code is pushed to `svnnath/LiVox` as **one fresh first commit**
  (no RustKam history), on the owner's go-ahead. The current clone keeps its history and
  `IbnkbarProject/RustKam` as `upstream`.
- **Check:** after the rebrand, a search for `rustkam` (any case) finds only the credits, the
  migration code that reads the old folder, and the changelog's history.

## Non-goals

- No change to how streaming, recording or capture work, beyond the bitrate fix.
- No Linux build or packaging work (the Linux code is renamed, not tested).
- No new logo design.

## Constraints

- `cargo test` and `cargo clippy --all-targets -- -D warnings` must pass, including the test that
  every language translates every text.
- Existing settings files must still load.

## Approaches considered

- **Bitrate: hide `0` in the UI only.** Rejected: the user asked for the cause to be fixed, and
  a hidden 0 would also hide a real stall.
- **Bitrate: read the OS network counters (IP Helper) per interface.** Rejected: they count all
  traffic on the adapter (browsers, updates), not this stream, and do not tell targets apart in a
  multistream. Counting the stream's own socket writes is exact.
- **Bitrate: count bytes written + a last-sent time + explicit states (chosen).** Exact, cheap,
  and it shows the difference between starting, live, stalled and failed.
- **Presets: streaming only.** Rejected in favor of one preset for everything, which is simpler
  for the people presets are for.
- **Rebrand: keep `%APPDATA%\rustkam`.** Rejected: the old name would stay visible on disk.
  Copying keeps users' data safe.

## Left to the builder

- The exact stall threshold (3 s proposed) and the meter window (2 s).
- The wording of the new status texts, in the app's existing tone.
- Where exactly the "last byte sent" time is updated (after each successful `write_all`).
