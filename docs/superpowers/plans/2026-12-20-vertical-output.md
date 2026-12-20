# Vertical Output Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** One session streams a 9:16 canvas and the landscape canvas at once, each target choosing its canvas, with a Landscape | Vertical preview tab.

**Architecture:** The Windows capture `Shared` gains an optional vertical output: a second `Stage` fed the same capture and webcam pictures, its own `Encoder` (H.264, joining the session's running clock) and its own `Outputs` holding the vertical stream sinks. The app builds the vertical composition from a clone of the scene laid out with `Scene::apply_vertical_layout`, routes each target's sink by its `TargetCanvas`, and tells the preview thread which stage to show.

**Tech Stack:** Rust 2024, eframe/egui 0.38, D3D11 compositor (`src/win/compositor.rs`), Media Foundation encoder (`src/win/encoder.rs`), RTMP (`src/rtmp.rs`).

**Spec:** `docs/superpowers/specs/2026-12-20-vertical-output-design.md`

## Global Constraints

- Older `settings.json` files load unchanged in behavior: every target `TargetCanvas::Main`, preview tab Landscape.
- Vertical output defaults: size 1080 × 1920 (`CanvasMode::Vertical1080`), layout `VerticalLayout::FitBlur`, bitrate 6000 kbps, kept within 1000–20000.
- The vertical encoder is always H.264, CBR, at the stream's keyframe interval and audio bitrate, Track 1 only, at the main canvas's fps, on the graphics card and encoder preference of Settings › Output.
- With the main canvas vertical (Settings › Video › Canvas), no second canvas is made; `TargetCanvas::Vertical` targets use the main one and the preview tab strip is hidden.
- A vertical failure never stops the landscape stream or the recording; its message starts "Vertical output: ".
- Nothing extra is drawn or encoded when no stream target uses Vertical and the Landscape tab is shown.
- The scene in the settings is never changed by the vertical layout (a clone is laid out).
- Every new `tr!` English text is in all ten tables `src/i18n/{de,fr,id,it,ja,pl,pt_br,ru,zh_hans,zh_hant}.rs` with the same `{}` holes; those files keep LF line endings.
- The Linux build keeps compiling: the new `Session` methods exist there as no-ops.
- Each task ends with `cargo test` and `cargo clippy --all-targets -- -D warnings` passing (PowerShell: prefix `$env:Path += ";$env:USERPROFILE\.cargo\bin";`).

## Review Focus

1. A vertical encoder joining a live session must not restart the shared clock: the landscape stream's timestamps keep going up (Task 2 test `a_second_encoder_joins_the_running_clock`).
2. A scene switch with a fade while the vertical canvas exists: both canvases fade to the new scene, neither keeps the old composition (Task 4 test `a_scene_change_reaches_both_canvases`).
3. Settings › Video › Canvas switched to vertical while the vertical output runs: the second canvas goes and vertical targets are routed to the main outputs (Task 5 test `targets_follow_the_main_canvas_when_it_is_vertical`).
4. The vertical encoder cannot start (no hardware session left): landscape targets still start and the status says "Vertical output: …" (Task 5 test `a_failed_vertical_encoder_leaves_the_landscape_targets`).
5. A stream joining a recording that already runs, then stopping while the recording goes on: the vertical encoder starts on the running session and stops with the stream; the recording file is untouched (Task 5 test `the_vertical_encoder_lives_as_long_as_the_stream`).

---

### Task 1: Settings for the vertical output and each target's canvas

**Files:**
- Modify: `src/config.rs`

**Interfaces:**
- Produces:
  - `pub enum TargetCanvas { #[default] Main, Vertical }` (serde, `Clone, Copy, PartialEq, Eq, Debug, Default`), with `pub const ALL: [Self; 2]`.
  - `StreamConfig.canvas: TargetCanvas` and `ExtraStreamTarget.canvas: TargetCanvas`.
  - `pub struct VerticalOutput { pub size: CanvasMode, pub layout: VerticalLayout, pub bitrate_kbps: u32 }` (serde default: `Vertical1080`, `FitBlur`, 6000).
  - `pub enum PreviewTab { #[default] Landscape, Vertical }` (serde).
  - `Config.vertical_output: VerticalOutput`, `Config.preview_tab: PreviewTab`.
  - `Config::vertical_size(&self) -> Option<(u32, u32)>`: `None` when `self.canvas.is_vertical()`, else the vertical output's size.
  - `ExtraStreamTarget::switch_service(&mut self, next: StreamService)`: sets `service`, and `canvas = Vertical` when `next == StreamService::TikTokLive`.
  - `StreamConfig::switch_service` also sets `canvas = Vertical` when switching to TikTok LIVE.

- [ ] **Step 1: Write the failing tests** in `config.rs`'s tests:

```rust
#[test]
fn older_settings_send_every_target_the_main_canvas() {
    let c = Config::parse(r#"{"stream":{"extra_targets":[{"id":1,"name":"YT"}]}}"#).unwrap();
    assert_eq!((c.stream.canvas, c.stream.extra_targets[0].canvas), (TargetCanvas::Main, TargetCanvas::Main));
    assert_eq!(c.preview_tab, PreviewTab::Landscape);
    assert_eq!((c.vertical_output.size, c.vertical_output.layout, c.vertical_output.bitrate_kbps), (CanvasMode::Vertical1080, VerticalLayout::FitBlur, 6000));
}

#[test]
fn a_tiktok_target_is_sent_the_vertical_canvas() {
    let mut c = Config::default();
    c.stream.switch_service(StreamService::TikTokLive);
    assert_eq!(c.stream.canvas, TargetCanvas::Vertical);
    let mut extra = ExtraStreamTarget::default();
    extra.switch_service(StreamService::TikTokLive);
    assert_eq!(extra.canvas, TargetCanvas::Vertical);
    extra.switch_service(StreamService::YouTubeRtmps);
    assert_eq!(extra.canvas, TargetCanvas::Vertical, "a choice is not undone by another service");
}

#[test]
fn the_vertical_output_is_kept_in_range_and_absent_on_a_vertical_main_canvas() {
    let mut c = Config::default();
    c.vertical_output.bitrate_kbps = 50;
    c.vertical_output.size = CanvasMode::Landscape;
    let c = c.within_range();
    assert_eq!((c.vertical_output.bitrate_kbps, c.vertical_output.size), (1000, CanvasMode::Vertical1080));
    assert_eq!(c.vertical_size(), Some((1080, 1920)));
    assert_eq!(Config { canvas: CanvasMode::Vertical720, ..c }.vertical_size(), None);
}
```

- [ ] **Step 2: Run them to see them fail**

Run: `cargo test --bin livox config::tests::older_settings_send_every_target_the_main_canvas` → FAIL (types not defined).

- [ ] **Step 3: Implement** the types, fields, defaults, `within_range` clamping (bitrate to 1000–20000; a `Landscape` size back to `Vertical1080`), `vertical_size`, and the two `switch_service` rules. Where the Stream page changes an extra target's service today, call `ExtraStreamTarget::switch_service` instead of assigning `service`.

- [ ] **Step 4: Run all tests and clippy** → PASS.

- [ ] **Step 5: Commit** `config: vertical output settings and a canvas per stream target`.

---

### Task 2: A second stage and encoder in the capture session

**Files:**
- Modify: `src/win/encoder.rs`, `src/win/capture.rs`, `src/linux/capture.rs`, `src/capture.rs`

**Interfaces:**
- Consumes: `Stage`, `Encoder`, `EncoderSettings`, `Outputs` as they are.
- Produces (in `src/capture.rs`, re-exported for both platforms): `pub struct VerticalSetup { pub size: (u32, u32), pub composition: crate::scene::Composition }`.
- Produces on `Session` (Windows; Linux no-ops, `start_vertical_encoder` returning `Err` there):
  - `pub fn set_vertical(&self, setup: Option<VerticalSetup>)`: `Some` makes the vertical stage on the main stage's device (now if the main stage exists, else when `stage_for` makes it) with the composition on its size; `None` stops the vertical encoder and drops the stage.
  - `pub fn set_vertical_composition(&self, composition: Composition, fade: Option<Duration>)`.
  - `pub fn start_vertical_encoder(&self, settings: EncoderSettings) -> Result<(), String>`: needs the vertical stage; the encoder is given `shared.clock` and `shared.encoder_ready` and the vertical `Outputs`. Calling it again while one runs is `Ok(())`.
  - `pub fn stop_vertical_encoder(&self)`: stops it; its outputs' sinks are cleared.
  - `pub fn vertical_outputs(&self) -> Option<Arc<Mutex<Outputs>>>` (only while the encoder runs).
  - `pub fn set_preview_vertical(&self, on: bool)`: the preview thread shows the vertical stage when on and it exists.
- Produces on `Shared`: `pub fn set_vertical(&self, setup: Option<VerticalSetup>)` (what `Session::set_vertical` calls; the tests use it directly), and `pub fn push_audio(&self, pcm: Vec<Vec<u8>>)`: to the main encoder as today, and Track 1 (`pcm[0]`) to the vertical encoder if any.
- Changes: `encode_video` restarts `clock` and sets `started` only when `started` is not already set.

- [ ] **Step 1: Write the failing tests** in `src/win/capture.rs` tests (skip like `the_encoder_goes_on_when_the_capture_changes_or_stops` when there is no device or encoder):
  - `both_canvases_are_drawn_from_one_capture`: a `Shared` with `CanvasSetup::Fixed { size: (64, 36), scale: false }`; `set_vertical(Some(VerticalSetup { size: (36, 64), composition: Composition::capture_only((1, 1), None, false, None) }))` through a `Session`-free helper on `Shared` (`Shared::set_vertical`); `sink.frame(...)` with a solid red 64×36 texture; both stages' snapshots have red at their middle, and the vertical stage's size is `(36, 64)`.
  - `a_second_encoder_joins_the_running_clock`: start the main encoder via `sink.frame`, wait until `encoder_ready`; sleep 200 ms; read `clock.elapsed()` as `before`; start the vertical encoder (`EncoderSettings { output: (36, 64), fps: 30, bitrate: 500_000, cbr: true, keyframe_secs: 2, audio_tracks: 0, audio_bitrate: 128_000, video: VideoChoice { codec: VideoCodec::H264, ..default } }`); after 300 ms, `clock.elapsed() >= before + 250 ms`, and the vertical encoder's `stats().0 > 0`.
- [ ] **Step 2: Run them to see them fail** (`cargo test --bin livox capture::tests::both_canvases`).
- [ ] **Step 3: Implement**:
  - In `encode_video`: `if !inner.started.load(Ordering::Acquire) { inner.clock.restart(); inner.started.store(true, Ordering::Release); }`.
  - In `Shared`: `vertical: Mutex<Option<VerticalOutputState>>` (stage, `Option<Encoder>`, `Arc<Mutex<Outputs>>`) and `vertical_setup: Mutex<Option<VerticalSetup>>`, `preview_vertical: AtomicBool`.
  - Feed the vertical stage wherever the main one is fed: `Sink::frame` (`push_capture`), `Shared::push_camera` / `clear_camera`, `Session::switch_source` (`clear_capture`), `set_webcam_place`, and fades in `set_vertical_composition`. Call `set_output_active(true)` on the vertical stage while its encoder runs.
  - `preview_loop` picks the vertical stage when `preview_vertical` is set and it exists.
  - `app.rs`'s mixer closure calls `shared.push_audio(pcm)`.
  - `Session::stop` stops the vertical encoder before handing back the main one.
- [ ] **Step 4: Run all tests and clippy** → PASS.
- [ ] **Step 5: Commit** `capture: an optional vertical stage and encoder beside the main canvas`.

---

### Task 3: Text and images cached per canvas height

**Files:**
- Modify: `src/overlay.rs`

**Interfaces:**
- `Overlays::bitmap(&mut self, item: &SceneItem, canvas_height: u32)` keeps its signature; entries are kept per `(item id, canvas_height)`, so a 1080 and a 1920 picture of the same text both stay cached. `error`, `retain` and `forget` act on every height of an id.

- [ ] **Step 1: Write the failing test** `a_text_is_kept_for_each_canvas_height`: a static text item; `bitmap(item, 1080)` then `bitmap(item, 1920)` then `bitmap(item, 1080)` again; the third is `Arc::ptr_eq` with the first; `forget(id)` drops both.
- [ ] **Step 2: Run it to see it fail.**
- [ ] **Step 3: Implement** the keyed entries.
- [ ] **Step 4: Run all tests and clippy** → PASS.
- [ ] **Step 5: Commit** `overlay: keep a picture per canvas height`.

---

### Task 4: The vertical composition and the preview tab

**Files:**
- Modify: `src/app/scene_ui.rs`, `src/app.rs`, `src/i18n/*.rs`

**Interfaces:**
- Consumes: Task 1 config, Task 2 `Session` methods, Task 3 cache.
- Produces:
  - `App::build_vertical_composition(&mut self) -> Option<Composition>` (scene_ui.rs): `None` when `config.vertical_size()` is `None`; otherwise the active scene **cloned**, `apply_vertical_layout(config.vertical_output.layout)`, then `composition(size, …)` with the same bitmap rules as `build_composition` (overlays at the vertical height; phone bars applied the same way). While a region is picked, `None`.
  - `RecState::Active` gains `vertical_live: bool` (a vertical encoder runs for this stream; always `false` until Task 5 sets it).
  - `App::vertical_wanted(&self) -> bool`: `config.vertical_size().is_some()` and (`config.preview_tab == PreviewTab::Vertical` or the active session's `vertical_live`).
  - `App::sync_vertical(&mut self, fade: Option<Duration>)`: on the shown session, `set_vertical(None)` when not wanted; otherwise `set_vertical(Some(..))` once and `set_vertical_composition` when the composition changed (kept in `scene_ui.pushed_vertical`), and `set_preview_vertical(tab == Vertical)`. Called at the end of `push_composition`, `apply_source_change` (with its fade), `restart_preview`, `start_session`, and after Settings' OK.
  - The tab strip above the preview: two `toned` buttons `tr!("Horizontal", "Landscape")` and `tr!("Vertical", "Vertical")`, shown only when `config.vertical_size()` is `Some`. Clicking sets `config.preview_tab`, saves, and calls `sync_vertical(None)`. On the Vertical tab the preview keeps the 9:16 shape centered on `pal().void`, layer dragging and selection on the preview are off, and a small line under it says `tr!("Las capas se colocan en la pestaña Horizontal.", "Layers are placed on the Landscape tab.")`.
- [ ] **Step 1: Write the failing tests** (app.rs tests, using the existing test `App` setup):
  - `the_vertical_composition_lays_out_a_copy_of_the_scene`: config with a capture item and a webcam, `vertical_output.layout = SplitScreen`; `build_vertical_composition()` is `Some` with canvas `(1080, 1920)`; `config.scene()` is equal to before the call.
  - `no_vertical_composition_on_a_vertical_main_canvas`: `config.canvas = Vertical1080` → `None`.
  - `a_scene_change_reaches_both_canvases`: with `preview_tab = Vertical`, switching to another scene changes both `scene_ui.pushed` and `scene_ui.pushed_vertical`.
- [ ] **Step 2: Run them to see them fail.**
- [ ] **Step 3: Implement**, adding the two new texts to all ten tables.
- [ ] **Step 4: Run all tests and clippy** → PASS.
- [ ] **Step 5: Commit** `app: vertical composition and a Landscape | Vertical preview tab`.

---

### Task 5: Sending each target its canvas

**Files:**
- Modify: `src/app.rs`, `src/app/stream_ui.rs`, `src/i18n/*.rs`

**Interfaces:**
- Consumes: Tasks 1, 2, 4.
- Produces:
  - `fn route(main_vertical: bool, canvas: TargetCanvas) -> TargetCanvas` (stream_ui.rs, pure): `Main` when `main_vertical`, else `canvas`.
  - `App::vertical_encoder_settings(&self) -> EncoderSettings` per the Global Constraints (`bitrate = vertical_output.bitrate_kbps * 1000`).
  - `App::stream_meta_for(&self, canvas: TargetCanvas) -> Option<StreamMeta>`: today's `stream_meta` for `Main`; the vertical size, fps and bitrate for `Vertical`.
  - Starting a stream: if any enabled target routes to `Vertical`, `sync_vertical` then `start_vertical_encoder`; on error, status `tr!("Salida vertical: {}", "Vertical output: {}", e)` and those targets are not started (the main target too, if vertical; extras on Main still start). Each sink goes to `session.shared.outputs` or `session.vertical_outputs()` by route; the stream delay is set on both.
  - Stop Streaming / delay flush / Discard Delay & Stop act on both outputs (`start_delay_flush` true if either holds something; flushed when both are); once no stream runs, `stop_vertical_encoder` and `vertical_live = false`, then `sync_vertical(None)`.
- [ ] **Step 1: Write the failing tests**:
  - `targets_follow_the_main_canvas_when_it_is_vertical`: `route(true, Vertical) == Main`, `route(false, Vertical) == Vertical`, `route(false, Main) == Main`.
  - `the_vertical_encoder_settings_follow_the_stream`: with stream keyframe 3 s, audio 160 kbps, vertical 720 at 4500 kbps, fps 30: settings are `(720, 1280)`, 30 fps, 4_500_000, CBR, keyframe 3, H.264, audio 160_000, one track with audio inputs.
  - `a_failed_vertical_encoder_leaves_the_landscape_targets` and `the_vertical_encoder_lives_as_long_as_the_stream`: drive the start/stop logic through a helper that takes the encoder start as a closure (`start: impl FnOnce() -> Result<(), String>`) and returns which targets start, so it runs without a GPU.
- [ ] **Step 2: Run them to see them fail.**
- [ ] **Step 3: Implement**, adding the new text to all ten tables.
- [ ] **Step 4: Run all tests and clippy** → PASS.
- [ ] **Step 5: Commit** `stream: send each target the canvas it asks for`.

---

### Task 6: Settings rows

**Files:**
- Modify: `src/app.rs` (Settings › Video), `src/app/stream_ui.rs` and the Stream page target rows, `src/i18n/*.rs`

**Interfaces:**
- Settings › Video, under Canvas, only when `draft.canvas` is landscape: group title `tr!("Salida vertical", "Vertical Output")`; rows `tr!("Tamaño vertical", "Vertical Size")` (combo of `Vertical720`, `Vertical1080` with their existing labels), `tr!("Diseño vertical", "Vertical Layout")` (existing text; `VerticalLayout::ALL`), `tr!("Bitrate vertical", "Vertical Bitrate")` (`DragValue` 1000–20000, suffix " kbps").
- Stream page, the main target and each extra target: a row `tr!("Lienzo", "Canvas")` (existing text) with a combo of `TargetCanvas::ALL` labelled `tr!("Principal", "Main")` / `tr!("Vertical", "Vertical")`, disabled with hover `tr!("El lienzo principal ya es vertical.", "The main canvas is already vertical.")` when `draft.canvas` is vertical.
- `apply_settings` copies `vertical_output`, `stream.canvas` (with the rest of `stream`) and calls `sync_vertical(None)` when they changed.
- [ ] **Step 1: Write the failing test** `ok_in_settings_copies_the_vertical_output`: draft with `vertical_output = { Vertical720, CropCenter, 3500 }` and `stream.canvas = Vertical`; after `apply_settings`, the config has both.
- [ ] **Step 2: Run it to see it fail.**
- [ ] **Step 3: Implement**, adding new texts to all ten tables.
- [ ] **Step 4: Run all tests and clippy** → PASS.
- [ ] **Step 5: Commit** `settings: vertical output rows and a canvas per target`.

---

### Task 7: Docs and a look at the real app

**Files:**
- Modify: `CHANGELOG.md` (`[Unreleased]` › Added), `README.md` (features list)

- [ ] **Step 1:** CHANGELOG entry: "**Vertical output.** Stream a 9:16 canvas and the landscape one at once: each stream target picks Main or Vertical (TikTok picks Vertical), Settings › Video › Vertical Output sets its size, layout and bitrate, and a Landscape | Vertical tab above the preview shows either." README: one line in the features list.
- [ ] **Step 2:** `cargo build --release`; copy `target\release\livox.exe` to a scratch folder with a `settings.json` of `{"preview_tab":"Vertical","check_updates":false}` (portable copy, so the owner's settings are untouched); start it, wait 6 s, screenshot the window; the preview shows a 9:16 picture with the tab strip. Stop it.
- [ ] **Step 3:** Full `cargo test` and clippy → PASS.
- [ ] **Step 4: Commit** `docs: vertical output`.
- [ ] **Step 5:** Hand the owner the by-hand checklist from the spec's Testing section (10 minutes TikTok vertical + YouTube landscape; picture, sound sync, GPU load, one target stopping alone).
