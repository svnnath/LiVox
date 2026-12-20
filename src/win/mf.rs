//! Media Foundation pieces of the encoder: colour conversion on the GPU, the video (H.264, HEVC
//! or AV1) and AAC encoders and the MP4 writer. Encoded data travels as `Packet`s, so the same packets can be
//! written to a file or kept in memory for the replay buffer.

use std::cell::{Cell, RefCell};
use std::mem::ManuallyDrop;
use std::path::Path;
use std::sync::Mutex;

use windows::Win32::Foundation::{E_FAIL, LUID, RECT};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_RENDER_TARGET, D3D11_BIND_VIDEO_ENCODER,
    D3D11_TEX2D_VPIV, D3D11_TEX2D_VPOV, D3D11_TEXTURE2D_DESC,
    D3D11_USAGE_DEFAULT, D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE, D3D11_VIDEO_PROCESSOR_COLOR_SPACE,
    D3D11_VIDEO_PROCESSOR_CONTENT_DESC, D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC, D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0,
    D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC, D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0, D3D11_VIDEO_PROCESSOR_STREAM,
    D3D11_VIDEO_USAGE_PLAYBACK_NORMAL, D3D11_VPIV_DIMENSION_TEXTURE2D, D3D11_VPOV_DIMENSION_TEXTURE2D, ID3D11Device,
    ID3D11Texture2D, ID3D11VideoContext, ID3D11VideoDevice, ID3D11VideoProcessor, ID3D11VideoProcessorEnumerator,
    ID3D11VideoProcessorInputView, ID3D11VideoProcessorOutputView,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_NV12, DXGI_RATIONAL, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory1, IDXGIDevice, IDXGIFactory1};
use windows::Win32::Media::MediaFoundation::{
    CODECAPI_AVEncCommonMaxBitRate, CODECAPI_AVEncCommonMeanBitRate, CODECAPI_AVEncCommonQualityVsSpeed, CODECAPI_AVEncCommonRateControlMode,
    CODECAPI_AVEncH264CABACEnable, CODECAPI_AVEncMPVDefaultBPictureCount, CODECAPI_AVEncMPVGOPSize,
    CODECAPI_AVEncVideoForceKeyFrame, CODECAPI_AVLowLatencyMode, ICodecAPI, IMF2DBuffer, IMFActivate,
    IMFDXGIDeviceManager, IMFMediaEventGenerator, IMFMediaType, IMFSample, IMFSinkWriter, IMFTransform,
    MF_E_TRANSFORM_NEED_MORE_INPUT, MF_E_TRANSFORM_STREAM_CHANGE, MF_EVENT_FLAG_NONE, MF_MT_AAC_PAYLOAD_TYPE,
    MF_MT_AUDIO_AVG_BYTES_PER_SECOND, MF_MT_AUDIO_BITS_PER_SAMPLE, MF_MT_AUDIO_BLOCK_ALIGNMENT,
    MF_MT_AUDIO_NUM_CHANNELS, MF_MT_AUDIO_SAMPLES_PER_SECOND, MF_MT_AVG_BITRATE, MF_MT_FRAME_RATE, MF_MT_FRAME_SIZE,
    MF_MT_INTERLACE_MODE, MF_MT_MAJOR_TYPE, MF_MT_MPEG2_PROFILE, MF_MT_MPEG_SEQUENCE_HEADER, MF_MT_PIXEL_ASPECT_RATIO, MF_MT_SUBTYPE, MF_MT_TRANSFER_FUNCTION,
    MF_MT_USER_DATA, MF_MT_VIDEO_NOMINAL_RANGE, MF_MT_VIDEO_PRIMARIES, MF_MT_YUV_MATRIX, MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS,
    MF_SINK_WRITER_DISABLE_THROTTLING, MF_TRANSCODE_CONTAINERTYPE, MF_TRANSFORM_ASYNC_UNLOCK, MFAudioFormat_AAC,
    MFAudioFormat_PCM, MFCreateAttributes, MFCreateDXGIDeviceManager, MFCreateDXGISurfaceBuffer, MFCreateMediaType,
    MFCreateMemoryBuffer, MFCreateSample, MFCreateSinkWriterFromURL, MFMediaType_Audio, MFMediaType_Video,
    MFNominalRange_16_235, MFSampleExtension_CleanPoint, MFT_CATEGORY_AUDIO_ENCODER, MFT_CATEGORY_VIDEO_ENCODER,
    MFT_ENUM_ADAPTER_LUID, MFT_ENUM_FLAG_HARDWARE, MFT_ENUM_FLAG_SORTANDFILTER, MFT_ENUM_FLAG_SYNCMFT,
    MFT_FRIENDLY_NAME_Attribute, MFT_MESSAGE_COMMAND_DRAIN, MFT_MESSAGE_NOTIFY_BEGIN_STREAMING,
    MFT_MESSAGE_NOTIFY_END_OF_STREAM, MFT_MESSAGE_NOTIFY_START_OF_STREAM, MFT_MESSAGE_SET_D3D_MANAGER,
    MFT_OUTPUT_DATA_BUFFER, MFT_OUTPUT_STREAM_PROVIDES_SAMPLES, MFT_REGISTER_TYPE_INFO, MF_VERSION, MFSTARTUP_FULL, MFShutdown, MFStartup, MFTEnum2,
    MFTEnumEx,
    MFTranscodeContainerType_FMPEG4, MFVideoFormat_AV1, MFVideoFormat_H264, MFVideoFormat_HEVC, MFVideoFormat_NV12, MFVideoInterlace_Progressive,
    MFVideoPrimaries_BT709, MFVideoTransFunc_709, MFVideoTransferMatrix_BT709, eAVEncCommonRateControlMode_CBR, eAVEncCommonRateControlMode_PeakConstrainedVBR, eAVEncCommonRateControlMode_UnconstrainedVBR, eAVEncH264VProfile_High,
    eAVEncH265VProfile_Main_420_8,
};
use windows::Win32::Graphics::Dxgi::{DXGI_ADAPTER_FLAG_SOFTWARE, IDXGIAdapter1};
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::System::Variant::VARIANT;
use windows::core::{GUID, HSTRING, Interface, Result};

use crate::config::{EncoderPreference, VideoCodec};
use crate::media::{Packet, TICKS_PER_SECOND};

pub const AUDIO_RATE: u32 = 48_000;
const AUDIO_CHANNELS: u32 = 2;

/// Keeps Media Foundation started while it lives (start-up is reference counted), so a file
/// can still be finished after the encoder that made it is gone.
pub struct Media(());

impl Media {
    pub fn start() -> Result<Self> {
        unsafe { MFStartup(MF_VERSION, MFSTARTUP_FULL)? };
        Ok(Self(()))
    }
}

impl Drop for Media {
    fn drop(&mut self) {
        let _ = unsafe { MFShutdown() };
    }
}

fn pack(high: u32, low: u32) -> u64 {
    ((high as u64) << 32) | low as u64
}

// ------------------------------------------------------------------ colour conversion

/// A GPU video processor from `input`-sized to `output`-sized pictures.
struct Processor {
    video_device: ID3D11VideoDevice,
    context: ID3D11VideoContext,
    enumerator: ID3D11VideoProcessorEnumerator,
    processor: ID3D11VideoProcessor,
}

fn full_rect((w, h): (u32, u32)) -> RECT {
    RECT { left: 0, top: 0, right: w as i32, bottom: h as i32 }
}

impl Processor {
    fn new(device: &ID3D11Device, input: (u32, u32), output: (u32, u32)) -> Result<Self> {
        unsafe {
            let video_device: ID3D11VideoDevice = device.cast()?;
            let context: ID3D11VideoContext = device.GetImmediateContext()?.cast()?;
            let rate = DXGI_RATIONAL { Numerator: 60, Denominator: 1 };
            let desc = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
                InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
                InputFrameRate: rate,
                InputWidth: input.0,
                InputHeight: input.1,
                OutputFrameRate: rate,
                OutputWidth: output.0,
                OutputHeight: output.1,
                Usage: D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
            };
            let enumerator = video_device.CreateVideoProcessorEnumerator(&desc)?;
            let processor = video_device.CreateVideoProcessor(&enumerator, 0)?;
            context.VideoProcessorSetStreamAutoProcessingMode(&processor, 0, false);
            context.VideoProcessorSetStreamSourceRect(&processor, 0, true, Some(&full_rect(input)));
            context.VideoProcessorSetStreamDestRect(&processor, 0, true, Some(&full_rect(output)));
            context.VideoProcessorSetOutputTargetRect(&processor, true, Some(&full_rect(output)));
            Ok(Self { video_device, context, enumerator, processor })
        }
    }

    fn input_view(&self, texture: &ID3D11Texture2D) -> Result<ID3D11VideoProcessorInputView> {
        let desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
            FourCC: 0,
            ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 { Texture2D: D3D11_TEX2D_VPIV { MipSlice: 0, ArraySlice: 0 } },
        };
        let mut view = None;
        unsafe { self.video_device.CreateVideoProcessorInputView(texture, &self.enumerator, &desc, Some(&mut view))? };
        Ok(view.expect("CreateVideoProcessorInputView returned no view"))
    }

    fn output_view(&self, texture: &ID3D11Texture2D) -> Result<ID3D11VideoProcessorOutputView> {
        let desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
            ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 { Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 } },
        };
        let mut view = None;
        unsafe { self.video_device.CreateVideoProcessorOutputView(texture, &self.enumerator, &desc, Some(&mut view))? };
        Ok(view.expect("CreateVideoProcessorOutputView returned no view"))
    }

    fn blit(&self, input: &ID3D11VideoProcessorInputView, output: &ID3D11VideoProcessorOutputView) -> Result<()> {
        let mut stream = D3D11_VIDEO_PROCESSOR_STREAM {
            Enable: true.into(),
            OutputIndex: 0,
            InputFrameOrField: 0,
            PastFrames: 0,
            FutureFrames: 0,
            ppPastSurfaces: std::ptr::null_mut(),
            pInputSurface: ManuallyDrop::new(Some(input.clone())),
            ppFutureSurfaces: std::ptr::null_mut(),
            ppPastSurfacesRight: std::ptr::null_mut(),
            pInputSurfaceRight: ManuallyDrop::new(None),
            ppFutureSurfacesRight: std::ptr::null_mut(),
        };
        let result = unsafe { self.context.VideoProcessorBlt(&self.processor, output, 0, std::slice::from_ref(&stream)) };
        unsafe { ManuallyDrop::drop(&mut stream.pInputSurface) };
        result
    }
}

/// Converts the BGRA canvas into NV12 textures at the output size, on the GPU.
pub struct Converter {
    processor: Processor,
    input: ID3D11VideoProcessorInputView,
    outputs: Vec<(ID3D11Texture2D, ID3D11VideoProcessorOutputView)>,
}

impl Converter {
    pub fn new(device: &ID3D11Device, canvas: &ID3D11Texture2D, input: (u32, u32), output: (u32, u32), count: usize) -> Result<Self> {
        let processor = Processor::new(device, input, output)?;
        // Full-range RGB in; BT.709 limited-range YCbCr out (what players expect for HD).
        let rgb_full = D3D11_VIDEO_PROCESSOR_COLOR_SPACE { _bitfield: 0 };
        let bt709_limited = D3D11_VIDEO_PROCESSOR_COLOR_SPACE { _bitfield: (1 << 2) | (1 << 4) };
        unsafe {
            processor.context.VideoProcessorSetStreamColorSpace(&processor.processor, 0, &rgb_full);
            processor.context.VideoProcessorSetOutputColorSpace(&processor.processor, &bt709_limited);
        }
        let input = processor.input_view(canvas)?;
        let mut outputs = Vec::with_capacity(count);
        for _ in 0..count {
            let texture = nv12_texture(device, output)?;
            let view = processor.output_view(&texture)?;
            outputs.push((texture, view));
        }
        Ok(Self { processor, input, outputs })
    }

    /// Converts the canvas into output texture `slot`.
    pub fn convert(&self, slot: usize) -> Result<()> {
        self.processor.blit(&self.input, &self.outputs[slot].1)
    }

    pub fn texture(&self, slot: usize) -> &ID3D11Texture2D {
        &self.outputs[slot].0
    }
}

fn nv12_texture(device: &ID3D11Device, (w, h): (u32, u32)) -> Result<ID3D11Texture2D> {
    let mut desc = D3D11_TEXTURE2D_DESC {
        Width: w,
        Height: h,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_NV12,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_VIDEO_ENCODER.0) as u32,
        CPUAccessFlags: 0,
        MiscFlags: 0,
    };
    let mut texture = None;
    // Older drivers do not know the video-encoder bind flag.
    if unsafe { device.CreateTexture2D(&desc, None, Some(&mut texture)) }.is_err() {
        desc.BindFlags = D3D11_BIND_RENDER_TARGET.0 as u32;
        unsafe { device.CreateTexture2D(&desc, None, Some(&mut texture))? };
    }
    Ok(texture.expect("CreateTexture2D returned no texture"))
}

// ------------------------------------------------------------------ video encoder

/// The Media Foundation subtype an encoder of `codec` outputs.
pub fn subtype(codec: VideoCodec) -> GUID {
    match codec {
        VideoCodec::H264 => MFVideoFormat_H264,
        VideoCodec::Hevc => MFVideoFormat_HEVC,
        // {31305641-0000-0010-8000-00AA00389B71}: 'AV01' as a FourCC GUID.
        VideoCodec::Av1 => MFVideoFormat_AV1,
    }
}

/// An adapter LUID as one number (what the settings keep), and back.
pub fn luid_to_u64(luid: LUID) -> u64 {
    ((luid.HighPart as u32 as u64) << 32) | luid.LowPart as u64
}

pub fn luid_from_u64(value: u64) -> LUID {
    LUID { LowPart: value as u32, HighPart: (value >> 32) as u32 as i32 }
}

/// The graphics cards that can draw and encode, as (LUID, name), the one Windows lists first
/// (the display's) first; Microsoft's software renderer (WARP) is left out.
pub fn list_gpu_adapters() -> Vec<(u64, String)> {
    let mut adapters = Vec::new();
    unsafe {
        let Ok(factory) = CreateDXGIFactory1::<IDXGIFactory1>() else { return adapters };
        let mut i = 0;
        while let Ok(adapter) = factory.EnumAdapters1(i) {
            i += 1;
            let Ok(desc) = adapter.GetDesc1() else { continue };
            // On headless VMs (including GitHub runners) and some RDP sessions, Microsoft Basic
            // Render Driver (WARP, 0x1414:0x008C) can be exposed without DXGI_ADAPTER_FLAG_SOFTWARE.
            if desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32 != 0
                || (desc.VendorId == 0x1414 && desc.DeviceId == 0x008C)
            {
                continue;
            }
            let len = desc.Description.iter().position(|&c| c == 0).unwrap_or(desc.Description.len());
            let name = String::from_utf16_lossy(&desc.Description[..len]).trim().to_owned();
            if name.is_empty() || name.contains("Microsoft Basic Render") {
                continue;
            }
            let luid = luid_to_u64(desc.AdapterLuid);
            if !adapters.iter().any(|(l, _)| *l == luid) {
                adapters.push((luid, name));
            }
        }
    }
    adapters
}

/// The DXGI adapter with LUID `luid`, if it is still there.
pub fn adapter_by_luid(luid: u64) -> Option<IDXGIAdapter1> {
    unsafe {
        let factory = CreateDXGIFactory1::<IDXGIFactory1>().ok()?;
        let mut i = 0;
        while let Ok(adapter) = factory.EnumAdapters1(i) {
            i += 1;
            if adapter.GetDesc1().is_ok_and(|d| luid_to_u64(d.AdapterLuid) == luid) {
                return Some(adapter);
            }
        }
        None
    }
}

/// A video encoder Settings offers: its name and whether it runs on a graphics card.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EncoderInfo {
    pub name: String,
    pub hardware: bool,
}

/// The encoders of `codec` on the graphics card `adapter` (the display's when `None`), hardware
/// first, then Windows' software ones. Empty when the system has none for that codec.
pub fn list_video_encoders(codec: VideoCodec, adapter: Option<u64>) -> Vec<EncoderInfo> {
    let _ = unsafe { windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_MULTITHREADED) };
    let Ok(_media) = Media::start() else { return Vec::new() };
    let luid = adapter.map(luid_from_u64).or_else(|| unsafe {
        let factory = CreateDXGIFactory1::<IDXGIFactory1>().ok()?;
        factory.EnumAdapters1(0).and_then(|a| a.GetDesc1()).ok().map(|d| d.AdapterLuid)
    });
    let hardware = luid.and_then(|l| hardware_encoders_of(l, codec).ok()).unwrap_or_default();
    let software = unsafe { software_encoders(codec) }.unwrap_or_default();
    let name = |a: &IMFActivate| string_attribute(a, &MFT_FRIENDLY_NAME_Attribute);
    let mut list: Vec<EncoderInfo> = Vec::new();
    for (activate, hardware) in hardware.iter().map(|a| (a, true)).chain(software.iter().map(|a| (a, false))) {
        if let Some(name) = name(activate)
            && !list.iter().any(|e| e.name == name)
        {
            list.push(EncoderInfo { name, hardware });
        }
    }
    list
}

/// How the encoder trades speed for quality. A stream (CBR) is encoded in low-latency mode, at
/// its bitrate. A recording (unconstrained VBR) on a hardware encoder is not: the encoder may
/// look at more of the motion, may spend up to twice the mean bitrate on a burst of fast action
/// (a game's quick turn) so it does not turn to blocks, leans to quality, and uses CABAC (H.264).
/// The software encoder stays in its fast low-latency mode with its own defaults: on a 4-core CPU
/// the quality settings made it fall behind 60 FPS (47 to 55 FPS, freezes of 150 ms). It gets
/// its sharpness from the bitrate instead, with no ceiling set (see `RateTuning::new`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RateTuning {
    pub mode: RateMode,
    pub low_latency: bool,
    pub max_bitrate: Option<u32>,
    /// 0 (fastest) to 100 (best).
    pub quality_vs_speed: Option<u32>,
    /// CABAC entropy coding (H.264).
    pub cabac: bool,
}

/// The encoder's rate control.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RateMode {
    Cbr,
    /// Variable, with no ceiling unless `max_bitrate` is set.
    UnconstrainedVbr,
    /// Variable, never above `max_bitrate` (measured against the others in a test: Windows'
    /// software encoder ignores it).
    #[cfg_attr(not(test), allow(dead_code))]
    PeakConstrainedVbr,
}

/// The most a recording's bitrate may peak at, bits a second.
const MAX_PEAK_BITRATE: u32 = 160_000_000;

impl RateTuning {
    pub fn new(cbr: bool, hardware: bool, bitrate: u32) -> Self {
        if cbr {
            return Self { mode: RateMode::Cbr, low_latency: true, max_bitrate: None, quality_vs_speed: None, cabac: false };
        }
        let peak = |times: u32, per: u32| ((bitrate as u64 * times as u64 / per as u64).min(u32::MAX as u64) as u32).clamp(bitrate, MAX_PEAK_BITRATE.max(bitrate));
        if hardware {
            Self { mode: RateMode::UnconstrainedVbr, low_latency: false, max_bitrate: Some(peak(2, 1)), quality_vs_speed: Some(70), cabac: true }
        } else {
            // As recordings were before they were tuned: Windows' software encoder takes a
            // ceiling (or peak-constrained VBR, or a buffer size) and then ignores it (measured:
            // the same bursts, about 1.8 times the mean, whatever is set), so its bursts are kept
            // down by its mean bitrate (see `Quality::bitrate`).
            Self { mode: RateMode::UnconstrainedVbr, low_latency: true, max_bitrate: None, quality_vs_speed: None, cabac: false }
        }
    }
}

/// What the video encoder asks for next.
#[derive(Clone, Copy)]
pub enum VideoEvent {
    NeedInput,
    HaveOutput,
    Drained,
    Other,
}

/// A video encoder (H.264, HEVC or AV1): a hardware one on the GPU the frames live on
/// (asynchronous MFT) or, without one, a Windows software encoder (synchronous MFT).
pub struct VideoEncoder {
    mft: IMFTransform,
    /// `None` for the software encoder, which is driven by `next` instead.
    events: Option<IMFMediaEventGenerator>,
    next: Cell<VideoEvent>,
    draining: Cell<bool>,
    codec: Option<ICodecAPI>,
    provides_samples: bool,
    _manager: Option<IMFDXGIDeviceManager>,
    pub name: String,
    kind: VideoCodec,
    /// HEVC's parameter sets (VPS, SPS, PPS) from the first keyframe, for an encoder that does
    /// not put them in its output type: the MP4 writer needs them to describe the track.
    parameter_sets: RefCell<Option<Vec<u8>>>,
    /// Last: shuts the encoder down once everything above is released.
    _activated: Activated,
}

/// An encoder activated from its `IMFActivate`, shut down when dropped. Releasing the
/// encoder's interfaces is not enough: until `ShutdownObject`, a hardware encoder keeps the D3D
/// device it was given alive, with every texture made on it (each 1080p recording left about
/// 120 MB behind).
struct Activated(IMFActivate);

impl Drop for Activated {
    fn drop(&mut self) {
        let _ = unsafe { self.0.ShutdownObject() };
    }
}

/// The order encoders are tried in for `preference`: the one named first (then the others, so a
/// card taken out does not stop the recording), the software ones alone, or hardware then software.
fn candidates(hardware: Vec<IMFActivate>, software: Vec<IMFActivate>, preference: &EncoderPreference) -> Vec<(IMFActivate, bool)> {
    let all = hardware.into_iter().map(|a| (a, true)).chain(software.into_iter().map(|a| (a, false)));
    match preference {
        EncoderPreference::Auto => all.collect(),
        EncoderPreference::Software => all.filter(|(_, hardware)| !hardware).collect(),
        EncoderPreference::Named(name) => {
            let (mut named, others): (Vec<_>, Vec<_>) = all.partition(|(a, _)| string_attribute(a, &MFT_FRIENDLY_NAME_Attribute).as_deref() == Some(name.as_str()));
            named.extend(others);
            named
        }
    }
}

impl VideoEncoder {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        device: &ID3D11Device,
        codec: VideoCodec,
        preference: &EncoderPreference,
        size: (u32, u32),
        fps: u32,
        bitrate: u32,
        cbr: bool,
        keyframe_secs: u32,
    ) -> std::result::Result<Self, String> {
        let hardware = if *preference == EncoderPreference::Software { Vec::new() } else { unsafe { hardware_encoders(device, codec) }.unwrap_or_default() };
        let software = unsafe { software_encoders(codec) }.unwrap_or_default();
        let mut last_error = format!("no {} encoder on this computer", codec.label());
        for (activate, hardware) in candidates(hardware, software, preference) {
            let tuning = RateTuning::new(cbr, hardware, bitrate);
            match unsafe { Self::open(device, &activate, hardware, codec, size, fps, bitrate, tuning, keyframe_secs) } {
                Ok(encoder) => return Ok(encoder),
                Err(e) => {
                    // The list may be out of date (a new graphics driver): the next recording
                    // lists them again.
                    if hardware {
                        *LISTED.lock().unwrap() = None;
                    }
                    last_error = e.to_string();
                }
            }
        }
        Err(last_error)
    }

    #[allow(clippy::too_many_arguments)]
    unsafe fn open(
        device: &ID3D11Device,
        activate: &IMFActivate,
        hardware: bool,
        codec: VideoCodec,
        size: (u32, u32),
        fps: u32,
        bitrate: u32,
        tuning: RateTuning,
        keyframe_secs: u32,
    ) -> Result<Self> {
        unsafe {
            let name = string_attribute(activate, &MFT_FRIENDLY_NAME_Attribute).unwrap_or_else(|| format!("{} (software)", codec.label()));
            let mft: IMFTransform = activate.ActivateObject()?;
            // Shuts it down also if setting it up fails below.
            let activated = Activated(activate.clone());
            let manager = if hardware {
                mft.GetAttributes()?.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1)?;
                let mut token = 0;
                let mut manager = None;
                MFCreateDXGIDeviceManager(&mut token, &mut manager)?;
                let manager = manager.expect("MFCreateDXGIDeviceManager returned no manager");
                manager.ResetDevice(device, token)?;
                mft.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, manager.as_raw() as usize)?;
                Some(manager)
            } else {
                None
            };

            // Not every encoder supports every setting; what it rejects keeps its default.
            let api = mft.cast::<ICodecAPI>().ok();
            if let Some(api) = &api {
                let set = |key: &GUID, value: u32| api.SetValue(key, &VARIANT::from(value));
                let mode = match tuning.mode {
                    RateMode::Cbr => eAVEncCommonRateControlMode_CBR.0 as u32,
                    RateMode::UnconstrainedVbr => eAVEncCommonRateControlMode_UnconstrainedVBR.0 as u32,
                    RateMode::PeakConstrainedVbr => eAVEncCommonRateControlMode_PeakConstrainedVBR.0 as u32,
                };
                let _ = set(&CODECAPI_AVEncCommonRateControlMode, mode);
                let _ = set(&CODECAPI_AVEncCommonMeanBitRate, bitrate);
                let _ = set(&CODECAPI_AVEncMPVGOPSize, fps * keyframe_secs.clamp(1, 4));
                if let Some(max) = tuning.max_bitrate {
                    let _ = set(&CODECAPI_AVEncCommonMaxBitRate, max);
                }
                if let Some(quality) = tuning.quality_vs_speed {
                    let _ = set(&CODECAPI_AVEncCommonQualityVsSpeed, quality);
                }
                if codec == VideoCodec::H264 && tuning.cabac {
                    let _ = api.SetValue(&CODECAPI_AVEncH264CABACEnable, &VARIANT::from(true));
                }
                // Out of low-latency mode an encoder may reorder frames (B-frames), and packets here
                // carry one time each (no decode time): asked for none. One that will not say so
                // stays in low-latency mode, which never reorders.
                let in_order = tuning.low_latency || set(&CODECAPI_AVEncMPVDefaultBPictureCount, 0).is_ok() || !hardware;
                let _ = api.SetValue(&CODECAPI_AVLowLatencyMode, &VARIANT::from(tuning.low_latency || !in_order));
            }

            let output = MFCreateMediaType()?;
            output.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            output.SetGUID(&MF_MT_SUBTYPE, &subtype(codec))?;
            output.SetUINT32(&MF_MT_AVG_BITRATE, bitrate)?;
            output.SetUINT64(&MF_MT_FRAME_SIZE, pack(size.0, size.1))?;
            output.SetUINT64(&MF_MT_FRAME_RATE, pack(fps, 1))?;
            output.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack(1, 1))?;
            output.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
            // Each codec's own profile: High for H.264, Main (8-bit 4:2:0) for HEVC; AV1 encoders
            // take their default (Main), and a profile meant for another codec could refuse the type.
            match codec {
                VideoCodec::H264 => output.SetUINT32(&MF_MT_MPEG2_PROFILE, eAVEncH264VProfile_High.0 as u32)?,
                VideoCodec::Hevc => output.SetUINT32(&MF_MT_MPEG2_PROFILE, eAVEncH265VProfile_Main_420_8.0 as u32)?,
                VideoCodec::Av1 => {}
            }
            // Signalled in the stream, so players do not have to guess the colours.
            output.SetUINT32(&MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT709.0 as u32)?;
            output.SetUINT32(&MF_MT_VIDEO_PRIMARIES, MFVideoPrimaries_BT709.0 as u32)?;
            output.SetUINT32(&MF_MT_TRANSFER_FUNCTION, MFVideoTransFunc_709.0 as u32)?;
            output.SetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_16_235.0 as u32)?;
            mft.SetOutputType(0, &output, 0)?;

            let mut input = None;
            for i in 0.. {
                let Ok(candidate) = mft.GetInputAvailableType(0, i) else { break };
                if candidate.GetGUID(&MF_MT_SUBTYPE)? == MFVideoFormat_NV12 {
                    input = Some(candidate);
                    break;
                }
            }
            let input = input.ok_or_else(|| windows::core::Error::from(windows::Win32::Foundation::E_NOTIMPL))?;
            input.SetUINT64(&MF_MT_FRAME_SIZE, pack(size.0, size.1))?;
            input.SetUINT64(&MF_MT_FRAME_RATE, pack(fps, 1))?;
            input.SetUINT32(&MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT709.0 as u32)?;
            input.SetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_16_235.0 as u32)?;
            mft.SetInputType(0, &input, 0)?;

            let provides_samples = mft.GetOutputStreamInfo(0)?.dwFlags & MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32 != 0;
            mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
            mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
            Ok(Self {
                events: if hardware { Some(mft.cast()?) } else { None },
                next: Cell::new(VideoEvent::NeedInput),
                draining: Cell::new(false),
                codec: api,
                mft,
                provides_samples,
                _manager: manager,
                name,
                kind: codec,
                parameter_sets: RefCell::new(None),
                _activated: activated,
            })
        }
    }

    /// Blocks until the encoder asks for something. An encoder that fails (a GPU reset, a driver
    /// error) says so with `MEError` or a failed status, and may send nothing after it: that is
    /// an error, not an event to wait past.
    pub fn next_event(&self) -> Result<VideoEvent> {
        use windows::Win32::Media::MediaFoundation::{
            MEError, METransformDrainComplete, METransformHaveOutput, METransformNeedInput,
        };
        let Some(events) = &self.events else { return Ok(self.next.get()) };
        let event = unsafe { events.GetEvent(MF_EVENT_FLAG_NONE)? };
        unsafe { event.GetStatus()? }.ok()?;
        Ok(match unsafe { event.GetType()? } {
            t if t == MEError.0 as u32 => return Err(E_FAIL.into()),
            t if t == METransformNeedInput.0 as u32 => VideoEvent::NeedInput,
            t if t == METransformHaveOutput.0 as u32 => VideoEvent::HaveOutput,
            t if t == METransformDrainComplete.0 as u32 => VideoEvent::Drained,
            _ => VideoEvent::Other,
        })
    }

    /// Hands an NV12 frame to the encoder (only after a `NeedInput` event).
    pub fn push(&self, texture: &ID3D11Texture2D, time: i64, duration: i64) -> Result<()> {
        unsafe {
            let buffer = MFCreateDXGISurfaceBuffer(&ID3D11Texture2D::IID, texture, 0, false)?;
            buffer.SetCurrentLength(buffer.cast::<IMF2DBuffer>()?.GetContiguousLength()?)?;
            let sample = MFCreateSample()?;
            sample.AddBuffer(&buffer)?;
            sample.SetSampleTime(time)?;
            sample.SetSampleDuration(duration)?;
            self.mft.ProcessInput(0, &sample, 0)?;
        }
        self.next.set(VideoEvent::HaveOutput);
        Ok(())
    }

    /// The encoded frame (only after a `HaveOutput` event); `None` if there is none yet.
    pub fn pull(&self) -> Result<Option<Packet>> {
        match unsafe { pull(&self.mft, self.provides_samples)? } {
            Pulled::Packet(packet) => {
                if self.kind == VideoCodec::Hevc && packet.key && self.parameter_sets.borrow().is_none() {
                    *self.parameter_sets.borrow_mut() = hevc_parameter_sets(&packet.data);
                }
                Ok(Some(packet))
            }
            Pulled::FormatChanged => Ok(None),
            Pulled::NeedInput => {
                self.next.set(if self.draining.get() { VideoEvent::Drained } else { VideoEvent::NeedInput });
                Ok(None)
            }
        }
    }

    /// Makes the next frame a keyframe, so a recording can start right away.
    pub fn force_keyframe(&self) {
        if let Some(codec) = &self.codec {
            let _ = unsafe { codec.SetValue(&CODECAPI_AVEncVideoForceKeyFrame, &VARIANT::from(1u32)) };
        }
    }

    /// Asks for the remaining frames; a `Drained` event follows them.
    pub fn drain(&self) -> Result<()> {
        unsafe {
            self.mft.ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0)?;
            self.mft.ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0)?;
        }
        self.draining.set(true);
        self.next.set(VideoEvent::HaveOutput);
        Ok(())
    }

    /// The stream description for the MP4 writer, with the codec parameters once known.
    pub fn output_type(&self) -> Result<IMFMediaType> {
        let current = unsafe { self.mft.GetOutputCurrentType(0) }?;
        let sets = self.parameter_sets.borrow();
        match sets.as_deref() {
            Some(sets) if video_codec_data(&current).is_none() => unsafe {
                // A copy: the encoder's own type is left as it is.
                let with = MFCreateMediaType()?;
                current.CopyAllItems(&with)?;
                with.SetBlob(&MF_MT_MPEG_SEQUENCE_HEADER, sets)?;
                Ok(with)
            },
            _ => Ok(current),
        }
    }
}

/// The VPS, SPS and PPS of an HEVC keyframe (Annex B), each after a 4-byte start code, as
/// `MF_MT_MPEG_SEQUENCE_HEADER` holds them; `None` without an SPS and a PPS.
fn hevc_parameter_sets(data: &[u8]) -> Option<Vec<u8>> {
    // Where each NAL unit starts (after its start code).
    let starts: Vec<usize> = (0..data.len().saturating_sub(2)).filter(|&i| data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1).map(|i| i + 3).collect();
    let mut sets = Vec::new();
    let mut found = [false; 3];
    for (n, &start) in starts.iter().enumerate() {
        let next = starts.get(n + 1).map(|next| next - 3);
        let mut end = next.unwrap_or(data.len());
        // The zero before a 4-byte start code belongs to it.
        while next.is_some() && end > start && data[end - 1] == 0 {
            end -= 1;
        }
        let Some(&header) = data.get(start) else { continue };
        let kind = (header >> 1) & 0x3F;
        if (32..=34).contains(&kind) {
            found[(kind - 32) as usize] = true;
            sets.extend_from_slice(&[0, 0, 0, 1]);
            sets.extend_from_slice(&data[start..end]);
        }
    }
    (found[1] && found[2]).then_some(sets)
}

/// The hardware H.264 encoders of one GPU (its adapter), with Media Foundation kept started for
/// them. Listing them took half a second at the start of every recording, and over a second the
/// first time (the GPU's encoder libraries load), while the screen was not being recorded: they
/// are listed before they are needed (see `list_hardware_encoders_early`), and listed again in
/// the background once taken.
struct Listed {
    adapter: LUID,
    codec: VideoCodec,
    encoders: Vec<IMFActivate>,
    _media: Media,
}

// Media Foundation's activation objects are free-threaded.
unsafe impl Send for Listed {}

static LISTED: Mutex<Option<Listed>> = Mutex::new(None);

/// Encoders of `codec` on the GPU the device (and so every frame) lives on.
unsafe fn hardware_encoders(device: &ID3D11Device, codec: VideoCodec) -> Result<Vec<IMFActivate>> {
    let adapter = unsafe { device.cast::<IDXGIDevice>()?.GetAdapter()?.GetDesc()? }.AdapterLuid;
    hardware_encoders_of(adapter, codec)
}

/// A list of hardware encoders for one encoder to pick from: the one listed ahead, taken, or one
/// listed now. A list is never handed out twice: an activation object gives whoever activates
/// it the same encoder until it is shut down, so two encoders running at once (the main canvas's
/// and the vertical one's) from one list were one hardware encoder set up twice, and the second
/// one starting, or either stopping, stopped the other.
fn hardware_encoders_of(adapter: LUID, codec: VideoCodec) -> Result<Vec<IMFActivate>> {
    // Waits for a list being made in the background: it is ready sooner than a new one.
    let taken = LISTED.lock().unwrap().take_if(|l| l.adapter == adapter && l.codec == codec);
    let encoders = match taken {
        Some(listed) => listed.encoders,
        None => {
            let _media = Media::start()?;
            unsafe { list_hardware(adapter, codec)? }
        }
    };
    // The next encoder (another recording, the vertical canvas's) finds one ready.
    let _ = std::thread::Builder::new().name("list-encoders".into()).spawn(move || {
        super::sys::init_com();
        let _ = list_ahead(adapter, codec);
    });
    Ok(encoders)
}

/// Lists the hardware encoders of `codec` on `adapter` for the next encoder, unless they are.
fn list_ahead(adapter: LUID, codec: VideoCodec) -> Result<()> {
    // Held while listing: a recording that starts meanwhile waits for this list.
    let mut listed = LISTED.lock().unwrap();
    if listed.as_ref().is_some_and(|l| l.adapter == adapter && l.codec == codec) {
        return Ok(());
    }
    let media = Media::start()?;
    let encoders = unsafe { list_hardware(adapter, codec)? };
    *listed = Some(Listed { adapter, codec, encoders, _media: media });
    Ok(())
}

/// New activation objects for the hardware encoders of `codec` on `adapter`.
unsafe fn list_hardware(adapter: LUID, codec: VideoCodec) -> Result<Vec<IMFActivate>> {
    unsafe {
        let mut attributes = None;
        MFCreateAttributes(&mut attributes, 1)?;
        let attributes = attributes.expect("MFCreateAttributes returned nothing");
        let luid = std::slice::from_raw_parts((&raw const adapter).cast::<u8>(), size_of_val(&adapter));
        attributes.SetBlob(&MFT_ENUM_ADAPTER_LUID, luid)?;
        let input = MFT_REGISTER_TYPE_INFO { guidMajorType: MFMediaType_Video, guidSubtype: MFVideoFormat_NV12 };
        let output = MFT_REGISTER_TYPE_INFO { guidMajorType: MFMediaType_Video, guidSubtype: subtype(codec) };
        let mut array = std::ptr::null_mut();
        let mut count = 0;
        let flags = MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER;
        MFTEnum2(MFT_CATEGORY_VIDEO_ENCODER, flags, Some(&input), Some(&output), &attributes, &mut array, &mut count)?;
        Ok(take_activates(array, count))
    }
}

/// Lists the hardware encoders of Windows' default graphics card, the one the screen is on unless
/// a laptop has two, in the background, so that the first recording starts at once.
pub fn list_hardware_encoders_early() {
    let _ = std::thread::Builder::new().name("list-encoders".into()).spawn(|| unsafe {
        // The list outlives this thread.
        super::sys::init_com();
        let Ok(factory) = CreateDXGIFactory1::<IDXGIFactory1>() else { return };
        let Ok(desc) = factory.EnumAdapters1(0).and_then(|a| a.GetDesc1()) else { return };
        let _ = list_ahead(desc.AdapterLuid, VideoCodec::H264);
    });
}

unsafe fn software_encoders(codec: VideoCodec) -> Result<Vec<IMFActivate>> {
    unsafe {
        let input = MFT_REGISTER_TYPE_INFO { guidMajorType: MFMediaType_Video, guidSubtype: MFVideoFormat_NV12 };
        let output = MFT_REGISTER_TYPE_INFO { guidMajorType: MFMediaType_Video, guidSubtype: subtype(codec) };
        let mut array = std::ptr::null_mut();
        let mut count = 0;
        let flags = MFT_ENUM_FLAG_SYNCMFT | MFT_ENUM_FLAG_SORTANDFILTER;
        MFTEnumEx(MFT_CATEGORY_VIDEO_ENCODER, flags, Some(&input), Some(&output), &mut array, &mut count)?;
        Ok(take_activates(array, count))
    }
}

unsafe fn take_activates(array: *mut Option<IMFActivate>, count: u32) -> Vec<IMFActivate> {
    if array.is_null() {
        return Vec::new();
    }
    let list = unsafe { std::slice::from_raw_parts_mut(array, count as usize) }.iter_mut().filter_map(Option::take).collect();
    unsafe { CoTaskMemFree(Some(array as *const _)) };
    list
}

fn string_attribute(activate: &IMFActivate, key: &GUID) -> Option<String> {
    unsafe {
        let mut value = windows::core::PWSTR::null();
        let mut len = 0;
        activate.GetAllocatedString(key, &mut value, &mut len).ok()?;
        let text = value.to_string().ok();
        CoTaskMemFree(Some(value.0 as *const _));
        text
    }
}

enum Pulled {
    Packet(Packet),
    NeedInput,
    FormatChanged,
}

/// One `ProcessOutput` call.
unsafe fn pull(mft: &IMFTransform, provides_samples: bool) -> Result<Pulled> {
    unsafe {
        let sample = if provides_samples {
            None
        } else {
            let size = mft.GetOutputStreamInfo(0)?.cbSize.max(1);
            let sample = MFCreateSample()?;
            sample.AddBuffer(&MFCreateMemoryBuffer(size)?)?;
            Some(sample)
        };
        let mut output = [MFT_OUTPUT_DATA_BUFFER {
            dwStreamID: 0,
            pSample: ManuallyDrop::new(sample),
            dwStatus: 0,
            pEvents: ManuallyDrop::new(None),
        }];
        let mut status = 0;
        let result = mft.ProcessOutput(0, &mut output, &mut status);
        let sample = ManuallyDrop::take(&mut output[0].pSample);
        drop(ManuallyDrop::take(&mut output[0].pEvents));
        match result {
            Ok(()) => match sample {
                Some(sample) => Ok(Pulled::Packet(to_packet(&sample)?)),
                None => Ok(Pulled::NeedInput),
            },
            Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => Ok(Pulled::NeedInput),
            Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                let format = mft.GetOutputAvailableType(0, 0)?;
                mft.SetOutputType(0, &format, 0)?;
                Ok(Pulled::FormatChanged)
            }
            Err(e) => Err(e),
        }
    }
}

fn to_packet(sample: &IMFSample) -> Result<Packet> {
    unsafe {
        let buffer = sample.ConvertToContiguousBuffer()?;
        let mut data = std::ptr::null_mut();
        let mut len = 0;
        buffer.Lock(&mut data, None, Some(&mut len))?;
        let bytes = std::slice::from_raw_parts(data, len as usize).into();
        buffer.Unlock()?;
        Ok(Packet {
            data: bytes,
            time: sample.GetSampleTime()?,
            duration: sample.GetSampleDuration().unwrap_or(0),
            key: sample.GetUINT32(&MFSampleExtension_CleanPoint).unwrap_or(0) != 0,
        })
    }
}

// ------------------------------------------------------------------ AAC

/// The Windows AAC encoder: 48 kHz stereo 16-bit PCM in, 192 kbit/s AAC-LC out.
pub struct Aac {
    mft: IMFTransform,
    frames: u64,
    _activated: Activated,
}

impl Aac {
    pub fn new(bitrate_bps: u32) -> Result<Self> {
        let bitrate_bps = match bitrate_bps {
            0..=111_999 => 96_000,
            112_000..=143_999 => 128_000,
            144_000..=175_999 => 160_000,
            _ => 192_000,
        };
        unsafe {
            let input = MFT_REGISTER_TYPE_INFO { guidMajorType: MFMediaType_Audio, guidSubtype: MFAudioFormat_PCM };
            let output = MFT_REGISTER_TYPE_INFO { guidMajorType: MFMediaType_Audio, guidSubtype: MFAudioFormat_AAC };
            let mut array = std::ptr::null_mut();
            let mut count = 0;
            let flags = MFT_ENUM_FLAG_SYNCMFT | MFT_ENUM_FLAG_SORTANDFILTER;
            MFTEnumEx(MFT_CATEGORY_AUDIO_ENCODER, flags, Some(&input), Some(&output), &mut array, &mut count)?;
            let activate = take_activates(array, count).into_iter().next();
            let activate = activate.ok_or_else(|| windows::core::Error::from(windows::Win32::Foundation::E_NOTIMPL))?;
            let mft: IMFTransform = activate.ActivateObject()?;
            let activated = Activated(activate);

            let audio = |subtype: &GUID| -> Result<IMFMediaType> {
                let t = MFCreateMediaType()?;
                t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
                t.SetGUID(&MF_MT_SUBTYPE, subtype)?;
                t.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)?;
                t.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, AUDIO_RATE)?;
                t.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, AUDIO_CHANNELS)?;
                Ok(t)
            };
            let aac = audio(&MFAudioFormat_AAC)?;
            aac.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, bitrate_bps / 8)?;
            aac.SetUINT32(&MF_MT_AAC_PAYLOAD_TYPE, 0)?;
            mft.SetOutputType(0, &aac, 0)?;
            let pcm = audio(&MFAudioFormat_PCM)?;
            pcm.SetUINT32(&MF_MT_AUDIO_BLOCK_ALIGNMENT, AUDIO_CHANNELS * 2)?;
            pcm.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, AUDIO_RATE * AUDIO_CHANNELS * 2)?;
            mft.SetInputType(0, &pcm, 0)?;
            mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
            mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
            Ok(Self { mft, frames: 0, _activated: activated })
        }
    }

    /// The next PCM given starts at frame `frames` (samples per channel) of the clock, not where
    /// the samples given so far end: an encoder joining a running session starts its sound there.
    pub fn seek(&mut self, frames: u64) {
        self.frames = frames;
    }

    /// Encodes interleaved 16-bit PCM; timestamps follow the samples given so far.
    pub fn encode(&mut self, pcm: &[u8]) -> Result<Vec<Packet>> {
        let frames = pcm.len() as u64 / (AUDIO_CHANNELS as u64 * 2);
        unsafe {
            // The buffer is made, and its length set, from this; the copy is of all of `pcm`.
            let length = u32::try_from(pcm.len()).map_err(|_| windows::core::Error::from(windows::Win32::Foundation::E_INVALIDARG))?;
            let buffer = MFCreateMemoryBuffer(length)?;
            let mut data = std::ptr::null_mut();
            buffer.Lock(&mut data, None, None)?;
            std::ptr::copy_nonoverlapping(pcm.as_ptr(), data, pcm.len());
            buffer.Unlock()?;
            buffer.SetCurrentLength(length)?;
            let sample = MFCreateSample()?;
            sample.AddBuffer(&buffer)?;
            sample.SetSampleTime(self.frames as i64 * TICKS_PER_SECOND / AUDIO_RATE as i64)?;
            sample.SetSampleDuration(frames as i64 * TICKS_PER_SECOND / AUDIO_RATE as i64)?;
            self.frames += frames;
            self.mft.ProcessInput(0, &sample, 0)?;
        }
        self.collect()
    }

    /// The audio still inside the encoder.
    pub fn drain(&mut self) -> Result<Vec<Packet>> {
        unsafe { self.mft.ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0)? };
        self.collect()
    }

    fn collect(&mut self) -> Result<Vec<Packet>> {
        let mut packets = Vec::new();
        loop {
            match unsafe { pull(&self.mft, false)? } {
                Pulled::Packet(packet) => packets.push(Packet { key: true, ..packet }),
                Pulled::FormatChanged => {}
                Pulled::NeedInput => return Ok(packets),
            }
        }
    }

    pub fn output_type(&self) -> Result<IMFMediaType> {
        unsafe { self.mft.GetOutputCurrentType(0) }
    }
}

fn get_blob_attr(mt: &IMFMediaType, key: &GUID) -> Option<Vec<u8>> {
    unsafe {
        let len = mt.GetBlobSize(key).ok()?;
        if len == 0 {
            return None;
        }
        let mut buf = vec![0u8; len as usize];
        mt.GetBlob(key, &mut buf, None).ok()?;
        Some(buf)
    }
}

pub fn video_codec_data(mt: &IMFMediaType) -> Option<Vec<u8>> {
    get_blob_attr(mt, &MF_MT_MPEG_SEQUENCE_HEADER)
}

pub fn audio_codec_data(mt: &IMFMediaType) -> Option<Vec<u8>> {
    // HEAACWAVEINFO starts with 12 bytes before AudioSpecificConfig.
    let blob = get_blob_attr(mt, &MF_MT_USER_DATA)?;
    if blob.len() >= 14 {
        Some(blob[12..].to_vec())
    } else {
        None
    }
}

// ------------------------------------------------------------------ MP4

/// Writes already encoded packets into an MP4 file: a video stream and up to four audio tracks.
/// Times are shifted so the file starts at `start` (a video keyframe). The file is fragmented
/// while it is written, so it plays up to its last fragment (about 0.3 s) if the process dies,
/// and becomes a regular MP4 when finished.
pub struct Mp4 {
    writer: IMFSinkWriter,
    path: std::path::PathBuf,
    /// The writer's stream index of the video, and of each audio track in order.
    video: u32,
    audio: Vec<u32>,
    start: i64,
    _media: Media,
}

impl Mp4 {
    pub fn create(path: &Path, video: &IMFMediaType, audio: &[IMFMediaType], start: i64) -> Result<Self> {
        let media = Media::start()?;
        unsafe {
            let mut attributes = None;
            MFCreateAttributes(&mut attributes, 3)?;
            let attributes = attributes.expect("MFCreateAttributes returned nothing");
            // H.264 is written fragmented, so a recording cut short (a crash, a power cut) can be
            // repaired. Windows' fragmented MP4 writer refuses HEVC and AV1: those are written as
            // a regular MP4, whose index comes when the file is finished.
            let fragmented = video.GetGUID(&MF_MT_SUBTYPE).is_ok_and(|s| s == MFVideoFormat_H264);
            let container = if fragmented { MFTranscodeContainerType_FMPEG4 } else { windows::Win32::Media::MediaFoundation::MFTranscodeContainerType_MPEG4 };
            attributes.SetGUID(&MF_TRANSCODE_CONTAINERTYPE, &container)?;
            attributes.SetUINT32(&MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS, 0)?;
            attributes.SetUINT32(&MF_SINK_WRITER_DISABLE_THROTTLING, 1)?;
            let path = std::path::absolute(path).map_err(|_| windows::core::Error::from(windows::Win32::Foundation::E_INVALIDARG))?;
            let writer = MFCreateSinkWriterFromURL(&HSTRING::from(path.as_os_str()), None, &attributes)?;
            // Same type in and out: the writer only packages what is already encoded.
            let video_stream = writer.AddStream(video)?;
            writer.SetInputMediaType(video_stream, video, None)?;
            let mut audio_streams = Vec::with_capacity(audio.len());
            for track in audio {
                let stream = writer.AddStream(track)?;
                writer.SetInputMediaType(stream, track, None)?;
                audio_streams.push(stream);
            }
            writer.BeginWriting()?;
            Ok(Self { writer, path, video: video_stream, audio: audio_streams, start, _media: media })
        }
    }

    /// Writes a packet; audio from before the file's start, or of a track the file does not
    /// have, is skipped.
    pub fn write(&self, stream: crate::media::Stream, packet: &Packet) -> Result<()> {
        let time = packet.time - self.start;
        let index = match stream {
            crate::media::Stream::Video => Some(self.video),
            crate::media::Stream::Audio(track) => self.audio.get(track).copied(),
        };
        let Some(index) = index.filter(|_| time >= 0) else { return Ok(()) };
        unsafe {
            let length = u32::try_from(packet.data.len()).map_err(|_| windows::core::Error::from(windows::Win32::Foundation::E_INVALIDARG))?;
            let buffer = MFCreateMemoryBuffer(length)?;
            let mut data = std::ptr::null_mut();
            buffer.Lock(&mut data, None, None)?;
            std::ptr::copy_nonoverlapping(packet.data.as_ptr(), data, packet.data.len());
            buffer.Unlock()?;
            buffer.SetCurrentLength(length)?;
            let sample = MFCreateSample()?;
            sample.AddBuffer(&buffer)?;
            sample.SetSampleTime(time)?;
            sample.SetSampleDuration(packet.duration)?;
            if packet.key {
                sample.SetUINT32(&MFSampleExtension_CleanPoint, 1)?;
            }
            self.writer.WriteSample(index, &sample)
        }
    }

    pub fn finish(self) -> Result<()> {
        unsafe { self.writer.Finalize() }?;
        // The writer lets the file go before it is opened again to be converted. If converting
        // fails the file stays fragmented, which still plays.
        let path = self.path.clone();
        drop(self);
        let _ = crate::mp4::defragment(&path);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
    use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_HARDWARE;
    use windows::Win32::Graphics::Direct3D11::{
        D3D11_BIND_SHADER_RESOURCE, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_SDK_VERSION,
        D3D11CreateDevice,
    };
    use windows::Win32::Graphics::Dxgi::{DXGI_MEMORY_SEGMENT_GROUP_LOCAL, DXGI_MEMORY_SEGMENT_GROUP_NON_LOCAL, IDXGIAdapter3};
    use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx};

    /// A hardware D3D11 device and a BGRA canvas with its converter, or `None` without a GPU
    /// video processor (a CI runner, for one).
    unsafe fn gpu(size: (u32, u32)) -> Option<(ID3D11Device, Converter)> {
        unsafe { gpu_canvas(size).map(|(device, _, converter)| (device, converter)) }
    }

    /// A device, its canvas (to draw into) and a converter of it.
    unsafe fn gpu_canvas(size: (u32, u32)) -> Option<(ID3D11Device, ID3D11Texture2D, Converter)> {
        unsafe {
            CoInitializeEx(None, COINIT_MULTITHREADED).ok().unwrap();
            let mut device = None;
            let flags = D3D11_CREATE_DEVICE_BGRA_SUPPORT;
            D3D11CreateDevice(None, D3D_DRIVER_TYPE_HARDWARE, Default::default(), flags, None, D3D11_SDK_VERSION, Some(&mut device), None, None)
                .ok()?;
            let device = device?;
            let desc = D3D11_TEXTURE2D_DESC {
                Width: size.0,
                Height: size.1,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
                CPUAccessFlags: 0,
                MiscFlags: 0,
            };
            let mut canvas = None;
            device.CreateTexture2D(&desc, None, Some(&mut canvas)).ok()?;
            let canvas = canvas?;
            match Converter::new(&device, &canvas, size, size, 1) {
                Ok(converter) => Some((device, canvas, converter)),
                Err(e) => {
                    eprintln!("skipped, no GPU video processor: {e}");
                    None
                }
            }
        }
    }

    /// Encodes `frames` frames of the canvas and drains the encoder; returns the packets.
    fn encode(h264: &VideoEncoder, converter: &Converter, frames: i64, fps: i64) -> Vec<Packet> {
        let (mut sent, mut packets) = (0, Vec::new());
        loop {
            match h264.next_event().unwrap() {
                VideoEvent::NeedInput if sent < frames => {
                    converter.convert(0).unwrap();
                    h264.push(converter.texture(0), sent * TICKS_PER_SECOND / fps, TICKS_PER_SECOND / fps).unwrap();
                    sent += 1;
                }
                VideoEvent::NeedInput => h264.drain().unwrap(),
                VideoEvent::HaveOutput => packets.extend(h264.pull().unwrap()),
                VideoEvent::Drained => return packets,
                VideoEvent::Other => {}
            }
        }
    }

    /// A GPU without a usable hardware encoder: the software encoder must still turn the canvas
    /// into H.264. Skipped where there is no GPU video processor (a CI runner, for one).
    #[test]
    fn software_encoder_encodes_the_canvas() {
        const SIZE: (u32, u32) = (320, 180);
        const FRAMES: i64 = 10;
        unsafe {
            let media = Media::start().unwrap();
            let Some((device, converter)) = gpu(SIZE) else { return };
            let activate = software_encoders(VideoCodec::H264).unwrap().into_iter().next().expect("no software H.264 encoder");
            // A recording (VBR, in the fast mode, peaks of 1.5 times) and a stream (CBR).
            for cbr in [false, true] {
                let h264 = VideoEncoder::open(&device, &activate, false, VideoCodec::H264, SIZE, 30, 1_000_000, RateTuning::new(cbr, false, 1_000_000), 2).unwrap();
                let packets = encode(&h264, &converter, FRAMES, 30);
                assert_eq!(packets.len(), FRAMES as usize, "cbr {cbr}");
                assert!(packets[0].key);
                assert!(packets.windows(2).all(|p| p[1].time > p[0].time), "in order (no B-frames), cbr {cbr}: {:?}", packets.iter().map(|p| p.time).collect::<Vec<_>>());
                assert!(h264.output_type().is_ok());
            }
            drop((converter, media));
        }
    }

    /// Every H.264 encoder on this computer, hardware ones too, hands a recording's frames on in
    /// order (`Packet` has no decode time): the quality tuning never turns on B-frames.
    #[test]
    fn recordings_come_out_in_order_on_every_encoder() {
        const SIZE: (u32, u32) = (640, 360);
        const FRAMES: i64 = 24;
        unsafe {
            let media = Media::start().unwrap();
            let Some((device, converter)) = gpu(SIZE) else { return };
            let hardware = hardware_encoders(&device, VideoCodec::H264).unwrap_or_default();
            let software = software_encoders(VideoCodec::H264).unwrap_or_default();
            for (activate, is_hardware) in hardware.into_iter().map(|a| (a, true)).chain(software.into_iter().map(|a| (a, false))) {
                let Ok(encoder) = VideoEncoder::open(&device, &activate, is_hardware, VideoCodec::H264, SIZE, 60, 8_000_000, RateTuning::new(false, is_hardware, 8_000_000), 2) else { continue };
                let packets = encode(&encoder, &converter, FRAMES, 60);
                eprintln!("{} ({}): {} packets", encoder.name, if is_hardware { "hardware" } else { "software" }, packets.len());
                assert!(packets.len() >= FRAMES as usize - 2, "{}", encoder.name);
                assert!(packets.windows(2).all(|p| p[1].time > p[0].time), "{} reorders frames", encoder.name);
            }
            drop((converter, media));
        }
    }

    /// Encodes `seconds` of game-like motion (textured scenes panning fast, a cut every second
    /// and a half) at `bitrate` with `tuning`; the mean bitrate and the most in any one second,
    /// bits a second.
    fn burst(tuning: RateTuning, size: (u32, u32), fps: u32, seconds: u32, bitrate: u32) -> Option<(u64, u64)> {
        unsafe {
            let media = Media::start().unwrap();
            let (device, canvas, converter) = gpu_canvas(size)?;
            let activate = software_encoders(VideoCodec::H264).unwrap().into_iter().next().expect("no software H.264 encoder");
            let encoder = VideoEncoder::open(&device, &activate, false, VideoCodec::H264, size, fps, bitrate, tuning, 2).unwrap();
            let context = device.GetImmediateContext().unwrap();
            // Two scenes of 8 x 8 blocks of noise (a busy game world), twice as wide as the
            // canvas, to pan across.
            let wide = size.0 * 2;
            let mut seed = 0x2545F491u32;
            let mut scene = || -> Vec<u8> {
                let blocks: Vec<[u8; 4]> = (0..(wide / 8 + 1) * (size.1 / 8 + 1))
                    .map(|_| {
                        seed ^= seed << 13;
                        seed ^= seed >> 17;
                        seed ^= seed << 5;
                        let b = seed.to_le_bytes();
                        [b[0], b[1], b[2], 255]
                    })
                    .collect();
                (0..wide * size.1).flat_map(|i| blocks[((i / wide / 8) * (wide / 8 + 1) + (i % wide) / 8) as usize]).collect()
            };
            let scenes = [scene(), scene()];
            let frames = (fps * seconds) as i64;
            let (mut sent, mut packets) = (0i64, Vec::new());
            loop {
                match encoder.next_event().unwrap() {
                    VideoEvent::NeedInput if sent < frames => {
                        let shown = &scenes[(sent / (fps as i64 * 3 / 2)) as usize % 2];
                        let x = (sent * 12) as u32 % size.0;
                        context.UpdateSubresource(&canvas, 0, None, shown[(x * 4) as usize..].as_ptr().cast(), wide * 4, 0);
                        converter.convert(0).unwrap();
                        encoder.push(converter.texture(0), sent * TICKS_PER_SECOND / fps as i64, TICKS_PER_SECOND / fps as i64).unwrap();
                        sent += 1;
                    }
                    VideoEvent::NeedInput => encoder.drain().unwrap(),
                    VideoEvent::HaveOutput => packets.extend(encoder.pull().unwrap()),
                    VideoEvent::Drained => break,
                    VideoEvent::Other => {}
                }
            }
            let sizes: Vec<u64> = packets.iter().map(|p| p.data.len() as u64 * 8).collect();
            let mean = sizes.iter().sum::<u64>() / seconds as u64;
            let peak = sizes.windows(fps as usize).map(|w| w.iter().sum::<u64>()).max().unwrap_or(0);
            drop((encoder, converter, media));
            Some((mean, peak))
        }
    }

    /// A software recording keeps to its mean, and its busiest second (a cut, a keyframe) within
    /// twice it: its bursts follow the mean bitrate, which is what keeps them down (a 22 Mbit/s
    /// recording once peaked at 39 Mbit/s).
    #[test]
    fn a_software_recording_keeps_its_bursts_in_check() {
        let bitrate = 4_000_000;
        let Some((mean, peak)) = burst(RateTuning::new(false, false, bitrate), (640, 360), 60, 4, bitrate) else { return };
        eprintln!("software recording: mean {:.1} Mbit/s, busiest second {:.1} Mbit/s", mean as f64 / 1e6, peak as f64 / 1e6);
        assert!(mean <= bitrate as u64 * 11 / 10, "mean {mean} for {bitrate}");
        assert!(peak <= bitrate as u64 * 2, "busiest second {peak} for {bitrate}");
    }

    /// The bursts of each rate control on the software encoder, at 1366 x 768 and 60 FPS (run by
    /// hand: `cargo test --release software_rate_controls -- --ignored --nocapture`).
    #[test]
    #[ignore]
    fn software_rate_controls_compared() {
        let mean = 9_000_000;
        let base = RateTuning::new(false, false, mean);
        for (name, tuning, bitrate) in [
            ("UnconstrainedVBR, max 1.5x", RateTuning { max_bitrate: Some(mean * 3 / 2), ..base }, mean),
            ("UnconstrainedVBR, no max (used)", base, mean),
            ("PeakConstrainedVBR, max 1.25x", RateTuning { mode: RateMode::PeakConstrainedVbr, max_bitrate: Some(mean * 5 / 4), ..base }, mean),
            ("CBR", RateTuning::new(true, false, mean), mean),
            ("UnconstrainedVBR, no max, 16.8 Mbit/s (High)", base, 16_797_000),
        ] {
            let start = std::time::Instant::now();
            let Some((mean, peak)) = burst(tuning, (1366, 768), 60, 6, bitrate) else { return };
            eprintln!("{name}: mean {:.1} Mbit/s, busiest second {:.1} Mbit/s, {:.1} s for 6 s", mean as f64 / 1e6, peak as f64 / 1e6, start.elapsed().as_secs_f64());
        }
    }

    #[test]
    fn streams_stay_low_latency_and_recordings_tune_for_quality() {
        let fast = RateTuning { mode: RateMode::Cbr, low_latency: true, max_bitrate: None, quality_vs_speed: None, cabac: false };
        assert_eq!(RateTuning::new(true, true, 6_000_000), fast, "a stream, hardware");
        assert_eq!(RateTuning::new(true, false, 6_000_000), fast, "a stream, software");
        // A recording on NVENC, QSV or AMF: as sharp as it gets.
        let hardware = RateTuning::new(false, true, 20_000_000);
        assert_eq!(hardware, RateTuning { mode: RateMode::UnconstrainedVbr, low_latency: false, max_bitrate: Some(40_000_000), quality_vs_speed: Some(70), cabac: true });
        // A recording on the CPU: as before any tuning (fast mode, no ceiling, the encoder's own
        // speed and entropy coding), so a 4-core CPU keeps 60 FPS; only the bitrate is up.
        for bitrate in [9_000_000, 17_000_000, u32::MAX] {
            let software = RateTuning::new(false, false, bitrate);
            assert_eq!(software, RateTuning { mode: RateMode::UnconstrainedVbr, low_latency: true, max_bitrate: None, quality_vs_speed: None, cabac: false });
        }
        // A hardware recording's peaks stay within reason, never under the mean.
        assert_eq!(RateTuning::new(false, true, 120_000_000).max_bitrate, Some(MAX_PEAK_BITRATE));
        assert_eq!(RateTuning::new(false, true, 200_000_000).max_bitrate, Some(200_000_000));
        assert_eq!(RateTuning::new(false, true, u32::MAX).max_bitrate, Some(u32::MAX));
    }

    /// The graphics cards are listed without the software (WARP) one, each with a LUID that
    /// finds it again; the encoders of each codec on the display's card come hardware first.
    /// A computer without a card, or without HEVC/AV1 encoders, lists fewer: nothing fails.
    #[test]
    fn graphics_cards_and_their_encoders_are_listed() {
        let adapters = list_gpu_adapters();
        for (luid, name) in &adapters {
            assert!(!name.is_empty() && !name.contains("Microsoft Basic Render"), "{name}");
            assert_eq!(luid_to_u64(luid_from_u64(*luid)), *luid);
            assert!(adapter_by_luid(*luid).is_some(), "{name} is found by its LUID");
        }
        for codec in VideoCodec::ALL {
            let list = list_video_encoders(codec, None);
            eprintln!("{}: {:?}", codec.label(), list.iter().map(|e| (&e.name, e.hardware)).collect::<Vec<_>>());
            assert!(list.windows(2).all(|w| w[0].hardware || !w[1].hardware), "hardware first");
            if codec == VideoCodec::H264 {
                assert!(!list.is_empty(), "Windows always has a software H.264 encoder");
            }
        }
        assert!(list_video_encoders(VideoCodec::H264, Some(u64::MAX)).iter().all(|e| !e.hardware), "a card that is not there has no hardware encoder");
    }

    /// HEVC and AV1 encode the canvas too, where the GPU (or Windows) has an encoder for them,
    /// each with its own output type and never H.264's profile.
    #[test]
    fn hevc_and_av1_encode_the_canvas_where_an_encoder_exists() {
        const SIZE: (u32, u32) = (640, 360);
        unsafe {
            let media = Media::start().unwrap();
            let Some((device, converter)) = gpu(SIZE) else { return };
            for codec in [VideoCodec::Hevc, VideoCodec::Av1] {
                let encoder = match VideoEncoder::new(&device, codec, &EncoderPreference::Auto, SIZE, 30, 2_000_000, false, 2) {
                    Ok(encoder) => encoder,
                    Err(e) => {
                        eprintln!("skipped {}: {e}", codec.label());
                        continue;
                    }
                };
                let packets = encode(&encoder, &converter, 10, 30);
                assert!(!packets.is_empty() && packets[0].key, "{}", codec.label());
                eprintln!("{} via {}", codec.label(), encoder.name);
                let output = encoder.output_type().unwrap();
                let subtype = output.GetGUID(&MF_MT_SUBTYPE).unwrap();
                assert_eq!(subtype, super::subtype(codec));
                // And it goes into an MP4 as H.264 does.
                let path = std::env::temp_dir().join(format!("livox-{}-{}.mp4", codec.label().len(), std::process::id()));
                let aac = Aac::new(192_000).unwrap();
                let mp4 = Mp4::create(&path, &output, &[aac.output_type().unwrap()], 0).unwrap_or_else(|e| panic!("{}: {e}", codec.label()));
                for packet in &packets {
                    mp4.write(crate::media::Stream::Video, packet).unwrap();
                }
                mp4.finish().unwrap();
                let file = std::fs::read(&path).unwrap();
                let entry: &[u8] = if codec == VideoCodec::Hevc { b"hvc" } else { b"av01" };
                assert!(file.windows(entry.len()).any(|w| w == entry), "{} track described", codec.label());
                assert_eq!(crate::mp4::repair(&path).ok(), Some(false), "a regular file, nothing to repair");
                let _ = std::fs::remove_file(&path);
            }
            drop((converter, media));
        }
    }

    #[test]
    fn hevc_parameter_sets_are_taken_from_a_keyframe() {
        // VPS (32), SPS (33), PPS (34), then a slice (19): 4- and 3-byte start codes.
        let frame = [&[0, 0, 0, 1, 0x40, 1, 0xAA][..], &[0, 0, 1, 0x42, 1, 0xBB, 0xBC], &[0, 0, 0, 1, 0x44, 1, 0xCC], &[0, 0, 1, 0x26, 1, 0xDD, 0, 0]].concat();
        let sets = hevc_parameter_sets(&frame).unwrap();
        assert_eq!(sets, [0, 0, 0, 1, 0x40, 1, 0xAA, 0, 0, 0, 1, 0x42, 1, 0xBB, 0xBC, 0, 0, 0, 1, 0x44, 1, 0xCC]);
        assert_eq!(hevc_parameter_sets(&[0, 0, 1, 0x26, 1, 0xDD]), None, "a frame without them");
    }

    /// GPU memory this process uses, local and shared, in bytes.
    unsafe fn gpu_memory(device: &ID3D11Device) -> u64 {
        unsafe {
            let adapter: IDXGIAdapter3 = device.cast::<IDXGIDevice>().unwrap().GetAdapter().unwrap().cast().unwrap();
            [DXGI_MEMORY_SEGMENT_GROUP_LOCAL, DXGI_MEMORY_SEGMENT_GROUP_NON_LOCAL]
                .iter()
                .map(|&group| {
                    let mut info = Default::default();
                    adapter.QueryVideoMemoryInfo(0, group, &mut info).unwrap();
                    info.CurrentUsage
                })
                .sum()
        }
    }

    /// Every recording makes a new D3D device (its capture session's) and a new hardware
    /// encoder on it: once a recording is over, the encoder must let the device go, and with it
    /// every texture made on it. Needs a GPU with a hardware H.264 encoder:
    /// `cargo test --release -- --ignored`.
    #[test]
    #[ignore]
    fn hardware_encoders_give_their_memory_back() {
        const SIZE: (u32, u32) = (1920, 1080);
        unsafe {
            let media = Media::start().unwrap();
            // Measures; the devices below come and go.
            let Some((probe, _)) = gpu((64, 64)) else { return };
            let mut used = Vec::new();
            for _ in 0..5 {
                let (device, converter) = gpu(SIZE).unwrap();
                let Some(activate) = hardware_encoders(&device, VideoCodec::H264).unwrap_or_default().into_iter().next() else {
                    eprintln!("skipped, no hardware H.264 encoder");
                    return;
                };
                let h264 = VideoEncoder::open(&device, &activate, true, VideoCodec::H264, SIZE, 60, 12_000_000, RateTuning::new(false, true, 12_000_000), 2).unwrap();
                let aac = Aac::new(192_000).unwrap();
                assert_eq!(encode(&h264, &converter, 30, 60).len(), 30);
                drop((h264, aac, converter, activate, device));
                used.push(gpu_memory(&probe));
            }
            let grown = used[4].saturating_sub(used[0]) as f64 / (1 << 20) as f64;
            assert!(grown < 10.0, "GPU memory grew {grown:.0} MB over four more recordings: {used:?}");
            drop(media);
        }
    }
}
