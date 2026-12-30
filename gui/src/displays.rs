//! The screens the compositor shows, by the connector names Droidloom's
//! density file has: GPUI lists its displays without them. Reading them
//! asks the compositor on a connection of its own, off the main thread.

use std::error::Error;

use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::{
    wl_output, wl_output::WlOutput, wl_registry, wl_registry::WlRegistry,
};
use wayland_client::{Connection, Dispatch, Proxy, QueueHandle, WEnum, delegate_noop};
use wayland_protocols::xdg::xdg_output::zv1::client::{
    zxdg_output_manager_v1::ZxdgOutputManagerV1, zxdg_output_v1, zxdg_output_v1::ZxdgOutputV1,
};

/// `wl_output` says its name from this version on.
const NAMED: u32 = 4;

#[derive(Clone, Debug, PartialEq)]
pub struct Display {
    /// Its connector, as "DP-1".
    pub name: String,
    pub scale: f64,
}

/// The screens there are; none where the compositor does not name them.
pub fn displays() -> Vec<Display> {
    read().unwrap_or_else(|error| {
        eprintln!("droidloom-gui: reading the screens: {error}");
        Vec::new()
    })
}

/// `scale` in the 120ths Wayland counts scales in.
pub fn in_120ths(scale: f64) -> f64 {
    (scale * 120.0).round() / 120.0
}

/// An output, as its events describe it.
#[derive(Default)]
struct Output {
    name: Option<String>,
    factor: i32,
    mode: (i32, i32),
    logical: (i32, i32),
}

impl Output {
    /// `wl_output` rounds the scale to a whole factor. The size in logical
    /// pixels beside the mode's tells it, whichever way the output is turned.
    fn scale(&self) -> f64 {
        let long = |(width, height): (i32, i32)| f64::from(width.max(height));
        if long(self.mode) > 0.0 && long(self.logical) > 0.0 {
            in_120ths(long(self.mode) / long(self.logical))
        } else {
            f64::from(self.factor.max(1))
        }
    }
}

struct Outputs(Vec<Output>);

fn read() -> Result<Vec<Display>, Box<dyn Error>> {
    let connection = Connection::connect_to_env()?;
    let (globals, mut queue) = registry_queue_init::<Outputs>(&connection)?;
    let handle = queue.handle();
    let sizes = globals
        .bind::<ZxdgOutputManagerV1, _, _>(&handle, 1..=3, ())
        .ok();
    let mut outputs = Outputs(Vec::new());
    for global in globals.contents().clone_list() {
        if global.interface != WlOutput::interface().name || global.version < NAMED {
            continue;
        }
        let ix = outputs.0.len();
        let output: WlOutput = globals.registry().bind(global.name, NAMED, &handle, ix);
        if let Some(sizes) = &sizes {
            sizes.get_xdg_output(&output, &handle, ix);
        }
        outputs.0.push(Output::default());
    }
    queue.roundtrip(&mut outputs)?;
    Ok(outputs
        .0
        .into_iter()
        .filter_map(|output| {
            let scale = output.scale();
            Some(Display {
                name: output.name?,
                scale,
            })
        })
        .collect())
}

impl Dispatch<WlOutput, usize> for Outputs {
    fn event(
        outputs: &mut Self,
        _: &WlOutput,
        event: wl_output::Event,
        ix: &usize,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let output = &mut outputs.0[*ix];
        match event {
            wl_output::Event::Name { name } => output.name = Some(name),
            wl_output::Event::Scale { factor } => output.factor = factor,
            wl_output::Event::Mode {
                flags: WEnum::Value(flags),
                width,
                height,
                ..
            } if flags.contains(wl_output::Mode::Current) => output.mode = (width, height),
            _ => {}
        }
    }
}

impl Dispatch<ZxdgOutputV1, usize> for Outputs {
    fn event(
        outputs: &mut Self,
        _: &ZxdgOutputV1,
        event: zxdg_output_v1::Event,
        ix: &usize,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let zxdg_output_v1::Event::LogicalSize { width, height } = event {
            outputs.0[*ix].logical = (width, height);
        }
    }
}

impl Dispatch<WlRegistry, GlobalListContents> for Outputs {
    fn event(
        _: &mut Self,
        _: &WlRegistry,
        _: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

delegate_noop!(Outputs: ZxdgOutputManagerV1);

#[cfg(test)]
mod tests {
    use super::*;

    fn output(factor: i32, mode: (i32, i32), logical: (i32, i32)) -> Output {
        Output {
            name: None,
            factor,
            mode,
            logical,
        }
    }

    #[test]
    fn a_fractional_scale_comes_from_the_logical_size() {
        assert_eq!(output(2, (3840, 2160), (2194, 1234)).scale(), 1.75);
        assert_eq!(output(2, (1920, 1080), (960, 540)).scale(), 2.0);
        // Turned on its side.
        assert_eq!(output(3, (1080, 2400), (960, 432)).scale(), 2.5);
    }

    #[test]
    fn without_a_logical_size_the_whole_factor_stands() {
        assert_eq!(output(2, (1920, 1080), (0, 0)).scale(), 2.0);
        assert_eq!(output(0, (0, 0), (0, 0)).scale(), 1.0);
    }
}
