use scrap::{EncodeYuvFormat, Pixfmt};

/// 4:2:0 needs even dimensions on both sides of the conversion. Crop up
/// to two trailing source pixels when halving would produce an odd size.
pub(super) fn half_size(w: usize, h: usize) -> Option<(usize, usize)> {
    if w < 4 || h < 4 || w % 2 != 0 || h % 2 != 0 {
        return None;
    }
    Some((w / 4 * 2, h / 4 * 2))
}

/// The layout the captured picture is converted at before it is halved: the
/// format the encoder takes, at the size the capturer delivers, with the
/// strides packed to the width.  Only the formats a hardware encoder takes are
/// scaled; anything else keeps the full picture, and so does an odd size.
pub(super) fn full_format(
    encoder: &EncodeYuvFormat,
    width: usize,
    height: usize,
) -> Option<EncodeYuvFormat> {
    if width % 2 != 0 || height % 2 != 0 {
        return None;
    }
    let (stride_uv, u, v) = match encoder.pixfmt {
        Pixfmt::I420 => {
            let chroma = (width / 2) * (height / 2);
            (width / 2, width * height, width * height + chroma)
        }
        Pixfmt::NV12 => (width, width * height, 0),
        _ => return None,
    };
    Some(EncodeYuvFormat {
        pixfmt: encoder.pixfmt,
        w: width,
        h: height,
        stride: vec![width, stride_uv],
        u,
        v,
    })
}

/// Halve a picture converted at `src_fmt` into the layout the encoder takes.
/// Every output sample is the mean of the four under it, so a line of text
/// keeps its weight instead of losing every other pixel to a point sample.
/// The destination must match the even half-size used to open the encoder.
pub(super) fn halve(
    src: &[u8],
    src_fmt: &EncodeYuvFormat,
    dst: &mut Vec<u8>,
    dst_fmt: &EncodeYuvFormat,
) {
    let (sw, sh) = (src_fmt.w, src_fmt.h);
    let (dw, dh) = (dst_fmt.w, dst_fmt.h);
    if half_size(sw, sh) != Some((dw, dh)) {
        return;
    }
    let (ss_y, ss_uv) = (src_fmt.stride[0], src_fmt.stride[1]);
    // A picture that was not converted is not halved: the caller keeps the
    // frame it has rather than reading past the end of an empty buffer.
    let src_end = match src_fmt.pixfmt {
        Pixfmt::NV12 => (src_fmt.u + ss_uv * (sh / 2)).max(ss_y * sh),
        _ => (src_fmt.v + ss_uv * (sh / 2)).max(ss_y * sh),
    };
    if src.len() < src_end {
        return;
    }
    let (ds_y, ds_uv) = (dst_fmt.stride[0], dst_fmt.stride[1]);
    let plane_end = |offset: usize, stride: usize, rows: usize| offset + stride * rows;
    let mut need = plane_end(0, ds_y, dh).max(plane_end(dst_fmt.u, ds_uv, dh / 2));
    if dst_fmt.pixfmt != Pixfmt::NV12 {
        need = need.max(plane_end(dst_fmt.v, ds_uv, dh / 2));
    }
    dst.resize(need, 0);

    for row in 0..dh {
        let s0 = row * 2 * ss_y;
        let s1 = s0 + ss_y;
        let d = row * ds_y;
        for x in 0..dw {
            let i = x * 2;
            let sum = src[s0 + i] as u32
                + src[s0 + i + 1] as u32
                + src[s1 + i] as u32
                + src[s1 + i + 1] as u32;
            dst[d + x] = ((sum + 2) >> 2) as u8;
        }
    }

    let (cw, ch) = (dw / 2, dh / 2);
    match dst_fmt.pixfmt {
        Pixfmt::I420 => {
            for (dst_offset, src_offset) in [(dst_fmt.u, src_fmt.u), (dst_fmt.v, src_fmt.v)] {
                for row in 0..ch {
                    let s0 = src_offset + row * 2 * ss_uv;
                    let s1 = s0 + ss_uv;
                    let d = dst_offset + row * ds_uv;
                    for x in 0..cw {
                        let i = x * 2;
                        let sum = src[s0 + i] as u32
                            + src[s0 + i + 1] as u32
                            + src[s1 + i] as u32
                            + src[s1 + i + 1] as u32;
                        dst[d + x] = ((sum + 2) >> 2) as u8;
                    }
                }
            }
        }
        Pixfmt::NV12 => {
            for row in 0..ch {
                let s0 = src_fmt.u + row * 2 * ss_uv;
                let s1 = s0 + ss_uv;
                let d = dst_fmt.u + row * ds_uv;
                for x in 0..cw {
                    let i = x * 4;
                    for c in 0..2 {
                        let sum = src[s0 + i + c] as u32
                            + src[s0 + i + 2 + c] as u32
                            + src[s1 + i + c] as u32
                            + src[s1 + i + 2 + c] as u32;
                        dst[d + x * 2 + c] = ((sum + 2) >> 2) as u8;
                    }
                }
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn i420(w: usize, h: usize) -> EncodeYuvFormat {
        let chroma = (w / 2) * (h / 2);
        EncodeYuvFormat {
            pixfmt: Pixfmt::I420,
            w,
            h,
            stride: vec![w, w / 2],
            u: w * h,
            v: w * h + chroma,
        }
    }

    #[test]
    fn a_full_layout_is_the_encoders_format_at_the_captured_size() {
        let encoder = i420(4, 2);
        let full = full_format(&encoder, 8, 4).unwrap();
        assert_eq!(full.pixfmt, Pixfmt::I420);
        assert_eq!((full.w, full.h), (8, 4));
        assert_eq!(full.stride, vec![8, 4]);
        assert_eq!(full.u, 32);
        assert_eq!(full.v, 40);
        // An odd size is not halved, and neither is a format the encoder does
        // not take as a packed picture.
        assert!(full_format(&encoder, 7, 4).is_none());
        let mut i444 = encoder.clone();
        i444.pixfmt = Pixfmt::I444;
        assert!(full_format(&i444, 8, 4).is_none());
    }

    #[test]
    fn halving_averages_the_four_samples_under_each_one() {
        let src_fmt = i420(4, 4);
        let dst_fmt = i420(2, 2);
        // Y: four rows of four, U and V after them.
        let mut src = vec![0u8; src_fmt.v + 4];
        for row in 0..4 {
            for x in 0..4 {
                src[row * 4 + x] = (row * 4 + x) as u8 * 4;
            }
        }
        for i in 0..4 {
            src[src_fmt.u + i] = 100 + i as u8;
            src[src_fmt.v + i] = 200 + i as u8;
        }
        let mut dst = Vec::new();
        halve(&src, &src_fmt, &mut dst, &dst_fmt);
        // (0 + 4 + 16 + 20 + 2) / 4 = 10
        assert_eq!(dst[0], 10);
        // (8 + 12 + 24 + 28 + 2) / 4 = 18
        assert_eq!(dst[1], 18);
        // (32 + 36 + 48 + 52 + 2) / 4 = 42, and (40 + 44 + 56 + 60 + 2) / 4 = 50
        assert_eq!(dst[2], 42);
        assert_eq!(dst[3], 50);
        // (100 + 101 + 102 + 103 + 2) / 4 = 102
        assert_eq!(dst[dst_fmt.u], 102);
        assert_eq!(dst[dst_fmt.v], 202);
    }

    #[test]
    fn a_retina_height_halves_to_even_luma_and_complete_chroma_planes() {
        assert_eq!(half_size(3600, 2338), Some((1800, 1168)));
        let mut src_fmt = i420(4, 6);
        src_fmt.pixfmt = Pixfmt::NV12;
        src_fmt.stride[1] = 4;
        let mut dst_fmt = i420(2, 2);
        dst_fmt.pixfmt = Pixfmt::NV12;
        dst_fmt.stride[1] = 2;
        let mut src = vec![80; 36];
        src[24..].copy_from_slice(&[20, 240].repeat(6));
        let mut dst = Vec::new();
        halve(&src, &src_fmt, &mut dst, &dst_fmt);
        assert_eq!(dst, [80, 80, 80, 80, 20, 240]);
    }

    #[test]
    fn a_picture_that_is_not_twice_the_encoders_size_is_left_alone() {
        let src_fmt = i420(8, 4);
        let dst_fmt = i420(2, 2);
        let src = vec![7u8; src_fmt.v + 4];
        let mut dst = Vec::new();
        halve(&src, &src_fmt, &mut dst, &dst_fmt);
        assert!(dst.is_empty());
    }
}
