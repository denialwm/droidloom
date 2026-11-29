//! Frame lanes: one app's plain frames for one layer, sent by the app straight
//! to the host, without SurfaceFlinger. SurfaceFlinger opens a lane for a layer
//! it shows directly (`layers::Request::BindLane`) and closes it when anything
//! but the buffer changes (`RevokeLane`). The host shows a lane frame in that
//! layer's place and gives the buffer back through the app's own buffer release
//! channel, as SurfaceFlinger would.
//!
//! Records are `DLN1`, opcode, payload size and descriptor count, all little
//! endian, then the payload. The app may only change its own layer's pixels,
//! which it can already do through SurfaceFlinger.

use crate::layers::{Buffer, decode_buffer};
use crate::{WireError, read_u32, read_u64};

/// Allocations one lane may hold imported.
pub const MAX_BUFFERS: usize = 8;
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
}

/// Host to app: the lane was revoked before this frame was shown. The app
/// sends it through `SurfaceFlinger`, or drops it when it has a newer one.
pub const REFUSED: u32 = 0x8001;
/// Host to app: `SurfaceFlinger` revoked the lane. The app sends the last
/// frame the lane showed through `SurfaceFlinger` unless a newer one is on its
/// way.
pub const REVOKED: u32 = 0x8002;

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
    };
    let mut bytes = header(opcode, p.len(), descriptors);
    bytes.extend_from_slice(&p);
    bytes
}

/// A frame the host will not show.
pub fn refused(frame: u64, buffer: u64) -> Vec<u8> {
    let mut bytes = header(REFUSED, 16, 0);
    bytes.extend_from_slice(&frame.to_le_bytes());
    bytes.extend_from_slice(&buffer.to_le_bytes());
    bytes
}

/// The lane of this generation ended.
pub fn revoked(generation: u32) -> Vec<u8> {
    let mut bytes = header(REVOKED, 8, 0);
    bytes.extend_from_slice(&generation.to_le_bytes());
    bytes.extend_from_slice(&0_u32.to_le_bytes());
    bytes
}

/// A buffer release in Android's buffer release channel format: the fence's
/// descriptor count, then the buffer ID and frame number as low and high
/// words, then the acquired-buffer count, whose `u32::MAX` tells the app's
/// queue to keep its own. The fence, when there is one, rides as the record's
/// single descriptor.
#[allow(clippy::cast_possible_truncation)] // IDs split into low and high words.
pub fn release(buffer: u64, frame: u64, fenced: bool) -> [u8; 24] {
    let words = [
        u32::from(fenced),
        buffer as u32,
        (buffer >> 32) as u32,
        frame as u32,
        (frame >> 32) as u32,
        u32::MAX,
    ];
    let mut bytes = [0; 24];
    for (chunk, word) in bytes.chunks_exact_mut(4).zip(words) {
        chunk.copy_from_slice(&word.to_le_bytes());
    }
    bytes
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
        let bytes = release(0x0000_1234_0000_0007, 0x0000_0001_0000_0002, true);
        let word = |i: usize| u32::from_le_bytes(bytes[i * 4..i * 4 + 4].try_into().unwrap());
        assert_eq!(
            [word(0), word(1), word(2), word(3), word(4), word(5)],
            [1, 7, 0x1234, 2, 1, u32::MAX]
        );
        assert_eq!(release(1, 1, false)[0], 0);
    }

    #[test]
    fn host_records_name_frame_and_generation() {
        let refused = refused(42, 7);
        assert_eq!(&refused[..4], b"DLN1");
        assert_eq!(read_u32(&refused, 4).unwrap(), REFUSED);
        assert_eq!(read_u64(&refused, 16).unwrap(), 42);
        assert_eq!(read_u64(&refused, 24).unwrap(), 7);
        let revoked = revoked(3);
        assert_eq!(read_u32(&revoked, 4).unwrap(), REVOKED);
        assert_eq!(read_u32(&revoked, 16).unwrap(), 3);
    }
}
