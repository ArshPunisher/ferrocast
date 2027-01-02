//! Apple Vision helpers on macOS (person segmentation + face detection): passes raw RGBA frames
//! directly as BGRA `CVPixelBuffer`s with zero PNG encode/decode overhead; nothing leaves the Mac.

use std::ptr::{NonNull, null_mut};

use objc2_core_foundation::CFRetained;
use objc2_core_video::{
    CVPixelBuffer, CVPixelBufferCreate, CVPixelBufferGetBaseAddress, CVPixelBufferGetBytesPerRow,
    CVPixelBufferGetHeight, CVPixelBufferGetWidth, CVPixelBufferLockBaseAddress, CVPixelBufferLockFlags,
    CVPixelBufferUnlockBaseAddress,
};

/// `kCVPixelFormatType_32BGRA` ('BGRA'): Apple's native Vision/Metal fast-path pixel format.
const BGRA_32: u32 = 0x4247_5241;

/// A person mask: one byte a pixel, 255 a person.
#[derive(Debug)]
pub(crate) struct Mask {
    pub w: u32,
    pub h: u32,
    pub px: Vec<u8>,
}

/// Copies top-left RGBA8 pixels into an owned, stride-aligned BGRA `CVPixelBuffer` so Vision can
/// process frames directly without CPU zlib PNG encode/decode or borrowed-slice lifetime hazards.
pub(crate) fn rgba_pixel_buffer(rgba: &[u8], w: u32, h: u32) -> Option<CFRetained<CVPixelBuffer>> {
    let (wu, hu) = (w as usize, h as usize);
    if w == 0 || h == 0 || rgba.len() != wu.checked_mul(hu)?.checked_mul(4)? {
        return None;
    }
    let mut raw: *mut CVPixelBuffer = null_mut();
    // SAFETY: `raw` is a valid out-pointer; `CVPixelBufferCreate` allocates a +1 retained buffer
    // when it returns 0 (`kCVReturnSuccess`).
    let status = unsafe { CVPixelBufferCreate(None, wu, hu, BGRA_32, None, NonNull::from(&mut raw)) };
    if status != 0 {
        return None;
    }
    let ptr = NonNull::new(raw)?;
    // SAFETY: `CVPixelBufferCreate` follows CoreFoundation's Create Rule (+1 ownership).
    let buf = unsafe { CFRetained::from_raw(ptr) };
    // SAFETY: locking the owned pixel buffer for write, writing row-by-row within its reported
    // stride and dimensions, then unlocking unconditionally.
    let ok = unsafe {
        if CVPixelBufferLockBaseAddress(&buf, CVPixelBufferLockFlags::empty()) != 0 {
            return None;
        }
        let base = CVPixelBufferGetBaseAddress(&buf) as *mut u8;
        let stride = CVPixelBufferGetBytesPerRow(&buf);
        let row_bytes = wu * 4;
        let written = if !base.is_null() && stride >= row_bytes {
            for y in 0..hu {
                let src = &rgba[y * row_bytes..(y + 1) * row_bytes];
                let dst = std::slice::from_raw_parts_mut(base.add(y * stride), row_bytes);
                for (s, d) in src.as_chunks::<4>().0.iter().zip(dst.as_chunks_mut::<4>().0.iter_mut()) {
                    d[0] = s[2];
                    d[1] = s[1];
                    d[2] = s[0];
                    d[3] = s[3];
                }
            }
            true
        } else {
            false
        };
        CVPixelBufferUnlockBaseAddress(&buf, CVPixelBufferLockFlags::empty());
        written
    };
    ok.then_some(buf)
}

/// Vision's mask of the person in `rgba` (`w`×`h`), or None when it finds nothing to say.
pub(crate) fn person_mask(rgba: &[u8], w: u32, h: u32) -> Option<Mask> {
    // Vision makes Objective-C objects each time: each round lets go of its own.
    objc2::rc::autoreleasepool(|_| ask_vision(rgba, w, h))
}

/// Vision face rectangles for `Auto-frame`, sorted largest first (normalized top-left `[0, 1]`).
pub(crate) fn vision_detect_faces(rgba: &[u8], w: u32, h: u32) -> Vec<crate::face_track::FaceBox> {
    use objc2::AnyThread;
    use objc2_foundation::{NSArray, NSDictionary};
    use objc2_vision::{VNDetectFaceRectanglesRequest, VNImageRequestHandler, VNRequest};

    objc2::rc::autoreleasepool(|_| {
        let Some(buf) = rgba_pixel_buffer(rgba, w, h) else {
            return Vec::new();
        };
        let options = NSDictionary::new();
        // SAFETY: `buf` is a live, unlocked owned BGRA CVPixelBuffer and `options` is an empty dict.
        let handler = unsafe {
            VNImageRequestHandler::initWithCVPixelBuffer_options(VNImageRequestHandler::alloc(), &buf, &options)
        };
        // SAFETY: plain newly allocated Vision request with no completion handler.
        let request = unsafe { VNDetectFaceRectanglesRequest::new() };
        let as_request: &VNRequest = &request;
        let list = NSArray::from_slice(&[as_request]);
        if handler.performRequests_error(&list).is_err() {
            return Vec::new();
        }
        // SAFETY: results of a request that just ran on this thread inside autoreleasepool.
        let Some(found) = (unsafe { request.results() }) else {
            return Vec::new();
        };
        let mut out: Vec<crate::face_track::FaceBox> = found
            .iter()
            .filter_map(|o| {
                // SAFETY: getters on a live VNFaceObservation inside autoreleasepool.
                let (b, score) = unsafe { (o.boundingBox(), o.confidence()) };
                let raw_x = b.origin.x as f32;
                let raw_y = 1.0 - b.origin.y as f32 - b.size.height as f32;
                let raw_w = b.size.width as f32;
                let raw_h = b.size.height as f32;
                if !(raw_x.is_finite()
                    && raw_y.is_finite()
                    && raw_w.is_finite()
                    && raw_h.is_finite()
                    && raw_w > 0.0
                    && raw_h > 0.0)
                {
                    return None;
                }
                let x0 = raw_x.clamp(0.0, 1.0);
                let y0 = raw_y.clamp(0.0, 1.0);
                let x1 = (raw_x + raw_w).clamp(0.0, 1.0);
                let y1 = (raw_y + raw_h).clamp(0.0, 1.0);
                let box_ = crate::face_track::FaceBox {
                    x: x0,
                    y: y0,
                    w: (x1 - x0).max(0.0),
                    h: (y1 - y0).max(0.0),
                    score: if score.is_finite() { score.clamp(0.0, 1.0) } else { 0.5 },
                };
                box_.is_valid().then_some(box_)
            })
            .collect();
        out.sort_by(|a, b| b.area().total_cmp(&a.area()));
        out
    })
}

fn ask_vision(rgba: &[u8], w: u32, h: u32) -> Option<Mask> {
    use objc2::AnyThread;
    use objc2_foundation::{NSArray, NSDictionary};
    use objc2_vision::{
        VNGeneratePersonSegmentationRequest, VNGeneratePersonSegmentationRequestQualityLevel, VNImageRequestHandler,
        VNRequest,
    };
    let in_buf = rgba_pixel_buffer(rgba, w, h)?;
    // SAFETY: `in_buf` is a live, unlocked owned BGRA CVPixelBuffer and options is an empty dict.
    let handler = unsafe {
        VNImageRequestHandler::initWithCVPixelBuffer_options(
            VNImageRequestHandler::alloc(),
            &in_buf,
            &NSDictionary::new(),
        )
    };
    // SAFETY: a plain new request; its quality and output format set before it runs.
    let request = unsafe { VNGeneratePersonSegmentationRequest::new() };
    // SAFETY: setters on a live request, before it runs.
    unsafe {
        request.setQualityLevel(VNGeneratePersonSegmentationRequestQualityLevel::Balanced);
        // kCVPixelFormatType_OneComponent8 ('L008'): one byte a pixel.
        request.setOutputPixelFormat(0x4C30_3038);
    }
    let as_request: &VNRequest = &request;
    handler.performRequests_error(&NSArray::from_slice(&[as_request])).ok()?;
    // SAFETY: results of a request that has run, read on the same thread.
    let found = unsafe { request.results() }?;
    let obs = found.firstObject()?;
    // SAFETY: a getter on a live observation.
    let buf = unsafe { obs.pixelBuffer() };
    let (mw, mh) = (CVPixelBufferGetWidth(&buf), CVPixelBufferGetHeight(&buf));
    // SAFETY: locked for reading, read row by row within the buffer's own sizes, then unlocked.
    unsafe {
        if CVPixelBufferLockBaseAddress(&buf, CVPixelBufferLockFlags::ReadOnly) != 0 {
            return None;
        }
        let base = CVPixelBufferGetBaseAddress(&buf) as *const u8;
        let row = CVPixelBufferGetBytesPerRow(&buf);
        let mut px = Vec::with_capacity(mw * mh);
        if !base.is_null() && row >= mw {
            for y in 0..mh {
                px.extend_from_slice(std::slice::from_raw_parts(base.add(y * row), mw));
            }
        }
        CVPixelBufferUnlockBaseAddress(&buf, CVPixelBufferLockFlags::ReadOnly);
        (px.len() == mw * mh).then_some(Mask { w: mw as u32, h: mh as u32, px })
    }
}
