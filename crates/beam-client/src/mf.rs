//! Hardware H.264 decoding on Windows: Media Foundation's H.264 decoder with
//! the GPU's video engine behind it (NVDEC on NVIDIA, VCN on AMD, Quick Sync on
//! Intel), one code path for all three, like the host's encoder.
//!
//! Software decoding (OpenH264) runs on one CPU core: on a fast desktop it
//! manages about 24 fps of a 100 Mbps 1440p stream, so a 60 fps stream falls
//! further and further behind. The video engine decodes such a picture in a
//! few ms. Pictures are copied back as NV12 (Y plane + interleaved UV), as
//! VideoToolbox gives them on a Mac.
//!
//! Where the GPU can't decode the stream, Windows's decoder decodes it on the
//! CPU itself, on several threads; that is still much faster than OpenH264.

use crate::timing::FrameTiming;
use crate::video::{Chroma, DecodedFrame, HwError, nal_units};
use std::mem::ManuallyDrop;
use windows::Win32::Foundation::HMODULE;
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_HARDWARE;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx};
use windows::Win32::System::Variant::VARIANT;
use windows::core::Interface;

/// Calls `MFShutdown` for its `MFStartup` once everything else is released.
struct MediaFoundation;

impl Drop for MediaFoundation {
    fn drop(&mut self) {
        let _ = unsafe { MFShutdown() };
    }
}

pub struct MfDecoder {
    transform: IMFTransform,
    context: ID3D11DeviceContext,
    device: ID3D11Device,
    _manager: IMFDXGIDeviceManager,
    /// The GPU's name, for the log.
    adapter: String,
    /// Whether the decoder hands out its own pictures (it does on the GPU);
    /// otherwise each needs a buffer of `output_len` bytes from us.
    provides_samples: bool,
    output_len: u32,
    /// The decoder's picture size (rounded up to 16) and the part to show.
    coded: (u32, u32),
    visible: (u32, u32),
    /// Where pictures are copied to on their way from the GPU to the CPU.
    staging: Option<(ID3D11Texture2D, u32, u32)>,
    /// Whether the last picture was decoded on the GPU.
    on_gpu: bool,
    /// Whether a keyframe (with the parameter sets) has gone in.
    started: bool,
    time: i64,
    _mf: MediaFoundation,
}

// Only used from the decode thread that creates it.
unsafe impl Send for MfDecoder {}

fn failed(what: &str) -> impl FnOnce(windows::core::Error) -> HwError + '_ {
    move |e| HwError::Failed(format!("{what}: {e}"))
}

impl MfDecoder {
    /// Call on the thread that decodes: Media Foundation objects belong to it.
    pub fn new() -> Result<Self, String> {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            MFStartup(MF_VERSION, MFSTARTUP_LITE).map_err(|e| format!("starting Media Foundation: {e}"))?;
            let mf = MediaFoundation;

            let (mut device, mut context) = (None, None);
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_HARDWARE,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )
            .map_err(|e| format!("no GPU to decode on: {e}"))?;
            let (device, context) = (device.ok_or("no GPU to decode on")?, context.ok_or("no GPU to decode on")?);
            // The decoder works the GPU from its own threads too.
            if let Ok(mt) = context.cast::<ID3D11Multithread>() {
                let _ = mt.SetMultithreadProtected(true);
            }
            let adapter = device
                .cast::<IDXGIDevice>()
                .and_then(|d| d.GetAdapter())
                .and_then(|a| a.GetDesc())
                .map(|d| String::from_utf16_lossy(&d.Description).trim_end_matches('\0').to_string())
                .unwrap_or_else(|_| "the GPU".into());

            let mut token = 0u32;
            let mut manager = None;
            MFCreateDXGIDeviceManager(&mut token, &mut manager).map_err(|e| format!("DXGI device manager: {e}"))?;
            let manager = manager.ok_or("no DXGI device manager")?;
            manager.ResetDevice(&device, token).map_err(|e| format!("DXGI device manager: {e}"))?;

            let transform: IMFTransform = CoCreateInstance(&CLSID_MSH264DecoderMFT, None, CLSCTX_INPROC_SERVER)
                .map_err(|e| format!("Windows has no H.264 decoder (an N edition without the Media Feature Pack?): {e}"))?;
            let attrs = transform.GetAttributes().map_err(|e| format!("decoder attributes: {e}"))?;
            let _ = attrs.SetUINT32(&MF_LOW_LATENCY, 1);
            if attrs.GetUINT32(&MF_SA_D3D11_AWARE).unwrap_or(0) != 0
                && let Err(e) = transform.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, manager.as_raw() as usize)
            {
                log::info!("the video decoder can't use {adapter} ({e}); it decodes on the CPU");
            }
            // Without this the decoder holds pictures back for reordering the stream doesn't use.
            if let Ok(codec) = transform.cast::<ICodecAPI>() {
                let _ = codec.SetValue(&CODECAPI_AVLowLatencyMode, &VARIANT::from(true));
            }

            let input = MFCreateMediaType().map_err(|e| format!("media type: {e}"))?;
            input.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video).map_err(|e| format!("media type: {e}"))?;
            input.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264).map_err(|e| format!("media type: {e}"))?;
            let _ = input.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32);
            transform.SetInputType(0, &input, 0).map_err(|e| format!("the decoder won't take H.264: {e}"))?;

            let mut decoder = MfDecoder {
                transform,
                context,
                device,
                _manager: manager,
                adapter,
                provides_samples: false,
                output_len: 0,
                coded: (0, 0),
                visible: (0, 0),
                staging: None,
                on_gpu: false,
                started: false,
                time: 0,
                _mf: mf,
            };
            // The real size comes with the first keyframe (a stream change).
            let _ = decoder.choose_output();
            let _ = decoder.transform.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0);
            let _ = decoder.transform.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0);
            Ok(decoder)
        }
    }

    /// "hardware" while the GPU decodes, "software" when Windows decodes on the CPU.
    pub fn kind(&self) -> &'static str {
        if self.on_gpu { "hardware" } else { "software" }
    }

    /// For the log, once the first picture is out.
    pub fn describe(&self) -> String {
        if self.on_gpu {
            format!("in hardware on {} (Media Foundation)", self.adapter)
        } else {
            "on the CPU with Windows's decoder (this GPU can't decode the stream)".into()
        }
    }

    pub fn decode(&mut self, data: &[u8], timing: FrameTiming) -> Result<Option<DecodedFrame>, HwError> {
        if !self.started {
            if !nal_units(data).iter().any(|n| n[0] & 0x1f == 7) {
                return Err(HwError::NeedKeyframe);
            }
            self.started = true;
        }
        let mut picture = None;
        unsafe {
            let sample = self.input_sample(data).map_err(failed("wrapping the frame"))?;
            if let Err(e) = self.transform.ProcessInput(0, &sample, 0) {
                if e.code() != MF_E_NOTACCEPTING {
                    return Err(HwError::Failed(format!("decoding: {e}")));
                }
                // Pictures are waiting to be taken first (not in low-latency mode).
                while let Some(p) = self.output()? {
                    picture = Some(p);
                }
                self.transform.ProcessInput(0, &sample, 0).map_err(failed("decoding"))?;
            }
            while let Some(p) = self.output()? {
                picture = Some(p);
            }
        }
        Ok(picture.map(|(width, height, y, uv)| DecodedFrame {
            width,
            height,
            y,
            chroma: Chroma::Interleaved(uv),
            timing: FrameTiming { decoded: std::time::Instant::now(), ..timing },
        }))
    }

    unsafe fn input_sample(&mut self, data: &[u8]) -> windows::core::Result<IMFSample> {
        unsafe {
            let buffer = MFCreateMemoryBuffer(data.len() as u32)?;
            let mut ptr = std::ptr::null_mut();
            buffer.Lock(&mut ptr, None, None)?;
            std::ptr::copy_nonoverlapping(data.as_ptr(), ptr, data.len());
            buffer.Unlock()?;
            buffer.SetCurrentLength(data.len() as u32)?;
            let sample = MFCreateSample()?;
            sample.AddBuffer(&buffer)?;
            // 100 ns units; the decoder only needs them to go up.
            sample.SetSampleTime(self.time)?;
            sample.SetSampleDuration(166_667)?;
            self.time += 166_667;
            Ok(sample)
        }
    }

    /// Picks NV12 output, and learns the picture size, after the stream changes.
    unsafe fn choose_output(&mut self) -> Result<(), HwError> {
        unsafe {
            for i in 0.. {
                let Ok(t) = self.transform.GetOutputAvailableType(0, i) else { break };
                if t.GetGUID(&MF_MT_SUBTYPE).ok() != Some(MFVideoFormat_NV12) {
                    continue;
                }
                self.transform.SetOutputType(0, &t, 0).map_err(failed("setting the picture format"))?;
                let size = t.GetUINT64(&MF_MT_FRAME_SIZE).unwrap_or(0);
                self.coded = ((size >> 32) as u32, size as u32);
                // The coded size is rounded up to 16 (1080 -> 1088); show the real part.
                let mut area = MFVideoArea::default();
                let bytes = std::slice::from_raw_parts_mut((&raw mut area).cast::<u8>(), size_of::<MFVideoArea>());
                self.visible = match t.GetBlob(&MF_MT_MINIMUM_DISPLAY_APERTURE, bytes, None) {
                    Ok(()) if area.Area.cx > 0 && area.Area.cy > 0 => (area.Area.cx as u32, area.Area.cy as u32),
                    _ => self.coded,
                };
                let info = self.transform.GetOutputStreamInfo(0).map_err(failed("reading the output format"))?;
                let provides = (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0) as u32;
                self.provides_samples = info.dwFlags & provides != 0;
                self.output_len = info.cbSize;
                return Ok(());
            }
            Err(HwError::Failed("the decoder offers no NV12 pictures".into()))
        }
    }

    /// The next decoded picture, if one is ready: (width, height, Y, UV).
    #[allow(clippy::type_complexity)]
    unsafe fn output(&mut self) -> Result<Option<(u32, u32, Vec<u8>, Vec<u8>)>, HwError> {
        unsafe {
            loop {
                let ours = if self.provides_samples {
                    None
                } else {
                    let buffer = MFCreateMemoryBuffer(self.output_len.max(1)).map_err(failed("picture buffer"))?;
                    let sample = MFCreateSample().map_err(failed("picture buffer"))?;
                    sample.AddBuffer(&buffer).map_err(failed("picture buffer"))?;
                    Some(sample)
                };
                let mut out = [MFT_OUTPUT_DATA_BUFFER {
                    dwStreamID: 0,
                    pSample: ManuallyDrop::new(ours),
                    dwStatus: 0,
                    pEvents: ManuallyDrop::new(None),
                }];
                let mut status = 0u32;
                let result = self.transform.ProcessOutput(0, &mut out, &mut status);
                let sample = ManuallyDrop::take(&mut out[0].pSample);
                drop(ManuallyDrop::take(&mut out[0].pEvents));
                match result {
                    Ok(()) => {}
                    Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(None),
                    // The first keyframe (or a new size): pick the format again and carry on.
                    Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE || e.code() == MF_E_TRANSFORM_TYPE_NOT_SET => {
                        self.choose_output()?;
                        continue;
                    }
                    Err(e) => return Err(HwError::Failed(format!("reading a picture: {e}"))),
                }
                let Some(sample) = sample else { return Ok(None) };
                let buffer = sample.GetBufferByIndex(0).map_err(failed("reading a picture"))?;
                return self.read(&buffer).map(Some);
            }
        }
    }

    /// Copies the picture to the CPU, without the rows and columns of padding.
    unsafe fn read(&mut self, buffer: &IMFMediaBuffer) -> Result<(u32, u32, Vec<u8>, Vec<u8>), HwError> {
        let (w, h) = self.visible;
        unsafe {
            if let Ok(dxgi) = buffer.cast::<IMFDXGIBuffer>() {
                self.on_gpu = true;
                let mut raw = std::ptr::null_mut();
                dxgi.GetResource(&ID3D11Texture2D::IID, &mut raw).map_err(failed("reading a picture"))?;
                let texture = ID3D11Texture2D::from_raw(raw);
                let index = dxgi.GetSubresourceIndex().map_err(failed("reading a picture"))?;
                let mut desc = D3D11_TEXTURE2D_DESC::default();
                texture.GetDesc(&mut desc);
                if self.staging.as_ref().is_none_or(|(_, sw, sh)| (*sw, *sh) != (desc.Width, desc.Height)) {
                    self.staging = Some((staging_texture(&self.device, desc.Width, desc.Height)?, desc.Width, desc.Height));
                }
                let staging = &self.staging.as_ref().unwrap().0;
                self.context.CopySubresourceRegion(staging, 0, 0, 0, 0, &texture, index, None);
                let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
                self.context.Map(staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped)).map_err(failed("reading a picture"))?;
                let pitch = mapped.RowPitch as usize;
                let base = mapped.pData as *const u8;
                let planes = copy_nv12(base, pitch, base.add(pitch * desc.Height as usize), (w, h));
                self.context.Unmap(staging, 0);
                return Ok((w, h, planes.0, planes.1));
            }
            // Decoded on the CPU into system memory.
            self.on_gpu = false;
            if let Ok(two_d) = buffer.cast::<IMF2DBuffer>() {
                let (mut base, mut pitch) = (std::ptr::null_mut(), 0i32);
                two_d.Lock2D(&mut base, &mut pitch).map_err(failed("reading a picture"))?;
                let pitch = pitch.unsigned_abs() as usize;
                let planes = copy_nv12(base, pitch, base.add(pitch * self.coded.1 as usize), (w, h));
                let _ = two_d.Unlock2D();
                return Ok((w, h, planes.0, planes.1));
            }
            let (mut base, mut len) = (std::ptr::null_mut(), 0u32);
            buffer.Lock(&mut base, None, Some(&mut len)).map_err(failed("reading a picture"))?;
            let pitch = self.coded.0 as usize;
            let fits = len as usize >= pitch * self.coded.1 as usize * 3 / 2;
            let planes = fits.then(|| copy_nv12(base, pitch, base.add(pitch * self.coded.1 as usize), (w, h)));
            let _ = buffer.Unlock();
            let (y, uv) = planes.ok_or_else(|| HwError::Failed("the picture is smaller than its format says".into()))?;
            Ok((w, h, y, uv))
        }
    }
}

impl Drop for MfDecoder {
    fn drop(&mut self) {
        unsafe {
            let _ = self.transform.ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
            let _ = self.transform.ProcessMessage(MFT_MESSAGE_NOTIFY_END_STREAMING, 0);
        }
    }
}

fn staging_texture(device: &ID3D11Device, width: u32, height: u32) -> Result<ID3D11Texture2D, HwError> {
    let desc = D3D11_TEXTURE2D_DESC {
        Width: width,
        Height: height,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_NV12,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Usage: D3D11_USAGE_STAGING,
        BindFlags: 0,
        CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
        MiscFlags: 0,
    };
    let mut texture = None;
    unsafe { device.CreateTexture2D(&desc, None, Some(&mut texture)) }.map_err(failed("picture copy"))?;
    texture.ok_or_else(|| HwError::Failed("no picture copy".into()))
}

/// The visible `w` x `h` of an NV12 picture as tightly packed planes.
unsafe fn copy_nv12(y: *const u8, pitch: usize, uv: *const u8, (w, h): (u32, u32)) -> (Vec<u8>, Vec<u8>) {
    let (w, h) = (w as usize, h as usize);
    let plane = |base: *const u8, row_bytes: usize, rows: usize| {
        let mut out = Vec::with_capacity(row_bytes * rows);
        for r in 0..rows {
            out.extend_from_slice(unsafe { std::slice::from_raw_parts(base.add(r * pitch), row_bytes.min(pitch)) });
        }
        out
    };
    (plane(y, w, h), plane(uv, w.div_ceil(2) * 2, h.div_ceil(2)))
}

#[cfg(all(test, feature = "openh264"))]
mod tests {
    use super::*;
    use openh264::formats::{YUVSlices, YUVSource};
    use std::time::{Duration, Instant};

    fn timing() -> FrameTiming {
        let now = Instant::now();
        FrameTiming { capture_us: 0, first_packet: now, received: now, decoded: now, after_loss: false }
    }

    /// Decodes `data` both ways; panics unless the pictures are the same.
    fn compare(hw: &mut MfDecoder, sw: &mut openh264::decoder::Decoder, data: &[u8], n: usize) -> (Duration, Duration) {
        let t = Instant::now();
        let a = hw.decode(data, timing()).ok().flatten().unwrap_or_else(|| panic!("no picture for frame {n}"));
        let hw_time = t.elapsed();
        let t = Instant::now();
        let b = sw.decode(data).unwrap().unwrap();
        let sw_time = t.elapsed();
        let (w, h) = b.dimensions();
        assert_eq!((a.width as usize, a.height as usize), (w, h), "frame {n}: size");
        let (sy, su, sv) = b.strides();
        for r in 0..h {
            assert!(a.y[r * w..][..w] == b.y()[r * sy..][..w], "frame {n}: luma row {r} differs");
        }
        let Chroma::Interleaved(uv) = &a.chroma else { panic!("not NV12") };
        let (cw, ch) = (w.div_ceil(2), h.div_ceil(2));
        for r in 0..ch {
            for c in 0..cw {
                let (u, v) = (uv[r * cw * 2 + c * 2], uv[r * cw * 2 + c * 2 + 1]);
                assert_eq!((u, v), (b.u()[r * su + c], b.v()[r * sv + c]), "frame {n}: colour at {c},{r}");
            }
        }
        (hw_time, sw_time)
    }

    /// The same pixels as OpenH264, one picture per frame (nothing held back),
    /// at 1080p, which the decoder pads to 1088 rows.
    #[test]
    fn decodes_the_same_pictures_as_openh264() {
        use openh264::OpenH264API;
        use openh264::encoder::{BitRate, Encoder, EncoderConfig, FrameRate};
        let mut hw = match MfDecoder::new() {
            Ok(d) => d,
            Err(e) => return eprintln!("skipped: {e}"),
        };
        let (w, h) = (1920usize, 1080usize);
        let config = EncoderConfig::new().bitrate(BitRate::from_bps(20_000_000)).max_frame_rate(FrameRate::from_hz(60.0)).skip_frames(false);
        let mut enc = Encoder::with_api_config(OpenH264API::from_source(), config).unwrap();
        let mut sw = openh264::decoder::Decoder::new().unwrap();
        let (mut y, mut u, mut v) = (vec![0u8; w * h], vec![0u8; w * h / 4], vec![0u8; w * h / 4]);
        for n in 0..30usize {
            for r in 0..h {
                for c in 0..w {
                    y[r * w + c] = ((c + n * 7) ^ (r + n * 3)) as u8;
                }
            }
            for r in 0..h / 2 {
                for c in 0..w / 2 {
                    u[r * w / 2 + c] = (c * 2 + n) as u8;
                    v[r * w / 2 + c] = (r * 2 + n * 5) as u8;
                }
            }
            let data = enc.encode(&YUVSlices::new((&y, &u, &v), (w, h), (w, w / 2, w / 2))).unwrap().to_vec();
            compare(&mut hw, &mut sw, &data, n);
        }
        println!("decoded {}", hw.describe());
    }

    /// Decode speed on real streams from the host's GPU encoder, saved by
    /// beam-host's `software_decode_speed` test with BEAM_SAVE_STREAMS=<dir>:
    /// `BEAM_STREAMS=<dir> cargo test --release -p beam-client decode_speed -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn decode_speed() {
        let dir = std::env::var("BEAM_STREAMS").expect("set BEAM_STREAMS to the saved streams' folder");
        let mut files: Vec<_> = std::fs::read_dir(&dir).unwrap().filter_map(|e| e.ok().map(|e| e.path())).collect();
        files.retain(|p| p.extension().is_some_and(|e| e == "h264s"));
        files.sort();
        assert!(!files.is_empty(), "no .h264s files in {dir}");
        for path in files {
            let bytes = std::fs::read(&path).unwrap();
            let mut frames = Vec::new();
            let mut rest = &bytes[..];
            while rest.len() >= 4 {
                let len = u32::from_le_bytes(rest[..4].try_into().unwrap()) as usize;
                frames.push(&rest[4..4 + len]);
                rest = &rest[4 + len..];
            }
            let mut hw = MfDecoder::new().unwrap();
            let mut sw = openh264::decoder::Decoder::new().unwrap();
            let (mut hw_total, mut sw_total) = (Duration::ZERO, Duration::ZERO);
            for (n, data) in frames.iter().enumerate() {
                let (a, b) = compare(&mut hw, &mut sw, data, n);
                hw_total += a;
                sw_total += b;
            }
            let ms = |d: Duration| d.as_secs_f64() * 1000.0 / frames.len() as f64;
            println!(
                "{}: {} ({}): {:.1} ms a picture, against {:.1} ms with OpenH264; same pixels",
                path.file_name().unwrap().to_string_lossy(),
                hw.kind(),
                hw.describe(),
                ms(hw_total),
                ms(sw_total)
            );
        }
    }
}
