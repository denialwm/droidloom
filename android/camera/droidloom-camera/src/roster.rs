//! The cameras Android has been told about. Each keeps its device number
//! for the provider's life: a webcam unplugged is no longer present, and
//! plugged in again it comes back as the same device. New cameras take the
//! next number; the first list puts the first back camera first and the
//! first front one next, where apps expect them.

use droidloom_device_protocol::{Camera, Facing};

/// What changed when a new list came.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Change {
    /// Device `n` is present: new, or back.
    Present(usize),
    /// Device `n` is gone.
    Gone(usize),
}

/// Every camera seen, by device number, and which are present.
#[derive(Debug, Default)]
pub struct Roster {
    cameras: Vec<Camera>,
    present: Vec<bool>,
}

/// The first back camera, then the first front one, then the rest.
fn ordered(mut cameras: Vec<Camera>) -> Vec<Camera> {
    let mut ordered = Vec::with_capacity(cameras.len());
    for facing in [Facing::Back, Facing::Front] {
        if let Some(index) = cameras.iter().position(|camera| camera.facing == facing) {
            ordered.push(cameras.remove(index));
        }
    }
    ordered.append(&mut cameras);
    ordered
}

impl Roster {
    /// The cameras listed first, all present.
    pub fn new(cameras: Vec<Camera>) -> Self {
        let cameras = ordered(cameras);
        let present = vec![true; cameras.len()];
        Self { cameras, present }
    }

    /// Takes the host's cameras now; what Android must hear.
    pub fn update(&mut self, cameras: Vec<Camera>) -> Vec<Change> {
        let mut changes = Vec::new();
        let mut listed = vec![false; self.cameras.len()];
        for camera in ordered(cameras) {
            if let Some(index) = self.cameras.iter().position(|known| known.id == camera.id) {
                listed[index] = true;
                if !self.present[index] {
                    self.present[index] = true;
                    changes.push(Change::Present(index));
                }
                // A camera back on another port may stream another size.
                self.cameras[index] = camera;
            } else {
                self.cameras.push(camera);
                self.present.push(true);
                listed.push(true);
                changes.push(Change::Present(self.cameras.len() - 1));
            }
        }
        for (index, listed) in listed.into_iter().enumerate() {
            if !listed && self.present[index] {
                self.present[index] = false;
                changes.push(Change::Gone(index));
            }
        }
        changes
    }

    /// Device numbers of the cameras present.
    pub fn present(&self) -> Vec<usize> {
        (0..self.cameras.len()).filter(|&index| self.present[index]).collect()
    }

    /// Device `index`, while present.
    pub fn get(&self, index: usize) -> Option<&Camera> {
        self.present
            .get(index)
            .copied()
            .unwrap_or(false)
            .then(|| &self.cameras[index])
    }

    /// Whether no camera is present.
    pub fn is_empty(&self) -> bool {
        !self.present.contains(&true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn camera(id: &str, facing: Facing) -> Camera {
        Camera {
            id: id.into(),
            name: id.into(),
            facing,
            width: 1280,
            height: 720,
            zoom: 0.0,
            lens: false,
        }
    }

    #[test]
    fn back_then_front_come_first() {
        let roster = Roster::new(vec![
            camera("usb", Facing::External),
            camera("selfie", Facing::Front),
            camera("main", Facing::Back),
            camera("wide", Facing::Back),
        ]);
        let ids: Vec<&str> = roster
            .present()
            .into_iter()
            .map(|index| roster.get(index).unwrap().id.as_str())
            .collect();
        assert_eq!(ids, ["main", "selfie", "usb", "wide"]);
    }

    #[test]
    fn webcams_keep_their_numbers_across_unplugging() {
        let mut roster = Roster::new(vec![camera("left", Facing::External)]);
        assert_eq!(roster.update(vec![camera("left", Facing::External)]), []);

        let changes = roster.update(vec![
            camera("left", Facing::External),
            camera("right", Facing::External),
        ]);
        assert_eq!(changes, [Change::Present(1)]);

        assert_eq!(roster.update(vec![camera("right", Facing::External)]), [Change::Gone(0)]);
        assert_eq!(roster.present(), [1]);
        assert!(roster.get(0).is_none());
        assert_eq!(roster.get(1).unwrap().id, "right");

        let mut back = camera("left", Facing::External);
        back.width = 1920;
        let changes = roster.update(vec![back, camera("right", Facing::External)]);
        assert_eq!(changes, [Change::Present(0)]);
        assert_eq!(roster.get(0).unwrap().width, 1920);

        assert_eq!(roster.update(Vec::new()), [Change::Gone(0), Change::Gone(1)]);
        assert!(roster.is_empty());
        assert!(roster.get(7).is_none());
    }

    #[test]
    fn a_first_camera_after_an_empty_start() {
        let mut roster = Roster::new(Vec::new());
        assert!(roster.is_empty());
        assert_eq!(roster.update(vec![camera("usb", Facing::External)]), [Change::Present(0)]);
        assert_eq!(roster.present(), [0]);
    }
}
