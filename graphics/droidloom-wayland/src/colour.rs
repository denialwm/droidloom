//! Colour for direct Android layers: an Android dataspace and its static HDR
//! metadata become a Wayland image description, and a YCbCr buffer gets the
//! matrix and range its dataspace names. The compositor converts; nothing is
//! converted or tone mapped here.
use super::*;
use droidloom_surface_bridge::layers::{self as wire, Description};
use std::collections::BTreeSet;
use wayland_client::WEnum;
use wayland_protocols::wp::color_management::v1::client::{
    wp_color_management_surface_v1::WpColorManagementSurfaceV1,
    wp_color_manager_v1::{self, WpColorManagerV1},
    wp_image_description_creator_params_v1::WpImageDescriptionCreatorParamsV1,
    wp_image_description_v1::{self, WpImageDescriptionV1},
};
use wayland_protocols::wp::color_representation::v1::client::{
    wp_color_representation_manager_v1::{self, WpColorRepresentationManagerV1},
    wp_color_representation_surface_v1::{Coefficients, Range, WpColorRepresentationSurfaceV1},
};

/// What the compositor's colour globals take, as their announcements said.
#[derive(Default)]
pub(super) struct Colour {
    pub manager: Option<WpColorManagerV1>,
    pub representation: Option<WpColorRepresentationManagerV1>,
    intents: BTreeSet<u32>,
    features: BTreeSet<u32>,
    tfs: BTreeSet<u32>,
    primaries: BTreeSet<u32>,
    pairs: BTreeSet<(u32, u32)>,
    manager_done: bool,
    representation_done: bool,
}

/// A transfer function: one the protocol names, or a power curve in 1/10000.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Transfer {
    Named(u32),
    Power(u32),
}

const PERCEPTUAL: u32 = 0;
const PARAMETRIC: u32 = 1;
const SET_TF_POWER: u32 = 3;
const SET_MASTERING: u32 = 5;
const BT709: u32 = 2;
const BT601: u32 = 4;
const BT2020: u32 = 6;
const FULL: u32 = 1;
const LIMITED: u32 = 2;

/// The primaries and transfer function of an Android dataspace, by the
/// protocol's names. Unspecified fields read as sRGB, as Android reads them.
/// SDR video (SMPTE 170M) shows as sRGB too, as phone display engines show
/// it under Android: composition and a hardware plane then show it alike.
pub(super) fn parametric(dataspace: u32) -> Option<(u32, Transfer)> {
    let standard = dataspace >> 16 & 0x3f;
    let transfer = dataspace >> 22 & 0x1f;
    let range = dataspace >> 27 & 7;
    let primaries = match standard {
        0 | 1 => 1, // BT.709: srgb
        2 | 3 => 3, // BT.601 625 lines: pal
        4 | 5 => 4, // BT.601 525 lines: ntsc
        6 | 7 => 6, // BT.2020
        8 => 2,     // BT.470 M: pal_m
        9 => 5,     // generic film
        10 => 9,    // DCI-P3, which Android shows with a D65 white: display_p3
        11 => 10,   // Adobe RGB
        _ => return None,
    };
    let tf = match transfer {
        0 | 2 if range == 3 => Transfer::Named(10), // ext_srgb
        0 | 2 => Transfer::Named(9),                // srgb
        1 => Transfer::Named(5),                    // ext_linear
        3 => Transfer::Named(9),                    // SMPTE 170M video: srgb
        4 => Transfer::Named(2),                    // gamma22
        5 => Transfer::Power(26_000),               // gamma 2.6
        6 => Transfer::Named(3),                    // gamma28
        7 => Transfer::Named(11),                   // st2084_pq
        8 => Transfer::Named(13),                   // hlg
        _ => return None,
    };
    Some((primaries, tf))
}

/// The YCbCr matrix and range of an Android dataspace. An unspecified matrix
/// is BT.709 for HD sizes and BT.601 below, as decoders assume.
pub(super) fn ycbcr(dataspace: u32, height: u32) -> (u32, u32) {
    let coefficients = match dataspace >> 16 & 0x3f {
        0 if height < 720 => BT601,
        2..=5 => BT601,
        6 => BT2020,
        7 => 7, // bt2020_cl
        _ => BT709,
    };
    let range = if dataspace >> 27 & 7 == 1 {
        FULL
    } else {
        LIMITED
    };
    (coefficients, range)
}

/// YCbCr formats: two-plane NV12 and P010, three-plane YV12.
pub(super) fn is_ycbcr(fourcc: u32) -> bool {
    [*b"NV12", *b"P010", *b"YV12"]
        .iter()
        .any(|code| fourcc == u32::from_le_bytes(*code))
}

/// A description that names no colour space: an unspecified dataspace
/// without HDR metadata, which only carries a YCbCr matrix. The surface
/// then gets none, and the compositor shows it as sRGB.
pub(super) fn unspecified(d: &Description) -> bool {
    d.dataspace >> 16 & 0x7ff == 0 && d.mastering.is_none() && d.light.is_none()
}

fn value<T: Into<u32>>(v: WEnum<T>) -> u32 {
    match v {
        WEnum::Value(v) => v.into(),
        WEnum::Unknown(v) => v,
    }
}

impl Colour {
    pub(super) fn bind(
        globals: &wayland_client::globals::GlobalList,
        qh: &QueueHandle<App>,
    ) -> Self {
        Self {
            manager: globals.bind(qh, 1..=2, ()).ok(),
            representation: globals.bind(qh, 1..=1, ()).ok(),
            ..Self::default()
        }
    }

    /// The layer stream capabilities colour adds.
    pub(super) fn capabilities(&self) -> u32 {
        let described = self.manager_done
            && self.features.contains(&PARAMETRIC)
            && self.intents.contains(&PERCEPTUAL);
        let ycbcr = described
            && self.representation_done
            && [BT601, BT709, BT2020]
                .iter()
                .all(|c| self.pairs.contains(&(*c, LIMITED)));
        (if described {
            wire::COLOR_DESCRIPTIONS
        } else {
            0
        }) | if ycbcr { wire::YCBCR } else { 0 }
    }

    /// Whether the compositor takes this matrix and range.
    pub(super) fn takes(&self, pair: (u32, u32)) -> bool {
        self.representation.is_some() && self.pairs.contains(&pair)
    }

    /// Ask for a description; None when the compositor cannot take it.
    pub(super) fn create(
        &self,
        qh: &QueueHandle<App>,
        d: &Description,
    ) -> Option<WpImageDescriptionV1> {
        let manager = self.manager.as_ref()?;
        let (primaries, tf) = parametric(d.dataspace)?;
        let tf_supported = match tf {
            Transfer::Named(t) => self.tfs.contains(&t),
            Transfer::Power(_) => self.features.contains(&SET_TF_POWER),
        };
        if !self.primaries.contains(&primaries) || !tf_supported {
            return None;
        }
        let creator = manager.create_parametric_creator(qh, ());
        creator.set_primaries_named(primaries.try_into().ok()?);
        match tf {
            Transfer::Named(t) => creator.set_tf_named(t.try_into().ok()?),
            Transfer::Power(e) => creator.set_tf_power(e),
        }
        if let Some((p, min, max)) = d.mastering
            && self.features.contains(&SET_MASTERING)
        {
            if p.iter().all(|v| (0..=1_000_000).contains(v)) && p.iter().any(|v| *v != 0) {
                creator.set_mastering_display_primaries(
                    p[0], p[1], p[2], p[3], p[4], p[5], p[6], p[7],
                );
            }
            if max > 0 && u64::from(max) * 10_000 > u64::from(min) {
                creator.set_mastering_luminance(min, max);
            }
        }
        // Version 1 also bounds them by the mastering range; leave them out.
        if let Some((cll, fall)) = d.light
            && manager.version() >= 2
        {
            if cll > 0 {
                creator.set_max_cll(cll);
            }
            if fall > 0 && (cll == 0 || fall <= cll) {
                creator.set_max_fall(fall);
            }
        }
        Some(creator.create(qh, ()))
    }
}

/// A stream's description under one ID.
pub(super) struct Described {
    pub image: Option<WpImageDescriptionV1>,
    /// None while the compositor builds it.
    pub ready: Option<bool>,
    /// Unique within the stream: a view shows one description per serial.
    pub serial: u64,
    pub dataspace: u32,
}

impl Drop for Described {
    fn drop(&mut self) {
        if let Some(image) = self.image.take() {
            image.destroy();
        }
    }
}

/// The colour state a view last committed.
#[derive(Default)]
pub(super) struct ViewColour {
    management: Option<WpColorManagementSurfaceV1>,
    representation: Option<WpColorRepresentationSurfaceV1>,
    serial: u64,
    pair: Option<(u32, u32)>,
}

impl ViewColour {
    /// Set a surface's description (None for sRGB) and YCbCr matrix and range
    /// for its next commit. Both are checked when the scene is admitted.
    pub(super) fn set(
        &mut self,
        colour: &Colour,
        qh: &QueueHandle<App>,
        surface: &wl_surface::WlSurface,
        description: Option<&Described>,
        pair: Option<(u32, u32)>,
    ) {
        let serial = description.map_or(0, |d| d.serial);
        if serial != self.serial {
            match (description.and_then(|d| d.image.as_ref()), &colour.manager) {
                (Some(image), Some(manager)) => {
                    self.management
                        .get_or_insert_with(|| manager.get_surface(surface, qh, ()))
                        .set_image_description(
                            image,
                            wp_color_manager_v1::RenderIntent::Perceptual,
                        );
                }
                _ => {
                    if let Some(m) = &self.management {
                        m.unset_image_description();
                    }
                }
            }
            self.serial = serial;
        }
        if pair != self.pair {
            match (pair, &colour.representation) {
                (Some((c, r)), Some(manager)) => {
                    if let (Ok(c), Ok(r)) = (Coefficients::try_from(c), Range::try_from(r)) {
                        self.representation
                            .get_or_insert_with(|| manager.get_surface(surface, qh, ()))
                            .set_coefficients_and_range(c, r);
                    }
                }
                // Destruction unsets the matrix with the next commit, before
                // an RGB buffer could meet a YCbCr matrix.
                _ => self.clear_representation(),
            }
            self.pair = pair;
        }
    }

    /// Unset the YCbCr matrix, before the surface shows an RGB pixel.
    pub(super) fn clear_representation(&mut self) {
        if let Some(r) = self.representation.take() {
            r.destroy();
        }
        self.pair = None;
    }
}

impl Drop for ViewColour {
    fn drop(&mut self) {
        if let Some(m) = self.management.take() {
            m.destroy();
        }
        self.clear_representation();
    }
}

impl Dispatch<WpColorManagerV1, ()> for App {
    fn event(
        app: &mut Self,
        _: &WpColorManagerV1,
        event: wp_color_manager_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        use wp_color_manager_v1::Event;
        let c = &mut app.colour;
        match event {
            Event::SupportedIntent { render_intent } => {
                c.intents.insert(value(render_intent));
            }
            Event::SupportedFeature { feature } => {
                c.features.insert(value(feature));
            }
            Event::SupportedTfNamed { tf } => {
                c.tfs.insert(value(tf));
            }
            Event::SupportedPrimariesNamed { primaries } => {
                c.primaries.insert(value(primaries));
            }
            Event::Done => {
                c.manager_done = true;
                app.colour_changed();
            }
            _ => {}
        }
    }
}

impl Dispatch<WpColorRepresentationManagerV1, ()> for App {
    fn event(
        app: &mut Self,
        _: &WpColorRepresentationManagerV1,
        event: wp_color_representation_manager_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        use wp_color_representation_manager_v1::Event;
        match event {
            Event::SupportedCoefficientsAndRanges {
                coefficients,
                range,
            } => {
                app.colour.pairs.insert((value(coefficients), value(range)));
            }
            Event::Done => {
                app.colour.representation_done = true;
                app.colour_changed();
            }
            _ => {}
        }
    }
}

impl Dispatch<WpImageDescriptionV1, ()> for App {
    fn event(
        app: &mut Self,
        image: &WpImageDescriptionV1,
        event: wp_image_description_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        use wp_image_description_v1::Event;
        let ready = match event {
            Event::Ready { .. } | Event::Ready2 { .. } => true,
            Event::Failed { msg, .. } => {
                eprintln!("Droidloom: the compositor refused a colour description: {msg}");
                false
            }
            _ => return,
        };
        app.colour_described(image, ready);
    }
}

impl App {
    /// The colour globals finished announcing: offer what they take.
    fn colour_changed(&mut self) {
        let objects: Vec<_> = self.tasks.keys().copied().collect();
        for object in objects {
            self.task_work.mark(object, readiness::CONFIG);
        }
    }

    /// A description is ready or failed: its stream reads requests again.
    fn colour_described(&mut self, image: &WpImageDescriptionV1, ready: bool) {
        for (object, task) in &mut self.tasks {
            let Some(stream) = task.layers.as_mut() else {
                continue;
            };
            if let Some(d) = stream
                .descriptions
                .values_mut()
                .find(|d| d.image.as_ref() == Some(image))
            {
                d.ready = Some(ready);
                self.task_work.mark(*object, readiness::REQUESTS);
                return;
            }
        }
    }
}

wayland_client::delegate_noop!(App: ignore WpImageDescriptionCreatorParamsV1);
wayland_client::delegate_noop!(App: ignore WpColorManagementSurfaceV1);
wayland_client::delegate_noop!(App: ignore WpColorRepresentationSurfaceV1);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dataspaces_name_their_colour() {
        // V0_SRGB, BT.2020 PQ (HDR10), BT.2020 HLG, Display P3, scRGB.
        assert_eq!(parametric(0x0881_0000), Some((1, Transfer::Named(9))));
        assert_eq!(parametric(0x09c6_0000), Some((6, Transfer::Named(11))));
        assert_eq!(parametric(0x0a06_0000), Some((6, Transfer::Named(13))));
        assert_eq!(parametric(0x088a_0000), Some((9, Transfer::Named(9))));
        assert_eq!(parametric(0x1841_0000), Some((1, Transfer::Named(5))));
        assert_eq!(parametric(0x0000_0000), Some((1, Transfer::Named(9))));
        // BT.709 video (V0_BT709: SMPTE 170M, limited range) shows as sRGB.
        assert_eq!(parametric(0x10c1_0000), Some((1, Transfer::Named(9))));
        assert_eq!(
            parametric(0x0801_0000 | 5 << 22),
            Some((1, Transfer::Power(26_000)))
        );
        assert_eq!(parametric(12 << 16), None);
        assert_eq!(parametric(9 << 22), None);
    }

    #[test]
    fn video_matrices_follow_the_dataspace() {
        // V0_BT709 limited, V0_JFIF full, BT.2020 PQ limited.
        assert_eq!(ycbcr(0x10c1_0000, 1080), (BT709, LIMITED));
        assert_eq!(ycbcr(0x08c2_0000, 480), (BT601, FULL));
        assert_eq!(ycbcr(0x11c6_0000, 2160), (BT2020, LIMITED));
        assert_eq!(ycbcr(0, 480), (BT601, LIMITED));
        assert_eq!(ycbcr(0, 1080), (BT709, LIMITED));
        assert!(is_ycbcr(0x3231_564e));
        assert!(is_ycbcr(u32::from_le_bytes(*b"YV12")));
        assert!(!is_ycbcr(0x3432_5258));
    }
}
