# Vertical output: a 9:16 canvas alongside the landscape one

## Intent

The owner wants one LiVox session to go live in two shapes at once: 9:16 to TikTok and 16:9 to
YouTube or Twitch, from one capture, with a **Vertical** tab to see the vertical picture. Today
LiVox has one canvas per session: Settings › Video › Canvas picks landscape *or* vertical for
everything, so going vertical for TikTok means leaving the other platforms vertical too.

Success: start one stream, TikTok gets a vertical picture laid out for a phone (screen, webcam,
blur), YouTube gets the normal landscape picture, both with the same sound, and either can fail
without stopping the other.

## Goals

- A second canvas, 9:16, drawn from the same capture, webcam and scene as the main one, with its
  own encoder.
- Each stream target (the main one and each extra one) chooses which canvas it is sent.
- A **Landscape | Vertical** tab above the preview to look at either canvas.
- Settings for the vertical output: size, layout, bitrate.

## Non-goals

- Recording or the replay buffer from the vertical canvas (recordings stay on the main canvas).
- Placing image, text or browser layers separately per canvas: they keep their relative
  position (see "Layers other than screen and webcam").
- A second TikTok sign-in for an extra target: TikTok's automatic room and key stay on the main
  target only, as today.
- Linux (the compositor is Windows-only; the Linux build keeps one canvas).

## Anti-goals

- Doubling the cost when nobody uses it: with no vertical target and the Landscape tab shown,
  nothing extra is drawn or encoded.
- A vertical failure stopping the landscape stream, or the reverse.

## Approaches

| | How | Trade-off |
|---|---|---|
| **A. Own vertical canvas (chosen)** | A second `Stage` the size of the vertical canvas, fed the same capture and webcam pictures, drawing the scene with the existing vertical layout; its own `Encoder` and `Outputs`. | Proper 9:16 layout (Split Screen with the webcam works). Two canvases composed and two encodes on the GPU. |
| B. Cut from the landscape canvas | Crop or blur the finished landscape picture into 9:16. | Cheaper to compose; no Split Screen (the webcam is already in the picture); text near the edges is cut. |
| C. Second capture session | Capture the screen twice. | Twice the capture cost and two clocks to keep together. Rejected. |

The owner chose A.

## How it works (decided)

### Pipeline

- `capture::Shared` (Windows) gains an optional **vertical output**: its own `Stage`, `Encoder`
  and `Outputs` (stream sinks only). It reuses the session's `Clock`, capture device and graphics
  card.
- Every point that feeds the main stage feeds the vertical one too: capture pictures
  (`push_capture`), the webcam (`push_camera`, `clear_camera`), `clear_capture`, the webcam
  place, and fades. Its composition is set separately (below).
- The mixer's PCM (`app.rs`, `enc.push_audio`) goes to both encoders. The vertical encoder has one
  audio track (Track 1), at the stream's audio bitrate.
- The vertical encoder always encodes H.264 with CBR, at the stream's keyframe interval, so every
  RTMP service takes it.

### When the vertical canvas exists

- It is made when a session starts or a stream starts if any enabled target is set to Vertical,
  or while the Vertical tab is shown (stage only, no encoder).
- Its encoder exists only while a stream with a Vertical target runs. Stopping the stream
  removes it; the stage stays as long as the Vertical tab is shown.
- If the main canvas (Settings › Video) is already vertical, there is no second canvas: targets
  set to Vertical use the main one, and the Vertical tab is hidden.

### What is drawn

- The vertical composition is the current scene **cloned** with `Scene::apply_vertical_layout`
  (the vertical output's layout), then `Scene::composition(vertical_size, …)`. The scene in the
  settings is not changed. A scene switch or edit updates both compositions; transitions (fades)
  run on both.
- Layers other than screen and webcam (images, text, browser sources) keep their position
  relative to the canvas, as `Transform` is already relative. They may need moving for 9:16; a
  per-canvas position is a non-goal.

### Stream targets

- `StreamConfig` (main target) and `ExtraStreamTarget` each gain `canvas: TargetCanvas`, with the
  values `Main` (default, today's behavior) and `Vertical`.
- Switching a target's service to TikTok LIVE sets it to `Vertical`; the owner can change it.
  Older settings load as `Main`.
- Starting a stream adds each target's sink to the main `Outputs` or the vertical one. Stream
  Delay applies to both the same way. Stats and the status bar show every target as today; the
  stream metadata (size, bitrate) is the vertical encoder's for vertical targets.
- Only H.264 can be streamed (today's rule); the vertical encoder is always H.264, so a vertical
  target never hits the "not streamable" conflict.

### Settings › Video › Vertical Output

New rows under Canvas (hidden when the main canvas is vertical):

| Row | Values | Default |
|---|---|---|
| Vertical Size | 720 × 1280, 1080 × 1920 | 1080 × 1920 |
| Vertical Layout | Crop Center, Fit + Blur, Split Screen (the existing `VerticalLayout`) | Fit + Blur |
| Vertical Bitrate | kbps, 1000–20000 | 6000 |

Frame rate is the main canvas's. The existing "Vertical Layout" row (used when the main canvas
is vertical) stays as is; the new rows are their own settings (`vertical_output` in
`settings.json`).

### Preview tab

- A two-button tab strip, **Landscape | Vertical**, above the preview, only when the main canvas
  is landscape. The choice is remembered (`settings.json`).
- The preview thread draws only the chosen canvas. The vertical picture is shown at its 9:16
  shape, centered, with the void color either side.
- Scene editing (dragging layers on the preview) works on the Landscape tab only; on the Vertical
  tab the preview is view-only, and a note says layers are placed on the Landscape tab.

### Failure

- The vertical stage or encoder failing to start (no second hardware encoder session, for
  example) fails only the vertical targets, with the reason in the status bar ("Vertical output:
  …"); landscape targets and the recording go on.
- A vertical target dropping reconnects on its own like any target today.

## Constraints

- Windows 10 and 11, D3D11, Media Foundation hardware encoders (NVENC, AMF, Quick Sync); a
  software H.264 encoder is used when there is no hardware one, as today.
- No new dependencies.
- Every new `tr!` text in all ten translation tables with the same `{}` holes, LF line endings.
- `cargo test` and `cargo clippy --all-targets -- -D warnings` pass.

## Calls made while checking this design (mine, for the owner to check)

- The vertical encoder uses the graphics card and encoder preference chosen in Settings › Output
  (`VideoChoice.adapter`, `preference`), with the codec forced to H.264.
- Stream Delay: "Discard Delay & Stop" and the flush on stop act on both `Outputs`; the delay
  shown is the longer of the two.
- A TikTok target added as an extra target takes a pasted key, as today; set to Vertical by
  default like the main one.

## Left to the builder

- Where the vertical output lives in `Shared` and how it is started and stopped, as long as the
  rules above hold.
- How the preview thread switches canvas.
- The tab strip's look, using the existing theme (`pal()`) and the `toned` button style.

## Testing

- Unit: the vertical composition comes from a clone (the scene in the config is unchanged); a
  target's canvas choice routes its sink to the right `Outputs`; TikTok defaults to Vertical; old
  settings load as `Main`; with a vertical main canvas no second canvas is made.
- Pipeline test (as the existing `capture` tests do with a small canvas): a session with a
  vertical output composes and encodes both canvases from one capture, with packets reaching
  both `Outputs`.
- By hand (owner): stream to TikTok (vertical) and YouTube (landscape) at once for 10 minutes;
  check both pictures, sound sync, CPU/GPU load, and that stopping one target leaves the other.
