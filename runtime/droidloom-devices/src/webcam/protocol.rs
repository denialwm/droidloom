//! braun's session protocol, braun's side of it: what Phonewave's braun
//! answers on the socket its `Connect` returns, spoken here for webcams so
//! that Android's camera provider cannot tell them apart. `SOCK_SEQPACKET`,
//! one message per packet, little-endian, the first byte the kind.

/// The largest message either side sends.
pub const MAX_MESSAGE: usize = 4096;

/// What the camera provider asks.
#[derive(Clone, Debug, PartialEq)]
pub enum Request {
    /// Open camera `id`, closing the one open.
    Open(String),
    /// Close the camera.
    Close,
    /// Focus on this point of the preview; webcams have no lens to move.
    Focus(f32, f32),
    /// Crop the middle `1 / zoom` of the frame, in the preview and photos.
    Zoom(f32),
    /// Take photo `shot` into the JPEG file beside the message: the whole
    /// frame, or its middle at this size's aspect ratio, scaled to it.
    Shoot(u32, Option<(u32, u32)>),
    /// The preview in this slot has been read.
    Release(u32),
}

/// What the broker says.
#[derive(Clone, Debug, PartialEq)]
pub enum Reply {
    /// The camera is open; previews come in `slots` slots of `slot_bytes`
    /// in the memory beside this message.
    Opened {
        /// Frame width, upright.
        width: u32,
        /// Frame height, upright.
        height: u32,
        /// Whether it focuses.
        lens: bool,
        /// Preview slots.
        slots: u32,
        /// Bytes per slot.
        slot_bytes: u32,
    },
    /// A preview in `slot`: BGRA, `width` x `height`, rows packed.
    Frame {
        /// Slot to read, then release.
        slot: u32,
        /// Pixels across.
        width: u32,
        /// Rows.
        height: u32,
        /// Counts frames.
        sequence: u64,
    },
    /// Photo `shot`'s frame is taken.
    Captured(u32),
    /// Photo `shot` is written.
    Saved(u32),
    /// Photo `shot` failed or, for 0, the camera did and is closed.
    Failed(u32, String),
}

struct Reader<'a>(&'a [u8]);

impl Reader<'_> {
    fn take<const N: usize>(&mut self) -> Option<[u8; N]> {
        let (head, rest) = self.0.split_at_checked(N)?;
        self.0 = rest;
        head.try_into().ok()
    }
    fn u32(&mut self) -> Option<u32> {
        self.take().map(u32::from_le_bytes)
    }
    fn f32(&mut self) -> Option<f32> {
        self.take().map(f32::from_le_bytes)
    }
}

impl Request {
    /// The request in `bytes`, or `None` for one the broker does not know.
    pub fn decode(bytes: &[u8]) -> Option<Self> {
        let (&kind, rest) = bytes.split_first()?;
        let mut reader = Reader(rest);
        Some(match kind {
            1 => Request::Open(String::from_utf8(rest.to_vec()).ok()?),
            2 => Request::Close,
            3 => Request::Focus(reader.f32()?, reader.f32()?),
            4 => Request::Zoom(reader.f32()?),
            5 => {
                let shot = reader.u32()?;
                let size = match (reader.u32(), reader.u32()) {
                    (Some(width), Some(height)) if width > 0 && height > 0 => Some((width, height)),
                    _ => None,
                };
                Request::Shoot(shot, size)
            }
            6 => Request::Release(reader.u32()?),
            _ => return None,
        })
    }
}

impl Reply {
    /// The message bytes.
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(32);
        match self {
            Reply::Opened {
                width,
                height,
                lens,
                slots,
                slot_bytes,
            } => {
                out.push(1);
                out.extend_from_slice(&width.to_le_bytes());
                out.extend_from_slice(&height.to_le_bytes());
                out.push(u8::from(*lens));
                out.extend_from_slice(&slots.to_le_bytes());
                out.extend_from_slice(&slot_bytes.to_le_bytes());
            }
            Reply::Frame {
                slot,
                width,
                height,
                sequence,
            } => {
                out.push(2);
                out.extend_from_slice(&slot.to_le_bytes());
                out.extend_from_slice(&width.to_le_bytes());
                out.extend_from_slice(&height.to_le_bytes());
                out.extend_from_slice(&sequence.to_le_bytes());
            }
            Reply::Captured(shot) => {
                out.push(3);
                out.extend_from_slice(&shot.to_le_bytes());
            }
            Reply::Saved(shot) => {
                out.push(4);
                out.extend_from_slice(&shot.to_le_bytes());
            }
            Reply::Failed(shot, reason) => {
                out.push(5);
                out.extend_from_slice(&shot.to_le_bytes());
                let mut end = reason.len().min(MAX_MESSAGE - out.len());
                while !reason.is_char_boundary(end) {
                    end -= 1;
                }
                out.extend_from_slice(&reason.as_bytes()[..end]);
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use droidloom_camera::braun as provider;

    /// Every request the camera provider sends reads back the same here.
    #[test]
    fn requests_from_the_provider() {
        let pairs = [
            (
                provider::Request::Open("usb-cam".into()),
                Request::Open("usb-cam".into()),
            ),
            (provider::Request::Close, Request::Close),
            (
                provider::Request::Focus(0.25, 0.75),
                Request::Focus(0.25, 0.75),
            ),
            (provider::Request::Zoom(2.0), Request::Zoom(2.0)),
            (provider::Request::Shoot(7, None), Request::Shoot(7, None)),
            (
                provider::Request::Shoot(8, Some((1440, 1080))),
                Request::Shoot(8, Some((1440, 1080))),
            ),
            (provider::Request::Release(2), Request::Release(2)),
        ];
        for (sent, read) in pairs {
            assert_eq!(Request::decode(&sent.encode()), Some(read));
        }
        assert_eq!(Request::decode(&[9]), None);
        assert_eq!(Request::decode(&[]), None);
    }

    /// Every reply sent here reads back the same in the camera provider.
    #[test]
    fn replies_to_the_provider() {
        let pairs = [
            (
                Reply::Opened {
                    width: 1280,
                    height: 720,
                    lens: false,
                    slots: 3,
                    slot_bytes: 1280 * 720 * 4,
                },
                provider::Reply::Opened {
                    width: 1280,
                    height: 720,
                    lens: false,
                    slots: 3,
                    slot_bytes: 1280 * 720 * 4,
                },
            ),
            (
                Reply::Frame {
                    slot: 1,
                    width: 640,
                    height: 360,
                    sequence: 1 << 40,
                },
                provider::Reply::Frame {
                    slot: 1,
                    width: 640,
                    height: 360,
                    sequence: 1 << 40,
                },
            ),
            (Reply::Captured(4), provider::Reply::Captured(4)),
            (Reply::Saved(4), provider::Reply::Saved(4)),
            (
                Reply::Failed(0, "unplugged".into()),
                provider::Reply::Failed(0, "unplugged".into()),
            ),
        ];
        for (sent, read) in pairs {
            assert_eq!(provider::Reply::decode(&sent.encode()), Some(read));
        }
        let long = Reply::Failed(1, "é".repeat(MAX_MESSAGE));
        assert!(long.encode().len() <= MAX_MESSAGE);
    }
}
