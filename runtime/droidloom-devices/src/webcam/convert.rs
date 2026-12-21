//! A webcam's frame into the packed BGRA braun's previews are, read in
//! place from PipeWire's buffer and written once into the preview slot:
//! cropped for zoom, mirrored for a front camera. MJPEG decodes straight to
//! BGRA, into the slot itself when nothing is cropped or mirrored. Photos
//! are the same BGRA, cropped and scaled to the size asked, as JPEG.

use zune_core::bytestream::ZCursor;
use zune_core::colorspace::ColorSpace;
use zune_core::options::DecoderOptions;
use zune_jpeg::JpegDecoder;

/// Pixel formats the broker reads, numbered as the C adapter numbers them.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Format {
    /// Packed B, G, R, A.
    Bgra,
    /// Packed B, G, R, padding.
    Bgrx,
    /// Packed R, G, B, A.
    Rgba,
    /// Packed R, G, B, padding.
    Rgbx,
    /// Packed Y0 U Y1 V.
    Yuy2,
    /// Packed U Y0 V Y1.
    Uyvy,
    /// Y plane, then interleaved U and V at half size.
    Nv12,
    /// Y, U and V planes, U and V at half size.
    I420,
    /// Motion JPEG: one JPEG per frame.
    Mjpg,
}

impl Format {
    /// The format the C adapter calls `number`.
    pub fn from_number(number: u32) -> Option<Self> {
        Some(match number {
            1 => Format::Bgra,
            2 => Format::Bgrx,
            3 => Format::Rgba,
            4 => Format::Rgbx,
            5 => Format::Yuy2,
            6 => Format::Uyvy,
            7 => Format::Nv12,
            8 => Format::I420,
            9 => Format::Mjpg,
            _ => return None,
        })
    }

    /// The C adapter's number.
    #[cfg(test)]
    pub fn number(self) -> u32 {
        match self {
            Format::Bgra => 1,
            Format::Bgrx => 2,
            Format::Rgba => 3,
            Format::Rgbx => 4,
            Format::Yuy2 => 5,
            Format::Uyvy => 6,
            Format::Nv12 => 7,
            Format::I420 => 8,
            Format::Mjpg => 9,
        }
    }

    /// How much work a frame takes to become BGRA: lower is cheaper.
    pub fn cost(self) -> u32 {
        match self {
            Format::Bgra | Format::Bgrx => 0,
            Format::Rgba | Format::Rgbx => 1,
            Format::Nv12 | Format::I420 => 2,
            Format::Yuy2 | Format::Uyvy => 3,
            Format::Mjpg => 4,
        }
    }
}

/// One plane of a frame, as PipeWire's buffer holds it.
#[derive(Clone, Copy)]
pub struct Plane<'a> {
    /// The plane's bytes.
    pub data: &'a [u8],
    /// Bytes from one row to the next; 0 when unknown.
    pub stride: usize,
}

/// A frame in its own format.
pub struct Frame<'a> {
    /// What the bytes are.
    pub format: Format,
    /// Pixels across.
    pub width: usize,
    /// Rows.
    pub height: usize,
    /// The buffer's planes; YUV formats may carry all planes in the first.
    pub planes: Vec<Plane<'a>>,
}

/// Part of a frame, in its pixels.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Rect {
    /// Left edge.
    pub x: usize,
    /// Top edge.
    pub y: usize,
    /// Pixels across.
    pub width: usize,
    /// Rows.
    pub height: usize,
}

/// The middle `1 / zoom` of a `width` x `height` frame, on even pixels so
/// that subsampled chroma lines up.
pub fn zoomed(width: usize, height: usize, zoom: f32) -> Rect {
    let zoom = if zoom.is_finite() {
        zoom.clamp(1.0, 8.0)
    } else {
        1.0
    };
    // Narrowing: a frame's sides are far below f32's exact integers.
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        clippy::cast_precision_loss
    )]
    let side = |full: usize| (((full as f32 / zoom) as usize) & !1).clamp(2.min(full), full);
    let (cropped_width, cropped_height) = (side(width), side(height));
    Rect {
        x: ((width - cropped_width) / 2) & !1,
        y: ((height - cropped_height) / 2) & !1,
        width: cropped_width,
        height: cropped_height,
    }
}

/// The middle of `area` at `width`:`height`'s aspect ratio.
pub fn aspect(area: Rect, width: usize, height: usize) -> Rect {
    if width == 0 || height == 0 {
        return area;
    }
    // Wider than asked: cut the sides; taller: cut top and bottom.
    let (cropped_width, cropped_height) = if area.width * height > area.height * width {
        ((area.height * width / height).max(1), area.height)
    } else {
        (area.width, (area.width * height / width).max(1))
    };
    Rect {
        x: area.x + (area.width - cropped_width) / 2,
        y: area.y + (area.height - cropped_height) / 2,
        width: cropped_width,
        height: cropped_height,
    }
}

/// Why a frame could not be read.
#[derive(Debug, Eq, PartialEq)]
pub enum Error {
    /// The buffer holds less than its format and size need.
    Short,
    /// The JPEG does not decode, or decodes to another size.
    Jpeg(String),
}

impl std::fmt::Display for Error {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::Short => formatter.write_str("the frame's buffer is short"),
            Error::Jpeg(reason) => write!(formatter, "the MJPEG frame does not decode: {reason}"),
        }
    }
}

fn clamp(value: i32) -> u8 {
    // Narrowing: clamped into a byte first.
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let byte = value.clamp(0, 255) as u8;
    byte
}

/// BT.601 limited range, as webcams send it, to B, G, R, A.
fn yuv(y: u8, u: u8, v: u8) -> [u8; 4] {
    let c = (i32::from(y) - 16) * 298 + 128;
    let d = i32::from(u) - 128;
    let e = i32::from(v) - 128;
    [
        clamp((c + 516 * d) >> 8),
        clamp((c - 100 * d - 208 * e) >> 8),
        clamp((c + 409 * e) >> 8),
        255,
    ]
}

/// The bytes of row `row` of a plane, `length` long.
fn row<'a>(plane: &Plane<'a>, stride: usize, row: usize, length: usize) -> Result<&'a [u8], Error> {
    let start = row * stride;
    plane.data.get(start..start + length).ok_or(Error::Short)
}

/// Where a planar format's planes are: their own, or one after another in
/// the first.
fn planes<'a>(frame: &Frame<'a>, count: usize) -> Result<Vec<Plane<'a>>, Error> {
    let first = *frame.planes.first().ok_or(Error::Short)?;
    if frame.planes.len() >= count {
        return Ok(frame.planes[..count]
            .iter()
            .map(|plane| Plane {
                data: plane.data,
                stride: plane.stride,
            })
            .collect());
    }
    let stride = if first.stride > 0 {
        first.stride
    } else {
        frame.width
    };
    let luma = stride * frame.height;
    let chroma_rows = frame.height.div_ceil(2);
    let data = first.data;
    let tail = |start: usize| data.get(start..).ok_or(Error::Short);
    Ok(if count == 2 {
        vec![
            Plane { data, stride },
            Plane {
                data: tail(luma)?,
                stride,
            },
        ]
    } else {
        let half = stride.div_ceil(2);
        vec![
            Plane { data, stride },
            Plane {
                data: tail(luma)?,
                stride: half,
            },
            Plane {
                data: tail(luma + half * chroma_rows)?,
                stride: half,
            },
        ]
    })
}

fn stride_of(plane: &Plane<'_>, minimum: usize) -> usize {
    if plane.stride >= minimum {
        plane.stride
    } else {
        minimum
    }
}

/// Writes `area` of `frame` into `out` as packed BGRA, mirrored left to
/// right when asked. `scratch` holds a decoded MJPEG frame between calls.
pub fn to_bgra(
    frame: &Frame<'_>,
    area: Rect,
    mirror: bool,
    out: &mut [u8],
    scratch: &mut Vec<u8>,
) -> Result<(), Error> {
    if area.x + area.width > frame.width
        || area.y + area.height > frame.height
        || out.len() < area.width * area.height * 4
    {
        return Err(Error::Short);
    }
    let out = &mut out[..area.width * area.height * 4];
    let target = |x: usize| if mirror { area.width - 1 - x } else { x } * 4;
    match frame.format {
        Format::Bgra | Format::Bgrx | Format::Rgba | Format::Rgbx => {
            let plane = frame.planes.first().ok_or(Error::Short)?;
            let stride = stride_of(plane, frame.width * 4);
            let swap = matches!(frame.format, Format::Rgba | Format::Rgbx);
            for y in 0..area.height {
                let source =
                    &row(plane, stride, area.y + y, (area.x + area.width) * 4)?[area.x * 4..];
                let line = &mut out[y * area.width * 4..(y + 1) * area.width * 4];
                if !mirror && !swap {
                    line.copy_from_slice(source);
                    for pixel in line.chunks_exact_mut(4) {
                        pixel[3] = 255;
                    }
                    continue;
                }
                for (x, pixel) in source.chunks_exact(4).enumerate() {
                    let at = target(x);
                    let [b, g, r] = if swap {
                        [pixel[2], pixel[1], pixel[0]]
                    } else {
                        [pixel[0], pixel[1], pixel[2]]
                    };
                    line[at..at + 4].copy_from_slice(&[b, g, r, 255]);
                }
            }
        }
        Format::Yuy2 | Format::Uyvy => {
            let plane = frame.planes.first().ok_or(Error::Short)?;
            let stride = stride_of(plane, frame.width * 2);
            let (y0, u, y1, v) = if frame.format == Format::Yuy2 {
                (0, 1, 2, 3)
            } else {
                (1, 0, 3, 2)
            };
            for y in 0..area.height {
                let source =
                    &row(plane, stride, area.y + y, (area.x + area.width) * 2)?[area.x * 2..];
                let line = &mut out[y * area.width * 4..(y + 1) * area.width * 4];
                for (pair, pixels) in source.chunks_exact(4).enumerate() {
                    let left = target(pair * 2);
                    let right = target(pair * 2 + 1);
                    line[left..left + 4].copy_from_slice(&yuv(pixels[y0], pixels[u], pixels[v]));
                    line[right..right + 4].copy_from_slice(&yuv(pixels[y1], pixels[u], pixels[v]));
                }
            }
        }
        Format::Nv12 | Format::I420 => {
            let nv12 = frame.format == Format::Nv12;
            let planes = planes(frame, if nv12 { 2 } else { 3 })?;
            let luma_stride = stride_of(&planes[0], frame.width);
            let chroma_width = frame.width.div_ceil(2);
            for y in 0..area.height {
                let source_row = area.y + y;
                let luma =
                    &row(&planes[0], luma_stride, source_row, area.x + area.width)?[area.x..];
                let line = &mut out[y * area.width * 4..(y + 1) * area.width * 4];
                if nv12 {
                    let stride = stride_of(&planes[1], chroma_width * 2);
                    let chroma = row(&planes[1], stride, source_row / 2, chroma_width * 2)?;
                    for (x, &value) in luma.iter().enumerate() {
                        let at = (area.x + x) / 2 * 2;
                        let at_out = target(x);
                        line[at_out..at_out + 4].copy_from_slice(&yuv(
                            value,
                            chroma[at],
                            chroma[at + 1],
                        ));
                    }
                } else {
                    let u_stride = stride_of(&planes[1], chroma_width);
                    let v_stride = stride_of(&planes[2], chroma_width);
                    let u = row(&planes[1], u_stride, source_row / 2, chroma_width)?;
                    let v = row(&planes[2], v_stride, source_row / 2, chroma_width)?;
                    for (x, &value) in luma.iter().enumerate() {
                        let at = (area.x + x) / 2;
                        let at_out = target(x);
                        line[at_out..at_out + 4].copy_from_slice(&yuv(value, u[at], v[at]));
                    }
                }
            }
        }
        Format::Mjpg => {
            let plane = frame.planes.first().ok_or(Error::Short)?;
            let whole = area
                == Rect {
                    x: 0,
                    y: 0,
                    width: frame.width,
                    height: frame.height,
                };
            if whole && !mirror {
                return decode_jpeg(plane.data, frame.width, frame.height, out);
            }
            scratch.resize(frame.width * frame.height * 4, 0);
            decode_jpeg(plane.data, frame.width, frame.height, scratch)?;
            let decoded = Frame {
                format: Format::Bgra,
                width: frame.width,
                height: frame.height,
                planes: vec![Plane {
                    data: scratch,
                    stride: frame.width * 4,
                }],
            };
            return to_bgra(&decoded, area, mirror, out, &mut Vec::new());
        }
    }
    Ok(())
}

/// Decodes one MJPEG frame of `width` x `height` into `out` as BGRA.
fn decode_jpeg(jpeg: &[u8], width: usize, height: usize, out: &mut [u8]) -> Result<(), Error> {
    let options = DecoderOptions::new_fast()
        .jpeg_set_out_colorspace(ColorSpace::BGRA)
        .set_max_width(width)
        .set_max_height(height);
    let mut decoder = JpegDecoder::new_with_options(ZCursor::new(jpeg), options);
    decoder
        .decode_headers()
        .map_err(|error| Error::Jpeg(error.to_string()))?;
    let info = decoder.info().ok_or(Error::Jpeg("no header".into()))?;
    if usize::from(info.width) != width || usize::from(info.height) != height {
        return Err(Error::Jpeg(format!(
            "{}x{}, not {width}x{height}",
            info.width, info.height
        )));
    }
    decoder
        .decode_into(&mut out[..width * height * 4])
        .map_err(|error| Error::Jpeg(error.to_string()))
}

/// `area` of packed BGRA `source`, `source_width` across, scaled to
/// `width` x `height` by averaging the pixels under each one.
pub fn scale(
    source: &[u8],
    source_width: usize,
    area: Rect,
    width: usize,
    height: usize,
) -> Vec<u8> {
    let mut out = vec![0; width * height * 4];
    if width == 0 || height == 0 {
        return out;
    }
    let span = |index: usize, out_length: usize, in_length: usize| {
        let start = index * in_length / out_length;
        let end = ((index + 1) * in_length / out_length).max(start + 1);
        start..end.min(in_length)
    };
    for y in 0..height {
        let rows = span(y, height, area.height);
        for x in 0..width {
            let columns = span(x, width, area.width);
            let mut sum = [0u32; 3];
            for source_row in rows.clone() {
                let start = ((area.y + source_row) * source_width + area.x + columns.start) * 4;
                for pixel in source[start..start + columns.len() * 4].chunks_exact(4) {
                    for (total, &value) in sum.iter_mut().zip(pixel) {
                        *total += u32::from(value);
                    }
                }
            }
            // Narrowing: never past usize, and the average fits a byte.
            #[allow(clippy::cast_possible_truncation)]
            let count = (rows.len() * columns.len()) as u32;
            let at = (y * width + x) * 4;
            for (channel, total) in sum.iter().enumerate() {
                #[allow(clippy::cast_possible_truncation)]
                let value = ((total + count / 2) / count) as u8;
                out[at + channel] = value;
            }
            out[at + 3] = 255;
        }
    }
    out
}

/// Packed BGRA as a JPEG.
pub fn jpeg(bgra: &[u8], width: usize, height: usize) -> Result<Vec<u8>, String> {
    let (Ok(width), Ok(height)) = (u16::try_from(width), u16::try_from(height)) else {
        return Err(format!("{width}x{height} is too large for a JPEG"));
    };
    let mut out = Vec::with_capacity(bgra.len() / 8);
    jpeg_encoder::Encoder::new(&mut out, 92)
        .encode(bgra, width, height, jpeg_encoder::ColorType::Bgra)
        .map_err(|error| error.to_string())?;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(format: Format, width: usize, height: usize, data: &[u8], stride: usize) -> Frame<'_> {
        Frame {
            format,
            width,
            height,
            planes: vec![Plane { data, stride }],
        }
    }

    fn whole(width: usize, height: usize) -> Rect {
        Rect {
            x: 0,
            y: 0,
            width,
            height,
        }
    }

    #[test]
    fn zoom_crops_the_middle_on_even_pixels() {
        assert_eq!(zoomed(1280, 720, 1.0), whole(1280, 720));
        assert_eq!(
            zoomed(1280, 720, 2.0),
            Rect {
                x: 320,
                y: 180,
                width: 640,
                height: 360
            }
        );
        let odd = zoomed(1280, 720, 3.0);
        assert_eq!(
            (odd.x % 2, odd.y % 2, odd.width % 2, odd.height % 2),
            (0, 0, 0, 0)
        );
        assert_eq!(zoomed(640, 480, f32::NAN), whole(640, 480));
        assert_eq!(zoomed(640, 480, 0.5), whole(640, 480));
    }

    #[test]
    fn aspect_cuts_the_long_side() {
        assert_eq!(
            aspect(whole(1280, 720), 4, 3),
            Rect {
                x: 160,
                y: 0,
                width: 960,
                height: 720
            }
        );
        assert_eq!(
            aspect(whole(640, 480), 16, 9),
            Rect {
                x: 0,
                y: 60,
                width: 640,
                height: 360
            }
        );
    }

    #[test]
    fn packed_rgb_formats_become_bgra() {
        // Two pixels, rows padded to 12 bytes.
        let rgbx = [1, 2, 3, 0, 4, 5, 6, 0, 9, 9, 9, 9];
        let mut out = [0; 8];
        let source = frame(Format::Rgbx, 2, 1, &rgbx, 12);
        to_bgra(&source, whole(2, 1), false, &mut out, &mut Vec::new()).unwrap();
        assert_eq!(out, [3, 2, 1, 255, 6, 5, 4, 255]);
        to_bgra(&source, whole(2, 1), true, &mut out, &mut Vec::new()).unwrap();
        assert_eq!(out, [6, 5, 4, 255, 3, 2, 1, 255]);
        let bgrx = [1, 2, 3, 0, 4, 5, 6, 0];
        let source = frame(Format::Bgrx, 2, 1, &bgrx, 0);
        to_bgra(&source, whole(2, 1), false, &mut out, &mut Vec::new()).unwrap();
        assert_eq!(out, [1, 2, 3, 255, 4, 5, 6, 255]);
    }

    #[test]
    fn limited_range_yuv_reaches_black_white_and_red() {
        assert_eq!(yuv(16, 128, 128), [0, 0, 0, 255]);
        assert_eq!(yuv(235, 128, 128), [255, 255, 255, 255]);
        let [b, g, r, _] = yuv(81, 90, 240);
        assert!(r > 250 && g < 5 && b < 5, "{r} {g} {b}");
    }

    #[test]
    fn yuy2_and_uyvy_agree() {
        let yuy2 = [235, 128, 16, 128];
        let uyvy = [128, 235, 128, 16];
        let mut a = [0; 8];
        let mut b = [0; 8];
        to_bgra(
            &frame(Format::Yuy2, 2, 1, &yuy2, 0),
            whole(2, 1),
            false,
            &mut a,
            &mut Vec::new(),
        )
        .unwrap();
        to_bgra(
            &frame(Format::Uyvy, 2, 1, &uyvy, 0),
            whole(2, 1),
            false,
            &mut b,
            &mut Vec::new(),
        )
        .unwrap();
        assert_eq!(a, b);
        assert_eq!(a, [255, 255, 255, 255, 0, 0, 0, 255]);
    }

    #[test]
    fn nv12_and_i420_in_one_buffer_agree() {
        // 4x2: white left half, black right half, grey chroma.
        let luma = [235, 235, 16, 16, 235, 235, 16, 16];
        let mut nv12 = luma.to_vec();
        nv12.extend([128; 4]);
        let mut i420 = luma.to_vec();
        i420.extend([128; 4]);
        let mut a = [0; 32];
        let mut b = [0; 32];
        to_bgra(
            &frame(Format::Nv12, 4, 2, &nv12, 4),
            whole(4, 2),
            false,
            &mut a,
            &mut Vec::new(),
        )
        .unwrap();
        to_bgra(
            &frame(Format::I420, 4, 2, &i420, 4),
            whole(4, 2),
            false,
            &mut b,
            &mut Vec::new(),
        )
        .unwrap();
        assert_eq!(a, b);
        assert_eq!(&a[..4], &[255, 255, 255, 255]);
        assert_eq!(&a[8..12], &[0, 0, 0, 255]);
        // The right half, mirrored, starts white.
        let mut c = [0; 16];
        let right = Rect {
            x: 2,
            y: 0,
            width: 2,
            height: 2,
        };
        to_bgra(
            &frame(Format::Nv12, 4, 2, &nv12, 4),
            right,
            false,
            &mut c,
            &mut Vec::new(),
        )
        .unwrap();
        assert_eq!(&c[..4], &[0, 0, 0, 255]);
    }

    #[test]
    fn short_buffers_are_refused() {
        let mut out = [0; 16];
        assert_eq!(
            to_bgra(
                &frame(Format::Yuy2, 2, 2, &[0; 4], 4),
                whole(2, 2),
                false,
                &mut out,
                &mut Vec::new()
            ),
            Err(Error::Short)
        );
        assert_eq!(
            to_bgra(
                &frame(Format::Bgra, 2, 2, &[0; 16], 8),
                whole(2, 3),
                false,
                &mut out,
                &mut Vec::new()
            ),
            Err(Error::Short)
        );
    }

    #[test]
    fn mjpeg_round_trips_through_bgra() {
        // A 16x8 frame, left half red, right half blue.
        let mut bgra = Vec::new();
        for _ in 0..8 {
            for x in 0..16 {
                bgra.extend(if x < 8 {
                    [0, 0, 255, 255]
                } else {
                    [255, 0, 0, 255]
                });
            }
        }
        let jpeg = jpeg(&bgra, 16, 8).unwrap();
        let mut out = vec![0; 16 * 8 * 4];
        let mut scratch = Vec::new();
        to_bgra(
            &frame(Format::Mjpg, 16, 8, &jpeg, 0),
            whole(16, 8),
            false,
            &mut out,
            &mut scratch,
        )
        .unwrap();
        assert!(out[2] > 200 && out[0] < 60, "{:?}", &out[..4]);
        // Mirrored, the left edge is blue.
        to_bgra(
            &frame(Format::Mjpg, 16, 8, &jpeg, 0),
            whole(16, 8),
            true,
            &mut out,
            &mut scratch,
        )
        .unwrap();
        assert!(out[0] > 200 && out[2] < 60, "{:?}", &out[..4]);
        let wrong = to_bgra(
            &frame(Format::Mjpg, 32, 8, &jpeg, 0),
            whole(32, 8),
            false,
            &mut vec![0; 32 * 8 * 4],
            &mut scratch,
        );
        assert!(matches!(wrong, Err(Error::Jpeg(_))));
    }

    #[test]
    fn scale_averages() {
        // 4x2 BGRA: two white columns, two black ones.
        let mut source = Vec::new();
        for _ in 0..2 {
            source.extend([255; 8]);
            source.extend([0, 0, 0, 255, 0, 0, 0, 255]);
        }
        let out = scale(&source, 4, whole(4, 2), 2, 1);
        assert_eq!(out, [255, 255, 255, 255, 0, 0, 0, 255]);
        let out = scale(&source, 4, whole(4, 2), 1, 1);
        assert_eq!(out, [128, 128, 128, 255]);
    }
}
