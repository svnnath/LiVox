//! Display capture through DXGI Desktop Duplication, as OBS Studio's Display Capture does. Unlike
//! Windows Graphics Capture it also sees a game in exclusive full screen (an OpenGL game such as
//! Minecraft Java), which Windows Graphics Capture shows as one frozen picture. Window Capture uses
//! it too, while such a game fills its screen.

use std::error::Error;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{E_ACCESSDENIED, E_FAIL, HMODULE};
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_UNKNOWN;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_RESOURCE_MISC_GDI_COMPATIBLE,
    D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext,
    ID3D11Multithread, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_MODE_ROTATION_IDENTITY, DXGI_MODE_ROTATION_UNSPECIFIED};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, DXGI_ERROR_ACCESS_LOST, DXGI_ERROR_INVALID_CALL, DXGI_ERROR_NOT_CURRENTLY_AVAILABLE, DXGI_ERROR_NOT_FOUND, DXGI_ERROR_SESSION_DISCONNECTED,
    DXGI_ERROR_UNSUPPORTED, DXGI_ERROR_WAIT_TIMEOUT, DXGI_OUTDUPL_FRAME_INFO, IDXGIFactory1,
    DXGI_OUTPUT_DESC, IDXGIAdapter1, IDXGIOutput, IDXGIOutput1, IDXGIOutputDuplication, IDXGISurface1,
};
use windows::Win32::Graphics::Gdi::{DeleteObject, GetMonitorInfoW, HMONITOR, MONITORINFO};
use windows::Win32::UI::WindowsAndMessaging::{
    CURSOR_SHOWING, CURSORINFO, DI_NORMAL, DrawIconEx, GetCursorInfo, GetIconInfo, HCURSOR, HICON, ICONINFO,
};
use windows::core::Interface;

use super::encoder::Com;

type BoxError = Box<dyn Error + Send + Sync>;

/// What a new picture is handed to: the device it is on, its context and the picture.
pub type OnFrame = Box<dyn FnMut(&ID3D11Device, &ID3D11DeviceContext, &ID3D11Texture2D) -> Result<(), BoxError> + Send>;

/// A running duplication of one monitor, on its own thread.
pub struct Duplication {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<Result<(), String>>>,
}

impl Duplication {
    /// Starts duplicating `monitor`, at most `fps` pictures a second, each handed to `on_frame`;
    /// `on_end` runs when the thread ends. Fails when the monitor cannot be duplicated: LiVox
    /// runs on another graphics card than the screen's (some laptops), the screen is rotated, or
    /// too many apps are duplicating it.
    pub fn start(monitor: isize, fps: u32, cursor: bool, mut on_frame: OnFrame, on_end: Box<dyn FnOnce() + Send>) -> Result<Self, String> {
        let stop = Arc::new(AtomicBool::new(false));
        let (started, is_started) = mpsc::channel();
        let thread = thread::Builder::new()
            .name("display-capture".into())
            .spawn({
                let stop = stop.clone();
                move || {
                    let output = match Output::open(HMONITOR(monitor as *mut _), None) {
                        Ok(output) => output,
                        Err(e) => {
                            let _ = started.send(Err(e.to_string()));
                            return Ok(());
                        }
                    };
                    let _ = started.send(Ok(()));
                    let result = run(output, fps, cursor, &stop, &mut || true, &mut on_frame);
                    on_end();
                    result
                }
            })
            .map_err(|e| e.to_string())?;
        match is_started.recv() {
            Ok(Ok(())) => Ok(Self { stop, thread: Some(thread) }),
            Ok(Err(e)) => {
                let _ = thread.join();
                Err(e)
            }
            Err(_) => Err(thread.join().err().map_or_else(|| "display capture ended".into(), |_| "display capture crashed".into())),
        }
    }

    /// The thread ended (an error, or stopped).
    pub fn is_finished(&self) -> bool {
        self.thread.as_ref().is_none_or(JoinHandle::is_finished)
    }

    /// Stops the thread and returns the error it ended with, if any.
    pub fn stop(mut self) -> Result<(), String> {
        self.end()
    }

    fn end(&mut self) -> Result<(), String> {
        self.stop.store(true, Ordering::Release);
        match self.thread.take() {
            Some(t) => t.join().unwrap_or_else(|_| Err("display capture crashed".into())),
            None => Ok(()),
        }
    }
}

impl Drop for Duplication {
    fn drop(&mut self) {
        let _ = self.end();
    }
}

/// A screen ready to be duplicated on the calling thread, on the device of another capture.
pub struct Screen((Output, IDXGIOutputDuplication));

impl Screen {
    /// Fails when `device` is not on the graphics card the screen is connected to, or as
    /// [`Duplication::start`] does.
    pub fn open_on(monitor: isize, device: &ID3D11Device) -> windows::core::Result<Self> {
        Output::open(HMONITOR(monitor as *mut _), Some(device)).map(Self)
    }

    /// Hands on new pictures, at most `fps` a second, until `stop` or until `keep` says no. `keep`
    /// is asked after each picture is taken and before it is handed on, so a picture taken once
    /// it says no is never handed on.
    pub fn run(self, fps: u32, cursor: bool, stop: &AtomicBool, keep: &mut dyn FnMut() -> bool, on_frame: &mut OnFrame) -> Result<(), String> {
        run(self.0, fps, cursor, stop, keep, on_frame)
    }
}

/// The monitor's output on the graphics card it is connected to, and a device on that card.
struct Output {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    /// Held while the pointer is drawn: other threads use the same context.
    lock: ID3D11Multithread,
    output: IDXGIOutput1,
    monitor: HMONITOR,
    /// Where the monitor is on the desktop, to place the mouse pointer.
    origin: (i32, i32),
}

impl Output {
    /// Duplicates the screen again after Windows took it away (a new display mode, the secure
    /// desktop of a UAC prompt). The screen may have moved on the desktop meanwhile.
    fn duplicate_again(&mut self) -> windows::core::Result<IDXGIOutputDuplication> {
        unsafe {
            let desc = self.output.GetDesc()?;
            if desc.Rotation != DXGI_MODE_ROTATION_IDENTITY && desc.Rotation != DXGI_MODE_ROTATION_UNSPECIFIED {
                return Err(windows::core::Error::new(E_FAIL, "the screen was rotated"));
            }
            self.origin = (desc.DesktopCoordinates.left, desc.DesktopCoordinates.top);
            self.output.DuplicateOutput(&self.device)
        }
    }

    /// Whether the screen is still connected.
    fn connected(&self) -> bool {
        let mut info = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
        unsafe { GetMonitorInfoW(self.monitor, &mut info) }.as_bool()
    }

    /// On `device` if one is given (it must be on that card), else on a new one.
    fn open(monitor: HMONITOR, device: Option<&ID3D11Device>) -> windows::core::Result<(Self, IDXGIOutputDuplication)> {
        unsafe {
            let (adapter, output, desc) = find(monitor)?;
            if desc.Rotation != DXGI_MODE_ROTATION_IDENTITY && desc.Rotation != DXGI_MODE_ROTATION_UNSPECIFIED {
                return Err(windows::core::Error::new(DXGI_ERROR_UNSUPPORTED, "rotated screen"));
            }
            let (device, context) = match device {
                Some(device) => (device.clone(), device.GetImmediateContext()?),
                None => create_device(&adapter)?,
            };
            // The encoder and the screenshot use the device from other threads.
            let lock: ID3D11Multithread = context.cast()?;
            let _ = lock.SetMultithreadProtected(true);
            let output: IDXGIOutput1 = output.cast()?;
            let duplication = output.DuplicateOutput(&device)?;
            let origin = (desc.DesktopCoordinates.left, desc.DesktopCoordinates.top);
            Ok((Self { device, context, lock, output, monitor, origin }, duplication))
        }
    }
}

/// A device on the graphics card `monitor` is connected to, which can duplicate that screen.
pub fn device_for(monitor: isize) -> windows::core::Result<(ID3D11Device, ID3D11DeviceContext)> {
    let (adapter, ..) = find(HMONITOR(monitor as *mut _))?;
    create_device(&adapter)
}

/// The graphics card `monitor` is connected to, its output there and that output's description.
fn find(monitor: HMONITOR) -> windows::core::Result<(IDXGIAdapter1, IDXGIOutput, DXGI_OUTPUT_DESC)> {
    unsafe {
        let factory: IDXGIFactory1 = CreateDXGIFactory1()?;
        let mut i = 0;
        while let Ok(adapter) = factory.EnumAdapters1(i) {
            i += 1;
            let mut j = 0;
            while let Ok(output) = adapter.EnumOutputs(j) {
                j += 1;
                let desc = output.GetDesc()?;
                if desc.Monitor == monitor {
                    return Ok((adapter, output, desc));
                }
            }
        }
        Err(windows::core::Error::new(DXGI_ERROR_NOT_FOUND, "screen not found"))
    }
}

/// A device on the graphics card with LUID `luid` (Settings › Output › GPU), if it is there.
pub fn device_on(luid: u64) -> windows::core::Result<(ID3D11Device, ID3D11DeviceContext)> {
    let adapter = super::mf::adapter_by_luid(luid).ok_or_else(|| windows::core::Error::new(DXGI_ERROR_NOT_FOUND, "graphics card not found"))?;
    create_device(&adapter)
}

fn create_device(adapter: &IDXGIAdapter1) -> windows::core::Result<(ID3D11Device, ID3D11DeviceContext)> {
    let (mut device, mut context) = (None, None);
    unsafe {
        D3D11CreateDevice(adapter, D3D_DRIVER_TYPE_UNKNOWN, HMODULE::default(), D3D11_CREATE_DEVICE_BGRA_SUPPORT, None, D3D11_SDK_VERSION, Some(&mut device), None, Some(&mut context))?;
    }
    Ok((device.expect("D3D11CreateDevice returned no device"), context.expect("D3D11CreateDevice returned no context")))
}

/// Hands on new pictures until `stop` or until `keep` says no, at most `fps` a second.
fn run(
    (mut output, duplication): (Output, IDXGIOutputDuplication),
    fps: u32,
    cursor: bool,
    stop: &AtomicBool,
    keep: &mut dyn FnMut() -> bool,
    on_frame: &mut OnFrame,
) -> Result<(), String> {
    let interval = Duration::from_secs_f64(1.0 / fps.max(1) as f64);
    let mut duplication = Some(duplication);
    // A new duplication's first picture can come before the desktop is in it (black).
    let mut have_image = false;
    let mut picture: Option<Com<ID3D11Texture2D>> = None;
    let mut pointer = Pointer::default();
    let mut next = Instant::now();
    // Invalid calls since the last picture.
    let mut invalid_calls = 0;
    while !stop.load(Ordering::Acquire) {
        let now = Instant::now();
        if next > now {
            // At most 100 ms at a time: a stop is seen soon even at a few frames a second.
            thread::sleep((next - now).min(Duration::from_millis(100)));
            continue;
        }
        // Lost when the screen changes mode (a game going full screen), or the secure desktop
        // (a UAC prompt) is shown: duplicated again once Windows allows it.
        let Some(dup) = duplication.as_ref() else {
            // Unplugged: the capture ends, as a closed window's does.
            if !output.connected() || !keep() {
                return Ok(());
            }
            match output.duplicate_again() {
                Ok(d) => (duplication, have_image) = (Some(d), false),
                Err(e) if [E_ACCESSDENIED, DXGI_ERROR_ACCESS_LOST, DXGI_ERROR_UNSUPPORTED, DXGI_ERROR_NOT_CURRENTLY_AVAILABLE, DXGI_ERROR_SESSION_DISCONNECTED].contains(&e.code()) => {
                    next = now + Duration::from_millis(250);
                }
                Err(e) => return Err(e.to_string()),
            }
            continue;
        };
        let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
        let mut resource = None;
        // Looked for without waiting, as OBS Studio does: waits one after another kept the device's
        // lock, and the frame producer and the encoder, on the same device, waited for it, at times
        // for hundreds of milliseconds, and frames were lost.
        match unsafe { dup.AcquireNextFrame(0, &mut info, &mut resource) } {
            Ok(()) => {}
            // Looked for again a step later, on the same steady steps as the pictures (a step from
            // now if it fell behind).
            Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => {
                next += interval;
                if next <= now {
                    next = now + interval;
                }
                continue;
            }
            // Also an invalid call for a duplication made while the screen was still changing mode
            // (unless it keeps coming). Made again after a moment: while a game changes mode, it
            // can be lost again at once.
            Err(e) if e.code() == DXGI_ERROR_ACCESS_LOST || (e.code() == DXGI_ERROR_INVALID_CALL && invalid_calls < 20) => {
                invalid_calls += u32::from(e.code() == DXGI_ERROR_INVALID_CALL);
                duplication = None;
                next = Instant::now() + Duration::from_millis(50);
                continue;
            }
            Err(e) => return Err(e.to_string()),
        }
        let acquired = Instant::now();
        invalid_calls = 0;
        // Asked after the picture was taken: one taken when it no longer applies is not used.
        if !keep() {
            let _ = unsafe { dup.ReleaseFrame() };
            return Ok(());
        }
        // Only the pointer moved, and it is not drawn (or there is no desktop picture yet):
        // nothing new to show.
        if info.LastPresentTime == 0 && !(cursor && have_image) {
            let _ = unsafe { dup.ReleaseFrame() };
            continue;
        }
        have_image = true;
        let copied = resource.ok_or_else(|| "no picture".into()).and_then(|r| copy(&output, &r.cast()?, &mut picture));
        // Held as short as possible: Windows waits for it to draw the next desktop picture.
        let _ = unsafe { dup.ReleaseFrame() };
        copied.map_err(|e: BoxError| e.to_string())?;
        let picture = &picture.as_ref().expect("set by copy").0;
        if cursor {
            // A pointer that cannot be drawn leaves the picture without it.
            let _ = pointer.draw(picture, &output);
        }
        on_frame(&output.device, &output.context, picture).map_err(|e| e.to_string())?;
        // Steady steps; after a hold-up (a slow picture, the thread held up), a step from now.
        next += interval;
        if next < acquired {
            next = acquired + interval;
        }
    }
    Ok(())
}

/// Copies the desktop picture into `picture`, made (again) when its size changes. Our own copy
/// can be drawn on with GDI, for the pointer.
fn copy(output: &Output, desktop: &ID3D11Texture2D, picture: &mut Option<Com<ID3D11Texture2D>>) -> Result<(), BoxError> {
    let mut desc = D3D11_TEXTURE2D_DESC::default();
    unsafe { desktop.GetDesc(&mut desc) };
    let same = picture.as_ref().is_some_and(|p| {
        let mut have = D3D11_TEXTURE2D_DESC::default();
        unsafe { p.0.GetDesc(&mut have) };
        (have.Width, have.Height, have.Format) == (desc.Width, desc.Height, desc.Format)
    });
    if !same {
        desc.Usage = D3D11_USAGE_DEFAULT;
        desc.BindFlags = (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32;
        desc.CPUAccessFlags = 0;
        desc.MiscFlags = if desc.Format == DXGI_FORMAT_B8G8R8A8_UNORM { D3D11_RESOURCE_MISC_GDI_COMPATIBLE.0 as u32 } else { 0 };
        (desc.MipLevels, desc.ArraySize) = (1, 1);
        let mut texture = None;
        unsafe { output.device.CreateTexture2D(&desc, None, Some(&mut texture))? };
        *picture = Some(Com(texture.expect("CreateTexture2D returned no texture")));
    }
    unsafe { output.context.CopyResource(&picture.as_ref().expect("set above").0, desktop) };
    Ok(())
}

/// The mouse pointer, drawn by us: duplication leaves it out of the picture.
#[derive(Default)]
struct Pointer {
    /// The last pointer shape and its hot spot, which Windows only gives with two bitmaps to free.
    shape: Option<(HCURSOR, (i32, i32))>,
}

impl Pointer {
    fn draw(&mut self, picture: &ID3D11Texture2D, output: &Output) -> windows::core::Result<()> {
        let mut info = CURSORINFO { cbSize: size_of::<CURSORINFO>() as u32, ..Default::default() };
        unsafe { GetCursorInfo(&mut info)? };
        if info.flags.0 & CURSOR_SHOWING.0 == 0 || info.hCursor.is_invalid() {
            return Ok(());
        }
        let hot = match self.shape {
            Some((shape, hot)) if shape == info.hCursor => hot,
            _ => {
                let mut icon = ICONINFO::default();
                unsafe { GetIconInfo(HICON(info.hCursor.0), &mut icon)? };
                unsafe {
                    let _ = DeleteObject(icon.hbmMask.into());
                    let _ = DeleteObject(icon.hbmColor.into());
                }
                let hot = (icon.xHotspot as i32, icon.yHotspot as i32);
                self.shape = Some((info.hCursor, hot));
                hot
            }
        };
        let (x, y) = (info.ptScreenPos.x - output.origin.0 - hot.0, info.ptScreenPos.y - output.origin.1 - hot.1);
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        unsafe { picture.GetDesc(&mut desc) };
        // On another screen: no need to draw (pointers are at most 256 pixels).
        if x >= desc.Width as i32 || y >= desc.Height as i32 || x + 256 <= 0 || y + 256 <= 0 {
            return Ok(());
        }
        let surface: IDXGISurface1 = picture.cast()?;
        unsafe {
            // No other thread may use the context until the GDI drawing is handed back.
            output.lock.Enter();
            let drawn = surface.GetDC(false).and_then(|dc| {
                let drawn = DrawIconEx(dc, x, y, HICON(info.hCursor.0), 0, 0, 0, None, DI_NORMAL);
                surface.ReleaseDC(None).and(drawn)
            });
            output.lock.Leave();
            drawn
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicU32;

    use windows::Win32::Graphics::Gdi::{MONITOR_DEFAULTTOPRIMARY, MonitorFromPoint};
    use windows::Win32::Foundation::POINT;

    use super::*;

    #[test]
    fn a_display_is_duplicated_with_the_pointer() {
        // Skipped where the screen cannot be duplicated (CI runners, a remote session).
        let monitor = unsafe { MonitorFromPoint(POINT::default(), MONITOR_DEFAULTTOPRIMARY) };
        let frames = Arc::new(AtomicU32::new(0));
        let size = Arc::new(std::sync::Mutex::new((0, 0)));
        let on_frame: OnFrame = Box::new({
            let (frames, size) = (frames.clone(), size.clone());
            move |_: &_, _: &_, texture: &ID3D11Texture2D| {
                let mut desc = D3D11_TEXTURE2D_DESC::default();
                unsafe { texture.GetDesc(&mut desc) };
                *size.lock().unwrap() = (desc.Width, desc.Height);
                frames.fetch_add(1, Ordering::Relaxed);
                Ok(())
            }
        });
        let ended = Arc::new(AtomicBool::new(false));
        let on_end = Box::new({
            let ended = ended.clone();
            move || ended.store(true, Ordering::Release)
        });
        let Ok(duplication) = Duplication::start(monitor.0 as isize, 30, true, on_frame, on_end) else {
            return eprintln!("skipped, the screen cannot be duplicated here");
        };
        // The first picture comes at once, even on a still screen.
        let deadline = Instant::now() + Duration::from_secs(3);
        while frames.load(Ordering::Relaxed) == 0 && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(20));
        }
        assert!(!duplication.is_finished());
        assert_eq!(duplication.stop(), Ok(()));
        assert!(ended.load(Ordering::Acquire));
        assert!(frames.load(Ordering::Relaxed) >= 1);
        let (w, h) = *size.lock().unwrap();
        assert!(w > 0 && h > 0);
    }
}
