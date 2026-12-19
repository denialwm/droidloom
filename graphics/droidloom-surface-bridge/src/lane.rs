//! Frame lanes: one app's plain frames for one layer, sent by the app straight
//! to the host, without SurfaceFlinger. SurfaceFlinger opens a lane for a layer
//! it shows directly (`layers::Request::BindLane`) and closes it when the layer
//! goes, changes format or must be composed (`RevokeLane`). The host shows a
//! lane frame in that layer's place and gives the buffer back through the
//! app's own buffer release channel, as SurfaceFlinger would. Every frame the
//! host reads comes back there, shown or refused. A frame that carries a
//! transaction still goes to SurfaceFlinger; the app says so on the lane
//! (`Message::Composed`) and the lane stays open behind it.
//!
//! The host also tells the app, on the lane, each frame grant of the
//! compositor's (`VSYNC`), which paces the app in place of
//! `SurfaceFlinger`'s vsync, and when the display showed each lane frame
//! (`PRESENTED`).
//!
//! Records are `DLN1`, opcode, payload size and descriptor count, all little
//! endian, then the payload. The app may only change its own layer's pixels,
//! which it can already do through SurfaceFlinger.

use crate::layers::{Buffer, decode_buffer};
use crate::{WireError, read_u32, read_u64};

/// Allocations one lane may hold imported.
pub const MAX_BUFFERS: usize = 16;
/// Largest record: a four-plane registration.
pub const MAX_PACKET: usize = 16 + 40 + 4 * 8;

/// One plain frame: only the layer's buffer changed.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Frame {
    /// A registered allocation.
    pub buffer: u64,
    /// The producer's frame number; it rises with every frame.
    pub frame: u64,
    /// `CLOCK_MONOTONIC` time the frame should be shown at, if it asks for one.
    pub present_at: Option<u64>,
    /// Left, top, width and height the producer changed, in buffer pixels.
    /// `None`: the whole buffer.
    pub damage: Option<[u32; 4]>,
}

/// App to host.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Message {
    /// Import one allocation; one descriptor per plane. Its ID is the
    /// producer's buffer ID, as the release channel names it.
    Register(Buffer),
    /// Show a frame; one optional descriptor, its acquire `sync_file`.
    Frame(Frame),
    /// Forget an allocation the app no longer uses.
    Unregister(u64),
    /// The app sent this frame to `SurfaceFlinger` instead, with a
    /// transaction: the host shows no later lane frame before a
    /// `SurfaceFlinger` scene shows this buffer. The lane stays open.
    Composed {
        /// The producer's buffer ID, as `SurfaceFlinger`'s records name it.
        buffer: u64,
        /// The producer's frame number.
        frame: u64,
    },
}

/// Widget factory to host: bind a born-laned widget's fresh `DLN1` lane and
/// `BufferReleaseChannel::ProducerEndpoint` descriptors for one generation.
pub const WIDGET_BIND: u32 = 0x0010;
/// Host to app: the lane of this generation ended; the host read every frame
/// the app sent on it. The app sends the last frame it sent on the lane
/// through `SurfaceFlinger` unless a newer one went there.
pub const REVOKED: u32 = 0x8002;
/// Host to app: a frame grant of the compositor's, the app's vsync while it
/// draws on the lane.
pub const VSYNC: u32 = 0x8003;
/// Host to app: the display showed a lane frame.
pub const PRESENTED: u32 = 0x8004;
/// Acquired-buffer count of a release for a frame the host showed.
pub const SHOWN: u32 = u32::MAX;
/// Acquired-buffer count of a release for a frame the host never showed: the
/// app sends it through `SurfaceFlinger` when it is the newest it sent.
pub const REFUSED: u32 = u32::MAX - 1;

#[allow(clippy::cast_possible_truncation)] // Records are at most MAX_PACKET bytes.
fn header(opcode: u32, payload: usize, descriptors: u32) -> Vec<u8> {
    let mut bytes = b"DLN1".to_vec();
    for value in [opcode, payload as u32, descriptors] {
        bytes.extend_from_slice(&value.to_le_bytes());
    }
    bytes
}

/// Decode an app record with exact descriptor accounting.
///
/// # Errors
/// Any malformed record; the host then closes the lane.
#[allow(clippy::many_single_char_names)] // Damage left, top, width, height.
pub fn decode(bytes: &[u8], descriptors: usize) -> Result<Message, WireError> {
    if bytes.len() < 16
        || bytes.len() > MAX_PACKET
        || &bytes[..4] != b"DLN1"
        || read_u32(bytes, 8)? as usize != bytes.len() - 16
        || read_u32(bytes, 12)? as usize != descriptors
    {
        return Err(WireError::Header);
    }
    let p = &bytes[16..];
    match read_u32(bytes, 4)? {
        1 => Ok(Message::Register(decode_buffer(p, descriptors)?)),
        2 if p.len() == 40 && descriptors <= 1 => {
            let [x, y, w, h] = [
                read_u32(p, 24)?,
                read_u32(p, 28)?,
                read_u32(p, 32)?,
                read_u32(p, 36)?,
            ];
            let frame = Frame {
                buffer: read_u64(p, 0)?,
                frame: read_u64(p, 8)?,
                present_at: Some(read_u64(p, 16)?).filter(|t| *t != 0),
                damage: (w != 0 && h != 0).then_some([x, y, w, h]),
            };
            if frame.buffer == 0 || frame.frame == 0 {
                return Err(WireError::Field);
            }
            Ok(Message::Frame(frame))
        }
        3 if p.len() == 8 && descriptors == 0 && read_u64(p, 0)? != 0 => {
            Ok(Message::Unregister(read_u64(p, 0)?))
        }
        4 if p.len() == 16 && descriptors == 0 => {
            let (buffer, frame) = (read_u64(p, 0)?, read_u64(p, 8)?);
            if buffer == 0 || frame == 0 {
                return Err(WireError::Field);
            }
            Ok(Message::Composed { buffer, frame })
        }
        _ => Err(WireError::Length),
    }
}

/// Encode an app record: what the app's side sends. Test and tooling use.
#[allow(clippy::cast_possible_truncation)] // At most four planes.
pub fn encode(message: &Message) -> Vec<u8> {
    let mut p = Vec::new();
    let put32 = |p: &mut Vec<u8>, v: u32| p.extend_from_slice(&v.to_le_bytes());
    let (opcode, descriptors) = match message {
        Message::Register(b) => {
            p.extend_from_slice(&b.id.to_le_bytes());
            put32(&mut p, b.width);
            put32(&mut p, b.height);
            put32(&mut p, b.fourcc);
            put32(&mut p, 0);
            p.extend_from_slice(&b.modifier.to_le_bytes());
            put32(&mut p, 0);
            put32(&mut p, b.planes.len() as u32);
            for plane in &b.planes {
                put32(&mut p, plane.offset);
                put32(&mut p, plane.stride);
            }
            (1, b.planes.len() as u32)
        }
        Message::Frame(f) => {
            p.extend_from_slice(&f.buffer.to_le_bytes());
            p.extend_from_slice(&f.frame.to_le_bytes());
            p.extend_from_slice(&f.present_at.unwrap_or(0).to_le_bytes());
            for v in f.damage.unwrap_or([0; 4]) {
                put32(&mut p, v);
            }
            (2, 0)
        }
        Message::Unregister(id) => {
            p.extend_from_slice(&id.to_le_bytes());
            (3, 0)
        }
        Message::Composed { buffer, frame } => {
            p.extend_from_slice(&buffer.to_le_bytes());
            p.extend_from_slice(&frame.to_le_bytes());
            (4, 0)
        }
    };
    let mut bytes = header(opcode, p.len(), descriptors);
    bytes.extend_from_slice(&p);
    bytes
}

/// Widget lane bind record sent over a per-widget factory socket with 2 fds:
/// `[lane_host_fd, buffer_release_producer_fd]`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct WidgetBind {
    /// Monotonic lane generation for this widget's `BLASTBufferQueue`.
    pub generation: u32,
    /// Bit 0: ignore alpha channel (widgets keep alpha, so 0).
    pub flags: u32,
}

/// Encode a `WIDGET_BIND` record (payload without descriptors). Test and tooling use.
pub fn encode_widget_bind(bind: WidgetBind) -> Vec<u8> {
    let mut bytes = header(WIDGET_BIND, 8, 2);
    bytes.extend_from_slice(&bind.generation.to_le_bytes());
    bytes.extend_from_slice(&bind.flags.to_le_bytes());
    bytes
}

/// Decode a `WIDGET_BIND` record with exact descriptor count (2).
///
/// # Errors
/// Any malformed header, payload, zero generation, or wrong descriptor count.
pub fn decode_widget_bind(bytes: &[u8], descriptors: usize) -> Result<WidgetBind, WireError> {
    if bytes.len() != 24
        || &bytes[..4] != b"DLN1"
        || read_u32(bytes, 4)? != WIDGET_BIND
        || read_u32(bytes, 8)? != 8
        || read_u32(bytes, 12)? != 2
        || descriptors != 2
    {
        return Err(WireError::Header);
    }
    let generation = read_u32(bytes, 16)?;
    let flags = read_u32(bytes, 20)?;
    if generation == 0 {
        return Err(WireError::Field);
    }
    Ok(WidgetBind { generation, flags })
}

/// The lane of this generation ended.
pub fn revoked(generation: u32) -> Vec<u8> {
    let mut bytes = header(REVOKED, 8, 0);
    bytes.extend_from_slice(&generation.to_le_bytes());
    bytes.extend_from_slice(&0_u32.to_le_bytes());
    bytes
}

/// A frame grant: `CLOCK_MONOTONIC` times by which a frame must reach the
/// compositor and at which the display then shows it, and the refresh period.
pub fn vsync(latch_ns: u64, present_ns: u64, period_ns: u64) -> Vec<u8> {
    let mut bytes = header(VSYNC, 24, 0);
    for value in [latch_ns, present_ns, period_ns] {
        bytes.extend_from_slice(&value.to_le_bytes());
    }
    bytes
}

/// The display showed `frame` at `present_ns`, at a refresh of `period_ns`
/// (zero when the compositor did not say). `latch_ns` is the latch of the
/// frame's grant, zero for a frame shown without one.
pub fn presented(frame: u64, latch_ns: u64, present_ns: u64, period_ns: u64) -> Vec<u8> {
    let mut bytes = header(PRESENTED, 32, 0);
    for value in [frame, latch_ns, present_ns, period_ns] {
        bytes.extend_from_slice(&value.to_le_bytes());
    }
    bytes
}

/// A buffer release in Android's buffer release channel format: the fence's
/// descriptor count, then the buffer ID and frame number as low and high
/// words, then the acquired-buffer count, [`SHOWN`] or [`REFUSED`], which
/// tells the app's queue to keep its own. The fence, when there is one, rides
/// as the record's single descriptor.
#[allow(clippy::cast_possible_truncation)] // IDs split into low and high words.
pub fn release(buffer: u64, frame: u64, fenced: bool, shown: bool) -> [u8; 24] {
    let words = [
        u32::from(fenced),
        buffer as u32,
        (buffer >> 32) as u32,
        frame as u32,
        (frame >> 32) as u32,
        if shown { SHOWN } else { REFUSED },
    ];
    let mut bytes = [0; 24];
    for (chunk, word) in bytes.chunks_exact_mut(4).zip(words) {
        chunk.copy_from_slice(&word.to_le_bytes());
    }
    bytes
}

/// Whether a lane allocation may be imported: the layout `SurfaceFlinger`
/// registered for the layer, and descriptors as large as that layout needs
/// (`sizes`, one per plane, `None` where the size is unknown). The compositor
/// ends the host's connection for a plane outside its descriptor.
pub fn fits(layout: &Buffer, buffer: &Buffer, sizes: &[Option<u64>]) -> bool {
    if (
        buffer.width,
        buffer.height,
        buffer.fourcc,
        buffer.modifier,
        &buffer.planes,
    ) != (
        layout.width,
        layout.height,
        layout.fourcc,
        layout.modifier,
        &layout.planes,
    ) || sizes.len() != buffer.planes.len()
        || i32::try_from(buffer.width).is_err()
        || i32::try_from(buffer.height).is_err()
    {
        return false;
    }
    buffer
        .planes
        .iter()
        .zip(sizes)
        .enumerate()
        .all(|(i, (plane, size))| {
            let Some(end) = plane
                .stride
                .checked_mul(buffer.height)
                .and_then(|e| e.checked_add(plane.offset))
            else {
                return false;
            };
            size.is_none_or(|size| {
                u64::from(plane.offset) + u64::from(plane.stride) <= size
                    && (i != 0 || u64::from(end) <= size)
            })
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Plane;

    fn buffer() -> Buffer {
        Buffer {
            id: 0x1234_0000_0007,
            width: 1080,
            height: 2400,
            fourcc: 0x3432_4258,
            modifier: 0,
            planes: vec![Plane {
                offset: 0,
                stride: 4352,
            }],
        }
    }

    #[test]
    fn app_records_round_trip_with_exact_descriptors() {
        let register = Message::Register(buffer());
        assert_eq!(decode(&encode(&register), 1).unwrap(), register);
        assert!(decode(&encode(&register), 0).is_err());
        let frame = Message::Frame(Frame {
            buffer: 7,
            frame: 42,
            present_at: None,
            damage: Some([0, 0, 64, 32]),
        });
        let bytes = encode(&frame);
        assert_eq!(decode(&bytes, 0).unwrap(), frame);
        let mut fenced = bytes.clone();
        fenced[12..16].copy_from_slice(&1_u32.to_le_bytes());
        assert_eq!(
            decode(&fenced, 1).unwrap(),
            frame,
            "acquire fence is optional"
        );
        assert!(decode(&bytes, 1).is_err(), "the header counts descriptors");
        let composed = Message::Composed {
            buffer: 7,
            frame: 43,
        };
        assert_eq!(decode(&encode(&composed), 0).unwrap(), composed);
        assert!(decode(&encode(&composed), 1).is_err());
        assert!(
            decode(
                &encode(&Message::Composed {
                    buffer: 0,
                    frame: 43
                }),
                0
            )
            .is_err()
        );
        fenced[12..16].copy_from_slice(&2_u32.to_le_bytes());
        assert!(decode(&fenced, 2).is_err());
        let unregister = Message::Unregister(7);
        assert_eq!(decode(&encode(&unregister), 0).unwrap(), unregister);
    }

    #[test]
    fn malformed_records_close_the_lane() {
        let mut frame = encode(&Message::Frame(Frame {
            buffer: 7,
            frame: 1,
            present_at: Some(5),
            damage: None,
        }));
        assert!(decode(&frame[..frame.len() - 4], 0).is_err());
        frame[0] = b'X';
        assert!(decode(&frame, 0).is_err());
        let zero_frame = encode(&Message::Frame(Frame {
            buffer: 7,
            frame: 0,
            present_at: None,
            damage: None,
        }));
        assert!(decode(&zero_frame, 0).is_err());
        assert!(decode(&encode(&Message::Unregister(0)), 0).is_err());
    }

    #[test]
    fn release_matches_androids_release_channel_layout() {
        let bytes = release(0x0000_1234_0000_0007, 0x0000_0001_0000_0002, true, true);
        let word = |i: usize| u32::from_le_bytes(bytes[i * 4..i * 4 + 4].try_into().unwrap());
        assert_eq!(
            [word(0), word(1), word(2), word(3), word(4), word(5)],
            [1, 7, 0x1234, 2, 1, SHOWN]
        );
        assert_eq!(release(1, 1, false, true)[0], 0);
        assert_eq!(read_u32(&release(1, 1, false, false), 20).unwrap(), REFUSED);
    }

    #[test]
    fn lane_allocations_match_the_layers_layout_and_fit_their_descriptors() {
        let layout = buffer();
        let size = Some(4352 * 2400);
        assert!(fits(&layout, &buffer(), &[size]));
        assert!(fits(&layout, &buffer(), &[None]));
        assert!(!fits(&layout, &buffer(), &[Some(1)]), "a one-byte memfd");
        assert!(!fits(&layout, &buffer(), &[]));
        let mut wide = buffer();
        wide.planes[0].stride = u32::MAX;
        assert!(!fits(&layout, &wide, &[size]), "another layout");
        assert!(
            !fits(&wide.clone(), &wide, &[None]),
            "stride times height overflows"
        );
        let mut other = buffer();
        other.fourcc = 0x3432_5241;
        assert!(!fits(&layout, &other, &[size]));
    }

    #[test]
    fn host_records_name_the_generation() {
        let revoked = revoked(3);
        assert_eq!(read_u32(&revoked, 4).unwrap(), REVOKED);
        assert_eq!(read_u32(&revoked, 16).unwrap(), 3);
    }

    #[test]
    fn host_timing_records_carry_whole_nanoseconds() {
        let vsync = vsync(5_000_000_000, 5_016_666_667, 16_666_667);
        assert_eq!(vsync.len(), 40);
        assert_eq!(
            [read_u32(&vsync, 4).unwrap(), read_u32(&vsync, 8).unwrap()],
            [VSYNC, 24]
        );
        assert_eq!(read_u64(&vsync, 16).unwrap(), 5_000_000_000);
        assert_eq!(read_u64(&vsync, 24).unwrap(), 5_016_666_667);
        assert_eq!(read_u64(&vsync, 32).unwrap(), 16_666_667);
        let presented = presented(42, 5_000_000_000, 5_016_700_000, 16_666_667);
        assert_eq!(presented.len(), 48);
        assert_eq!(
            [
                read_u32(&presented, 4).unwrap(),
                read_u32(&presented, 8).unwrap()
            ],
            [PRESENTED, 32]
        );
        assert_eq!(read_u64(&presented, 16).unwrap(), 42);
        assert_eq!(read_u64(&presented, 32).unwrap(), 5_016_700_000);
    }

    #[test]
    fn widget_bind_round_trips_and_validates_generation_and_fds() {
        let bind = WidgetBind {
            generation: 7,
            flags: 0,
        };
        let encoded = encode_widget_bind(bind);
        assert_eq!(encoded.len(), 24);
        assert_eq!(decode_widget_bind(&encoded, 2).unwrap(), bind);
        assert!(decode_widget_bind(&encoded, 1).is_err());
        assert!(decode_widget_bind(&encoded, 3).is_err());
        let zero_gen = encode_widget_bind(WidgetBind {
            generation: 0,
            flags: 0,
        });
        assert!(decode_widget_bind(&zero_gen, 2).is_err());
    }
}
