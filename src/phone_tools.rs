//! The outside programs of Phone Mirroring's Android Pro and iOS modes: scrcpy and its adb
//! (downloaded on demand into `%APPDATA%\livox\tools\scrcpy`, never bundled) and UxPlay (found
//! where the user installed it). Each runs as a process of its own:
//!
//! - without `__COMPAT_LAYER` (which Explorer and the Start Menu set, see `browser.rs`), and
//!   without a console window;
//! - adb's commands always with a time limit, on the caller's (background) thread;
//! - the mirror (scrcpy, UxPlay) inside a job object that kills it, and whatever it started,
//!   when the job closes: when mirroring stops, and when LiVox closes or crashes.
//!
//! The pure parts (parsers, command lines, checks) are in `phone.rs`, with their tests.

#![cfg_attr(not(windows), allow(dead_code))]

use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use crate::i18n::tr;
use crate::phone::{self, AndroidDevice};

/// adb's commands are given this long (`connect`, `pair` and `tcpip` wait on the network).
pub const ADB_TIMEOUT: Duration = Duration::from_secs(10);

/// `%APPDATA%\livox\tools`: where downloaded tools go.
pub fn tools_dir() -> Option<PathBuf> {
    dirs::config_dir().map(|d| d.join("livox").join("tools"))
}

/// A program's command: no `__COMPAT_LAYER`, no console window, nothing on its input, run from
/// its own folder (scrcpy finds `scrcpy-server` and its DLLs there).
fn command(exe: &Path) -> Command {
    let mut command = Command::new(exe);
    command.env_remove("__COMPAT_LAYER").stdin(Stdio::null());
    if let Some(dir) = exe.parent().filter(|d| !d.as_os_str().is_empty()) {
        command.current_dir(dir);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    command
}

fn env_dir(var: &str) -> Option<PathBuf> {
    std::env::var_os(var).filter(|v| !v.is_empty()).map(PathBuf::from)
}

fn first_file(candidates: Vec<PathBuf>) -> Option<PathBuf> {
    candidates.into_iter().find(|p| p.is_file())
}

/// scrcpy and the adb that came with it (the same adb as scrcpy's: two versions of adb stop each
/// other's server).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScrcpyTools {
    pub scrcpy: PathBuf,
    pub adb: PathBuf,
}

/// scrcpy, looked for in the path chosen by hand, LiVox's tools folder, PATH, WinGet's and
/// Scoop's folders; the adb beside it, or else the one on PATH.
pub fn find_scrcpy(custom: Option<&Path>) -> Option<ScrcpyTools> {
    let mut others = Vec::new();
    if let Some(local) = env_dir("LOCALAPPDATA") {
        let winget = local.join("Microsoft").join("WinGet");
        others.push(winget.join("Links"));
        for package in phone::folders_starting_with(&winget.join("Packages"), "Genymobile.scrcpy") {
            others.extend(phone::folders_starting_with(&package, "scrcpy-win64"));
            others.push(package);
        }
    }
    if let Some(home) = env_dir("USERPROFILE") {
        others.push(home.join("scoop").join("apps").join("scrcpy").join("current"));
        others.push(home.join("scoop").join("shims"));
    }
    let tools = tools_dir().map(|t| t.join("scrcpy"));
    let path = std::env::var_os("PATH");
    let scrcpy = first_file(phone::tool_candidates(&["scrcpy.exe"], custom, tools.as_deref(), path.as_deref(), &others))?;
    // A WinGet link or a Scoop shim stands for the real folder, which holds adb.
    let beside = scrcpy.with_file_name("adb.exe");
    let adb = if beside.is_file() { beside } else { first_file(phone::tool_candidates(&["adb.exe"], None, None, path.as_deref(), &others))? };
    Some(ScrcpyTools { scrcpy, adb })
}

/// UxPlay: the path chosen by hand, LiVox's tools folder, PATH, then where uxplay-windows'
/// installer (`winget install leapbtw.uxplay`) and the usual builds put it.
pub fn find_uxplay(custom: Option<&Path>) -> Option<PathBuf> {
    let mut others = Vec::new();
    for base in ["ProgramFiles", "ProgramFiles(x86)"].iter().filter_map(|v| env_dir(v)) {
        others.push(base.join("uxplay-windows"));
        others.extend(phone::folders_starting_with(&base, "UxPlay"));
    }
    if let Some(local) = env_dir("LOCALAPPDATA") {
        others.extend(phone::folders_starting_with(&local.join("Programs"), "UxPlay"));
        others.push(local.join("Programs").join("uxplay-windows"));
        others.extend(phone::folders_starting_with(&local, "UxPlay"));
        others.push(local.join("Microsoft").join("WinGet").join("Links"));
    }
    // Builds keep the program in a bin folder too.
    let bins: Vec<PathBuf> = others.iter().map(|d| d.join("bin")).collect();
    others.extend(bins);
    let tools = tools_dir().map(|t| t.join("uxplay"));
    let path = std::env::var_os("PATH");
    first_file(phone::tool_candidates(&["uxplay.exe", "uxplay-windows.exe"], custom, tools.as_deref(), path.as_deref(), &others))
}

/// Whether `exe` is uxplay-windows (the tray app, which reads its arguments from a file) rather
/// than UxPlay itself (which takes them on its command line).
pub fn is_uxplay_windows(exe: &Path) -> bool {
    exe.file_name().is_some_and(|n| n.eq_ignore_ascii_case("uxplay-windows.exe"))
}

/// uxplay-windows' own arguments file, and the administrator's that overrides it if it exists.
pub fn uxplay_windows_arguments() -> (Option<PathBuf>, Option<PathBuf>) {
    let user = dirs::config_dir().map(|d| d.join("leapbtw").join("uxplay-windows").join("arguments.txt"));
    let machine = env_dir("ProgramData").map(|d| d.join("uxplay-windows").join("arguments.txt")).filter(|p| p.is_file());
    (user, machine)
}

/// Writes `args` into uxplay-windows' arguments file, keeping the user's own once as
/// `arguments.txt.livox-backup`.
pub fn write_uxplay_windows_arguments(args: &[String]) -> Result<PathBuf, String> {
    let (Some(file), _) = uxplay_windows_arguments() else { return Err("no application data folder".into()) };
    let text = phone::uxplay_arguments_file(args);
    let old = std::fs::read_to_string(&file).ok();
    if old.as_deref().map(str::trim) == Some(text.as_str()) {
        return Ok(file);
    }
    if let Some(dir) = file.parent() {
        std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    }
    let backup = file.with_extension("txt.livox-backup");
    if let Some(old) = old
        && !backup.exists()
    {
        let _ = std::fs::write(&backup, old);
    }
    std::fs::write(&file, text).map_err(|e| e.to_string())?;
    Ok(file)
}

// ------------------------------------------------------------------ commands

/// Runs `exe` with `args` and gives its output (standard output, then errors) and whether it
/// succeeded; killed past `timeout`.
pub fn run(exe: &Path, args: &[&str], timeout: Duration) -> Result<(bool, String), String> {
    let mut child = command(exe).args(args).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().map_err(|e| e.to_string())?;
    let (tx, rx) = mpsc::channel();
    let streams: [(u8, Option<Box<dyn Read + Send>>); 2] =
        [(0, child.stdout.take().map(|s| Box::new(s) as Box<dyn Read + Send>)), (1, child.stderr.take().map(|s| Box::new(s) as Box<dyn Read + Send>))];
    for (n, stream) in streams {
        let Some(mut stream) = stream else { continue };
        let tx = tx.clone();
        thread::spawn(move || {
            let mut bytes = Vec::new();
            let _ = stream.read_to_end(&mut bytes);
            let _ = tx.send((n, bytes));
        });
    }
    drop(tx);
    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(20)),
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
            Err(e) => return Err(e.to_string()),
        }
    };
    // A server it started may hold the pipes open: what came within a moment is enough.
    let mut out = [Vec::new(), Vec::new()];
    let until = Instant::now() + Duration::from_millis(500);
    while let Ok((n, bytes)) = rx.recv_timeout(until.saturating_duration_since(Instant::now())) {
        out[usize::from(n)] = bytes;
    }
    let text = format!("{}{}", String::from_utf8_lossy(&out[0]), String::from_utf8_lossy(&out[1]));
    match status {
        Some(status) => Ok((status.success(), text)),
        None => Err(tr!("{} no respondió a tiempo", "{} did not answer in time", exe.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default())),
    }
}

/// The adb server, started without pipes (it outlives the command and would hold them open).
fn adb_start_server(adb: &Path) -> Result<(), String> {
    let mut child = command(adb).arg("start-server").stdout(Stdio::null()).stderr(Stdio::null()).spawn().map_err(|e| e.to_string())?;
    let deadline = Instant::now() + ADB_TIMEOUT;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => return Ok(()),
            Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(30)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(tr!("{} no respondió a tiempo", "{} did not answer in time", "adb"));
            }
        }
    }
}

fn adb(adb: &Path, args: &[&str]) -> Result<String, String> {
    match run(adb, args, ADB_TIMEOUT)? {
        (true, out) => Ok(out),
        (false, out) => Err(last_line(&out)),
    }
}

/// The last line saying something: adb's error.
fn last_line(text: &str) -> String {
    text.lines().map(str::trim).rfind(|l| !l.is_empty()).unwrap_or("adb").to_owned()
}

/// The phones adb sees.
pub fn adb_devices(adb_exe: &Path) -> Result<Vec<AndroidDevice>, String> {
    adb_start_server(adb_exe)?;
    Ok(phone::parse_adb_devices(&adb(adb_exe, &["devices", "-l"])?))
}

/// `adb connect ip:port`: the address connected to.
pub fn adb_connect(adb_exe: &Path, endpoint: &str) -> Result<String, String> {
    adb_start_server(adb_exe)?;
    let out = adb(adb_exe, &["connect", endpoint])?;
    // adb says why it failed on its output and still exits with 0.
    if out.contains("connected to") { Ok(endpoint.to_owned()) } else { Err(last_line(&out)) }
}

pub fn adb_disconnect(adb_exe: &Path, endpoint: &str) -> Result<(), String> {
    adb(adb_exe, &["disconnect", endpoint]).map(drop)
}

/// Android 11+ Wireless debugging: pairs with the code the phone shows.
pub fn adb_pair(adb_exe: &Path, endpoint: &str, code: &str) -> Result<(), String> {
    adb_start_server(adb_exe)?;
    let out = adb(adb_exe, &["pair", endpoint, code])?;
    if out.contains("Successfully paired") { Ok(()) } else { Err(last_line(&out)) }
}

/// A phone on USB to Wi-Fi: its Wi-Fi address, adb over TCP on port 5555, and a connection to it.
/// The USB cable can be unplugged afterwards. Gives `ip:5555`.
pub fn adb_switch_to_wifi(adb_exe: &Path, serial: &str) -> Result<String, String> {
    let route = adb(adb_exe, &["-s", serial, "shell", "ip", "route"]).unwrap_or_default();
    let ip = match phone::parse_android_ip(&route) {
        Some(ip) => ip,
        None => phone::parse_android_ip(&adb(adb_exe, &["-s", serial, "shell", "ip", "-f", "inet", "addr", "show", "wlan0"]).unwrap_or_default())
            .ok_or_else(|| tr!("El teléfono no está en una red Wi-Fi.", "The phone is not on a Wi-Fi network.").to_owned())?,
    };
    adb(adb_exe, &["-s", serial, "tcpip", "5555"])?;
    let endpoint = format!("{ip}:5555");
    // adb on the phone restarts in TCP mode: a moment, then a few tries.
    let deadline = Instant::now() + Duration::from_secs(9);
    thread::sleep(Duration::from_secs(1));
    loop {
        match adb_connect(adb_exe, &endpoint) {
            Ok(endpoint) => return Ok(endpoint),
            Err(e) if Instant::now() >= deadline => return Err(e),
            Err(_) => thread::sleep(Duration::from_millis(800)),
        }
    }
}

// ------------------------------------------------------------------ the mirror's process

/// The mirror program (scrcpy, UxPlay), in a job that kills it and its children when dropped
/// or when LiVox ends; its output lines are kept for messages.
pub struct MirrorProcess {
    child: Child,
    #[cfg(windows)]
    job: Job,
    log: Arc<Mutex<VecDeque<String>>>,
}

impl MirrorProcess {
    pub fn spawn(exe: &Path, args: &[String]) -> Result<Self, String> {
        #[cfg(windows)]
        let job = Job::new()?;
        let mut child = command(exe).args(args).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().map_err(|e| e.to_string())?;
        // Into the job before it is a moment old: whatever it starts is in the job too.
        #[cfg(windows)]
        if let Err(e) = job.assign(&child) {
            let _ = child.kill();
            let _ = child.wait();
            return Err(e);
        }
        let log = Arc::new(Mutex::new(VecDeque::new()));
        let streams: [Option<Box<dyn Read + Send>>; 2] =
            [child.stdout.take().map(|s| Box::new(s) as Box<dyn Read + Send>), child.stderr.take().map(|s| Box::new(s) as Box<dyn Read + Send>)];
        for stream in streams.into_iter().flatten() {
            let log = log.clone();
            thread::spawn(move || {
                let mut reader = BufReader::new(stream);
                let mut line = Vec::new();
                while reader.read_until(b'\n', &mut line).is_ok_and(|n| n > 0) {
                    let text = String::from_utf8_lossy(&line).trim_end().to_owned();
                    line.clear();
                    let mut log = log.lock().unwrap();
                    if log.len() >= 200 {
                        log.pop_front();
                    }
                    log.push_back(text);
                }
            });
        }
        Ok(Self {
            child,
            #[cfg(windows)]
            job,
            log,
        })
    }

    /// Whether anything of it still runs (any process in its job: a program may hand over to
    /// a child and exit).
    pub fn alive(&mut self) -> bool {
        #[cfg(windows)]
        if let Some(active) = self.job.active_processes() {
            return active > 0;
        }
        matches!(self.child.try_wait(), Ok(None))
    }

    /// Its exit code, once it has exited.
    pub fn exit_code(&mut self) -> Option<i32> {
        self.child.try_wait().ok().flatten().and_then(|s| s.code())
    }

    /// What it has written, oldest first.
    pub fn lines(&self) -> Vec<String> {
        self.log.lock().unwrap().iter().cloned().collect()
    }
}

impl Drop for MirrorProcess {
    fn drop(&mut self) {
        #[cfg(windows)]
        self.job.terminate();
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// A job object that kills its processes when its handle closes
/// (`JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`), as `browser.rs`' does.
#[cfg(windows)]
struct Job(windows::Win32::Foundation::HANDLE);

// The handle is used by the thread that owns the job, or closed by it.
#[cfg(windows)]
unsafe impl Send for Job {}

#[cfg(windows)]
impl Job {
    fn new() -> Result<Self, String> {
        use windows::Win32::Foundation::CloseHandle;
        use windows::Win32::System::JobObjects::{
            CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE, JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation, SetInformationJobObject,
        };
        unsafe {
            let job = CreateJobObjectW(None, windows::core::PCWSTR::null()).map_err(|e| e.to_string())?;
            let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
            info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            let set = SetInformationJobObject(job, JobObjectExtendedLimitInformation, &info as *const _ as *const core::ffi::c_void, size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32);
            if let Err(e) = set {
                let _ = CloseHandle(job);
                return Err(e.to_string());
            }
            Ok(Self(job))
        }
    }

    fn assign(&self, child: &Child) -> Result<(), String> {
        use std::os::windows::io::AsRawHandle;
        use windows::Win32::System::JobObjects::AssignProcessToJobObject;
        unsafe { AssignProcessToJobObject(self.0, windows::Win32::Foundation::HANDLE(child.as_raw_handle())) }.map_err(|e| e.to_string())
    }

    /// `QueryInformationJobObject`'s count of the processes running in the job.
    fn active_processes(&self) -> Option<u32> {
        use windows::Win32::System::JobObjects::{JOBOBJECT_BASIC_ACCOUNTING_INFORMATION, JobObjectBasicAccountingInformation, QueryInformationJobObject};
        let mut accounting = JOBOBJECT_BASIC_ACCOUNTING_INFORMATION::default();
        let queried = unsafe {
            QueryInformationJobObject(
                Some(self.0),
                JobObjectBasicAccountingInformation,
                &mut accounting as *mut _ as *mut core::ffi::c_void,
                size_of::<JOBOBJECT_BASIC_ACCOUNTING_INFORMATION>() as u32,
                None,
            )
        };
        queried.is_ok().then_some(accounting.ActiveProcesses)
    }

    fn terminate(&self) {
        let _ = unsafe { windows::Win32::System::JobObjects::TerminateJobObject(self.0, 0) };
    }
}

#[cfg(windows)]
impl Drop for Job {
    fn drop(&mut self) {
        self.terminate();
        let _ = unsafe { windows::Win32::Foundation::CloseHandle(self.0) };
    }
}

// ------------------------------------------------------------------ downloading scrcpy

/// Where the one-click download of scrcpy is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DownloadStage {
    Checking,
    Downloading(String),
    Verifying,
    Extracting,
    Ready(PathBuf),
    Error(String),
}

/// Downloads the latest scrcpy for Windows from Genymobile/scrcpy's GitHub releases, checks its
/// SHA-256 against the release's `SHA256SUMS.txt` (and GitHub's own digest), unpacks it with
/// Windows' `tar.exe` into a folder of its own after checking every name in it, and moves it
/// into `%APPDATA%\livox\tools\scrcpy`. Gives `scrcpy.exe`'s path.
#[cfg(windows)]
pub fn download_scrcpy(stage: &dyn Fn(DownloadStage)) -> Result<PathBuf, String> {
    use crate::platform::sys;
    stage(DownloadStage::Checking);
    let release = phone::parse_scrcpy_release(&sys::http_get(phone::SCRCPY_LATEST)?).ok_or(tr!("respuesta inesperada", "unexpected response"))?;
    let sums = String::from_utf8_lossy(&sys::http_get_bytes(&release.sums_url)?).into_owned();
    let expected = phone::sha256_from_sums(&sums, &release.zip_name).ok_or(tr!("respuesta inesperada", "unexpected response"))?;
    if release.digest.as_ref().is_some_and(|d| *d != expected) {
        return Err(tr!("el archivo no coincide con su SHA-256", "the file does not match its SHA-256").to_owned());
    }
    stage(DownloadStage::Downloading(release.version.clone()));
    let zip = sys::http_get_bytes(&release.zip_url)?;
    stage(DownloadStage::Verifying);
    if phone::hex(&sys::sha256(&zip)?) != expected {
        return Err(tr!("el archivo no coincide con su SHA-256", "the file does not match its SHA-256").to_owned());
    }
    stage(DownloadStage::Extracting);
    let tools = tools_dir().ok_or("no application data folder")?;
    let staging = tools.join(format!(".scrcpy-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&staging);
    std::fs::create_dir_all(&staging).map_err(|e| e.to_string())?;
    let result = unpack_scrcpy(&zip, &staging, &tools);
    let _ = std::fs::remove_dir_all(&staging);
    let exe = result?;
    stage(DownloadStage::Ready(exe.clone()));
    Ok(exe)
}

#[cfg(windows)]
fn unpack_scrcpy(zip: &[u8], staging: &Path, tools: &Path) -> Result<PathBuf, String> {
    let tar = env_dir("SystemRoot").unwrap_or_else(|| PathBuf::from(r"C:\Windows")).join("System32").join("tar.exe");
    let archive = staging.join("scrcpy.zip");
    std::fs::write(&archive, zip).map_err(|e| e.to_string())?;
    let archive_arg = archive.to_string_lossy().into_owned();
    let (ok, list) = run(&tar, &["-tf", &archive_arg], Duration::from_secs(30))?;
    let entries: Vec<String> = list.lines().map(str::trim).filter(|l| !l.is_empty()).map(str::to_owned).collect();
    let root = match (ok, phone::scrcpy_archive_root(&entries)) {
        (true, Some(root)) => root,
        _ => return Err(tr!("el archivo zip no es seguro o no es scrcpy", "the zip is unsafe or not scrcpy").to_owned()),
    };
    let out = staging.join("x");
    std::fs::create_dir_all(&out).map_err(|e| e.to_string())?;
    let out_arg = out.to_string_lossy().into_owned();
    let (ok, text) = run(&tar, &["-xf", &archive_arg, "-C", &out_arg], Duration::from_secs(60))?;
    let unpacked = if root.is_empty() { out.clone() } else { out.join(&root) };
    if !ok || !unpacked.join("scrcpy.exe").is_file() || !unpacked.join("adb.exe").is_file() {
        return Err(last_line(&text));
    }
    let dest = tools.join("scrcpy");
    let old = tools.join("scrcpy.old");
    let _ = std::fs::remove_dir_all(&old);
    if dest.exists() {
        // Its adb server would hold the folder.
        let _ = run(&dest.join("adb.exe"), &["kill-server"], Duration::from_secs(5));
        std::fs::rename(&dest, &old).map_err(|e| e.to_string())?;
    }
    if let Err(e) = std::fs::rename(&unpacked, &dest) {
        let _ = std::fs::rename(&old, &dest);
        return Err(e.to_string());
    }
    let _ = std::fs::remove_dir_all(&old);
    Ok(dest.join("scrcpy.exe"))
}

#[cfg(not(windows))]
pub fn download_scrcpy(_stage: &dyn Fn(DownloadStage)) -> Result<PathBuf, String> {
    Err("scrcpy's download is for Windows".into())
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    fn cmd() -> PathBuf {
        env_dir("SystemRoot").unwrap_or_else(|| PathBuf::from(r"C:\Windows")).join("System32").join("cmd.exe")
    }

    /// A command is answered, and one that does not answer is killed at its time limit.
    #[test]
    fn commands_answer_or_are_cut_off() {
        let (ok, out) = run(&cmd(), &["/d", "/c", "echo livox"], ADB_TIMEOUT).unwrap();
        assert!(ok && out.contains("livox"), "{out:?}");
        let (ok, _) = run(&cmd(), &["/d", "/c", "exit 3"], ADB_TIMEOUT).unwrap();
        assert!(!ok);
        let started = Instant::now();
        assert!(run(&cmd(), &["/d", "/c", "ping -n 30 127.0.0.1 >nul"], Duration::from_millis(300)).is_err());
        assert!(started.elapsed() < Duration::from_secs(5), "cut off, not waited for");
    }

    /// The mirror's job holds the program and what it starts (cmd, then ping), and ending the
    /// job ends them all: nothing is left running.
    #[test]
    fn the_mirrors_job_ends_its_whole_tree() {
        let mut p = MirrorProcess::spawn(&cmd(), &["/d".into(), "/c".into(), "echo started & ping -n 60 127.0.0.1 >nul".into()]).unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while (p.job.active_processes().unwrap_or(0) < 2 || !p.lines().iter().any(|l| l == "started")) && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(20));
        }
        assert!(p.lines().iter().any(|l| l == "started"), "its output is read: {:?}", p.lines());
        // cmd and its ping (and the console host Windows may give cmd), all in the job.
        assert!(p.job.active_processes().is_some_and(|n| n >= 2), "{:?}", p.job.active_processes());
        assert!(p.alive());
        p.job.terminate();
        while p.alive() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(20));
        }
        assert!(!p.alive(), "no process left");
        assert_eq!(p.job.active_processes(), Some(0));
    }

    /// The real download, by hand: the latest scrcpy from GitHub, checked against its
    /// SHA256SUMS.txt, its names checked, unpacked into a folder of its own.
    #[test]
    #[ignore = "network, run by hand: cargo test scrcpy_is_downloaded -- --ignored"]
    fn scrcpy_is_downloaded_checked_and_unpacked() {
        use crate::platform::sys;
        let release = phone::parse_scrcpy_release(&sys::http_get(phone::SCRCPY_LATEST).unwrap()).unwrap();
        let sums = String::from_utf8_lossy(&sys::http_get_bytes(&release.sums_url).unwrap()).into_owned();
        let expected = phone::sha256_from_sums(&sums, &release.zip_name).unwrap();
        assert_eq!(release.digest.as_deref().unwrap_or(&expected), expected, "GitHub's digest agrees");
        let zip = sys::http_get_bytes(&release.zip_url).unwrap();
        assert_eq!(phone::hex(&sys::sha256(&zip).unwrap()), expected);
        let tools = std::env::temp_dir().join(format!("livox-scrcpy-test-{}", std::process::id()));
        let staging = tools.join(".staging");
        std::fs::create_dir_all(&staging).unwrap();
        let exe = unpack_scrcpy(&zip, &staging, &tools).unwrap();
        println!("scrcpy {} unpacked to {}", release.version, exe.display());
        assert!(exe.is_file() && exe.with_file_name("adb.exe").is_file() && exe.with_file_name("scrcpy-server").is_file());
        let (_, version) = run(&exe, &["--version"], ADB_TIMEOUT).unwrap();
        assert!(version.contains(&format!("scrcpy {}", release.version)), "{version}");
        println!("{}", version.lines().next().unwrap_or_default());
        std::fs::remove_dir_all(&tools).unwrap();
    }
}
