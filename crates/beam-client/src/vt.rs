//! Hardware H.264 decoding on macOS with VideoToolbox (Apple's media engine).
//!
//! Software decoding (OpenH264) runs on one CPU core and can't keep up with
//! 1440p at 120 fps; the media engine decodes a frame in a millisecond or two.
//! The stream is Annex B (start codes); VideoToolbox wants each NAL unit
//! prefixed by its length, and the parameter sets (SPS, PPS) up front in a
//! format description. Pictures come out as NV12 (Y plane + interleaved UV).

use crate::video::{Chroma, DecodedFrame, HwError, nal_units};
use crate::timing::FrameTiming;
use objc2_core_foundation::{CFBoolean, CFDictionary, CFNumber, CFRetained, CFString, kCFAllocatorNull};
use objc2_core_media::{
    CMBlockBuffer, CMFormatDescription, CMSampleBuffer, CMTime, CMVideoFormatDescriptionCreateFromH264ParameterSets,
};
use objc2_core_video::{
    CVImageBuffer, CVPixelBufferGetBaseAddressOfPlane, CVPixelBufferGetBytesPerRowOfPlane, CVPixelBufferGetHeight,
    CVPixelBufferGetHeightOfPlane, CVPixelBufferGetPlaneCount, CVPixelBufferGetWidth, CVPixelBufferLockBaseAddress, CVPixelBufferLockFlags,
    CVPixelBufferUnlockBaseAddress, kCVPixelBufferPixelFormatTypeKey, kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange,
};
use objc2_video_toolbox::{
    VTDecodeFrameFlags, VTDecodeInfoFlags, VTDecompressionOutputCallbackRecord, VTDecompressionSession,
    VTSessionSetProperty, kVTDecompressionPropertyKey_RealTime,
    kVTVideoDecoderSpecification_EnableHardwareAcceleratedVideoDecoder,
};
use std::ffi::c_void;
use std::ptr::{NonNull, null, null_mut};

/// Where the output callback leaves the picture. Boxed so its address is stable.
#[derive(Default)]
struct Slot {
    status: i32,
    picture: Option<(u32, u32, Vec<u8>, Vec<u8>)>,
}

pub struct VtDecoder {
    session: Option<CFRetained<VTDecompressionSession>>,
    format: Option<CFRetained<CMFormatDescription>>,
    sps: Vec<u8>,
    pps: Vec<u8>,
    slot: Box<Slot>,
    avcc: Vec<u8>,
}

// The session is only used from the decode thread.
unsafe impl Send for VtDecoder {}

impl VtDecoder {
    pub fn new() -> Self {
        VtDecoder { session: None, format: None, sps: Vec::new(), pps: Vec::new(), slot: Box::default(), avcc: Vec::new() }
    }

    pub fn kind(&self) -> &'static str {
        "hardware"
    }

    /// For the log, once the first picture is out.
    pub fn describe(&self) -> String {
        "in hardware (VideoToolbox)".into()
    }

    pub fn decode(&mut self, data: &[u8], timing: FrameTiming) -> Result<Option<DecodedFrame>, HwError> {
        // Split into NAL units; keep parameter sets aside, length-prefix the rest.
        let (mut sps, mut pps) = (None, None);
        self.avcc.clear();
        for nal in nal_units(data) {
            match nal[0] & 0x1f {
                7 => sps = Some(nal),
                8 => pps = Some(nal),
                9 | 12 => {} // access unit delimiter, filler
                _ => {
                    self.avcc.extend_from_slice(&(nal.len() as u32).to_be_bytes());
                    self.avcc.extend_from_slice(nal);
                }
            }
        }
        if let (Some(sps), Some(pps)) = (sps, pps)
            && (sps != self.sps.as_slice() || pps != self.pps.as_slice() || self.session.is_none())
        {
            self.start(sps, pps)?;
        }
        let (Some(session), Some(format)) = (&self.session, &self.format) else {
            return Err(HwError::NeedKeyframe);
        };
        if self.avcc.is_empty() {
            return Ok(None);
        }

        unsafe {
            // The block buffer borrows `avcc`; it lives until the frame is decoded below.
            let mut block: *mut CMBlockBuffer = null_mut();
            let status = CMBlockBuffer::create_with_memory_block(
                None,
                self.avcc.as_mut_ptr().cast(),
                self.avcc.len(),
                kCFAllocatorNull,
                null(),
                0,
                self.avcc.len(),
                0,
                NonNull::from(&mut block),
            );
            let Some(block) = NonNull::new(block).filter(|_| status == 0) else {
                return Err(HwError::Failed(format!("couldn't wrap the frame (error {status})")));
            };
            let block = CFRetained::from_raw(block);
            let size = self.avcc.len();
            let mut sample: *mut CMSampleBuffer = null_mut();
            let status =
                CMSampleBuffer::create_ready(None, Some(&block), Some(format), 1, 0, null(), 1, &size, NonNull::from(&mut sample));
            let Some(sample) = NonNull::new(sample).filter(|_| status == 0) else {
                return Err(HwError::Failed(format!("couldn't make a sample (error {status})")));
            };
            let sample = CFRetained::from_raw(sample);

            *self.slot = Slot::default();
            let mut info = VTDecodeInfoFlags::empty();
            let status = session.decode_frame(&sample, VTDecodeFrameFlags::empty(), null_mut(), &mut info);
            // Synchronous decoding has called back by now; make sure of it.
            session.wait_for_asynchronous_frames();
            if status != 0 {
                return Err(HwError::Failed(format!("decoding failed (error {status})")));
            }
        }
        if self.slot.status != 0 {
            return Err(HwError::Failed(format!("decoding failed (error {})", self.slot.status)));
        }
        Ok(self.slot.picture.take().map(|(width, height, y, uv)| DecodedFrame {
            width,
            height,
            y,
            chroma: Chroma::Interleaved(uv),
            timing: FrameTiming { decoded: std::time::Instant::now(), ..timing },
        }))
    }

    /// (Re)creates the session for new parameter sets.
    fn start(&mut self, sps: &[u8], pps: &[u8]) -> Result<(), HwError> {
        if let Some(old) = self.session.take() {
            unsafe { old.invalidate() };
        }
        self.format = None;
        let sets = [NonNull::from(&sps[0]), NonNull::from(&pps[0])];
        let sizes = [sps.len(), pps.len()];
        let mut format: *const CMFormatDescription = null();
        let status = unsafe {
            CMVideoFormatDescriptionCreateFromH264ParameterSets(
                None,
                2,
                NonNull::from(&sets[0]),
                NonNull::from(&sizes[0]),
                4,
                NonNull::from(&mut format),
            )
        };
        let Some(format) = NonNull::new(format as *mut CMFormatDescription).filter(|_| status == 0) else {
            return Err(HwError::Failed(format!("the stream's parameters were rejected (error {status})")));
        };
        let format = unsafe { CFRetained::from_raw(format) };

        let hardware: &CFString = unsafe { kVTVideoDecoderSpecification_EnableHardwareAcceleratedVideoDecoder };
        let spec = CFDictionary::<CFString, CFBoolean>::from_slices(&[hardware], &[CFBoolean::new(true)]);
        let nv12 = CFNumber::new_i32(kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange as i32);
        let pixel_format: &CFString = unsafe { kCVPixelBufferPixelFormatTypeKey };
        let attrs = CFDictionary::<CFString, CFNumber>::from_slices(&[pixel_format], &[&nv12]);
        let record = VTDecompressionOutputCallbackRecord {
            decompressionOutputCallback: Some(on_output),
            decompressionOutputRefCon: (&mut *self.slot as *mut Slot).cast(),
        };
        let mut session: *mut VTDecompressionSession = null_mut();
        let status = unsafe {
            VTDecompressionSession::create(
                None,
                &format,
                Some(spec.as_ref()),
                Some(attrs.as_ref()),
                &record,
                NonNull::from(&mut session),
            )
        };
        let Some(session) = NonNull::new(session).filter(|_| status == 0) else {
            return Err(HwError::Failed(format!("couldn't start the hardware decoder (error {status})")));
        };
        let session = unsafe { CFRetained::from_raw(session) };
        unsafe {
            VTSessionSetProperty(&session, kVTDecompressionPropertyKey_RealTime, Some(CFBoolean::new(true)));
        }
        self.sps = sps.to_vec();
        self.pps = pps.to_vec();
        self.session = Some(session);
        self.format = Some(format);
        Ok(())
    }
}

impl Drop for VtDecoder {
    fn drop(&mut self) {
        if let Some(session) = self.session.take() {
            unsafe { session.invalidate() };
        }
    }
}

/// Copies the decoded NV12 picture out of VideoToolbox's buffer.
unsafe extern "C-unwind" fn on_output(
    refcon: *mut c_void,
    _frame: *mut c_void,
    status: i32,
    _flags: VTDecodeInfoFlags,
    image: *mut CVImageBuffer,
    _pts: CMTime,
    _duration: CMTime,
) {
    let slot = unsafe { &mut *refcon.cast::<Slot>() };
    slot.status = status;
    let Some(image) = (unsafe { image.as_ref() }) else { return };
    if status != 0 {
        return;
    }
    // Asked for NV12; anything else would be read wrongly.
    if CVPixelBufferGetPlaneCount(image) != 2 {
        slot.status = -2;
        return;
    }
    unsafe {
        if CVPixelBufferLockBaseAddress(image, CVPixelBufferLockFlags::ReadOnly) != 0 {
            slot.status = -1;
            return;
        }
        let (w, h) = (CVPixelBufferGetWidth(image), CVPixelBufferGetHeight(image));
        let plane = |i: usize, row_bytes: usize| -> Vec<u8> {
            let base = CVPixelBufferGetBaseAddressOfPlane(image, i) as *const u8;
            let stride = CVPixelBufferGetBytesPerRowOfPlane(image, i);
            let rows = CVPixelBufferGetHeightOfPlane(image, i);
            let mut out = Vec::with_capacity(row_bytes * rows);
            if !base.is_null() {
                for r in 0..rows {
                    out.extend_from_slice(std::slice::from_raw_parts(base.add(r * stride), row_bytes.min(stride)));
                }
            }
            out
        };
        let y = plane(0, w);
        let uv = plane(1, w.div_ceil(2) * 2);
        CVPixelBufferUnlockBaseAddress(image, CVPixelBufferLockFlags::ReadOnly);
        slot.picture = Some((w as u32, h as u32, y, uv));
    }
}
