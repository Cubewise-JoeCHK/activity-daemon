//! BGRA -> NV12 conversion with built-in nearest-neighbour scaling.
//!
//! Pure and cross-platform (unit-tested on every CI OS): the Media
//! Foundation H.264 encoder accepts NV12, not the BGRA the capture
//! engine produces, so the sink converts on the way in. Colour follows
//! BT.709 with limited (video) range - the default players assume for
//! HD H.264 in MP4. Output dimensions must be even (4:2:0); the caller
//! gets them from [`crate::frame::cap_to_1080p`].

use std::io;
use std::io::ErrorKind;

use crate::frame::Frame;

/// NV12 buffer size: a `width * height` Y plane plus a `width * height/2`
/// interleaved UV plane (one U/V pair per 2x2 block).
pub fn nv12_buffer_len(width: u16, height: u16) -> usize {
    width as usize * height as usize * 3 / 2
}

/// Sample `frame` (any size) down or up to `(out_w, out_h)` and encode as
/// NV12. Nearest neighbour - a 5 fps meeting recording needs no resampler
/// quality beyond that.
pub fn bgra_to_nv12_scaled(frame: &Frame, out_w: u16, out_h: u16) -> io::Result<Vec<u8>> {
    let expected = frame.width as usize * frame.height as usize * 4;
    if frame.bgra.len() != expected {
        return Err(io::Error::new(
            ErrorKind::InvalidData,
            format!(
                "BGRA buffer holds {} byte(s), expected {expected} for {}x{}",
                frame.bgra.len(),
                frame.width,
                frame.height
            ),
        ));
    }
    if out_w == 0 || out_h == 0 || !out_w.is_multiple_of(2) || !out_h.is_multiple_of(2) {
        return Err(io::Error::new(
            ErrorKind::InvalidData,
            format!("NV12 output {out_w}x{out_h} must be non-zero and even"),
        ));
    }

    let (in_w, in_h) = (frame.width as usize, frame.height as usize);
    let (out_w, out_h) = (out_w as usize, out_h as usize);

    // Source pixel (b, g, r) sampled for output pixel (ox, oy).
    let pixel = |ox: usize, oy: usize| -> (u8, u8, u8) {
        let sx = ox * in_w / out_w;
        let sy = oy * in_h / out_h;
        let off = (sy * in_w + sx) * 4;
        (frame.bgra[off], frame.bgra[off + 1], frame.bgra[off + 2])
    };
    // BT.709 limited range, RGB in 0..255: luma 16..235, chroma 16..240.
    let y_of = |b: u8, g: u8, r: u8| -> u8 {
        let y = 16.0 + 0.182586 * f32::from(r) + 0.614231 * f32::from(g) + 0.062008 * f32::from(b);
        y.round().clamp(16.0, 235.0) as u8
    };
    let cb_of = |b: u8, g: u8, r: u8| -> u8 {
        let cb =
            128.0 - 0.050326 * f32::from(r) - 0.169298 * f32::from(g) + 0.219624 * f32::from(b);
        cb.round().clamp(16.0, 240.0) as u8
    };
    let cr_of = |b: u8, g: u8, r: u8| -> u8 {
        let cr =
            128.0 + 0.219624 * f32::from(r) - 0.199482 * f32::from(g) - 0.020137 * f32::from(b);
        cr.round().clamp(16.0, 240.0) as u8
    };

    let mut nv12 = vec![0u8; nv12_buffer_len(out_w as u16, out_h as u16)];
    let (y_plane, uv_plane) = nv12.split_at_mut(out_w * out_h);

    for oy in 0..out_h {
        for ox in 0..out_w {
            let (b, g, r) = pixel(ox, oy);
            y_plane[oy * out_w + ox] = y_of(b, g, r);
        }
    }
    for cy in (0..out_h).step_by(2) {
        for cx in (0..out_w).step_by(2) {
            let quad = [
                pixel(cx, cy),
                pixel(cx + 1, cy),
                pixel(cx, cy + 1),
                pixel(cx + 1, cy + 1),
            ];
            let cb = quad
                .iter()
                .map(|&(b, g, r)| u32::from(cb_of(b, g, r)))
                .sum::<u32>();
            let cr = quad
                .iter()
                .map(|&(b, g, r)| u32::from(cr_of(b, g, r)))
                .sum::<u32>();
            let off = (cy / 2) * out_w + cx;
            uv_plane[off] = (cb / 4) as u8;
            uv_plane[off + 1] = (cr / 4) as u8;
        }
    }
    Ok(nv12)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::frame::Frame;

    fn solid(width: u16, height: u16, b: u8, g: u8, r: u8) -> Frame {
        let mut f = Frame::synthetic(width, height, 0);
        for px in f.bgra.as_chunks_mut::<4>().0 {
            px.copy_from_slice(&[b, g, r, 255]);
        }
        f
    }

    #[test]
    fn nv12_buffer_len_matches_layout() {
        assert_eq!(nv12_buffer_len(2, 2), 6);
        assert_eq!(nv12_buffer_len(4, 2), 12);
        assert_eq!(nv12_buffer_len(1920, 1080), 1920 * 1080 * 3 / 2);
    }

    #[test]
    fn white_and_black_map_to_limited_range_anchors() {
        let white = bgra_to_nv12_scaled(&solid(2, 2, 255, 255, 255), 2, 2).expect("white");
        assert_eq!(white.len(), 6);
        assert!(
            white[..4].iter().all(|&y| y == 235),
            "Y(white)=235, got {:?}",
            &white[..4]
        );
        assert_eq!(&white[4..], &[128, 128], "chroma neutral");

        let black = bgra_to_nv12_scaled(&solid(2, 2, 0, 0, 0), 2, 2).expect("black");
        assert!(
            black[..4].iter().all(|&y| y == 16),
            "Y(black)=16, got {:?}",
            &black[..4]
        );
        assert_eq!(&black[4..], &[128, 128]);
    }

    #[test]
    fn pure_green_uses_the_chroma_planes() {
        let green = bgra_to_nv12_scaled(&solid(2, 2, 0, 255, 0), 2, 2).expect("green");
        // Published BT.709 limited-range anchors for pure green:
        // Y=173, Cb=85, Cr=77.
        assert_eq!(green[0], 173);
        assert_eq!(green[4], 85);
        assert_eq!(green[5], 77);
        // Red and blue chroma anchors.
        let red = bgra_to_nv12_scaled(&solid(2, 2, 0, 0, 255), 2, 2).expect("red");
        assert_eq!(red[5], 184, "red Cr");
        let blue = bgra_to_nv12_scaled(&solid(2, 2, 255, 0, 0), 2, 2).expect("blue");
        assert_eq!(blue[4], 184, "blue Cb");
    }

    #[test]
    fn downscale_samples_the_top_left_of_each_block() {
        // Explicit gray levels: input pixel i carries value i*10.
        let mut f = Frame::synthetic(4, 4, 0);
        for (idx, px) in f.bgra.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            let v = (idx as u8) * 10;
            px.copy_from_slice(&[v, v, v, 255]);
        }
        let nv12 = bgra_to_nv12_scaled(&f, 2, 2).expect("downscale");
        // Y(0,0) samples input (0,0); Y(1,0) samples input (2,0).
        let gray_y = |v: u8| 16.0 + 219.0 * f32::from(v) / 255.0;
        assert_eq!(nv12[0], gray_y(0).round().clamp(16.0, 235.0) as u8);
        assert_eq!(nv12[1], gray_y(20).round().clamp(16.0, 235.0) as u8);
    }

    #[test]
    fn upscale_duplicates_source_pixels() {
        // 2x2 of distinct grays -> 4x4: each source pixel fills a 2x2 block.
        let mut f = Frame::synthetic(2, 2, 0);
        for (idx, px) in f.bgra.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            let v = (idx as u8) * 60;
            px.copy_from_slice(&[v, v, v, 255]);
        }
        let nv12 = bgra_to_nv12_scaled(&f, 4, 4).expect("upscale");
        assert_eq!(nv12.len(), 24);
        assert_eq!(nv12[0], nv12[1], "source (0,0) fills the top-left 2x2");
        assert_eq!(nv12[2], nv12[3], "source (1,0) fills the top-right 2x2");
        assert_ne!(nv12[0], nv12[2]);
    }

    #[test]
    fn rejects_bad_buffer_and_odd_output() {
        let mut f = Frame::synthetic(2, 2, 0);
        f.bgra.pop();
        let err = bgra_to_nv12_scaled(&f, 2, 2).expect_err("wrong buffer length");
        assert_eq!(err.kind(), ErrorKind::InvalidData);

        let ok = Frame::synthetic(2, 2, 0);
        let err = bgra_to_nv12_scaled(&ok, 3, 2).expect_err("odd width");
        assert_eq!(err.kind(), ErrorKind::InvalidData);
        let err = bgra_to_nv12_scaled(&ok, 2, 0).expect_err("zero height");
        assert_eq!(err.kind(), ErrorKind::InvalidData);
    }
}
