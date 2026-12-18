//! Phone Mirroring's decoders: Windows' own H.264 decoder (`CMSH264DecoderMFT`) and AAC decoder
//! (`CMSAACDecMFT`), both Media Foundation transforms that ship with Windows 10 and 11.
//!
//! The H.264 decoder runs in low-latency mode (each picture out as soon as it is decoded) and
//! hands out NV12 in system memory. When the phone turns (portrait ↔ landscape) or its app
//! restarts the encoder, the new parameter sets make the decoder report a stream change: the
//! output type is set again and the new coded size, row pitch and display aperture are read, so
//! the padding the codec adds (1080 coded as 1088) is cut instead of showing as a green edge.

use std::mem::ManuallyDrop;

use windows::Win32::Media::MediaFoundation::{
    CMSAACDecMFT, CMSH264DecoderMFT, CODECAPI_AVLowLatencyMode, ICodecAPI, IMF2DBuffer, IMFMediaType, IMFSample, IMFTransform, MF_E_NOTACCEPTING,
    MF_E_TRANSFORM_NEED_MORE_INPUT, MF_E_TRANSFORM_STREAM_CHANGE, MF_LOW_LATENCY, MF_MT_AAC_PAYLOAD_TYPE, MF_MT_AUDIO_BITS_PER_SAMPLE,
    MF_MT_AUDIO_NUM_CHANNELS, MF_MT_AUDIO_SAMPLES_PER_SECOND, MF_MT_DEFAULT_STRIDE, MF_MT_FRAME_SIZE, MF_MT_GEOMETRIC_APERTURE, MF_MT_MAJOR_TYPE,
    MF_MT_MINIMUM_DISPLAY_APERTURE, MF_MT_SUBTYPE, MF_MT_USER_DATA, MF_MT_VIDEO_NOMINAL_RANGE, MF_MT_YUV_MATRIX, MFAudioFormat_AAC, MFAudioFormat_Float,
    MFAudioFormat_PCM, MFCreateMediaType, MFCreateMemoryBuffer, MFCreateSample, MFMediaType_Audio, MFMediaType_Video, MFNominalRange_0_255,
    MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, MFT_MESSAGE_NOTIFY_START_OF_STREAM, MFT_OUTPUT_DATA_BUFFER, MFT_OUTPUT_STREAM_PROVIDES_SAMPLES, MFVideoArea,
    MFVideoFormat_H264, MFVideoFormat_NV12, MFVideoTransferMatrix_BT601, MFVideoTransferMatrix_BT709,
};
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance};
use windows::Win32::System::Variant::VARIANT;
use windows::core::{GUID, Interface};

use crate::overlay::Bitmap;
use crate::phone::{Crop, Pcm, YuvMatrix, nv12_to_rgba, size_allowed};
use crate::rtmp_ingest::AacConfig;

fn err(what: &str, e: windows::core::Error) -> String {
    format!("{what}: {e}")
}

/// A sample holding `data`, at `time` (100 ns units).
unsafe fn sample_of(data: &[u8], time: i64) -> windows::core::Result<IMFSample> {
    unsafe {
        let len = u32::try_from(data.len()).map_err(|_| windows::core::Error::from(windows::Win32::Foundation::E_INVALIDARG))?;
        let buffer = MFCreateMemoryBuffer(len.max(1))?;
        let mut ptr = std::ptr::null_mut();
        buffer.Lock(&mut ptr, None, None)?;
        std::ptr::copy_nonoverlapping(data.as_ptr(), ptr, data.len());
        buffer.Unlock()?;
        buffer.SetCurrentLength(len)?;
        let sample = MFCreateSample()?;
        sample.AddBuffer(&buffer)?;
        sample.SetSampleTime(time)?;
        Ok(sample)
    }
}

enum Out {
    Sample(IMFSample),
    NeedInput,
    FormatChanged,
}

/// One `ProcessOutput` into a sample of our own (neither decoder provides samples without a
/// D3D manager).
unsafe fn take_output(mft: &IMFTransform) -> windows::core::Result<Out> {
    unsafe {
        let info = mft.GetOutputStreamInfo(0)?;
        let provides = info.dwFlags & MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32 != 0;
        let sample = if provides {
            None
        } else {
            let sample = MFCreateSample()?;
            sample.AddBuffer(&MFCreateMemoryBuffer(info.cbSize.max(4096))?)?;
            Some(sample)
        };
        let mut output = [MFT_OUTPUT_DATA_BUFFER { dwStreamID: 0, pSample: ManuallyDrop::new(sample), dwStatus: 0, pEvents: ManuallyDrop::new(None) }];
        let mut status = 0;
        let result = mft.ProcessOutput(0, &mut output, &mut status);
        let sample = ManuallyDrop::take(&mut output[0].pSample);
        drop(ManuallyDrop::take(&mut output[0].pEvents));
        match result {
            Ok(()) => Ok(sample.map_or(Out::NeedInput, Out::Sample)),
            Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => Ok(Out::NeedInput),
            Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => Ok(Out::FormatChanged),
            Err(e) => Err(e),
        }
    }
}

/// How the decoder lays out its pictures, from its output type.
#[derive(Clone, Copy, Debug)]
struct Layout {
    /// The coded size: the buffer's rows and columns (a multiple of 16 high).
    coded: (u32, u32),
    /// Bytes per row, when the type says (the 2-D lock says it otherwise).
    stride: Option<usize>,
    /// What is shown of it.
    crop: Crop,
    matrix: YuvMatrix,
    full_range: bool,
}

unsafe fn layout_of(t: &IMFMediaType) -> windows::core::Result<Layout> {
    unsafe {
        let size = t.GetUINT64(&MF_MT_FRAME_SIZE)?;
        let coded = ((size >> 32) as u32, size as u32);
        let stride = t.GetUINT32(&MF_MT_DEFAULT_STRIDE).ok().map(|s| (s as i32).unsigned_abs() as usize).filter(|&s| s >= coded.0 as usize);
        let area = |key: &GUID| -> Option<Crop> {
            let mut a = MFVideoArea::default();
            let bytes = std::slice::from_raw_parts_mut((&raw mut a).cast::<u8>(), size_of::<MFVideoArea>());
            t.GetBlob(key, bytes, None).ok()?;
            let (x, y) = (a.OffsetX.value.max(0) as u32, a.OffsetY.value.max(0) as u32);
            let (w, h) = (a.Area.cx.max(0) as u32, a.Area.cy.max(0) as u32);
            (w > 0 && h > 0 && x + w <= coded.0 && y + h <= coded.1).then_some(Crop { x, y, width: w, height: h })
        };
        let crop = area(&MF_MT_MINIMUM_DISPLAY_APERTURE)
            .or_else(|| area(&MF_MT_GEOMETRIC_APERTURE))
            .unwrap_or(Crop { x: 0, y: 0, width: coded.0, height: coded.1 });
        let matrix = match t.GetUINT32(&MF_MT_YUV_MATRIX) {
            Ok(m) if m == MFVideoTransferMatrix_BT709.0 as u32 => YuvMatrix::Bt709,
            Ok(m) if m == MFVideoTransferMatrix_BT601.0 as u32 => YuvMatrix::Bt601,
            _ => YuvMatrix::for_size(crop.width, crop.height),
        };
        let full_range = t.GetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE).is_ok_and(|r| r == MFNominalRange_0_255.0 as u32);
        Ok(Layout { coded, stride, crop, matrix, full_range })
    }
}

/// Windows' H.264 decoder, Annex B in, RGBA pictures out.
pub struct H264Decoder {
    mft: IMFTransform,
    layout: Option<Layout>,
    /// The size of a picture left out for being larger than 4K, until read.
    pub oversize: Option<(u32, u32)>,
}

impl H264Decoder {
    pub fn new() -> Result<Self, String> {
        unsafe {
            let mft: IMFTransform = CoCreateInstance(&CMSH264DecoderMFT, None, CLSCTX_INPROC_SERVER).map_err(|e| err("H.264 decoder", e))?;
            if let Ok(attributes) = mft.GetAttributes() {
                let _ = attributes.SetUINT32(&MF_LOW_LATENCY, 1);
            }
            if let Ok(api) = mft.cast::<ICodecAPI>() {
                let _ = api.SetValue(&CODECAPI_AVLowLatencyMode, &VARIANT::from(true));
            }
            let input = MFCreateMediaType().map_err(|e| err("H.264 input type", e))?;
            input.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video).map_err(|e| err("H.264 input type", e))?;
            input.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264).map_err(|e| err("H.264 input type", e))?;
            mft.SetInputType(0, &input, 0).map_err(|e| err("H.264 input type", e))?;
            let mut decoder = Self { mft, layout: None, oversize: None };
            decoder.set_output().map_err(|e| err("H.264 output type", e))?;
            decoder.mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0).map_err(|e| err("H.264 decoder", e))?;
            decoder.mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0).map_err(|e| err("H.264 decoder", e))?;
            Ok(decoder)
        }
    }

    /// Picks NV12 among the output types (again after a stream change) and reads its layout.
    fn set_output(&mut self) -> windows::core::Result<()> {
        unsafe {
            for i in 0.. {
                let t = self.mft.GetOutputAvailableType(0, i)?;
                if t.GetGUID(&MF_MT_SUBTYPE)? == MFVideoFormat_NV12 {
                    self.mft.SetOutputType(0, &t, 0)?;
                    let current = self.mft.GetOutputCurrentType(0)?;
                    // Before the first parameter sets the size is not known yet (zero).
                    self.layout = layout_of(&current).ok().filter(|l| l.coded.0 > 0 && l.coded.1 > 0);
                    return Ok(());
                }
            }
            Ok(())
        }
    }

    /// Decodes one access unit (`time` in 100 ns units); returns the pictures it completed.
    pub fn decode(&mut self, annex_b: &[u8], time: i64) -> Result<Vec<Bitmap>, String> {
        let mut pictures = Vec::new();
        unsafe {
            let sample = sample_of(annex_b, time).map_err(|e| err("H.264 input", e))?;
            let mut tries = 0;
            loop {
                match self.mft.ProcessInput(0, &sample, 0) {
                    Ok(()) => break,
                    Err(e) if e.code() == MF_E_NOTACCEPTING && tries < 4 => {
                        tries += 1;
                        self.collect(&mut pictures)?;
                    }
                    Err(e) => return Err(err("H.264 decoding", e)),
                }
            }
            self.collect(&mut pictures)?;
        }
        Ok(pictures)
    }

    unsafe fn collect(&mut self, pictures: &mut Vec<Bitmap>) -> Result<(), String> {
        for _ in 0..64 {
            match unsafe { take_output(&self.mft) }.map_err(|e| err("H.264 decoding", e))? {
                Out::NeedInput => return Ok(()),
                Out::FormatChanged => self.set_output().map_err(|e| err("H.264 stream change", e))?,
                Out::Sample(sample) => {
                    if let Some(picture) = unsafe { self.picture(&sample) }? {
                        pictures.push(picture);
                    }
                }
            }
        }
        Ok(())
    }

    /// The RGBA picture in a decoded NV12 sample, cropped to its display aperture.
    unsafe fn picture(&mut self, sample: &IMFSample) -> Result<Option<Bitmap>, String> {
        let Some(layout) = self.layout else { return Ok(None) };
        let (cw, ch) = layout.coded;
        if !size_allowed(layout.crop.width, layout.crop.height) || cw > 4096 || ch > 4096 {
            self.oversize = Some((layout.crop.width, layout.crop.height));
            return Ok(None);
        }
        unsafe {
            let buffer = sample.GetBufferByIndex(0).map_err(|e| err("H.264 output", e))?;
            // The 2-D lock gives the real pitch; a plain lock is the fallback.
            let rgba = if let Ok(two_d) = buffer.cast::<IMF2DBuffer>() {
                let (mut scan0, mut pitch) = (std::ptr::null_mut(), 0i32);
                two_d.Lock2D(&mut scan0, &mut pitch).map_err(|e| err("H.264 output", e))?;
                let stride = pitch.unsigned_abs() as usize;
                let rgba = if pitch > 0 && !scan0.is_null() {
                    let y = std::slice::from_raw_parts(scan0, stride * ch as usize);
                    let uv = std::slice::from_raw_parts(scan0.add(stride * ch as usize), stride * ch.div_ceil(2) as usize);
                    nv12_to_rgba(y, uv, stride, layout.crop, layout.matrix, layout.full_range)
                } else {
                    None
                };
                let _ = two_d.Unlock2D();
                rgba
            } else {
                let (mut data, mut len) = (std::ptr::null_mut(), 0u32);
                buffer.Lock(&mut data, None, Some(&mut len)).map_err(|e| err("H.264 output", e))?;
                let stride = layout.stride.unwrap_or(cw as usize);
                let bytes = std::slice::from_raw_parts(data, len as usize);
                let split = stride * ch as usize;
                let rgba = (bytes.len() >= split).then(|| nv12_to_rgba(&bytes[..split], &bytes[split..], stride, layout.crop, layout.matrix, layout.full_range)).flatten();
                let _ = buffer.Unlock();
                rgba
            };
            Ok(rgba.map(|rgba| Bitmap::new(layout.crop.width, layout.crop.height, rgba)))
        }
    }
}

/// Windows' AAC decoder, raw AAC frames in, float samples out.
pub struct AacDecoder {
    mft: IMFTransform,
    float: bool,
    rate: u32,
    channels: usize,
}

impl AacDecoder {
    pub fn new(config: &AacConfig) -> Result<Self, String> {
        unsafe {
            let mft: IMFTransform = CoCreateInstance(&CMSAACDecMFT, None, CLSCTX_INPROC_SERVER).map_err(|e| err("AAC decoder", e))?;
            let input = MFCreateMediaType().map_err(|e| err("AAC input type", e))?;
            let set = || -> windows::core::Result<()> {
                input.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
                input.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_AAC)?;
                input.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, config.sample_rate)?;
                input.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, u32::from(config.channels))?;
                input.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)?;
                // Raw AAC; the user data is HEAACWAVEINFO's tail (payload type 0, profile 0xFE:
                // unspecified) followed by the AudioSpecificConfig.
                input.SetUINT32(&MF_MT_AAC_PAYLOAD_TYPE, 0)?;
                let mut info = vec![0u8, 0, 0xFE, 0, 0, 0, 0, 0, 0, 0, 0, 0];
                info.extend_from_slice(&config.raw);
                input.SetBlob(&MF_MT_USER_DATA, &info)?;
                Ok(())
            };
            set().map_err(|e| err("AAC input type", e))?;
            mft.SetInputType(0, &input, 0).map_err(|e| err("AAC input type", e))?;
            let mut chosen = None;
            for i in 0.. {
                let Ok(t) = mft.GetOutputAvailableType(0, i) else { break };
                let subtype = t.GetGUID(&MF_MT_SUBTYPE).unwrap_or_default();
                if subtype == MFAudioFormat_Float {
                    chosen = Some((t, true));
                    break;
                }
                if subtype == MFAudioFormat_PCM && t.GetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE).is_ok_and(|b| b == 16) && chosen.is_none() {
                    chosen = Some((t, false));
                }
            }
            let (output, float) = chosen.ok_or_else(|| "AAC decoder: no PCM output".to_owned())?;
            mft.SetOutputType(0, &output, 0).map_err(|e| err("AAC output type", e))?;
            let current = mft.GetOutputCurrentType(0).map_err(|e| err("AAC output type", e))?;
            let rate = current.GetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND).unwrap_or(config.sample_rate);
            let channels = current.GetUINT32(&MF_MT_AUDIO_NUM_CHANNELS).unwrap_or(u32::from(config.channels)).max(1) as usize;
            mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0).map_err(|e| err("AAC decoder", e))?;
            mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0).map_err(|e| err("AAC decoder", e))?;
            Ok(Self { mft, float, rate, channels })
        }
    }

    /// Decodes one raw AAC frame; `None` while the decoder holds it back.
    pub fn decode(&mut self, raw: &[u8]) -> Result<Option<Pcm>, String> {
        let mut samples = Vec::new();
        unsafe {
            let sample = sample_of(raw, 0).map_err(|e| err("AAC input", e))?;
            if let Err(e) = self.mft.ProcessInput(0, &sample, 0) {
                if e.code() != MF_E_NOTACCEPTING {
                    return Err(err("AAC decoding", e));
                }
                self.collect(&mut samples)?;
                self.mft.ProcessInput(0, &sample, 0).map_err(|e| err("AAC decoding", e))?;
            }
            self.collect(&mut samples)?;
        }
        Ok((!samples.is_empty()).then_some(Pcm { samples, rate: self.rate, channels: self.channels }))
    }

    unsafe fn collect(&mut self, samples: &mut Vec<f32>) -> Result<(), String> {
        for _ in 0..16 {
            match unsafe { take_output(&self.mft) }.map_err(|e| err("AAC decoding", e))? {
                Out::NeedInput => return Ok(()),
                Out::FormatChanged => unsafe {
                    let t = self.mft.GetOutputAvailableType(0, 0).map_err(|e| err("AAC output type", e))?;
                    self.mft.SetOutputType(0, &t, 0).map_err(|e| err("AAC output type", e))?;
                    self.float = t.GetGUID(&MF_MT_SUBTYPE).is_ok_and(|s| s == MFAudioFormat_Float);
                    self.rate = t.GetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND).unwrap_or(self.rate);
                    self.channels = t.GetUINT32(&MF_MT_AUDIO_NUM_CHANNELS).map_or(self.channels, |c| c.max(1) as usize);
                },
                Out::Sample(sample) => unsafe {
                    let buffer = sample.ConvertToContiguousBuffer().map_err(|e| err("AAC output", e))?;
                    let (mut data, mut len) = (std::ptr::null_mut(), 0u32);
                    buffer.Lock(&mut data, None, Some(&mut len)).map_err(|e| err("AAC output", e))?;
                    let bytes = std::slice::from_raw_parts(data, len as usize);
                    if self.float {
                        samples.extend(bytes.as_chunks::<4>().0.iter().map(|b| f32::from_le_bytes(*b)));
                    } else {
                        samples.extend(bytes.as_chunks::<2>().0.iter().map(|b| f32::from(i16::from_le_bytes(*b)) / 32768.0));
                    }
                    let _ = buffer.Unlock();
                },
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::{Input, InputKind};
    use crate::config::{EncoderPreference, VideoCodec};
    use crate::media::{Packet, TICKS_PER_SECOND};
    use crate::phone::{PhoneMirrorReceiver, server_url};
    use crate::platform::mf::{Aac, Media, VideoEncoder, VideoEvent, audio_codec_data, video_codec_data};
    use crate::rtmp::{StreamClient, StreamConnectionState, StreamMeta, parse_rtmp_url};
    use std::time::{Duration, Instant};
    use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP};
    use windows::Win32::Graphics::Direct3D11::{
        D3D11_BIND_RENDER_TARGET, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_SDK_VERSION, D3D11_SUBRESOURCE_DATA, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT,
        D3D11CreateDevice, ID3D11Device, ID3D11Texture2D,
    };
    use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_NV12, DXGI_SAMPLE_DESC};

    /// Left half red, right half green, in limited-range BT.601/709-ish NV12.
    const LEFT: (u8, u8, u8) = (81, 90, 240);
    const RIGHT: (u8, u8, u8) = (145, 54, 34);

    fn device() -> Option<ID3D11Device> {
        for driver in [D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP] {
            let mut device = None;
            let made = unsafe { D3D11CreateDevice(None, driver, Default::default(), D3D11_CREATE_DEVICE_BGRA_SUPPORT, None, D3D11_SDK_VERSION, Some(&mut device), None, None) };
            if made.is_ok() {
                return device;
            }
        }
        None
    }

    /// An NV12 texture of the two-colour test picture.
    fn picture(device: &ID3D11Device, (w, h): (u32, u32)) -> ID3D11Texture2D {
        let (wu, hu) = (w as usize, h as usize);
        let mut data = vec![0u8; wu * hu * 3 / 2];
        for y in 0..hu {
            for x in 0..wu {
                data[y * wu + x] = if x < wu / 2 { LEFT.0 } else { RIGHT.0 };
            }
        }
        for y in 0..hu / 2 {
            for x in (0..wu).step_by(2) {
                let (u, v) = if x < wu / 2 { (LEFT.1, LEFT.2) } else { (RIGHT.1, RIGHT.2) };
                data[wu * hu + y * wu + x] = u;
                data[wu * hu + y * wu + x + 1] = v;
            }
        }
        let desc = D3D11_TEXTURE2D_DESC {
            Width: w,
            Height: h,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_NV12,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let init = D3D11_SUBRESOURCE_DATA { pSysMem: data.as_ptr().cast(), SysMemPitch: w, SysMemSlicePitch: 0 };
        let mut texture = None;
        unsafe { device.CreateTexture2D(&desc, Some(&init), Some(&mut texture)).unwrap() };
        texture.unwrap()
    }

    /// `frames` frames of the test picture through LiVox's own encoder (the software one, as
    /// on a computer without a GPU encoder).
    fn encode(device: &ID3D11Device, size: (u32, u32), frames: i64) -> (Vec<Packet>, Vec<u8>) {
        let encoder = VideoEncoder::new(device, VideoCodec::H264, &EncoderPreference::Software, size, 30, 2_000_000, true, 1).unwrap();
        let texture = picture(device, size);
        let (mut sent, mut packets) = (0, Vec::new());
        loop {
            match encoder.next_event().unwrap() {
                VideoEvent::NeedInput if sent < frames => {
                    encoder.push(&texture, sent * TICKS_PER_SECOND / 30, TICKS_PER_SECOND / 30).unwrap();
                    sent += 1;
                }
                VideoEvent::NeedInput => encoder.drain().unwrap(),
                VideoEvent::HaveOutput => packets.extend(encoder.pull().unwrap()),
                VideoEvent::Drained => break,
                VideoEvent::Other => {}
            }
        }
        let codec_data = encoder.output_type().ok().and_then(|t| video_codec_data(&t)).unwrap_or_default();
        (packets, codec_data)
    }

    fn near(px: [u8; 4], (y, u, v): (u8, u8, u8)) -> bool {
        let expected = nv12_to_rgba(&[y, y, y, y], &[u, v], 2, Crop { x: 0, y: 0, width: 2, height: 2 }, YuvMatrix::Bt601, false).unwrap();
        let other = nv12_to_rgba(&[y, y, y, y], &[u, v], 2, Crop { x: 0, y: 0, width: 2, height: 2 }, YuvMatrix::Bt709, false).unwrap();
        [&expected[..4], &other[..4]].iter().any(|e| e.iter().zip(px).all(|(a, b)| a.abs_diff(b) <= 24))
    }

    fn annex_b_with(config: &[u8], packet: &Packet) -> Vec<u8> {
        if packet.key { [config, &packet.data].concat() } else { packet.data.to_vec() }
    }

    /// The decoder follows a phone that turns: a portrait stream, then a landscape one with new
    /// parameter sets, through the same decoder (a stream change), each picture its own size,
    /// odd-sized 1080-style padding cut.
    #[test]
    #[ignore = "encodes and decodes video with Media Foundation (a few seconds)"]
    fn the_h264_decoder_follows_a_rotation() {
        crate::platform::sys::init_com();
        let _media = Media::start().unwrap();
        let device = device().expect("a D3D11 device");
        let mut decoder = H264Decoder::new().unwrap();
        let mut sizes = Vec::new();
        for size in [(360u32, 640u32), (640, 360), (720, 1280)] {
            let (packets, config) = encode(&device, size, 10);
            assert!(!packets.is_empty() && packets[0].key);
            let mut last = None;
            for (i, p) in packets.iter().enumerate() {
                for picture in decoder.decode(&annex_b_with(&config, p), i as i64 * 333_333).unwrap() {
                    last = Some(picture);
                }
            }
            let picture = last.expect("pictures came out");
            assert_eq!((picture.width, picture.height), size, "no padding rows or columns");
            let (w, h) = (picture.width, picture.height);
            assert!(near(picture.pixel(w / 4, h / 2), LEFT), "left {:?}", picture.pixel(w / 4, h / 2));
            assert!(near(picture.pixel(w * 3 / 4, h / 2), RIGHT), "right {:?}", picture.pixel(w * 3 / 4, h / 2));
            assert!(near(picture.pixel(w - 1, h - 1), RIGHT), "the last row and column are picture, not green padding: {:?}", picture.pixel(w - 1, h - 1));
            sizes.push((w, h));
        }
        eprintln!("decoded sizes: {sizes:?}");
    }

    /// Phone Mirroring end to end on one computer: LiVox's own encoders (H.264 and AAC) →
    /// LiVox's RTMP client → the local RTMP server → Windows' decoders → a picture of the
    /// right size and colours for the scene, and sound (not silence) in the Phone Audio channel.
    #[test]
    #[ignore = "a real RTMP loopback with Media Foundation encoders and decoders (a few seconds)"]
    fn phone_mirroring_end_to_end_over_rtmp_loopback() {
        crate::platform::sys::init_com();
        let _media = Media::start().unwrap();
        let device = device().expect("a D3D11 device");
        const SIZE: (u32, u32) = (1080, 1920);
        let (video, config) = encode(&device, SIZE, 30);
        eprintln!("encoded {} H.264 packets ({} bytes), codec data {} bytes", video.len(), video.iter().map(|p| p.data.len()).sum::<usize>(), config.len());

        // A second of a 440 Hz tone at half scale, 48 kHz stereo, through LiVox's AAC encoder.
        let mut aac = Aac::new(128_000).unwrap();
        let pcm: Vec<u8> = (0..48_000)
            .flat_map(|i| {
                let s = ((i as f64 / 48_000.0 * 440.0 * std::f64::consts::TAU).sin() * 16_000.0) as i16;
                [s, s]
            })
            .flat_map(i16::to_le_bytes)
            .collect();
        let mut audio: Vec<Packet> = pcm.chunks(4096).flat_map(|block| aac.encode(block).unwrap()).collect();
        audio.extend(aac.drain().unwrap());
        let asc = audio_codec_data(&aac.output_type().unwrap()).unwrap();
        eprintln!("encoded {} AAC packets, AudioSpecificConfig {asc:02X?}", audio.len());

        let phone_audio = Input::external(InputKind::Phone, 1.0, None);
        let receiver = PhoneMirrorReceiver::start("127.0.0.1:0".parse().unwrap(), "mirror", Some(phone_audio.shared.clone()), None).unwrap();
        let url = server_url(std::net::Ipv4Addr::LOCALHOST, receiver.addr.port());
        let meta = StreamMeta { width: SIZE.0, height: SIZE.1, fps: 30, video_kbps: 2000, audio_kbps: 128, has_audio: true };
        let (client, mut sink) = StreamClient::start(parse_rtmp_url(&url, "mirror").unwrap(), meta, false, None);
        let deadline = Instant::now() + Duration::from_secs(20);
        while client.status().state != StreamConnectionState::Live && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(client.status().state, StreamConnectionState::Live);
        sink.push_video_codec_data(config);
        sink.push_audio_codec_data(asc);
        let mut audio_iter = audio.into_iter().peekable();
        let mut loudest = 0f32;
        for packet in video {
            let time = packet.time;
            sink.push_video(packet);
            while let Some(a) = audio_iter.next_if(|a| a.time <= time) {
                sink.push_audio(a);
            }
            // At about the phone's pace, so the queues never overflow.
            std::thread::sleep(Duration::from_millis(15));
            let (l, r) = phone_audio.shared.stereo_peaks();
            loudest = loudest.max(l.max(r));
        }
        let mut picture = None;
        let pictures = || receiver.state().mirroring.map_or(0, |m| m.pictures);
        while Instant::now() < deadline && pictures() < 30 {
            std::thread::sleep(Duration::from_millis(20));
        }
        while Instant::now() < deadline {
            let (l, r) = phone_audio.shared.stereo_peaks();
            loudest = loudest.max(l.max(r));
            if let Some(p) = receiver.frame() {
                picture = Some(p);
                if loudest > 0.05 {
                    break;
                }
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let state = receiver.state();
        eprintln!("receiver: {state:?}");
        let picture = picture.expect("a decoded picture reached the scene");
        assert_eq!((picture.width, picture.height), SIZE, "1080 × 1920, the codec's 1088/1920 padding cut");
        let (w, h) = (picture.width, picture.height);
        assert!(near(picture.pixel(w / 4, h / 2), LEFT) && near(picture.pixel(w * 3 / 4, h / 2), RIGHT), "{:?} {:?}", picture.pixel(w / 4, h / 2), picture.pixel(w * 3 / 4, h / 2));
        assert!(picture.rgba.chunks(4).any(|p| p[0] > 100), "not an empty picture");
        let m = state.mirroring.expect("a phone is mirroring");
        assert_eq!(m.size, Some(SIZE));
        assert!(m.audio, "AAC decoded");
        assert_eq!(m.pictures, 30, "every picture sent was decoded");
        assert!(loudest > 0.05, "Phone Audio is not silent: peak {loudest}");
        eprintln!("picture {}×{}, {} pictures decoded, Phone Audio peak {loudest:.3}, fps {:.0}", w, h, m.pictures, m.fps);
        client.stop();
    }
}
