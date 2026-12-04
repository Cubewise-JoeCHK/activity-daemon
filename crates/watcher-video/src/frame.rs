//! The frame type flowing into the video sink, plus the 1080p cap.
//!
//! `Frame` mirrors `watcher-screen::capture::Frame` field-for-field
//! (tightly packed top-down BGRA, 4 bytes per pixel) so the daemon glue
//! (issue #76) can copy the struct across; plugins must not depend on
//! other plugins (ADR), so the type is re-declared here rather than
//! imported across watcher crates.

/// One video frame: tightly packed BGRA (4 bytes/pixel, X unused).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    pub width: u16,
    pub height: u16,
    /// Exactly `width * height * 4` bytes, row-major, top-down.
    pub bgra: Vec<u8>,
}

impl Frame {
    /// A synthetic frame with a deterministic per-pixel gradient. Test
    /// helper mirroring `watcher-screen`'s, so sinks can be exercised
    /// without a capture device.
    pub fn synthetic(width: u16, height: u16, seed: u8) -> Frame {
        let mut bgra = Vec::with_capacity(width as usize * height as usize * 4);
        for i in 0..width as usize * height as usize {
            let px = (i + seed as usize) as u8;
            bgra.extend_from_slice(&[px, px.wrapping_add(1), px.wrapping_add(2), 255]);
        }
        Frame {
            width,
            height,
            bgra,
        }
    }
}

/// Encode-resolution ceiling: `native or 1080p-capped` (issue #75). A
/// monitor no larger than this box is encoded at native resolution;
/// anything larger is scaled down to fit while keeping the aspect ratio.
pub const MAX_VIDEO_WIDTH: u16 = 1920;
pub const MAX_VIDEO_HEIGHT: u16 = 1080;

/// Cap `(width, height)` to the 1080p box: returns the input unchanged
/// when it already fits, otherwise the largest aspect-preserving fit
/// inside `MAX_VIDEO_WIDTH x MAX_VIDEO_HEIGHT` with even dimensions
/// (H.264 4:2:0 requires both sides even).
pub fn cap_to_1080p(width: u16, height: u16) -> (u16, u16) {
    if width == 0 || height == 0 {
        return (width, height);
    }
    if width <= MAX_VIDEO_WIDTH && height <= MAX_VIDEO_HEIGHT {
        return (width, height);
    }
    let (w, h) = (width as u64, height as u64);
    let (max_w, max_h) = (u64::from(MAX_VIDEO_WIDTH), u64::from(MAX_VIDEO_HEIGHT));
    // Which side is the binding constraint? Cross-multiply to stay in
    // integer math: w * max_h >= h * max_w means the width limit binds.
    let capped = if w * max_h >= h * max_w {
        (max_w, h * max_w / w)
    } else {
        (w * max_h / h, max_h)
    };
    let even = |v: u64| -> u16 { (v & !1).clamp(2, u64::from(u16::MAX)) as u16 };
    (even(capped.0), even(capped.1))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn synthetic_frame_layout_is_bgra() {
        let f = Frame::synthetic(2, 2, 0);
        assert_eq!(f.bgra.len(), 16);
        // First pixel: [seed, seed+1, seed+2, 255].
        assert_eq!(&f.bgra[..4], &[0, 1, 2, 255]);
        assert_eq!(&f.bgra[4..8], &[1, 2, 3, 255]);
    }

    #[test]
    fn native_sizes_within_the_box_are_kept() {
        assert_eq!(cap_to_1080p(320, 240), (320, 240));
        assert_eq!(cap_to_1080p(1920, 1080), (1920, 1080));
        assert_eq!(cap_to_1080p(1280, 720), (1280, 720));
        // Portrait 1080x1920 exceeds the height limit: capped, not native.
        assert_eq!(cap_to_1080p(1080, 1920), (606, 1080));
    }

    #[test]
    fn oversized_screens_scale_down_even() {
        assert_eq!(cap_to_1080p(3840, 2160), (1920, 1080));
        assert_eq!(cap_to_1080p(2560, 1440), (1920, 1080));
        // 2560x1080 ultra-wide: width binds, 810 stays even.
        assert_eq!(cap_to_1080p(2560, 1080), (1920, 810));
        // Portrait 4K phone mirrored: height binds, 607.5 floors to 606.
        assert_eq!(cap_to_1080p(2160, 3840), (606, 1080));
        // 5760x1000: width binds, 333.3 floors to the even 332.
        assert_eq!(cap_to_1080p(5760, 1000), (1920, 332));
    }

    #[test]
    fn zero_sized_input_is_returned_unchanged() {
        assert_eq!(cap_to_1080p(0, 0), (0, 0));
        assert_eq!(cap_to_1080p(0, 4000), (0, 4000));
    }
}
