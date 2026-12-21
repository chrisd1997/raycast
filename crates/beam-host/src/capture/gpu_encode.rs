//! Hardware H.264 encoding on Windows, through Media Foundation's encoder for
//! the GPU that shows the desktop: NVENC on NVIDIA, AMF on AMD, Quick Sync on
//! Intel. One code path for all three.
//!
//! The desktop image never leaves the GPU. Direct3D's video processor converts
//! it from BGRA to NV12 (BT.709, limited range, scaled to the stream size), and
//! the encoder reads that texture. Software encoding instead copies every frame
//! to the CPU, converts it there and encodes it there: about 10 ms per 1440p
//! frame, against a few ms here with the CPU left to the game.

use anyhow::{Context, Result, bail};
use std::collections::VecDeque;
use std::mem::ManuallyDrop;
use std::time::{Duration, Instant};
use windows::Win32::Foundation::LUID;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoTaskMemFree};
use windows::Win32::System::Variant::VARIANT;
use windows::core::{GUID, Interface, PWSTR};

/// NV12 pictures in rotation: the encoder may still read one while the next is converted.
const POOL: usize = 4;

pub struct GpuEncoder {
    pub name: String,
    pub source_size: (u32, u32),
    fps: u32,
    video_device: ID3D11VideoDevice,
    video_context: ID3D11VideoContext,
    enumerator: ID3D11VideoProcessorEnumerator,
    processor: ID3D11VideoProcessor,
    /// The view of the source texture, kept while the texture stays the same.
    input: Option<(usize, ID3D11VideoProcessorInputView)>,
    pool: Vec<(ID3D11Texture2D, ID3D11VideoProcessorOutputView)>,
    /// The pool entry holding the latest converted picture.
    current: Option<usize>,
    transform: IMFTransform,
    events: IMFMediaEventGenerator,
    codec: ICodecAPI,
    _manager: IMFDXGIDeviceManager,
    /// Pictures the encoder has asked for and not yet received.
    need_input: u32,
    ready: VecDeque<(Vec<u8>, bool)>,
    /// SPS and PPS, for keyframes the encoder sends without them.
    header: Option<Vec<u8>>,
    epoch: Instant,
}

/// The encoder's quality-versus-speed setting for streams (see `with_quality`).
/// The default: on an RTX 4090 at 1440p (gpu_encode_speed), 67-100 doubles
/// the encode time (3.7 -> 7.0 ms) for 0.1-0.3 dB of PSNR, which nobody sees.
const QUALITY: Option<u32> = None;

// Only used from the capture thread; Media Foundation's own threads are protected
// by the device's multithread lock.
unsafe impl Send for GpuEncoder {}

impl GpuEncoder {
    /// `adapter` is the GPU `device` runs on; the encoder must be the one on it.
    pub fn new(
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        adapter: LUID,
        source_size: (u32, u32),
        size: (u32, u32),
        fps: u32,
        bitrate_kbps: u32,
    ) -> Result<Self> {
        Self::with_quality(device, context, adapter, source_size, size, fps, bitrate_kbps, QUALITY)
    }

    /// Like [`GpuEncoder::new`], with Media Foundation's quality-versus-speed
    /// setting (0 fastest, 100 best; `None` leaves the encoder's default).
    #[allow(clippy::too_many_arguments)]
    pub fn with_quality(
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        adapter: LUID,
        source_size: (u32, u32),
        size: (u32, u32),
        fps: u32,
        bitrate_kbps: u32,
        quality: Option<u32>,
    ) -> Result<Self> {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            MFStartup(MF_VERSION, MFSTARTUP_LITE).context("starting Media Foundation")?;
            // The encoder uses the device from its own threads.
            if let Ok(mt) = context.cast::<ID3D11Multithread>() {
                let _ = mt.SetMultithreadProtected(true);
            }

            // Colour conversion and scaling on the GPU.
            let video_device: ID3D11VideoDevice = device.cast().context("the GPU has no video engine")?;
            let video_context: ID3D11VideoContext = context.cast().context("the GPU has no video engine")?;
            let rate = DXGI_RATIONAL { Numerator: fps, Denominator: 1 };
            let desc = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
                InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
                InputFrameRate: rate,
                InputWidth: source_size.0,
                InputHeight: source_size.1,
                OutputFrameRate: rate,
                OutputWidth: size.0,
                OutputHeight: size.1,
                Usage: D3D11_VIDEO_USAGE_OPTIMAL_SPEED,
            };
            let enumerator = video_device.CreateVideoProcessorEnumerator(&desc).context("video processor")?;
            let processor = video_device.CreateVideoProcessor(&enumerator, 0).context("video processor")?;
            if let Ok(vc1) = video_context.cast::<ID3D11VideoContext1>() {
                vc1.VideoProcessorSetStreamColorSpace1(&processor, 0, DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709);
                vc1.VideoProcessorSetOutputColorSpace1(&processor, DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709);
            } else {
                // RGB full range in; BT.709 (bit 2), 16-235 (bits 4-5 = 1) out.
                let input = D3D11_VIDEO_PROCESSOR_COLOR_SPACE { _bitfield: 0 };
                let output = D3D11_VIDEO_PROCESSOR_COLOR_SPACE { _bitfield: (1 << 2) | (1 << 4) };
                video_context.VideoProcessorSetStreamColorSpace(&processor, 0, &input);
                video_context.VideoProcessorSetOutputColorSpace(&processor, &output);
            }
            video_context.VideoProcessorSetStreamAutoProcessingMode(&processor, 0, false);

            let mut pool = Vec::with_capacity(POOL);
            for _ in 0..POOL {
                let texture = nv12_texture(device, size)?;
                let view_desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
                    ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
                    Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 { Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 } },
                };
                let mut view = None;
                video_device
                    .CreateVideoProcessorOutputView(&texture, &enumerator, &view_desc, Some(&mut view))
                    .context("video processor output")?;
                pool.push((texture, view.context("no output view")?));
            }

            // The encoder, on the same device.
            let mut token = 0u32;
            let mut manager = None;
            MFCreateDXGIDeviceManager(&mut token, &mut manager).context("DXGI device manager")?;
            let manager = manager.context("no DXGI device manager")?;
            manager.ResetDevice(device, token).context("DXGI device manager")?;
            let (transform, name) = find_encoder(adapter)?;
            let attrs = transform.GetAttributes().context("encoder attributes")?;
            if attrs.GetUINT32(&MF_TRANSFORM_ASYNC).unwrap_or(0) == 0 {
                bail!("{name} isn't a hardware (asynchronous) encoder");
            }
            attrs.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1).context("unlocking the encoder")?;
            let _ = attrs.SetUINT32(&MF_LOW_LATENCY, 1);
            let events: IMFMediaEventGenerator = transform.cast().context("encoder events")?;
            let codec: ICodecAPI = transform.cast().context("encoder settings")?;
            transform.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, manager.as_raw() as usize).context("giving the encoder the GPU")?;

            // Streaming: constant bitrate, no B-frames, no delay, keyframes only on request.
            let bps = bitrate_kbps.saturating_mul(1000);
            let set = |api: &GUID, value: VARIANT, what: &str| {
                if let Err(e) = codec.SetValue(api, &value) {
                    log::debug!("{name}: couldn't set {what}: {e}");
                }
            };
            set(&CODECAPI_AVEncCommonRateControlMode, VARIANT::from(eAVEncCommonRateControlMode_CBR.0 as u32), "CBR");
            set(&CODECAPI_AVEncCommonMeanBitRate, VARIANT::from(bps), "bitrate");
            // A frame's worth of buffer keeps each frame near the average size.
            set(&CODECAPI_AVEncCommonBufferSize, VARIANT::from(bps / fps.max(1)), "buffer size");
            set(&CODECAPI_AVLowLatencyMode, VARIANT::from(true), "low latency");
            set(&CODECAPI_AVEncMPVDefaultBPictureCount, VARIANT::from(0u32), "B-frames");
            set(&CODECAPI_AVEncMPVGOPSize, VARIANT::from(fps.saturating_mul(3600)), "keyframe interval");
            if let Some(q) = quality {
                set(&CODECAPI_AVEncCommonQualityVsSpeed, VARIANT::from(q), "quality");
            }

            let output = video_type(&MFVideoFormat_H264, size, fps)?;
            output.SetUINT32(&MF_MT_AVG_BITRATE, bps)?;
            output.SetUINT32(&MF_MT_MPEG2_PROFILE, eAVEncH264VProfile_High.0 as u32)?;
            transform.SetOutputType(0, &output, 0).context("encoder output format")?;
            let input = video_type(&MFVideoFormat_NV12, size, fps)?;
            input.SetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_16_235.0 as u32)?;
            input.SetUINT32(&MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT709.0 as u32)?;
            transform.SetInputType(0, &input, 0).context("encoder input format")?;

            transform.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0)?;
            transform.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
            transform.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;

            Ok(GpuEncoder {
                name,
                source_size,
                fps,
                video_device,
                video_context,
                enumerator,
                processor,
                input: None,
                pool,
                current: None,
                transform,
                events,
                codec,
                _manager: manager,
                need_input: 0,
                ready: VecDeque::new(),
                header: None,
                epoch: Instant::now(),
            })
        }
    }

    /// Converts `source` (BGRA, `source_size`) into the next NV12 picture.
    /// Changes the bitrate while encoding. The encoder gives each picture
    /// `bitrate / fps` bits (and its buffer holds one picture), so when
    /// pictures come slower than the stream's frame rate, as when a game runs
    /// below it, raising this lets each use the bits the stream has room for.
    pub fn set_bitrate(&mut self, bitrate_kbps: u32) -> Result<()> {
        let bps = bitrate_kbps.saturating_mul(1000);
        unsafe {
            self.codec.SetValue(&CODECAPI_AVEncCommonMeanBitRate, &VARIANT::from(bps)).context("changing the bitrate")?;
            let _ = self.codec.SetValue(&CODECAPI_AVEncCommonBufferSize, &VARIANT::from(bps / self.fps.max(1)));
        }
        Ok(())
    }

    pub fn convert(&mut self, source: &ID3D11Texture2D) -> Result<()> {
        unsafe {
            let key = source.as_raw() as usize;
            if self.input.as_ref().is_none_or(|(k, _)| *k != key) {
                let desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
                    FourCC: 0,
                    ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
                    Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                        Texture2D: D3D11_TEX2D_VPIV { MipSlice: 0, ArraySlice: 0 },
                    },
                };
                let mut view = None;
                self.video_device
                    .CreateVideoProcessorInputView(source, &self.enumerator, &desc, Some(&mut view))
                    .context("video processor input")?;
                self.input = Some((key, view.context("no input view")?));
            }
            let view = self.input.as_ref().map(|(_, v)| v.clone());
            let index = self.current.map_or(0, |c| (c + 1) % POOL);
            let mut streams = [D3D11_VIDEO_PROCESSOR_STREAM {
                Enable: true.into(),
                pInputSurface: ManuallyDrop::new(view),
                ..Default::default()
            }];
            let result = self.video_context.VideoProcessorBlt(&self.processor, &self.pool[index].1, 0, &streams);
            ManuallyDrop::drop(&mut streams[0].pInputSurface);
            result.context("converting the picture")?;
            self.current = Some(index);
        }
        Ok(())
    }

    /// Encodes the latest converted picture (again, if nothing new was converted).
    pub fn encode(&mut self, force_keyframe: bool) -> Result<Option<(Vec<u8>, bool)>> {
        let Some(index) = self.current else { return Ok(None) };
        self.pump(|s| s.need_input > 0, Duration::from_millis(500))?;
        if self.need_input == 0 {
            bail!("{} stopped asking for pictures", self.name);
        }
        unsafe {
            let buffer = MFCreateDXGISurfaceBuffer(&ID3D11Texture2D::IID, &self.pool[index].0, 0, false)
                .context("wrapping the picture")?;
            if let Ok(two_d) = buffer.cast::<IMF2DBuffer>()
                && let Ok(len) = two_d.GetContiguousLength()
            {
                let _ = buffer.SetCurrentLength(len);
            }
            let sample = MFCreateSample()?;
            sample.AddBuffer(&buffer)?;
            sample.SetSampleTime((self.epoch.elapsed().as_nanos() / 100) as i64)?;
            sample.SetSampleDuration(10_000_000 / self.fps.max(1) as i64)?;
            if force_keyframe {
                let _ = self.codec.SetValue(&CODECAPI_AVEncVideoForceKeyFrame, &VARIANT::from(1u32));
            }
            self.transform.ProcessInput(0, &sample, 0).context("encoding")?;
        }
        self.need_input -= 1;
        // Low-latency mode: this picture's output follows within a few ms.
        self.pump(|s| !s.ready.is_empty(), Duration::from_millis(100))?;
        let Some((mut data, keyframe)) = self.ready.pop_front() else { return Ok(None) };
        if keyframe && !has_parameter_sets(&data) {
            // Decoders start at a keyframe and need SPS and PPS with it.
            if self.header.is_none() {
                self.header = self.sequence_header();
            }
            if let Some(h) = &self.header {
                data.splice(0..0, h.iter().copied());
            }
        }
        Ok(Some((data, keyframe)))
    }

    /// Handles the encoder's events until `done` or `timeout`.
    fn pump(&mut self, done: impl Fn(&Self) -> bool, timeout: Duration) -> Result<()> {
        let deadline = Instant::now() + timeout;
        loop {
            loop {
                let event = match unsafe { self.events.GetEvent(MF_EVENT_FLAG_NO_WAIT) } {
                    Ok(e) => e,
                    Err(e) if e.code() == MF_E_NO_EVENTS_AVAILABLE => break,
                    Err(e) => return Err(e).context("encoder event"),
                };
                let kind = unsafe { event.GetType()? };
                if kind == METransformNeedInput.0 as u32 {
                    self.need_input += 1;
                } else if kind == METransformHaveOutput.0 as u32 {
                    self.take_output()?;
                }
            }
            if done(self) || Instant::now() >= deadline {
                return Ok(());
            }
            std::thread::sleep(Duration::from_micros(200));
        }
    }

    fn take_output(&mut self) -> Result<()> {
        let mut out = [MFT_OUTPUT_DATA_BUFFER {
            dwStreamID: 0,
            pSample: ManuallyDrop::new(None),
            dwStatus: 0,
            pEvents: ManuallyDrop::new(None),
        }];
        let mut status = 0u32;
        let result = unsafe { self.transform.ProcessOutput(0, &mut out, &mut status) };
        let sample = unsafe { ManuallyDrop::take(&mut out[0].pSample) };
        drop(unsafe { ManuallyDrop::take(&mut out[0].pEvents) });
        match result {
            Ok(()) => {}
            // The encoder settled its output format: accept it and carry on.
            Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => unsafe {
                let t = self.transform.GetOutputAvailableType(0, 0)?;
                self.transform.SetOutputType(0, &t, 0)?;
                self.header = None;
                return Ok(());
            },
            Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(()),
            Err(e) => return Err(e).context("reading the encoder's output"),
        }
        let Some(sample) = sample else { return Ok(()) };
        unsafe {
            let keyframe = sample.GetUINT32(&MFSampleExtension_CleanPoint).unwrap_or(0) == 1;
            let buffer = sample.ConvertToContiguousBuffer()?;
            let mut ptr = std::ptr::null_mut();
            let mut len = 0u32;
            buffer.Lock(&mut ptr, None, Some(&mut len))?;
            let data = std::slice::from_raw_parts(ptr, len as usize).to_vec();
            let _ = buffer.Unlock();
            if !data.is_empty() {
                self.ready.push_back((data, keyframe));
            }
        }
        Ok(())
    }

    /// SPS and PPS from the encoder's output format, in Annex B form.
    fn sequence_header(&self) -> Option<Vec<u8>> {
        unsafe {
            let t = self.transform.GetOutputCurrentType(0).ok()?;
            let mut ptr = std::ptr::null_mut();
            let mut len = 0u32;
            t.GetAllocatedBlob(&MF_MT_MPEG_SEQUENCE_HEADER, &mut ptr, &mut len).ok()?;
            let header = std::slice::from_raw_parts(ptr, len as usize).to_vec();
            CoTaskMemFree(Some(ptr as _));
            (!header.is_empty()).then_some(header)
        }
    }
}

impl Drop for GpuEncoder {
    fn drop(&mut self) {
        unsafe {
            let _ = self.transform.ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
            let _ = self.transform.ProcessMessage(MFT_MESSAGE_NOTIFY_END_STREAMING, 0);
            if let Ok(s) = self.transform.cast::<IMFShutdown>() {
                let _ = s.Shutdown();
            }
            let _ = MFShutdown();
        }
    }
}

/// The first hardware H.264 encoder on `adapter`, and its name.
unsafe fn find_encoder(adapter: LUID) -> Result<(IMFTransform, String)> {
    unsafe {
        let input = MFT_REGISTER_TYPE_INFO { guidMajorType: MFMediaType_Video, guidSubtype: MFVideoFormat_NV12 };
        let output = MFT_REGISTER_TYPE_INFO { guidMajorType: MFMediaType_Video, guidSubtype: MFVideoFormat_H264 };
        let mut attrs = None;
        MFCreateAttributes(&mut attrs, 1)?;
        let attrs = attrs.context("no attributes")?;
        let mut luid = [0u8; 8];
        luid[..4].copy_from_slice(&adapter.LowPart.to_le_bytes());
        luid[4..].copy_from_slice(&adapter.HighPart.to_le_bytes());
        attrs.SetBlob(&MFT_ENUM_ADAPTER_LUID, &luid)?;
        let mut list: *mut Option<IMFActivate> = std::ptr::null_mut();
        let mut count = 0u32;
        MFTEnum2(
            MFT_CATEGORY_VIDEO_ENCODER,
            MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER,
            Some(&input),
            Some(&output),
            &attrs,
            &mut list,
            &mut count,
        )
        .context("looking for a hardware encoder")?;
        let found: Vec<IMFActivate> = (0..count as usize).filter_map(|i| (*list.add(i)).take()).collect();
        if !list.is_null() {
            CoTaskMemFree(Some(list as _));
        }
        let mut last_error = None;
        for activate in found {
            let mut name = PWSTR::null();
            let mut len = 0u32;
            let label = if activate.GetAllocatedString(&MFT_FRIENDLY_NAME_Attribute, &mut name, &mut len).is_ok() {
                let s = name.to_string().unwrap_or_default();
                CoTaskMemFree(Some(name.0 as _));
                s
            } else {
                "hardware H.264 encoder".to_string()
            };
            match activate.ActivateObject::<IMFTransform>() {
                Ok(t) => return Ok((t, label)),
                Err(e) => last_error = Some(format!("{label}: {e}")),
            }
        }
        match last_error {
            Some(e) => bail!("couldn't start the GPU's encoder ({e})"),
            None => bail!("this GPU has no H.264 encoder that Windows can use"),
        }
    }
}

unsafe fn video_type(subtype: &GUID, (w, h): (u32, u32), fps: u32) -> Result<IMFMediaType> {
    unsafe {
        let t = MFCreateMediaType()?;
        t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        t.SetGUID(&MF_MT_SUBTYPE, subtype)?;
        t.SetUINT64(&MF_MT_FRAME_SIZE, ((w as u64) << 32) | h as u64)?;
        t.SetUINT64(&MF_MT_FRAME_RATE, ((fps as u64) << 32) | 1)?;
        t.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, (1 << 32) | 1)?;
        t.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
        Ok(t)
    }
}

/// An NV12 texture the video processor can write and the encoder can read.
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
    if unsafe { device.CreateTexture2D(&desc, None, Some(&mut texture)) }.is_err() {
        // Older drivers don't know the encoder bind flag.
        desc.BindFlags = D3D11_BIND_RENDER_TARGET.0 as u32;
        unsafe { device.CreateTexture2D(&desc, None, Some(&mut texture)) }.context("NV12 texture")?;
    }
    texture.context("no NV12 texture")
}

/// Whether an Annex B access unit carries an SPS.
fn has_parameter_sets(data: &[u8]) -> bool {
    data.windows(4).any(|w| w[0] == 0 && w[1] == 0 && w[2] == 1 && w[3] & 0x1f == 7)
}

#[cfg(test)]
mod tests {
    /// Whether the GPU's encoder takes a bitrate change mid-stream, on picture
    /// noise that uses every bit it gets.
    /// `cargo test --release -p beam-host gpu_bitrate_change -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn gpu_bitrate_change() {
        use super::*;
        use windows::Win32::Foundation::HMODULE;
        use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_HARDWARE;
        use windows::Win32::Graphics::Dxgi::IDXGIDevice;

        let (w, h, fps, kbps) = (2560u32, 1440u32, 120u32, 70_000u32);
        unsafe {
            let (mut device, mut context) = (None, None);
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_HARDWARE,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )
            .unwrap();
            let (device, context) = (device.unwrap(), context.unwrap());
            let luid = device.cast::<IDXGIDevice>().unwrap().GetAdapter().unwrap().GetDesc().unwrap().AdapterLuid;
            let desc = D3D11_TEXTURE2D_DESC {
                Width: w,
                Height: h,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
                CPUAccessFlags: 0,
                MiscFlags: 0,
            };
            let mut source = None;
            device.CreateTexture2D(&desc, None, Some(&mut source)).unwrap();
            let source = source.unwrap();
            let mut enc = GpuEncoder::new(&device, &context, luid, (w, h), (w, h), fps, kbps).unwrap();
            println!("{}: {w}x{h} at {fps} fps, {kbps} kbps", enc.name);
            let mut bgra = vec![0u8; (w * h * 4) as usize];
            let mut rng = 0x2545_f491_4f6c_dd1du64;
            let mut run = |enc: &mut GpuEncoder, frames: usize| -> f64 {
                let mut sizes = Vec::new();
                for _ in 0..frames {
                    for chunk in bgra.as_chunks_mut::<8>().0 {
                        rng ^= rng << 13;
                        rng ^= rng >> 7;
                        rng ^= rng << 17;
                        *chunk = rng.to_le_bytes();
                    }
                    context.UpdateSubresource(&source, 0, None, bgra.as_ptr().cast(), w * 4, 0);
                    enc.convert(&source).unwrap();
                    if let Some((data, key)) = enc.encode(false).unwrap()
                        && !key
                    {
                        sizes.push(data.len());
                    }
                }
                sizes.iter().skip(5).sum::<usize>() as f64 / sizes.len().saturating_sub(5).max(1) as f64
            };
            let before = run(&mut enc, 40);
            enc.set_bitrate(kbps * 3).unwrap();
            let after = run(&mut enc, 40);
            let budget = kbps as f64 * 1000.0 / 8.0 / fps as f64;
            println!(
                "bytes per frame: {before:.0} at {kbps} kbps (budget {budget:.0}), {after:.0} at {} kbps ({:.2}x)",
                kbps * 3,
                after / before
            );
            assert!(after > before * 2.0, "the encoder ignored the bitrate change");
        }
    }

    #[test]
    fn finds_sps() {
        assert!(super::has_parameter_sets(&[0, 0, 0, 1, 0x67, 1, 0, 0, 1, 0x65]));
        assert!(!super::has_parameter_sets(&[0, 0, 0, 1, 0x65, 0x67, 0, 0, 1, 0x41]));
    }

    /// Speed, bitrate and picture quality of GPU encoding at 1440p120 on a
    /// panning, zooming noise texture (hard to compress, like game footage).
    /// `cargo test --release -p beam-host gpu_encode_speed -- --ignored --nocapture`
    #[cfg(feature = "openh264")]
    #[test]
    #[ignore]
    fn gpu_encode_speed() {
        use super::*;
        use crate::convert::{I420, bgra_to_i420};
        use openh264::formats::YUVSource;
        use windows::Win32::Foundation::HMODULE;
        use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_HARDWARE;
        use windows::Win32::Graphics::Dxgi::IDXGIDevice;

        let (w, h, fps) = (2560u32, 1440u32, 120u32);
        let (wu, hu) = (w as usize, h as usize);
        // Grey value noise in three octaves, 1.5x the picture so the camera can move.
        let (tw, th) = (wu * 3 / 2, hu * 3 / 2);
        let hash = |x: usize, y: usize, o: usize| -> f32 {
            let mut v = (x as u64).wrapping_mul(374_761_393) ^ (y as u64).wrapping_mul(668_265_263) ^ (o as u64).wrapping_mul(2_147_483_647);
            v = (v ^ (v >> 13)).wrapping_mul(1_274_126_177);
            ((v >> 40) & 0xFFFF) as f32 / 65535.0
        };
        let mut tex = vec![0u8; tw * th];
        for y in 0..th {
            for x in 0..tw {
                let v = [(64usize, 0.5f32), (16, 0.3), (4, 0.2)].iter().enumerate().map(|(o, &(c, a))| hash(x / c, y / c, o) * a).sum::<f32>();
                tex[y * tw + x] = (30.0 + v * 200.0) as u8;
            }
        }
        unsafe {
            let (mut device, mut context) = (None, None);
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_HARDWARE,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )
            .unwrap();
            let (device, context) = (device.unwrap(), context.unwrap());
            let luid = device.cast::<IDXGIDevice>().unwrap().GetAdapter().unwrap().GetDesc().unwrap().AdapterLuid;
            let desc = D3D11_TEXTURE2D_DESC {
                Width: w,
                Height: h,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
                CPUAccessFlags: 0,
                MiscFlags: 0,
            };
            let mut source = None;
            device.CreateTexture2D(&desc, None, Some(&mut source)).unwrap();
            let source = source.unwrap();
            // Heavy grain at a high bitrate (every frame is new noise), and
            // detailed textures with light grain at a tighter one, where
            // finding motion matters more.
            for (scene, kbps, grain_amount) in [("heavy grain", 70_000u32, 24.0f32), ("detail", 25_000, 4.0)] {
            for quality in [None, Some(0), Some(33), Some(50), Some(67), Some(100)] {
            let mut enc = GpuEncoder::with_quality(&device, &context, luid, (w, h), (w, h), fps, kbps, quality).unwrap();
            println!("{} ({scene}): {w}x{h} at {fps} fps, {kbps} kbps, quality {quality:?}", enc.name);

            let mut dec = openh264::decoder::Decoder::new().unwrap();
            let mut bgra = vec![0u8; wu * hu * 4];
            let mut reference = I420::new(wu, hu);
            let (mut times, mut bytes, mut psnrs) = (Vec::new(), 0usize, Vec::new());
            let frames = 180;
            for n in 0..frames {
                // Pan by a few pixels a frame, like a turning camera.
                let (ox, oy) = (n * 5 % (tw - wu), n * 2 % (th - hu));
                for y in 0..hu {
                    let row = &tex[(y + oy) * tw + ox..][..wu];
                    for (x, &v) in row.iter().enumerate() {
                        // Film grain that changes every frame, as in many games.
                        let grain = (hash(x, y, n + 7) * grain_amount) as u8;
                        let v = v.saturating_add(grain);
                        let p = &mut bgra[(y * wu + x) * 4..][..4];
                        p.copy_from_slice(&[v, v.saturating_add(20), v.saturating_sub(10), 255]);
                    }
                }
                context.UpdateSubresource(&source, 0, None, bgra.as_ptr().cast(), w * 4, 0);
                // Wait for the upload: in a real stream the picture is already on the GPU.
                let mut query = None;
                device.CreateQuery(&D3D11_QUERY_DESC { Query: D3D11_QUERY_EVENT, MiscFlags: 0 }, Some(&mut query)).unwrap();
                let query = query.unwrap();
                context.End(&query);
                let mut done = windows::core::BOOL(0);
                while !done.as_bool() {
                    let _ = context.GetData(&query, Some((&raw mut done).cast()), 4, 0);
                }
                let t = Instant::now();
                enc.convert(&source).unwrap();
                let out = enc.encode(n == 0).unwrap();
                times.push(t.elapsed());
                let Some((data, _)) = out else { continue };
                bytes += data.len();
                let picture = dec.decode(&data).unwrap();
                if n % 20 == 0
                    && let Some(yuv) = picture
                {
                    bgra_to_i420(&bgra, wu, hu, wu * 4, &mut reference);
                    let (sy, _, _) = yuv.strides();
                    let mut mse = 0.0f64;
                    for y in 0..hu {
                        for x in 0..wu {
                            let d = yuv.y()[y * sy + x] as f64 - reference.y[y * wu + x] as f64;
                            mse += d * d;
                        }
                    }
                    mse /= (wu * hu) as f64;
                    psnrs.push(10.0 * (255.0f64 * 255.0 / mse.max(1e-9)).log10());
                }
            }
            times.sort();
            let avg = times.iter().sum::<Duration>().as_secs_f64() * 1000.0 / times.len() as f64;
            let p99 = times[times.len() * 99 / 100].as_secs_f64() * 1000.0;
            let mbps = bytes as f64 * 8.0 / (frames as f64 / fps as f64) / 1e6;
            let psnr = psnrs.iter().sum::<f64>() / psnrs.len().max(1) as f64;
            println!("  convert + encode: {avg:.2} ms average, {p99:.2} ms 99th percentile; {mbps:.1} Mbps; Y PSNR {psnr:.2} dB");
            }
            }
        }
    }

    /// How long software decoding (OpenH264, what a Windows client uses)
    /// takes per picture of a 1440p60 stream at the bitrates games reach.
    /// `cargo test --release -p beam-host software_decode_speed -- --ignored --nocapture`
    #[cfg(feature = "openh264")]
    #[test]
    #[ignore]
    fn software_decode_speed() {
        use super::*;
        use windows::Win32::Foundation::HMODULE;
        use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_HARDWARE;
        use windows::Win32::Graphics::Dxgi::IDXGIDevice;

        let (w, h, fps) = (2560u32, 1440u32, 60u32);
        let (wu, hu) = (w as usize, h as usize);
        let hash = |x: usize, y: usize, o: usize| -> u8 {
            let mut v = (x as u64).wrapping_mul(374_761_393) ^ (y as u64).wrapping_mul(668_265_263) ^ (o as u64).wrapping_mul(2_147_483_647);
            v = (v ^ (v >> 13)).wrapping_mul(1_274_126_177);
            (v >> 56) as u8
        };
        unsafe {
            let (mut device, mut context) = (None, None);
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_HARDWARE,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )
            .unwrap();
            let (device, context) = (device.unwrap(), context.unwrap());
            let luid = device.cast::<IDXGIDevice>().unwrap().GetAdapter().unwrap().GetDesc().unwrap().AdapterLuid;
            let desc = D3D11_TEXTURE2D_DESC {
                Width: w,
                Height: h,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
                CPUAccessFlags: 0,
                MiscFlags: 0,
            };
            let mut source = None;
            device.CreateTexture2D(&desc, None, Some(&mut source)).unwrap();
            let source = source.unwrap();
            let mut bgra = vec![0u8; wu * hu * 4];
            for kbps in [30_000u32, 60_000, 100_000, 200_000] {
                let mut enc = GpuEncoder::new(&device, &context, luid, (w, h), (w, h), fps, kbps).unwrap();
                let mut stream = Vec::new();
                for n in 0..120usize {
                    // Coarse moving shapes under grain that changes every frame.
                    for y in 0..hu {
                        for x in 0..wu {
                            let base = (((x + n * 6) / 40 + (y + n * 2) / 40) % 7 * 30) as u8;
                            let v = base.saturating_add(hash(x, y, n) / 6);
                            bgra[(y * wu + x) * 4..][..4].copy_from_slice(&[v, v.saturating_add(15), v.saturating_sub(10), 255]);
                        }
                    }
                    context.UpdateSubresource(&source, 0, None, bgra.as_ptr().cast(), w * 4, 0);
                    enc.convert(&source).unwrap();
                    if let Some((data, _)) = enc.encode(n == 0).unwrap() {
                        stream.push(data);
                    }
                }
                let mbps = stream.iter().map(Vec::len).sum::<usize>() as f64 * 8.0 / (stream.len() as f64 / fps as f64) / 1e6;
                // For beam-client's decode_speed test: each frame after its length.
                if let Some(dir) = std::env::var_os("BEAM_SAVE_STREAMS") {
                    let file: Vec<u8> = stream.iter().flat_map(|f| (f.len() as u32).to_le_bytes().into_iter().chain(f.iter().copied())).collect();
                    std::fs::write(std::path::Path::new(&dir).join(format!("1440p60-{:03}mbps.h264s", kbps / 1000)), file).unwrap();
                }
                let mut dec = openh264::decoder::Decoder::new().unwrap();
                let mut times = Vec::new();
                for data in &stream {
                    let t = Instant::now();
                    dec.decode(data).unwrap();
                    times.push(t.elapsed());
                }
                times.sort();
                let avg = times.iter().sum::<Duration>().as_secs_f64() * 1000.0 / times.len() as f64;
                let p90 = times[times.len() * 9 / 10].as_secs_f64() * 1000.0;
                println!(
                    "{kbps} kbps asked, {mbps:.0} Mbps made: OpenH264 {avg:.1} ms average, {p90:.1} ms 90th percentile ({:.0} fps at most)",
                    1000.0 / avg
                );
            }
        }
    }
}
