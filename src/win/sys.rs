//! Small Windows system calls the rest of the app needs.

use std::ffi::OsString;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use windows::Win32::Foundation::HWND;

use crate::i18n::Language;

/// The main window's handle, for the calls below.
pub fn window_handle(cc: &eframe::CreationContext<'_>) -> Option<isize> {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    match cc.window_handle().ok()?.as_raw() {
        RawWindowHandle::Win32(h) => Some(h.hwnd.get()),
        _ => None,
    }
}

/// Moves the hidden window's top-left corner to `position` (desktop pixels), unless its title bar
/// would then not be on any screen (one unplugged since): it then stays where the system put it.
/// A maximized window stays maximized, and goes there when restored.
pub fn move_window(window: isize, position: [i32; 2], maximized: bool) {
    use windows::Win32::Foundation::POINT;
    use windows::Win32::Graphics::Gdi::{GetMonitorInfoW, MONITOR_DEFAULTTONULL, MONITORINFO, MonitorFromPoint};
    use windows::Win32::UI::WindowsAndMessaging::{
        GetWindowPlacement, SW_HIDE, SWP_NOACTIVATE, SWP_NOSIZE, SWP_NOZORDER, SetWindowPlacement, SetWindowPos, WINDOWPLACEMENT,
    };
    let [x, y] = position;
    // A point of the title bar, past the frame's invisible border, to take hold of it by.
    let grip = POINT { x: x.saturating_add(80), y: y.saturating_add(16) };
    let screen = unsafe { MonitorFromPoint(grip, MONITOR_DEFAULTTONULL) };
    if screen.is_invalid() {
        return;
    }
    let hwnd = HWND(window as *mut _);
    if !maximized {
        let _ = unsafe { SetWindowPos(hwnd, None, x, y, 0, 0, SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE) };
        return;
    }
    let mut placement = WINDOWPLACEMENT { length: size_of::<WINDOWPLACEMENT>() as u32, ..Default::default() };
    if unsafe { GetWindowPlacement(hwnd, &mut placement) }.is_err() {
        return;
    }
    // The restored place is counted from its screen's work area (right of a taskbar on the left,
    // say), not from the desktop's corner.
    let mut info = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
    if !unsafe { GetMonitorInfoW(screen, &mut info) }.as_bool() {
        return;
    }
    let normal = &mut placement.rcNormalPosition;
    let (dx, dy) = (x - (info.rcWork.left - info.rcMonitor.left) - normal.left, y - (info.rcWork.top - info.rcMonitor.top) - normal.top);
    (normal.left, normal.right, normal.top, normal.bottom) = (normal.left + dx, normal.right + dx, normal.top + dy, normal.bottom + dy);
    // Still hidden: eframe shows it, maximized, after its first picture.
    placement.showCmd = SW_HIDE.0 as u32;
    placement.flags = Default::default();
    let _ = unsafe { SetWindowPlacement(hwnd, &placement) };
}

/// Shows or removes the window's taskbar button (minimize to tray).
pub fn set_taskbar_button(window: isize, visible: bool) {
    use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx};
    use windows::Win32::UI::Shell::{ITaskbarList, TaskbarList};
    unsafe {
        // Already initialized as STA by winit on this thread; this only makes sure.
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let Ok(list) = CoCreateInstance::<_, ITaskbarList>(&TaskbarList, None, CLSCTX_INPROC_SERVER) else { return };
        if list.HrInit().is_ok() {
            let hwnd = HWND(window as *mut _);
            let _ = if visible { list.AddTab(hwnd) } else { list.DeleteTab(hwnd) };
        }
    }
}

/// Keeps the window out of screen captures (ours and other programs').
pub fn exclude_from_capture(window: isize, exclude: bool) {
    use windows::Win32::UI::WindowsAndMessaging::{SetWindowDisplayAffinity, WDA_EXCLUDEFROMCAPTURE, WDA_NONE};
    let affinity = if exclude { WDA_EXCLUDEFROMCAPTURE } else { WDA_NONE };
    // Fails before Windows 10 2004; the window then simply stays capturable.
    let _ = unsafe { SetWindowDisplayAffinity(HWND(window as *mut _), affinity) };
}

/// CPU time used by this process so far, in 100 ns units.
pub fn process_cpu_time() -> Option<u64> {
    use windows::Win32::Foundation::FILETIME;
    use windows::Win32::System::Threading::{GetCurrentProcess, GetProcessTimes};
    let (mut created, mut exited, mut kernel, mut user) = Default::default();
    unsafe { GetProcessTimes(GetCurrentProcess(), &mut created, &mut exited, &mut kernel, &mut user) }.ok()?;
    let ticks = |t: FILETIME| ((t.dwHighDateTime as u64) << 32) | t.dwLowDateTime as u64;
    Some(ticks(kernel) + ticks(user))
}

/// Memory this process uses: its private bytes (what Task Manager's Memory column shows), or
/// its working set when Windows does not say.
pub fn process_memory_bytes() -> Option<u64> {
    use windows::Win32::System::ProcessStatus::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS, PROCESS_MEMORY_COUNTERS_EX};
    use windows::Win32::System::Threading::GetCurrentProcess;
    let mut counters = PROCESS_MEMORY_COUNTERS_EX { cb: size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32, ..Default::default() };
    let ptr = &mut counters as *mut PROCESS_MEMORY_COUNTERS_EX as *mut PROCESS_MEMORY_COUNTERS;
    unsafe { GetProcessMemoryInfo(GetCurrentProcess(), ptr, counters.cb) }.ok()?;
    let bytes = if counters.PrivateUsage > 0 { counters.PrivateUsage } else { counters.WorkingSetSize };
    (bytes > 0).then_some(bytes as u64)
}

/// The local date and time: year, month, day, hour, minute, second.
pub fn local_time() -> [u32; 6] {
    let t = unsafe { windows::Win32::System::SystemInformation::GetLocalTime() };
    [t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond].map(u32::from)
}

/// The Windows display language.
pub fn system_language() -> Language {
    Language::from_lang_id(unsafe { windows::Win32::Globalization::GetUserDefaultUILanguage() })
}

/// A system font with the characters of Chinese or Japanese, as the file and the face in it.
pub fn cjk_font(language: Language) -> Option<(Vec<u8>, u32)> {
    // Each language's own UI font first: the same characters are drawn differently in each.
    let files: &[&str] = match language {
        Language::Japanese => &["YuGothR.ttc", "meiryo.ttc", "msgothic.ttc"],
        Language::ChineseSimplified => &["msyh.ttc", "simsun.ttc"],
        Language::ChineseTraditional => &["msjh.ttc", "mingliu.ttc"],
        _ => return None,
    };
    let fonts = PathBuf::from(std::env::var_os("WINDIR")?).join("Fonts");
    files.iter().find_map(|file| std::fs::read(fonts.join(file)).ok()).map(|bytes| (bytes, 0))
}

/// Release builds use the GUI subsystem; reattach to the parent console for selftest output.
pub fn attach_console() {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn AttachConsole(process_id: u32) -> i32;
    }
    unsafe {
        AttachConsole(u32::MAX);
    }
}

/// The event another start of LiVox sets to bring back this one's window; 0 when none.
static SHOW_EVENT: std::sync::atomic::AtomicIsize = std::sync::atomic::AtomicIsize::new(0);
static EXITING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
/// The thread waiting on that event, joined before the event is closed.
static SHOW_WAITER: std::sync::Mutex<Option<std::thread::JoinHandle<()>>> = std::sync::Mutex::new(None);

/// Whether this is the only LiVox running with the settings at `settings`. Started again while
/// one runs (hidden in the tray, say), it asks that one to show its window and returns `false`.
/// A portable copy, with its own settings, runs on its own. When the event cannot be made, both
/// run, as before.
pub fn single_instance(settings: Option<&Path>) -> bool {
    use std::sync::atomic::Ordering;
    use windows::Win32::Foundation::{CloseHandle, ERROR_ALREADY_EXISTS, GetLastError};
    use windows::Win32::System::Threading::{CreateEventW, SetEvent};
    let key = settings.map_or(String::new(), |p| p.to_string_lossy().to_lowercase());
    // FNV-1a: the same name in every version, unlike the standard library's hasher.
    let hash = key.bytes().fold(0xcbf2_9ce4_8422_2325_u64, |h, b| (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3));
    let name = windows::core::HSTRING::from(format!("Local\\livox-{hash:016x}"));
    let Ok(event) = (unsafe { CreateEventW(None, false, false, &name) }) else { return true };
    if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
        unsafe {
            let _ = SetEvent(event);
            let _ = CloseHandle(event);
        }
        return false;
    }
    SHOW_EVENT.store(event.0 as isize, Ordering::Release);
    true
}

/// Calls `show` each time another start of LiVox asks for the window. The thread waits on the
/// event and costs nothing until then.
pub fn on_show_request(show: impl Fn() + Send + 'static) {
    use std::sync::atomic::Ordering;
    use windows::Win32::Foundation::{HANDLE, WAIT_OBJECT_0};
    use windows::Win32::System::Threading::{INFINITE, WaitForSingleObject};
    let event = SHOW_EVENT.load(Ordering::Acquire);
    if event == 0 {
        return;
    }
    let waiter = std::thread::Builder::new().name("show-request".into()).stack_size(64 * 1024).spawn(move || {
        let event = HANDLE(event as *mut _);
        while unsafe { WaitForSingleObject(event, INFINITE) } == WAIT_OBJECT_0 && !EXITING.load(Ordering::Acquire) {
            show();
        }
    });
    *SHOW_WAITER.lock().unwrap_or_else(|e| e.into_inner()) = waiter.ok();
}

/// LiVox is closing (finishing a recording can take a while): a start from now on opens a new
/// window instead of asking this one, which would never show it.
pub fn stop_show_requests() {
    use std::sync::atomic::Ordering;
    use windows::Win32::Foundation::{CloseHandle, HANDLE};
    use windows::Win32::System::Threading::SetEvent;
    let event = SHOW_EVENT.swap(0, Ordering::AcqRel);
    if event == 0 {
        return;
    }
    let event = HANDLE(event as *mut _);
    EXITING.store(true, Ordering::Release);
    let _ = unsafe { SetEvent(event) };
    // The handle is closed once nothing waits on it any more.
    if let Some(waiter) = SHOW_WAITER.lock().unwrap_or_else(|e| e.into_inner()).take() {
        let _ = waiter.join();
    }
    let _ = unsafe { CloseHandle(event) };
}

/// Opens `dir` in Explorer.
pub fn open_folder(dir: &Path) {
    let _ = explorer().raw_arg(quoted(dir)).spawn();
}

/// Opens the folder that holds `file` in Explorer, with the file selected.
pub fn show_in_folder(file: &Path) {
    let mut arg = OsString::from("/select,");
    arg.push(quoted(file));
    let _ = explorer().raw_arg(arg).spawn();
}

/// Opens a web page in the default browser. Not through Explorer: it splits its arguments at
/// characters such as `=`, so a link with a query (`?file=msi`) opened the Documents folder.
/// On a thread of its own, as the browser may take a moment to answer.
pub fn open_url(url: &str) {
    use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE, CoInitializeEx};
    use windows::Win32::UI::Shell::ShellExecuteW;
    use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
    use windows::core::{HSTRING, PCWSTR, w};
    let url = HSTRING::from(url);
    std::thread::spawn(move || unsafe {
        // What the shell asks of a thread that calls ShellExecute.
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE);
        ShellExecuteW(None, w!("open"), &url, PCWSTR::null(), PCWSTR::null(), SW_SHOWNORMAL);
    });
}

/// Explorer from the Windows folder. Found by name, it would be looked for first in livox's
/// own folder, which for the portable build may be a downloads folder.
fn explorer() -> Command {
    use windows::Win32::System::SystemInformation::GetSystemWindowsDirectoryW;
    let mut dir = [0u16; 260];
    let len = unsafe { GetSystemWindowsDirectoryW(Some(&mut dir)) } as usize;
    match dir.get(..len).filter(|d| !d.is_empty()) {
        Some(dir) => Command::new(PathBuf::from(OsString::from_wide(dir)).join("explorer.exe")),
        None => Command::new("explorer"),
    }
}

/// `path` in quotes: Explorer splits its arguments at commas, which a path can hold, and a path
/// cannot hold a quote.
fn quoted(path: &Path) -> OsString {
    let mut arg = OsString::from("\"");
    arg.push(path);
    arg.push("\"");
    arg
}

/// The path as the user should see it; on Windows, the path itself.
pub fn display_path(path: &Path) -> PathBuf {
    path.to_owned()
}

/// Files are never kept only in memory here (that is the Linux sandbox's case).
pub fn volatile(_path: &Path) -> bool {
    false
}

/// Starts COM on this thread (multithreaded) unless it already runs here, as it must before
/// calling Windows Runtime APIs, and keeps the multithreaded apartment up for good. windows-rs
/// caches the objects those APIs are reached through, for the whole process; once every thread
/// that had started COM ended, Windows unloaded the code behind them, and the next call crashed.
/// On the UI thread, which winit started as single-threaded, the first part changes nothing.
pub fn init_com() {
    use std::sync::Once;
    use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoIncrementMTAUsage, CoInitializeEx};
    static KEEP_MTA: Once = Once::new();
    // The cookie would only give the usage back, which is never wanted.
    KEEP_MTA.call_once(|| {
        let _ = unsafe { CoIncrementMTAUsage() };
    });
    let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
}

/// The IPv4 addresses of the network adapters that are up: each adapter's name as Windows shows
/// it, its description, its interface type (IANA ifType) and the address (Phone Mirroring).
pub fn ipv4_adapters() -> Vec<(String, String, u32, std::net::Ipv4Addr)> {
    use windows::Win32::Foundation::{ERROR_BUFFER_OVERFLOW, NO_ERROR};
    use windows::Win32::NetworkManagement::IpHelper::{
        GAA_FLAG_SKIP_ANYCAST, GAA_FLAG_SKIP_DNS_SERVER, GAA_FLAG_SKIP_MULTICAST, GetAdaptersAddresses, IP_ADAPTER_ADDRESSES_LH,
    };
    use windows::Win32::NetworkManagement::Ndis::IfOperStatusUp;
    use windows::Win32::Networking::WinSock::{AF_INET, SOCKADDR_IN};
    let flags = GAA_FLAG_SKIP_ANYCAST | GAA_FLAG_SKIP_MULTICAST | GAA_FLAG_SKIP_DNS_SERVER;
    let mut size: u32 = 16 * 1024;
    // The list may grow between asking its size and reading it: tried a few times.
    for _ in 0..4 {
        // u64s, so the structures in it are aligned.
        let mut buf = vec![0u64; (size as usize).div_ceil(8)];
        let first = buf.as_mut_ptr().cast::<IP_ADAPTER_ADDRESSES_LH>();
        let result = unsafe { GetAdaptersAddresses(u32::from(AF_INET.0), flags, None, Some(first), &mut size) };
        if result == ERROR_BUFFER_OVERFLOW.0 {
            continue;
        }
        if result != NO_ERROR.0 {
            return Vec::new();
        }
        let mut out = Vec::new();
        let mut adapter = first.cast_const();
        while let Some(a) = unsafe { adapter.as_ref() } {
            if a.OperStatus == IfOperStatusUp {
                let name = unsafe { a.FriendlyName.to_string() }.unwrap_or_default();
                let description = unsafe { a.Description.to_string() }.unwrap_or_default();
                let mut unicast = a.FirstUnicastAddress.cast_const();
                while let Some(u) = unsafe { unicast.as_ref() } {
                    let sockaddr = u.Address.lpSockaddr;
                    if !sockaddr.is_null() && unsafe { (*sockaddr).sa_family } == AF_INET {
                        let sin = unsafe { &*sockaddr.cast::<SOCKADDR_IN>() };
                        let ip = std::net::Ipv4Addr::from(unsafe { sin.sin_addr.S_un.S_addr }.to_ne_bytes());
                        out.push((name.clone(), description.clone(), a.IfType, ip));
                    }
                    unicast = u.Next.cast_const();
                }
            }
            adapter = a.Next.cast_const();
        }
        return out;
    }
    Vec::new()
}

/// An HTTP client for GitHub, for a thread of its own.
fn http_client() -> windows::core::Result<windows::Web::Http::HttpClient> {
    use windows::core::HSTRING;
    init_com();
    let client = windows::Web::Http::HttpClient::new()?;
    // GitHub's API rejects requests without a User-Agent.
    let agent = concat!("livox/", env!("CARGO_PKG_VERSION"));
    client.DefaultRequestHeaders()?.TryAppendWithoutValidation(&HSTRING::from("User-Agent"), &HSTRING::from(agent))?;
    Ok(client)
}

fn uri(url: &str) -> windows::core::Result<windows::Foundation::Uri> {
    windows::Foundation::Uri::CreateUri(&windows::core::HSTRING::from(url))
}

/// GET `url` and return the body as text.
pub fn http_get(url: &str) -> Result<String, String> {
    let get = || -> windows::core::Result<String> { Ok(http_client()?.GetStringAsync(&uri(url)?)?.join()?.to_string()) };
    get().map_err(|e| e.to_string())
}

/// GET `url`, following redirects, and return the body.
pub fn http_get_bytes(url: &str) -> Result<Vec<u8>, String> {
    let get = || -> windows::core::Result<Vec<u8>> {
        let buffer = http_client()?.GetBufferAsync(&uri(url)?)?.join()?;
        let mut bytes = vec![0; buffer.Length()? as usize];
        windows::Storage::Streams::DataReader::FromBuffer(&buffer)?.ReadBytes(&mut bytes)?;
        Ok(bytes)
    };
    get().map_err(|e| e.to_string())
}

/// SHA-256 of `data`, from Windows' own cryptography.
pub fn sha256(data: &[u8]) -> Result<[u8; 32], String> {
    use windows::Win32::Security::Cryptography::{BCRYPT_SHA256_ALG_HANDLE, BCryptHash};
    let mut hash = [0; 32];
    unsafe { BCryptHash(BCRYPT_SHA256_ALG_HANDLE, None, data, &mut hash) }.ok().map_err(|e| e.to_string())?;
    Ok(hash)
}

/// Starts the installer `msi` with no questions, only a progress bar, then `exe` again. Called as
/// the very last thing before exiting: Windows Installer takes seconds to get to replacing files,
/// so by then this process has ended. Each program is waited for with `start /wait`.
pub fn install_and_restart(msi: &Path, exe: &Path) -> Result<(), String> {
    // Inside the quotes cmd takes everything literally but % (environment variables).
    if [msi, exe].iter().any(|p| p.as_os_str().to_string_lossy().contains(['"', '%'])) {
        return Err("unexpected character in a path".into());
    }
    let system = system_dir().ok_or("no system folder")?;
    let mut line = OsString::from("/d /c start \"\" /wait ");
    line.push(quoted(&system.join("msiexec.exe")));
    line.push(" /i ");
    line.push(quoted(msi));
    line.push(" /passive & start \"\" ");
    line.push(quoted(exe));
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    Command::new(system.join("cmd.exe")).raw_arg(line).creation_flags(CREATE_NO_WINDOW).spawn().map(drop).map_err(|e| e.to_string())
}

/// Shows `text` for two seconds in a small box at the top of the screen with the mouse, kept out
/// of every capture as the window can be: a toast would end up in a recording of the screen. A
/// red dot heads it when `on`, a grey one otherwise. A newer one replaces it. Nothing is shown
/// where Windows cannot keep it out of captures (before Windows 10 2004).
pub fn flash(text: &str, on: bool) {
    if cfg!(test) {
        return;
    }
    let text: Vec<u16> = text.encode_utf16().collect();
    // Numbered here, in the order asked for: each box is made on its own thread, and an older one
    // can be ready after a newer one.
    let number = FLASHES.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
    std::thread::spawn(move || {
        let _ = show_flash(text, on, number);
    });
}

/// How many `flash` boxes were asked for.
static FLASHES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// The number of the newest `flash` box shown, and its window while it is open (0 otherwise), to
/// close when a newer one comes.
static FLASH: std::sync::Mutex<(u64, isize)> = std::sync::Mutex::new((0, 0));

/// What a `flash` box draws.
struct Flash {
    text: Vec<u16>,
    font: windows::Win32::Graphics::Gdi::HFONT,
    on: bool,
    /// Pixels per point on its screen, times 96.
    dpi: i32,
}

fn show_flash(text: Vec<u16>, on: bool, number: u64) -> windows::core::Result<()> {
    use windows::Win32::Foundation::{LPARAM, POINT, SIZE, WPARAM};
    use windows::Win32::Graphics::Dwm::{DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND, DwmSetWindowAttribute};
    use windows::Win32::Graphics::Gdi::{
        CLEARTYPE_QUALITY, CLIP_DEFAULT_PRECIS, CreateFontW, DEFAULT_CHARSET, DeleteObject, FW_SEMIBOLD, GetDC, GetMonitorInfoW,
        GetTextExtentPoint32W, MONITOR_DEFAULTTOPRIMARY, MONITORINFO, MonitorFromPoint, OUT_DEFAULT_PRECIS, ReleaseDC, SelectObject,
    };
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DestroyWindow, DispatchMessageW, GWLP_USERDATA, GetCursorPos, GetMessageW, MSG, PostMessageW, RegisterClassW,
        SW_SHOWNOACTIVATE, SetLayeredWindowAttributes, SetTimer, SetWindowDisplayAffinity, SetWindowLongPtrW, ShowWindow, LWA_ALPHA,
        WDA_EXCLUDEFROMCAPTURE, WM_CLOSE, WNDCLASSW, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT,
        WS_POPUP,
    };
    use windows::core::{PCWSTR, w};

    let instance = unsafe { GetModuleHandleW(None) }?;
    let class = w!("LiVoxFlash");
    let window_class = WNDCLASSW { lpfnWndProc: Some(flash_procedure), hInstance: instance.into(), lpszClassName: class, ..Default::default() };
    // Fails once the class is registered, which is fine.
    unsafe { RegisterClassW(&window_class) };

    let mut cursor = POINT::default();
    unsafe { GetCursorPos(&mut cursor) }?;
    let monitor = unsafe { MonitorFromPoint(cursor, MONITOR_DEFAULTTOPRIMARY) };
    let mut info = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
    unsafe { GetMonitorInfoW(monitor, &mut info) }.ok()?;
    let (mut dpi, mut dpi_y) = (96, 96);
    let _ = unsafe { GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dpi, &mut dpi_y) };
    let dpi = dpi as i32;
    let px = |points: i32| points * dpi / 96;

    let font = unsafe {
        CreateFontW(
            -px(15),
            0,
            0,
            0,
            FW_SEMIBOLD.0 as i32,
            0,
            0,
            0,
            DEFAULT_CHARSET,
            OUT_DEFAULT_PRECIS,
            CLIP_DEFAULT_PRECIS,
            CLEARTYPE_QUALITY,
            0,
            w!("Segoe UI"),
        )
    };
    let mut size = SIZE::default();
    unsafe {
        let dc = GetDC(None);
        let old = SelectObject(dc, font.into());
        let _ = GetTextExtentPoint32W(dc, &text, &mut size);
        SelectObject(dc, old);
        ReleaseDC(None, dc);
    }
    let (width, height) = (px(16 + 10 + 10 + 18) + size.cx, px(20) + size.cy);
    let work = info.rcWork;
    let (x, y) = (work.left + (work.right - work.left - width) / 2, work.top + px(24));

    // Never activated, never in the way of the mouse, on top of everything but exclusive full screen.
    let style = WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_LAYERED | WS_EX_TRANSPARENT;
    let window = unsafe { CreateWindowExW(style, class, PCWSTR::null(), WS_POPUP, x, y, width, height, None, None, Some(instance.into()), None) };
    let window = match window {
        Ok(window) => window,
        Err(e) => {
            let _ = unsafe { DeleteObject(font.into()) };
            return Err(e);
        }
    };
    let mut flash = Flash { text, font, on, dpi };
    // Out of captures before it is ever shown; where Windows cannot do that, it is not shown.
    let shown = unsafe { SetWindowDisplayAffinity(window, WDA_EXCLUDEFROMCAPTURE) }.is_ok()
        && unsafe { SetLayeredWindowAttributes(window, Default::default(), 240, LWA_ALPHA) }.is_ok();
    // Shown only if no newer box was shown meanwhile; an older one still open is closed.
    let newest = shown && {
        let mut newest = FLASH.lock().unwrap_or_else(|e| e.into_inner());
        if number > newest.0 {
            if newest.1 != 0 {
                let _ = unsafe { PostMessageW(Some(HWND(newest.1 as _)), WM_CLOSE, WPARAM(0), LPARAM(0)) };
            }
            *newest = (number, window.0 as isize);
            true
        } else {
            false
        }
    };
    if newest {
        unsafe {
            SetWindowLongPtrW(window, GWLP_USERDATA, &mut flash as *mut Flash as isize);
            // Rounded like other Windows 11 pop-ups; Windows 10 ignores it.
            let round = DWMWCP_ROUND;
            let _ = DwmSetWindowAttribute(window, DWMWA_WINDOW_CORNER_PREFERENCE, &round as *const _ as _, size_of_val(&round) as u32);
            let _ = ShowWindow(window, SW_SHOWNOACTIVATE);
            SetTimer(Some(window), 1, 2000, None);
            let mut message = MSG::default();
            while GetMessageW(&mut message, None, 0, 0).0 > 0 {
                DispatchMessageW(&message);
            }
        }
        let mut newest = FLASH.lock().unwrap_or_else(|e| e.into_inner());
        if newest.1 == window.0 as isize {
            newest.1 = 0;
        }
    } else {
        let _ = unsafe { DestroyWindow(window) };
    }
    let _ = unsafe { DeleteObject(flash.font.into()) };
    Ok(())
}

/// A `size` pixels wide circle of `colour` on `background` (RGB), its edge smoothed from 4×4
/// samples per pixel, as 32-bit BGR pixels, top row first.
fn round_dot(size: i32, background: [u8; 3], colour: [u8; 3]) -> Vec<u32> {
    const SAMPLES: i32 = 4;
    let radius = size as f32 / 2.0;
    let mut pixels = Vec::with_capacity((size * size).max(0) as usize);
    for y in 0..size {
        for x in 0..size {
            let mut inside = 0;
            for sy in 0..SAMPLES {
                for sx in 0..SAMPLES {
                    let dx = x as f32 + (sx as f32 + 0.5) / SAMPLES as f32 - radius;
                    let dy = y as f32 + (sy as f32 + 0.5) / SAMPLES as f32 - radius;
                    inside += i32::from(dx * dx + dy * dy <= radius * radius);
                }
            }
            let cover = inside as f32 / (SAMPLES * SAMPLES) as f32;
            let mix = |i: usize| (f32::from(background[i]) + (f32::from(colour[i]) - f32::from(background[i])) * cover).round() as u32;
            pixels.push(mix(0) << 16 | mix(1) << 8 | mix(2));
        }
    }
    pixels
}

unsafe extern "system" fn flash_procedure(window: HWND, message: u32, wparam: windows::Win32::Foundation::WPARAM, lparam: windows::Win32::Foundation::LPARAM) -> windows::Win32::Foundation::LRESULT {
    use windows::Win32::Foundation::{COLORREF, LRESULT, RECT};
    use windows::Win32::Graphics::Gdi::{
        BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BeginPaint, CreateSolidBrush, DIB_RGB_COLORS, DT_LEFT, DT_SINGLELINE, DT_VCENTER, DeleteObject, DrawTextW,
        EndPaint, FillRect, PAINTSTRUCT, SelectObject, SetBkMode, SetDIBitsToDevice, SetTextColor, TRANSPARENT,
    };
    use windows::Win32::UI::WindowsAndMessaging::{DefWindowProcW, DestroyWindow, GWLP_USERDATA, GetClientRect, GetWindowLongPtrW, PostQuitMessage, WM_CLOSE, WM_DESTROY, WM_PAINT, WM_TIMER};
    let rgb = |r: u8, g: u8, b: u8| COLORREF(u32::from(r) | u32::from(g) << 8 | u32::from(b) << 16);
    match message {
        WM_TIMER | WM_CLOSE => {
            let _ = unsafe { DestroyWindow(window) };
            LRESULT(0)
        }
        WM_DESTROY => {
            unsafe { PostQuitMessage(0) };
            LRESULT(0)
        }
        WM_PAINT => {
            let flash = unsafe { GetWindowLongPtrW(window, GWLP_USERDATA) } as *mut Flash;
            let mut paint = PAINTSTRUCT::default();
            let dc = unsafe { BeginPaint(window, &mut paint) };
            if let Some(flash) = unsafe { flash.as_mut() } {
                let px = |points: i32| points * flash.dpi / 96;
                let mut area = RECT::default();
                let _ = unsafe { GetClientRect(window, &mut area) };
                unsafe {
                    // The app's colours: grey 6 behind, red or grey 1 for the dot, light text.
                    let background = CreateSolidBrush(rgb(0x27, 0x2A, 0x33));
                    FillRect(dc, &area, background);
                    let _ = DeleteObject(background.into());
                    // GDI draws a small circle with jagged edges: this one is smoothed.
                    let size = px(10);
                    let colour = if flash.on { [0xE3, 0x3B, 0x57] } else { [0x5B, 0x62, 0x73] };
                    let dot = round_dot(size, [0x27, 0x2A, 0x33], colour);
                    let header = BITMAPINFOHEADER {
                        biSize: size_of::<BITMAPINFOHEADER>() as u32,
                        biWidth: size,
                        biHeight: -size, // top row first
                        biPlanes: 1,
                        biBitCount: 32,
                        biCompression: BI_RGB.0,
                        ..Default::default()
                    };
                    let info = BITMAPINFO { bmiHeader: header, ..Default::default() };
                    let top = (area.top + area.bottom - size) / 2;
                    let rows = size as u32;
                    SetDIBitsToDevice(dc, px(16), top, rows, rows, 0, 0, 0, rows, dot.as_ptr().cast(), &info, DIB_RGB_COLORS);
                    let old_font = SelectObject(dc, flash.font.into());
                    SetTextColor(dc, rgb(0xE8, 0xEA, 0xF0));
                    SetBkMode(dc, TRANSPARENT);
                    let mut text_area = RECT { left: px(36), ..area };
                    DrawTextW(dc, &mut flash.text, &mut text_area, DT_LEFT | DT_SINGLELINE | DT_VCENTER);
                    SelectObject(dc, old_font);
                }
            }
            let _ = unsafe { EndPaint(window, &paint) };
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(window, message, wparam, lparam) },
    }
}

/// Shows `text` in a Windows toast notification, on its own thread; one that cannot be shown is
/// left out. Windows heads it with the app's name, registered per user in HKCU (the installer
/// removes it on uninstall), so the portable version shows it too.
pub fn notify(text: &str) {
    if cfg!(test) {
        return;
    }
    let text = text.to_owned();
    std::thread::spawn(move || {
        // WinRT needs COM on the calling thread.
        let _ = unsafe { windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_MULTITHREADED) };
        let _ = show_toast(&text);
    });
}

fn show_toast(text: &str) -> windows::core::Result<()> {
    use std::sync::Once;
    use windows::Data::Xml::Dom::XmlDocument;
    use windows::UI::Notifications::{ToastNotification, ToastNotificationManager};
    use windows::core::HSTRING;

    const AUMID: &str = "io.github.svnnath.LiVox";
    static REGISTERED: Once = Once::new();
    REGISTERED.call_once(|| register_aumid(AUMID, "LiVox"));

    let xml = format!("<toast><visual><binding template=\"ToastGeneric\"><text>{}</text></binding></visual></toast>", escape_xml(text));
    let doc = XmlDocument::new()?;
    doc.LoadXml(&HSTRING::from(xml))?;
    let toast = ToastNotification::CreateToastNotification(&doc)?;
    let notifier = ToastNotificationManager::CreateToastNotifierWithId(&HSTRING::from(AUMID))?;
    notifier.Show(&toast)
}

fn register_aumid(aumid: &str, display_name: &str) {
    use windows::Win32::System::Registry::{
        HKEY, HKEY_CURRENT_USER, KEY_SET_VALUE, REG_OPTION_NON_VOLATILE, REG_SZ, RegCloseKey,
        RegCreateKeyExW, RegSetValueExW,
    };
    use windows::core::{PCWSTR, w};

    let sub_key: Vec<u16> = format!("SOFTWARE\\Classes\\AppUserModelId\\{aumid}\0").encode_utf16().collect();
    let name: Vec<u16> = format!("{display_name}\0").encode_utf16().collect();
    let mut hkey = HKEY::default();
    unsafe {
        if RegCreateKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(sub_key.as_ptr()),
            Some(0),
            None,
            REG_OPTION_NON_VOLATILE,
            KEY_SET_VALUE,
            None,
            &mut hkey,
            None,
        )
        .is_ok()
        {
            let bytes = std::slice::from_raw_parts(name.as_ptr() as *const u8, name.len() * 2);
            let _ = RegSetValueExW(hkey, w!("DisplayName"), Some(0), REG_SZ, Some(bytes));
            let _ = RegCloseKey(hkey);
        }
    }
}

fn escape_xml(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            _ => out.push(c),
        }
    }
    out
}

/// `data` encrypted with DPAPI for the current Windows user, so only this user on this computer
/// can read it back (`unprotect_secret`). `None` if Windows refuses.
pub fn protect_secret(data: &[u8]) -> Option<Vec<u8>> {
    use windows::Win32::Security::Cryptography::{CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptProtectData};
    let input = CRYPT_INTEGER_BLOB { cbData: u32::try_from(data.len()).ok()?, pbData: data.as_ptr().cast_mut() };
    let mut output = CRYPT_INTEGER_BLOB::default();
    unsafe { CryptProtectData(&input, windows::core::PCWSTR::null(), None, None, None, CRYPTPROTECT_UI_FORBIDDEN, &mut output) }.ok()?;
    Some(take_blob(output))
}

/// What `protect_secret` encrypted; `None` if it cannot be decrypted here (another user or
/// computer, or not DPAPI data at all).
pub fn unprotect_secret(data: &[u8]) -> Option<Vec<u8>> {
    use windows::Win32::Security::Cryptography::{CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptUnprotectData};
    let input = CRYPT_INTEGER_BLOB { cbData: u32::try_from(data.len()).ok()?, pbData: data.as_ptr().cast_mut() };
    let mut output = CRYPT_INTEGER_BLOB::default();
    unsafe { CryptUnprotectData(&input, None, None, None, None, CRYPTPROTECT_UI_FORBIDDEN, &mut output) }.ok()?;
    Some(take_blob(output))
}

/// Copies a buffer DPAPI allocated and gives it back to Windows.
fn take_blob(blob: windows::Win32::Security::Cryptography::CRYPT_INTEGER_BLOB) -> Vec<u8> {
    use windows::Win32::Foundation::{HLOCAL, LocalFree};
    if blob.pbData.is_null() {
        return Vec::new();
    }
    let bytes = unsafe { std::slice::from_raw_parts(blob.pbData, blob.cbData as usize) }.to_vec();
    unsafe { LocalFree(Some(HLOCAL(blob.pbData.cast()))) };
    bytes
}

/// Free space for this user on the drive of `path`, or of the nearest folder above it that
/// exists (the recordings folder is made at the first recording).
pub fn free_disk_bytes(path: &Path) -> Option<u64> {
    use windows::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
    let dir = path.ancestors().find(|p| p.is_dir())?;
    let wide: Vec<u16> = dir.as_os_str().encode_wide().chain(Some(0)).collect();
    let mut free = 0u64;
    unsafe { GetDiskFreeSpaceExW(windows::core::PCWSTR(wide.as_ptr()), Some(&mut free), None, None) }.ok()?;
    Some(free)
}

/// System32, so that cmd and msiexec are never looked for in livox's own folder first.
fn system_dir() -> Option<PathBuf> {
    use windows::Win32::System::SystemInformation::GetSystemDirectoryW;
    let mut dir = [0u16; 260];
    let len = unsafe { GetSystemDirectoryW(Some(&mut dir)) } as usize;
    dir.get(..len).filter(|d| !d.is_empty()).map(|d| PathBuf::from(OsString::from_wide(d)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_memory_this_process_uses_is_known() {
        let bytes = process_memory_bytes().expect("Windows tells a process its memory");
        // At least the test binary itself, and less than the whole address space.
        assert!(bytes > 1 << 20 && bytes < 1 << 40, "{bytes}");
    }

    #[test]
    fn a_second_start_shows_the_first_window_until_it_closes() {
        let dir = std::env::temp_dir().join(format!("livox-instance-{}", std::process::id()));
        let (settings, portable) = (dir.join("settings.json"), dir.join("portable").join("settings.json"));
        assert!(single_instance(Some(&settings)));
        let (tx, rx) = std::sync::mpsc::channel();
        on_show_request(move || tx.send(()).unwrap());
        // Started again with the same settings (any case of the path): the first is asked to show.
        assert!(!single_instance(Some(&PathBuf::from(settings.to_string_lossy().to_ascii_uppercase()))));
        rx.recv_timeout(std::time::Duration::from_secs(2)).expect("the first one was not asked to show");
        // Closing: a start from then on runs, rather than asking a window about to go.
        stop_show_requests();
        assert!(single_instance(Some(&settings)), "a start while the first one closes did not run");
        assert!(rx.try_recv().is_err(), "the closing one was asked to show");
        // A portable copy has its own settings: it runs beside it.
        assert!(single_instance(Some(&portable)));
    }

    #[test]
    fn the_notice_dot_is_round_with_a_smoothed_edge() {
        let (back, red) = ([0x27, 0x2A, 0x33], [0xE3, 0x3B, 0x57]);
        let bgr = |[r, g, b]: [u8; 3]| u32::from(r) << 16 | u32::from(g) << 8 | u32::from(b);
        // At 100 %, 150 % and 200 %.
        for size in [10, 15, 20] {
            let dot = round_dot(size, back, red);
            let at = |x: i32, y: i32| dot[(y * size + x) as usize];
            let red_part = |x, y| f32::from((at(x, y) >> 16) as u8 - back[0]) / f32::from(red[0] - back[0]);
            let last = size - 1;
            // Mirrored both ways and across the diagonal: no side sticks out.
            for y in 0..size {
                for x in 0..size {
                    for (mx, my) in [(last - x, y), (x, last - y), (y, x)] {
                        assert_eq!(at(x, y), at(mx, my), "{size}: ({x}, {y}) and ({mx}, {my})");
                    }
                }
            }
            // Solid in the middle, background in the corners, in between only along the edge.
            assert_eq!(at(size / 2, size / 2), bgr(red));
            assert_eq!(at(0, 0), bgr(back));
            let radius = size as f32 / 2.0;
            let mut smoothed = 0;
            for y in 0..size {
                for x in 0..size {
                    let part = red_part(x, y);
                    if part > 0.0 && part < 1.0 {
                        smoothed += 1;
                        let from_middle = ((x as f32 + 0.5 - radius).powi(2) + (y as f32 + 0.5 - radius).powi(2)).sqrt();
                        assert!((from_middle - radius).abs() < 1.0, "{size}: ({x}, {y}) is {part} red");
                    }
                }
            }
            assert!(smoothed >= size, "{size}: only {smoothed} pixels smoothed");
            // The middle of an edge is no more covered than a circle's: the old dot's 1-pixel spike was solid.
            let area: f32 = (0..size).flat_map(|y| (0..size).map(move |x| (x, y))).map(|(x, y)| red_part(x, y)).sum();
            let circle = std::f32::consts::PI * (size as f32 / 2.0).powi(2);
            assert!((area - circle).abs() < circle * 0.03, "{size}: {area} for {circle}");
        }
    }

    #[test]
    fn explorer_is_started_from_the_windows_folder_with_the_path_in_quotes() {
        let program = PathBuf::from(explorer().get_program());
        assert!(program.is_absolute() && program.ends_with("explorer.exe") && program.exists(), "{program:?}");
        // Unquoted, Explorer took the part before the comma for the folder.
        assert_eq!(quoted(Path::new(r"D:\Videos, games\a.mp4")), OsString::from(r#""D:\Videos, games\a.mp4""#));
    }

    #[test]
    fn a_secret_round_trips_through_dpapi_and_garbage_is_refused() {
        let secret = "live_1234_abcdEFGH".as_bytes();
        let sealed = protect_secret(secret).expect("DPAPI is available for the current user");
        assert_ne!(sealed, secret);
        assert!(!sealed.windows(secret.len()).any(|w| w == secret), "the key is visible in the encrypted data");
        assert_eq!(unprotect_secret(&sealed).as_deref(), Some(secret));
        assert_eq!(unprotect_secret(b"not dpapi at all"), None);
        assert_eq!(unprotect_secret(&sealed[..sealed.len() / 2]), None, "cut short");
    }

    #[test]
    fn free_space_is_found_for_a_folder_not_made_yet() {
        let temp = std::env::temp_dir();
        let free = free_disk_bytes(&temp).expect("the temp folder's drive");
        assert!(free > 0);
        assert!(free_disk_bytes(&temp.join("livox-not-made").join("yet")).is_some());
    }

    #[test]
    fn sha256_matches_the_standard_test_vector() {
        let hex: String = sha256(b"abc").unwrap().iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(hex, "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
    }

    #[test]
    fn the_installer_is_not_run_from_a_path_cmd_would_change() {
        let exe = Path::new(r"C:\Users\Ana\AppData\Local\Programs\livox\livox.exe");
        assert!(install_and_restart(Path::new(r"C:\Temp\100%TEMP%\livox-update.msi"), exe).is_err());
        assert!(install_and_restart(Path::new(r#"C:\Temp\a"b.msi"#), exe).is_err());
        let system = system_dir().unwrap();
        assert!(system.join("msiexec.exe").exists() && system.join("cmd.exe").exists(), "{system:?}");
    }
}
