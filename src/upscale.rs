//! Post-recording upscale: once a recording is saved (never while one runs, or a stream), FFmpeg
//! makes a 1440p or 4K copy of it in the background, Lanczos-scaled and sharpened with AMD
//! FidelityFX CAS, the audio tracks copied as they are. YouTube gives a 1440p or 4K upload its
//! better codecs (VP9, AV1), so a 1080p recording looks sharper there once upscaled.
//!
//! FFmpeg is not shipped: it is looked for where the user chose, next to livox.exe, then in
//! `PATH`. Its hardware encoders are tried once per process on a tiny clip (`ffmpeg -encoders`
//! lists NVENC on cards that do not have it, a GT 1030 for one); libx264 is the sure fallback, and
//! a job whose hardware encoder fails anyway is encoded again with it.

use std::collections::{HashMap, VecDeque};
use std::ffi::OsString;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU8, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::config::{PostUpscaleConfig, UpscaleQuality, UpscaleTarget};
use crate::i18n::tr;

/// What a hardware encoder probe may take before it counts as failed.
const PROBE_TIMEOUT: Duration = Duration::from_secs(20);

/// The H.264 encoders an upscale may use, in the order they are tried.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum VideoEncoder {
    Nvenc,
    Qsv,
    Amf,
    X264,
}

impl VideoEncoder {
    pub const PROBE_ORDER: [Self; 4] = [Self::Nvenc, Self::Qsv, Self::Amf, Self::X264];

    /// FFmpeg's name for it.
    pub fn codec(self) -> &'static str {
        match self {
            Self::Nvenc => "h264_nvenc",
            Self::Qsv => "h264_qsv",
            Self::Amf => "h264_amf",
            Self::X264 => "libx264",
        }
    }

    /// What Settings shows.
    pub fn label(self) -> &'static str {
        match self {
            Self::Nvenc => "NVENC",
            Self::Qsv => "QSV",
            Self::Amf => "AMF",
            Self::X264 => "x264",
        }
    }

    /// The encoder's arguments for `quality`: constant quality (CRF, CQ, ICQ or CQP), no bitrate.
    pub fn args(self, quality: UpscaleQuality) -> Vec<&'static str> {
        let pick = |fast, balanced, high| match quality {
            UpscaleQuality::Fast => fast,
            UpscaleQuality::Balanced => balanced,
            UpscaleQuality::High => high,
        };
        let q = pick("20", "18", "16");
        match self {
            Self::X264 => vec!["-c:v", self.codec(), "-preset", pick("veryfast", "fast", "medium"), "-crf", q, "-pix_fmt", "yuv420p"],
            Self::Nvenc => vec!["-c:v", self.codec(), "-preset", pick("p4", "p5", "p6"), "-rc", "vbr", "-cq", q, "-b:v", "0", "-pix_fmt", "yuv420p"],
            // ICQ: a global quality without a bitrate; Quick Sync takes NV12.
            Self::Qsv => vec!["-c:v", self.codec(), "-preset", pick("veryfast", "medium", "slower"), "-global_quality", q, "-look_ahead", "0", "-pix_fmt", "nv12"],
            Self::Amf => vec!["-c:v", self.codec(), "-quality", pick("speed", "balanced", "quality"), "-rc", "cqp", "-qp_i", q, "-qp_p", q, "-qp_b", q, "-pix_fmt", "yuv420p"],
        }
    }
}

/// FFmpeg as found on this computer: where, the encoder that works, and whether it has `cas`.
#[derive(Clone, Debug, PartialEq)]
pub struct Toolkit {
    pub ffmpeg: PathBuf,
    pub encoder: VideoEncoder,
    pub cas: bool,
}

/// A command with no console window (and nothing to read from), below normal priority: the
/// game and anything else the user does come first.
fn quiet(program: &Path) -> Command {
    let mut command = Command::new(program);
    command.stdin(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        const BELOW_NORMAL_PRIORITY_CLASS: u32 = 0x0000_4000;
        command.creation_flags(CREATE_NO_WINDOW | BELOW_NORMAL_PRIORITY_CLASS);
    }
    command
}

/// FFmpeg: `custom` if it is there, else next to livox.exe, else in `PATH`.
pub fn find_ffmpeg(custom: Option<&Path>) -> Option<PathBuf> {
    if let Some(path) = custom.filter(|p| p.is_file()) {
        return Some(path.to_owned());
    }
    let name = if cfg!(windows) { "ffmpeg.exe" } else { "ffmpeg" };
    let beside = std::env::current_exe().ok().and_then(|exe| exe.parent().map(|dir| dir.join(name)));
    let in_path = std::env::var_os("PATH").into_iter().flat_map(|paths| std::env::split_paths(&paths).collect::<Vec<_>>()).map(|dir| dir.join(name));
    beside.into_iter().chain(in_path).find(|p| p.is_file())
}

/// Whether `encoder` makes one frame of a small black clip: listed is not enough.
fn encodes(ffmpeg: &Path, encoder: VideoEncoder) -> bool {
    let mut command = quiet(ffmpeg);
    command
        .args(["-hide_banner", "-loglevel", "error", "-f", "lavfi", "-i", "color=c=black:s=256x256:d=0.04", "-frames:v", "1"])
        .args(encoder.args(UpscaleQuality::Balanced))
        .args(["-f", "null", "-"])
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let Ok(mut child) = command.spawn() else { return false };
    let start = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return status.success(),
            Ok(None) if start.elapsed() < PROBE_TIMEOUT => thread::sleep(Duration::from_millis(20)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return false;
            }
        }
    }
}

/// Whether this FFmpeg has the `cas` filter (builds without it sharpen nothing).
fn has_cas(ffmpeg: &Path) -> bool {
    let Ok(out) = quiet(ffmpeg).args(["-hide_banner", "-filters"]).stderr(Stdio::null()).output() else { return false };
    String::from_utf8_lossy(&out.stdout).lines().any(|l| l.split_whitespace().nth(1) == Some("cas"))
}

/// FFmpeg at `ffmpeg`, its encoder tried once per process (and kept).
pub fn toolkit(ffmpeg: &Path) -> Result<Toolkit, String> {
    static PROBED: Mutex<Option<HashMap<PathBuf, Toolkit>>> = Mutex::new(None);
    if let Some(found) = PROBED.lock().unwrap_or_else(|e| e.into_inner()).as_ref().and_then(|m| m.get(ffmpeg)) {
        return Ok(found.clone());
    }
    let runs = quiet(ffmpeg).arg("-version").stdout(Stdio::null()).stderr(Stdio::null()).status().is_ok_and(|s| s.success());
    if !runs {
        return Err(tr!("FFmpeg no se pudo ejecutar", "FFmpeg could not be run").into());
    }
    // libx264 last, and kept even if its probe fails: the job then says why.
    let encoder = VideoEncoder::PROBE_ORDER.into_iter().find(|&e| e == VideoEncoder::X264 || encodes(ffmpeg, e)).unwrap_or(VideoEncoder::X264);
    let found = Toolkit { ffmpeg: ffmpeg.to_owned(), encoder, cas: has_cas(ffmpeg) };
    PROBED.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert_with(HashMap::new).insert(ffmpeg.to_owned(), found.clone());
    Ok(found)
}

/// What Settings shows of FFmpeg.
#[derive(Clone, Debug, PartialEq)]
pub enum Detection {
    Checking,
    Missing,
    Broken(String),
    Found(Toolkit),
}

/// FFmpeg as found for `custom` (`None`: next to livox.exe or in `PATH`), looked for in the
/// background the first time it is asked (a repaint follows).
pub fn detection(custom: Option<&Path>, ctx: &eframe::egui::Context) -> Detection {
    static FOUND: Mutex<Option<HashMap<Option<PathBuf>, Detection>>> = Mutex::new(None);
    let key = custom.map(Path::to_owned);
    let mut found = FOUND.lock().unwrap_or_else(|e| e.into_inner());
    let map = found.get_or_insert_with(HashMap::new);
    if let Some(d) = map.get(&key) {
        return d.clone();
    }
    map.insert(key.clone(), Detection::Checking);
    drop(found);
    let ctx = ctx.clone();
    let _ = thread::Builder::new().name("find-ffmpeg".into()).spawn(move || {
        let result = match find_ffmpeg(key.as_deref()) {
            None => Detection::Missing,
            Some(ffmpeg) => toolkit(&ffmpeg).map_or_else(Detection::Broken, Detection::Found),
        };
        FOUND.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert_with(HashMap::new).insert(key, result);
        ctx.request_repaint();
    });
    Detection::Checking
}

/// A video's picture size and length, as FFmpeg reads it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MediaInfo {
    pub width: u32,
    pub height: u32,
    pub duration: Option<Duration>,
    pub audio_streams: usize,
}

/// `hh:mm:ss.xx` as a duration.
fn clock_time(text: &str) -> Option<Duration> {
    let mut parts = text.trim().split(':');
    let (h, m, s) = (parts.next()?.parse::<u64>().ok()?, parts.next()?.parse::<u64>().ok()?, parts.next()?.parse::<f64>().ok()?);
    (parts.next().is_none() && s >= 0.0).then(|| Duration::from_secs(h * 3600 + m * 60) + Duration::from_secs_f64(s))
}

/// The first video stream's size, the length and the number of audio streams in what
/// `ffmpeg -i` writes about its input.
pub fn parse_media_info(log: &str) -> Option<MediaInfo> {
    let duration = log.lines().find_map(|l| l.trim().strip_prefix("Duration:")).and_then(|rest| clock_time(rest.split(',').next()?));
    let size = log.lines().filter(|l| l.contains("Stream #") && l.contains("Video:")).find_map(|l| {
        let after = &l[l.find("Video:")?..];
        after.split([' ', ',']).find_map(|token| {
            let (w, h) = token.split_once('x')?;
            let (w, h) = (w.parse::<u32>().ok()?, h.parse::<u32>().ok()?);
            (w > 0 && h > 0).then_some((w, h))
        })
    })?;
    let audio_streams = log.lines().filter(|l| l.contains("Stream #") && l.contains("Audio:")).count();
    Some(MediaInfo { width: size.0, height: size.1, duration, audio_streams })
}

/// The picture size and length of the video at `path`.
pub fn media_info(ffmpeg: &Path, path: &Path) -> Result<MediaInfo, String> {
    let out = quiet(ffmpeg).arg("-hide_banner").arg("-i").arg(path).stdout(Stdio::null()).output().map_err(|e| e.to_string())?;
    let log = String::from_utf8_lossy(&out.stderr);
    parse_media_info(&log).ok_or_else(|| tr!("no se pudo leer el vídeo: {}", "could not read the video: {}", log.lines().last().unwrap_or("").trim()))
}

/// The size a `(width, height)` video is upscaled to for `target`, its aspect ratio kept, both
/// sides even: within the target's landscape box, or its portrait one for a vertical video.
/// `None` when the video is already that large (nothing would be gained).
pub fn target_size((w, h): (u32, u32), target: UpscaleTarget) -> Option<(u32, u32)> {
    if w == 0 || h == 0 {
        return None;
    }
    let (long, short) = target.sides();
    let (bw, bh) = if w >= h { (long, short) } else { (short, long) };
    let factor = (bw as f64 / w as f64).min(bh as f64 / h as f64);
    if factor <= 1.0 {
        return None;
    }
    let even = |v: f64, most: u32| (((v / 2.0).round() as u32) * 2).clamp(2, most);
    let size = (even(w as f64 * factor, bw), even(h as f64 * factor, bh));
    (size.0 > w || size.1 > h).then_some(size)
}

/// The scale (Lanczos, BT.709 kept, limited range), the frames tagged BT.709 (FFmpeg 7 and
/// later write the frames' own colour tags, unknown for a recording without them, over
/// `-color_primaries`), and, with `sharpen`, CAS.
pub fn video_filter((w, h): (u32, u32), sharpen: Option<f32>) -> String {
    let scale = format!(
        "scale={w}:{h}:flags=lanczos:in_color_matrix=bt709:out_color_matrix=bt709:in_range=tv:out_range=tv,setparams=color_primaries=bt709:color_trc=bt709:colorspace=bt709:range=tv"
    );
    match sharpen {
        Some(strength) => format!("{scale},cas=strength={strength:.2}"),
        None => scale,
    }
}

/// FFmpeg's arguments for one upscale of `input` into `output`.
pub fn ffmpeg_args(input: &Path, output: &Path, size: (u32, u32), sharpen: Option<f32>, encoder: VideoEncoder, quality: UpscaleQuality) -> Vec<OsString> {
    let mut args: Vec<OsString> = ["-hide_banner", "-nostdin", "-y", "-i"].map(OsString::from).into();
    args.push(input.into());
    let rest = ["-map", "0:v:0", "-map", "0:a?", "-vf"].map(OsString::from);
    args.extend(rest);
    args.push(video_filter(size, sharpen).into());
    args.extend(encoder.args(quality).into_iter().map(OsString::from));
    let tail = [
        "-c:a", "copy", "-colorspace", "bt709", "-color_primaries", "bt709", "-color_trc", "bt709", "-color_range", "tv", "-movflags", "+faststart", "-progress", "pipe:1",
        "-nostats", "-loglevel", "error",
    ];
    args.extend(tail.map(OsString::from));
    args.push(output.into());
    args
}

/// Where the upscaled copy of `input` goes: `<stem>_<tag>.mp4` beside it, or `<stem>_<tag>
/// (2).mp4` and on when that (or its unfinished file) is there already.
pub fn output_path(input: &Path, tag: &str) -> PathBuf {
    let dir = input.parent().unwrap_or(Path::new(""));
    let stem = input.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    (1..)
        .map(|n| if n == 1 { dir.join(format!("{stem}_{tag}.mp4")) } else { dir.join(format!("{stem}_{tag} ({n}).mp4")) })
        .find(|p| !p.exists() && !temp_path(p).exists())
        .expect("a free name")
}

/// The file an upscale writes until it is done: `<output stem>.upscaling.mp4`.
pub fn temp_path(output: &Path) -> PathBuf {
    let stem = output.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    output.with_file_name(format!("{stem}.upscaling.mp4"))
}

/// One line of `-progress pipe:1`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Progress {
    /// Encoded up to this point of the video.
    Time(Duration),
    End,
}

pub fn parse_progress(line: &str) -> Option<Progress> {
    let (key, value) = line.trim().split_once('=')?;
    match key {
        "out_time_us" => value.trim().parse::<i64>().ok().map(|us| Progress::Time(Duration::from_micros(us.max(0) as u64))),
        "progress" if value.trim() == "end" => Some(Progress::End),
        _ => None,
    }
}

/// How far, 0 to 100, `done` of a `total`-long video is.
pub fn percent(done: Duration, total: Option<Duration>) -> u8 {
    match total {
        Some(total) if !total.is_zero() => (done.as_secs_f64() / total.as_secs_f64() * 100.0).clamp(0.0, 100.0) as u8,
        _ => 0,
    }
}

/// A recording to upscale, with the settings it was saved with.
#[derive(Clone, Debug, PartialEq)]
pub struct Job {
    pub input: PathBuf,
    pub settings: PostUpscaleConfig,
}

/// How an upscale ended.
#[derive(Debug)]
pub enum Outcome {
    Done { output: PathBuf, encoder: VideoEncoder, took: Duration, replaced: bool },
    /// The video is `size` already: as large as the target, or larger.
    Skipped { size: (u32, u32) },
    Cancelled,
    /// A recording or a stream started: the job waits in the queue again.
    Paused(Job),
    NoFfmpeg,
    Failed(String),
}

const RUN: u8 = 0;
const CANCEL: u8 = 1;
const PAUSE: u8 = 2;

/// Stops a job: the request, and FFmpeg while it runs, to end at once.
#[derive(Default)]
struct Stop {
    request: AtomicU8,
    child: Mutex<Option<Child>>,
}

impl Stop {
    fn request(&self, what: u8) {
        if self.request.compare_exchange(RUN, what, Ordering::AcqRel, Ordering::Acquire).is_ok()
            && let Some(child) = self.child.lock().unwrap_or_else(|e| e.into_inner()).as_mut()
        {
            let _ = child.kill();
        }
    }

    fn requested(&self) -> u8 {
        self.request.load(Ordering::Acquire)
    }
}

struct Running {
    tag: &'static str,
    /// 0 to 100.
    progress: Arc<AtomicU32>,
    stop: Arc<Stop>,
    thread: JoinHandle<Outcome>,
}

/// What the status bar shows of the upscales.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum View {
    Running { tag: &'static str, percent: u32, queued: usize },
    Queued(usize),
}

/// The upscales: one at a time, the others queued, none while a recording or a stream runs.
#[derive(Default)]
pub struct Upscaler {
    queue: VecDeque<Job>,
    running: Option<Running>,
}

impl Upscaler {
    pub fn push(&mut self, job: Job) {
        self.queue.push_back(job);
    }

    /// Collects the job that ended, if one did, and starts the next one unless `busy` (a
    /// recording or a stream runs), which also stops the one running: it is queued again.
    pub fn tick(&mut self, busy: bool) -> Option<Outcome> {
        let mut ended = None;
        if self.running.as_ref().is_some_and(|r| r.thread.is_finished()) {
            let running = self.running.take().expect("checked above");
            match running.thread.join() {
                Ok(Outcome::Paused(job)) => self.queue.push_front(job),
                Ok(outcome) => ended = Some(outcome),
                Err(_) => ended = Some(Outcome::Failed("panic".into())),
            }
        }
        match &self.running {
            Some(running) if busy => running.stop.request(PAUSE),
            None if !busy => {
                if let Some(job) = self.queue.pop_front() {
                    self.running = Some(start(job));
                }
            }
            _ => {}
        }
        ended
    }

    pub fn view(&self) -> Option<View> {
        match &self.running {
            Some(r) => Some(View::Running { tag: r.tag, percent: r.progress.load(Ordering::Relaxed), queued: self.queue.len() }),
            None if !self.queue.is_empty() => Some(View::Queued(self.queue.len())),
            None => None,
        }
    }

    /// Cancels every upscale: the one running (its unfinished file deleted) and those queued.
    pub fn cancel_all(&mut self) {
        self.queue.clear();
        if let Some(running) = &self.running {
            running.stop.request(CANCEL);
        }
    }

    /// Cancels and waits for the one running (LiVox closing).
    fn shut_down(&mut self) {
        self.cancel_all();
        if let Some(running) = self.running.take() {
            let _ = running.thread.join();
        }
    }
}

impl Drop for Upscaler {
    fn drop(&mut self) {
        self.shut_down();
    }
}

fn start(job: Job) -> Running {
    let tag = job.settings.target.tag();
    let progress = Arc::new(AtomicU32::new(0));
    let stop = Arc::new(Stop::default());
    let thread = {
        let (progress, stop) = (progress.clone(), stop.clone());
        thread::Builder::new().name("upscale".into()).spawn(move || run(job, &progress, &stop)).unwrap_or_else(|e| {
            let message = e.to_string();
            thread::spawn(move || Outcome::Failed(message))
        })
    };
    Running { tag, progress, stop, thread }
}

/// What ended an FFmpeg run other than success.
enum Stopped {
    By(u8),
    Failed(String),
}

/// One upscale, from finding FFmpeg to the finished file.
fn run(job: Job, progress: &AtomicU32, stop: &Stop) -> Outcome {
    let settings = &job.settings;
    let Some(ffmpeg) = find_ffmpeg(settings.ffmpeg_path.as_deref()) else { return Outcome::NoFfmpeg };
    let kit = match toolkit(&ffmpeg) {
        Ok(kit) => kit,
        Err(e) => return Outcome::Failed(e),
    };
    let info = match media_info(&ffmpeg, &job.input) {
        Ok(info) => info,
        Err(e) => return Outcome::Failed(e),
    };
    let Some(size) = target_size((info.width, info.height), settings.target) else {
        return Outcome::Skipped { size: (info.width, info.height) };
    };
    let output = output_path(&job.input, settings.target.tag());
    let temp = temp_path(&output);
    let sharpen = settings.sharpen.strength().filter(|_| kit.cas);
    let started = Instant::now();
    // The encoder found, then libx264 once if that one fails on this video after all.
    let encoders = std::iter::once(kit.encoder).chain((kit.encoder != VideoEncoder::X264).then_some(VideoEncoder::X264));
    let mut failure = String::new();
    let mut used = None;
    for encoder in encoders {
        let _ = std::fs::remove_file(&temp);
        progress.store(0, Ordering::Relaxed);
        let args = ffmpeg_args(&job.input, &temp, size, sharpen, encoder, settings.quality);
        match encode(&ffmpeg, &args, info.duration, progress, stop) {
            Ok(()) => {
                used = Some(encoder);
                break;
            }
            Err(Stopped::By(why)) => {
                let _ = std::fs::remove_file(&temp);
                return if why == PAUSE { Outcome::Paused(job) } else { Outcome::Cancelled };
            }
            Err(Stopped::Failed(e)) => failure = e,
        }
    }
    let Some(encoder) = used else {
        let _ = std::fs::remove_file(&temp);
        return Outcome::Failed(failure);
    };
    if std::fs::metadata(&temp).map_or(0, |m| m.len()) == 0 {
        let _ = std::fs::remove_file(&temp);
        return Outcome::Failed(tr!("FFmpeg no escribió nada", "FFmpeg wrote nothing").into());
    }
    if let Err(e) = std::fs::rename(&temp, &output) {
        let _ = std::fs::remove_file(&temp);
        return Outcome::Failed(e.to_string());
    }
    let replaced = settings.replace_original && std::fs::remove_file(&job.input).is_ok();
    progress.store(100, Ordering::Relaxed);
    Outcome::Done { output, encoder, took: started.elapsed(), replaced }
}

/// Runs FFmpeg with `args`, following its progress, until it ends or is stopped.
fn encode(ffmpeg: &Path, args: &[OsString], duration: Option<Duration>, progress: &AtomicU32, stop: &Stop) -> Result<(), Stopped> {
    if stop.requested() != RUN {
        return Err(Stopped::By(stop.requested()));
    }
    let mut child = quiet(ffmpeg).args(args).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().map_err(|e| Stopped::Failed(e.to_string()))?;
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    *stop.child.lock().unwrap_or_else(|e| e.into_inner()) = Some(child);
    // Asked to stop between the check above and now: the kill would have found no child.
    if stop.requested() != RUN
        && let Some(child) = stop.child.lock().unwrap_or_else(|e| e.into_inner()).as_mut()
    {
        let _ = child.kill();
    }
    // FFmpeg's errors, read meanwhile so a full pipe never blocks it.
    let errors = thread::spawn(move || {
        let mut text = String::new();
        if let Some(mut stderr) = stderr {
            let _ = stderr.read_to_string(&mut text);
        }
        text
    });
    if let Some(stdout) = stdout {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            match parse_progress(&line) {
                Some(Progress::Time(t)) => progress.store(percent(t, duration).min(99) as u32, Ordering::Relaxed),
                Some(Progress::End) => progress.store(100, Ordering::Relaxed),
                None => {}
            }
        }
    }
    let status = stop.child.lock().unwrap_or_else(|e| e.into_inner()).take().map(|mut c| c.wait());
    let errors = errors.join().unwrap_or_default();
    match stop.requested() {
        RUN => {}
        why => return Err(Stopped::By(why)),
    }
    match status {
        Some(Ok(s)) if s.success() => Ok(()),
        Some(Ok(s)) => Err(Stopped::Failed(errors.lines().rev().find(|l| !l.trim().is_empty()).map_or_else(|| s.to_string(), |l| l.trim().to_owned()))),
        Some(Err(e)) => Err(Stopped::Failed(e.to_string())),
        None => Err(Stopped::Failed("FFmpeg".into())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::UpscaleSharpen;

    #[test]
    fn progress_lines_become_a_percentage() {
        assert_eq!(parse_progress("out_time_us=2500000"), Some(Progress::Time(Duration::from_millis(2500))));
        assert_eq!(parse_progress("out_time_us=-9223372036854775807"), Some(Progress::Time(Duration::ZERO)), "before the first frame");
        assert_eq!(parse_progress("out_time_us=N/A"), None);
        assert_eq!(parse_progress("progress=continue"), None);
        assert_eq!(parse_progress("progress=end"), Some(Progress::End));
        assert_eq!(parse_progress("frame=12"), None);
        let ten = Some(Duration::from_secs(10));
        assert_eq!(percent(Duration::from_millis(4_200), ten), 42);
        assert_eq!(percent(Duration::ZERO, ten), 0);
        assert_eq!(percent(Duration::from_secs(11), ten), 100, "never past 100");
        assert_eq!(percent(Duration::from_secs(3), None), 0, "no length known");
        assert_eq!(percent(Duration::from_secs(3), Some(Duration::ZERO)), 0);
    }

    #[test]
    fn landscape_and_vertical_videos_keep_their_shape_and_large_ones_are_left_alone() {
        use UpscaleTarget::{P1440, Uhd4k};
        assert_eq!(target_size((1920, 1080), P1440), Some((2560, 1440)));
        assert_eq!(target_size((1920, 1080), Uhd4k), Some((3840, 2160)));
        assert_eq!(target_size((1366, 768), P1440), Some((2560, 1440)), "even, within the box");
        assert_eq!(target_size((1280, 720), Uhd4k), Some((3840, 2160)));
        // 9:16: the portrait box.
        assert_eq!(target_size((1080, 1920), P1440), Some((1440, 2560)));
        assert_eq!(target_size((720, 1280), Uhd4k), Some((2160, 3840)));
        // Another shape: fitted, both sides even.
        let (w, h) = target_size((1440, 1080), P1440).unwrap();
        assert_eq!((w, h), (1920, 1440));
        let (w, h) = target_size((2560, 1080), Uhd4k).unwrap();
        assert!(w <= 3840 && h <= 2160 && w % 2 == 0 && h % 2 == 0 && w == 3840, "{w}x{h}");
        // As large as the target already, or larger: skipped.
        assert_eq!(target_size((2560, 1440), P1440), None);
        assert_eq!(target_size((3840, 2160), P1440), None);
        assert_eq!(target_size((3840, 2160), Uhd4k), None);
        assert_eq!(target_size((2160, 3840), Uhd4k), None);
        assert_eq!(target_size((2560, 1080), P1440), None, "as wide as 1440p already");
        assert_eq!(target_size((0, 0), P1440), None);
    }

    fn args_text(encoder: VideoEncoder, quality: UpscaleQuality, sharpen: Option<f32>) -> String {
        ffmpeg_args(Path::new("in.mp4"), Path::new("out.upscaling.mp4"), (2560, 1440), sharpen, encoder, quality)
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect::<Vec<_>>()
            .join(" ")
    }

    #[test]
    fn the_arguments_scale_sharpen_keep_bt709_and_copy_every_audio_track() {
        let text = args_text(VideoEncoder::X264, UpscaleQuality::Balanced, UpscaleSharpen::Subtle.strength());
        assert!(text.starts_with("-hide_banner -nostdin -y -i in.mp4"), "{text}");
        assert!(text.contains("-map 0:v:0 -map 0:a?"), "{text}");
        assert!(
            text.contains("-vf scale=2560:1440:flags=lanczos:in_color_matrix=bt709:out_color_matrix=bt709:in_range=tv:out_range=tv,setparams=color_primaries=bt709:color_trc=bt709:colorspace=bt709:range=tv,cas=strength=0.25 "),
            "{text}"
        );
        assert!(text.contains("-c:a copy"), "{text}");
        assert!(text.contains("-colorspace bt709 -color_primaries bt709 -color_trc bt709 -color_range tv"), "{text}");
        assert!(text.contains("-movflags +faststart -progress pipe:1 -nostats -loglevel error"), "{text}");
        assert!(text.ends_with("out.upscaling.mp4"), "{text}");
        assert!(text.contains("-c:v libx264 -preset fast -crf 18 -pix_fmt yuv420p"), "{text}");
        let crisp = args_text(VideoEncoder::X264, UpscaleQuality::Balanced, UpscaleSharpen::Crisp.strength());
        assert!(crisp.contains(",cas=strength=0.45 "), "{crisp}");
        let plain = args_text(VideoEncoder::X264, UpscaleQuality::Balanced, UpscaleSharpen::Off.strength());
        assert!(!plain.contains("cas="), "{plain}");
    }

    #[test]
    fn every_encoder_has_its_quality_presets() {
        use UpscaleQuality::{Balanced, Fast, High};
        assert!(args_text(VideoEncoder::X264, Fast, None).contains("-c:v libx264 -preset veryfast -crf 20 -pix_fmt yuv420p"));
        assert!(args_text(VideoEncoder::X264, High, None).contains("-c:v libx264 -preset medium -crf 16 -pix_fmt yuv420p"));
        for (q, preset, cq) in [(Fast, "p4", "20"), (Balanced, "p5", "18"), (High, "p6", "16")] {
            let text = args_text(VideoEncoder::Nvenc, q, None);
            assert!(text.contains(&format!("-c:v h264_nvenc -preset {preset} -rc vbr -cq {cq} -b:v 0 -pix_fmt yuv420p")), "{text}");
        }
        let qsv = args_text(VideoEncoder::Qsv, Balanced, None);
        assert!(qsv.contains("-c:v h264_qsv -preset medium -global_quality 18 -look_ahead 0 -pix_fmt nv12"), "{qsv}");
        let amf = args_text(VideoEncoder::Amf, High, None);
        assert!(amf.contains("-c:v h264_amf -quality quality -rc cqp -qp_i 16 -qp_p 16 -qp_b 16 -pix_fmt yuv420p"), "{amf}");
        for e in VideoEncoder::PROBE_ORDER {
            assert!(args_text(e, Fast, None).contains("-c:a copy -colorspace bt709"), "{e:?}");
        }
        assert_eq!(VideoEncoder::PROBE_ORDER.last(), Some(&VideoEncoder::X264), "the sure fallback last");
    }

    #[test]
    fn upscaled_files_get_a_name_of_their_own_and_never_overwrite_one() {
        let dir = std::env::temp_dir().join(format!("livox-upscale-names-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let input = dir.join("Game 2026-12-14 20-00-00.mp4");
        assert_eq!(output_path(&input, "1440p"), dir.join("Game 2026-12-14 20-00-00_1440p.mp4"));
        assert_eq!(output_path(&input, "4K"), dir.join("Game 2026-12-14 20-00-00_4K.mp4"));
        assert_eq!(temp_path(&dir.join("a_4K.mp4")), dir.join("a_4K.upscaling.mp4"));
        std::fs::write(dir.join("Game 2026-12-14 20-00-00_4K.mp4"), b"x").unwrap();
        assert_eq!(output_path(&input, "4K"), dir.join("Game 2026-12-14 20-00-00_4K (2).mp4"), "an earlier upscale is kept");
        std::fs::write(dir.join("Game 2026-12-14 20-00-00_4K (2).upscaling.mp4"), b"x").unwrap();
        assert_eq!(output_path(&input, "4K"), dir.join("Game 2026-12-14 20-00-00_4K (3).mp4"), "nor one being written");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ffmpeg_tells_the_size_length_and_audio_tracks() {
        let log = "Input #0, mov,mp4,m4a,3gp,3g2,mj2, from 'rec.mp4':\n  Duration: 00:01:05.50, start: 0.000000, bitrate: 9000 kb/s\n  Stream #0:0[0x1](und): Video: h264 (High) (avc1 / 0x31637661), yuv420p(tv, bt709, progressive), 1366x768 [SAR 1:1 DAR 683:384], 8998 kb/s, 60 fps, 60 tbr, 90k tbn (default)\n  Stream #0:1[0x2](und): Audio: aac (LC) (mp4a / 0x6134706D), 48000 Hz, stereo, fltp, 160 kb/s (default)\n  Stream #0:2[0x3](und): Audio: aac (LC) (mp4a / 0x6134706D), 48000 Hz, stereo, fltp, 160 kb/s\nAt least one output file must be specified";
        let info = parse_media_info(log).unwrap();
        assert_eq!((info.width, info.height, info.audio_streams), (1366, 768, 2));
        assert_eq!(info.duration, Some(Duration::from_millis(65_500)));
        assert_eq!(parse_media_info("Duration: N/A\n"), None, "no video");
    }

    #[test]
    fn cancelling_leaves_nothing_queued_and_old_settings_queue_nothing() {
        let mut upscaler = Upscaler::default();
        assert_eq!(upscaler.view(), None);
        upscaler.push(Job { input: PathBuf::from("a.mp4"), settings: PostUpscaleConfig::default() });
        upscaler.push(Job { input: PathBuf::from("b.mp4"), settings: PostUpscaleConfig::default() });
        assert!(upscaler.tick(true).is_none(), "recording: nothing starts");
        assert_eq!(upscaler.view(), Some(View::Queued(2)));
        upscaler.cancel_all();
        assert_eq!(upscaler.view(), None);
    }

    /// A short clip with two audio tracks, made by FFmpeg itself, upscaled for real: the encoder
    /// found (libx264 on a card without a hardware encoder), a valid 1440p landscape and a 4K
    /// vertical file, every audio track copied. Skipped without FFmpeg.
    #[test]
    fn a_clip_is_upscaled_end_to_end_when_ffmpeg_is_there() {
        let Some(ffmpeg) = find_ffmpeg(None) else {
            eprintln!("no FFmpeg: skipped");
            return;
        };
        let kit = toolkit(&ffmpeg).expect("FFmpeg runs");
        eprintln!("FFmpeg {} · encoder {} · cas {}", ffmpeg.display(), kit.encoder.label(), kit.cas);
        let dir = std::env::temp_dir().join(format!("livox-upscale-e2e-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        for (name, size, target, wanted) in [("landscape", "640x360", UpscaleTarget::P1440, (2560, 1440)), ("vertical", "360x640", UpscaleTarget::Uhd4k, (2160, 3840))] {
            let input = dir.join(format!("{name}.mp4"));
            let made = quiet(&ffmpeg)
                .args(["-hide_banner", "-loglevel", "error", "-y", "-f", "lavfi", "-i", &format!("testsrc2=s={size}:r=30:d=0.5"), "-f", "lavfi", "-i", "sine=frequency=440:d=0.5"])
                .args(["-f", "lavfi", "-i", "sine=frequency=660:d=0.5", "-map", "0:v", "-map", "1:a", "-map", "2:a", "-c:v", "libx264", "-pix_fmt", "yuv420p", "-c:a", "aac", "-shortest"])
                .arg(&input)
                .status()
                .unwrap();
            assert!(made.success(), "the test clip");
            let settings = PostUpscaleConfig { enabled: true, target, ..PostUpscaleConfig::default() };
            let progress = AtomicU32::new(0);
            let outcome = run(Job { input: input.clone(), settings }, &progress, &Stop::default());
            let Outcome::Done { output, encoder, took, replaced } = outcome else { panic!("{name}: {outcome:?}") };
            eprintln!("{name}: {} with {} in {:.2} s", output.display(), encoder.label(), took.as_secs_f64());
            assert_eq!(output, dir.join(format!("{name}_{}.mp4", target.tag())));
            assert!(!replaced && input.exists(), "the original is kept");
            assert!(!temp_path(&output).exists(), "nothing left unfinished");
            assert_eq!(progress.load(Ordering::Relaxed), 100);
            let info = media_info(&ffmpeg, &output).unwrap();
            assert_eq!((info.width, info.height), wanted, "{name}");
            assert_eq!(info.audio_streams, 2, "{name}: both audio tracks copied");
            let log = quiet(&ffmpeg).arg("-hide_banner").arg("-i").arg(&output).output().unwrap();
            let log = String::from_utf8_lossy(&log.stderr);
            assert!(log.contains("tv, bt709, progressive") || log.contains("tv, bt709)"), "{name}: tagged BT.709 limited range: {log}");
            assert!(info.duration.is_some_and(|d| d >= Duration::from_millis(400)), "{name}: {:?}", info.duration);
        }
        // Already 1440p: left alone.
        let large = dir.join("large.mp4");
        let made = quiet(&ffmpeg).args(["-hide_banner", "-loglevel", "error", "-y", "-f", "lavfi", "-i", "color=c=gray:s=2560x1440:r=30:d=0.2", "-c:v", "libx264", "-pix_fmt", "yuv420p"]).arg(&large).status().unwrap();
        assert!(made.success());
        let settings = PostUpscaleConfig { enabled: true, ..PostUpscaleConfig::default() };
        let outcome = run(Job { input: large, settings }, &AtomicU32::new(0), &Stop::default());
        assert!(matches!(outcome, Outcome::Skipped { size: (2560, 1440) }), "{outcome:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_cancelled_upscale_deletes_its_unfinished_file() {
        let Some(ffmpeg) = find_ffmpeg(None) else { return };
        let dir = std::env::temp_dir().join(format!("livox-upscale-cancel-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let input = dir.join("long.mp4");
        let made = quiet(&ffmpeg).args(["-hide_banner", "-loglevel", "error", "-y", "-f", "lavfi", "-i", "testsrc2=s=640x360:r=30:d=20", "-c:v", "libx264", "-preset", "ultrafast", "-pix_fmt", "yuv420p"]).arg(&input).status().unwrap();
        assert!(made.success());
        let mut upscaler = Upscaler::default();
        upscaler.push(Job { input: input.clone(), settings: PostUpscaleConfig { enabled: true, target: UpscaleTarget::Uhd4k, ..PostUpscaleConfig::default() } });
        assert!(upscaler.tick(false).is_none());
        assert!(matches!(upscaler.view(), Some(View::Running { tag: "4K", .. })));
        // Until FFmpeg writes (or gives up), then cancelled.
        let temp = temp_path(&output_path(&input, "4K"));
        let start = Instant::now();
        while !temp.exists() && start.elapsed() < Duration::from_secs(30) && upscaler.running.as_ref().is_some_and(|r| !r.thread.is_finished()) {
            thread::sleep(Duration::from_millis(50));
        }
        upscaler.cancel_all();
        let start = Instant::now();
        let outcome = loop {
            if let Some(outcome) = upscaler.tick(false) {
                break outcome;
            }
            assert!(start.elapsed() < Duration::from_secs(30), "cancelled in time");
            thread::sleep(Duration::from_millis(20));
        };
        assert!(matches!(outcome, Outcome::Cancelled | Outcome::Done { .. }), "{outcome:?}");
        if matches!(outcome, Outcome::Cancelled) {
            assert!(!temp.exists(), "the unfinished file is gone");
            assert!(!dir.join("long_4K.mp4").exists(), "nor a finished one made");
        }
        assert!(input.exists(), "the recording is never touched");
        assert_eq!(upscaler.view(), None);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
