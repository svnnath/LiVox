//! Audio capture through WASAPI, in shared mode with automatic conversion to 48 kHz stereo f32,
//! and the monitor's playback (a render stream, event-driven with a 20 ms buffer).

use std::collections::VecDeque;
use std::error::Error;
use std::thread;
use std::time::{Duration, Instant};

use wasapi::{AudioClient, DeviceEnumerator, Direction, SampleType, StreamMode, WaveFormat};

use crate::audio::{CHANNELS, Device, InputKind, InputShared, MonitorFeed, SAMPLE_RATE};

fn direction(kind: InputKind) -> Direction {
    match kind {
        // Loopback capture opens the render (output) endpoint.
        InputKind::System | InputKind::SystemExcept(_) | InputKind::Application(_) | InputKind::Phone => Direction::Render,
        InputKind::Microphone => Direction::Capture,
    }
}

/// Active endpoints for an input kind.
pub fn list_devices(kind: InputKind) -> Vec<Device> {
    let list = move || -> Result<Vec<Device>, Box<dyn Error>> {
        wasapi::initialize_mta().ok()?;
        let enumerator = DeviceEnumerator::new()?;
        let collection = enumerator.get_device_collection(direction(kind))?;
        let mut out = Vec::new();
        for device in &collection {
            let device = device?;
            out.push(Device { id: device.get_id()?, name: device.get_friendlyname()? });
        }
        // The default endpoint first: virtual cables (Voicemeeter, VB-Cable) otherwise fill the
        // drop-down and push the real microphone below its fold, where it looks missing.
        let default = enumerator.get_default_device(direction(kind)).and_then(|d| d.get_id()).ok();
        out.sort_by_key(|d| default.as_deref() != Some(d.id.as_str()));
        Ok(out)
    };
    // COM is initialized per thread; keep it off the UI thread.
    thread::spawn(move || list().map_err(|e| e.to_string())).join().ok().and_then(Result::ok).unwrap_or_default()
}

/// Captures until asked to stop. An input on the default device follows it: when Windows
/// switches to another (headphones plugged in) or the one in use goes away, the new default is
/// opened. A chosen device that goes away, or a stream that never opened, ends with an error.
pub fn capture(kind: InputKind, device_id: Option<&str>, shared: &InputShared) -> Result<(), Box<dyn Error>> {
    wasapi::initialize_mta().ok()?;
    let follows_default = device_id.is_none() && matches!(kind, InputKind::System | InputKind::Microphone);
    let mut opened = false;
    while !shared.stopped() {
        match stream(kind, device_id, shared, follows_default, &mut opened) {
            Ok(()) => {}
            Err(_) if follows_default && opened => {
                // No default device for now (the only one was unplugged): try again shortly, still
                // stopping at once when asked.
                shared.silent();
                for _ in 0..20 {
                    if shared.stopped() {
                        break;
                    }
                    thread::sleep(Duration::from_millis(50));
                }
            }
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// One stream, until asked to stop or, when following the default device, until that changes.
fn stream(kind: InputKind, device_id: Option<&str>, shared: &InputShared, follows_default: bool, opened: &mut bool) -> Result<(), Box<dyn Error>> {
    let format = WaveFormat::new(32, 32, SampleType::Float, SAMPLE_RATE as usize, CHANNELS, None);
    let enumerator = DeviceEnumerator::new()?;
    let mut device_in_use = None;
    let (mut client, mode) = match kind {
        // Process loopback (Windows 10 2004+) only works event-driven. It includes the process
        // tree, or excludes it and takes everything else that plays.
        InputKind::Application(pid) | InputKind::SystemExcept(pid) => (
            AudioClient::new_application_loopback_client(pid, matches!(kind, InputKind::Application(_)))?,
            StreamMode::EventsShared { autoconvert: true, buffer_duration_hns: 0 },
        ),
        _ => {
            let device = match device_id {
                Some(id) => enumerator.get_device(id)?,
                None => enumerator.get_default_device(direction(kind))?,
            };
            device_in_use = Some(device.get_id()?);
            (device.get_iaudioclient()?, StreamMode::PollingShared { autoconvert: true, buffer_duration_hns: 1_000_000 })
        }
    };
    client.initialize_client(&format, Direction::Capture, mode, None)?;
    let event = match mode {
        StreamMode::EventsShared { .. } => Some(client.set_get_eventhandle()?),
        _ => None,
    };
    let capture = client.get_audiocaptureclient()?;
    client.start_stream()?;
    *opened = true;

    let mut raw: VecDeque<u8> = VecDeque::new();
    let mut checked = Instant::now();
    let mut last_sound = Instant::now();
    while !shared.stopped() {
        // Every packet waiting, not one per wake-up: otherwise a delay is never caught up.
        loop {
            let before = raw.len();
            let info = capture.read_from_device_to_deque(&mut raw)?;
            if raw.len() == before {
                break;
            }
            if info.flags.silent {
                raw.range_mut(before..).for_each(|b| *b = 0);
            }
        }
        let usable = raw.len() / 4 * 4;
        if usable > 0 {
            let bytes: Vec<u8> = raw.drain(..usable).collect();
            shared.deliver(bytes.as_chunks::<4>().0.iter().map(|c| f32::from_le_bytes(*c)).collect());
            last_sound = Instant::now();
        } else if last_sound.elapsed() >= Duration::from_millis(50) {
            // Polled every 5 ms against 10 ms packets, half the polls find nothing: only a
            // longer wait is silence. Otherwise the meter dropped between packets and every
            // packet woke the window, about 100 times a second (as on Linux, after 50 ms).
            shared.silent();
        }
        if follows_default && checked.elapsed() >= Duration::from_secs(1) {
            checked = Instant::now();
            let default = enumerator.get_default_device(direction(kind)).and_then(|d| d.get_id());
            if default.ok() != device_in_use {
                break;
            }
        }
        match &event {
            // Times out while the application is silent; that is fine.
            Some(event) => {
                let _ = event.wait_for_event(20);
            }
            // After 50 ms without a packet the system is silent (a loopback delivers nothing
            // then): asked every 10 ms, not 5. Not longer: the first packets of a new sound
            // would then wait so long that the mixer, which keeps only a 10 ms cushion, would cut
            // a few ms out of that sound a second later, a click in the file.
            None => thread::sleep(Duration::from_millis(if last_sound.elapsed() >= Duration::from_millis(50) { 10 } else { 5 })),
        }
    }
    client.stop_stream()?;
    Ok(())
}

/// The id of Windows' default output device, if there is one.
pub fn default_output() -> Option<String> {
    let get = || -> Result<String, Box<dyn Error>> {
        wasapi::initialize_mta().ok()?;
        Ok(DeviceEnumerator::new()?.get_default_device(Direction::Render)?.get_id()?)
    };
    thread::spawn(move || get().map_err(|e| e.to_string())).join().ok().and_then(Result::ok)
}

/// The buffer the monitor plays from: short, for little delay (10 ms is the engine's period).
const MONITOR_BUFFER_HNS: i64 = 200_000;

/// Plays the monitored channels on `device_id` (the default output with `None`, followed when it
/// changes) until the feed is stopped.
pub fn monitor(device_id: Option<&str>, feed: &MonitorFeed) -> Result<(), Box<dyn Error>> {
    wasapi::initialize_mta().ok()?;
    let mut opened = false;
    while !feed.stopped() {
        match render(device_id, feed, &mut opened) {
            Ok(()) => {}
            // The default device went away (unplugged): try again shortly.
            Err(_) if device_id.is_none() && opened => {
                for _ in 0..20 {
                    if feed.stopped() {
                        break;
                    }
                    thread::sleep(Duration::from_millis(50));
                }
            }
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// One render stream, until stopped or, on the default device, until that changes.
fn render(device_id: Option<&str>, feed: &MonitorFeed, opened: &mut bool) -> Result<(), Box<dyn Error>> {
    let format = WaveFormat::new(32, 32, SampleType::Float, SAMPLE_RATE as usize, CHANNELS, None);
    let enumerator = DeviceEnumerator::new()?;
    let device = match device_id {
        Some(id) => enumerator.get_device(id)?,
        None => enumerator.get_default_device(Direction::Render)?,
    };
    let in_use = device.get_id()?;
    let mut client = device.get_iaudioclient()?;
    client.initialize_client(&format, Direction::Render, StreamMode::EventsShared { autoconvert: true, buffer_duration_hns: MONITOR_BUFFER_HNS }, None)?;
    let event = client.set_get_eventhandle()?;
    let render = client.get_audiorenderclient()?;
    let mut samples = Vec::new();
    let mut bytes = Vec::new();
    // Starts on silence, so the first wake-up finds room rather than an underrun.
    let space = client.get_available_space_in_frames()? as usize;
    render.write_to_device(&vec![0u8; space * CHANNELS * 4], None)?;
    client.start_stream()?;
    *opened = true;
    let mut checked = Instant::now();
    while !feed.stopped() {
        let _ = event.wait_for_event(100);
        let space = client.get_available_space_in_frames()? as usize;
        if space > 0 {
            feed.fill(space, &mut samples);
            bytes.clear();
            bytes.extend(samples.iter().flat_map(|s| s.to_le_bytes()));
            render.write_to_device(&bytes, None)?;
        }
        if device_id.is_none() && checked.elapsed() >= Duration::from_secs(1) {
            checked = Instant::now();
            if enumerator.get_default_device(Direction::Render).and_then(|d| d.get_id()).ok().as_deref() != Some(in_use.as_str()) {
                break;
            }
        }
    }
    client.stop_stream()?;
    Ok(())
}
