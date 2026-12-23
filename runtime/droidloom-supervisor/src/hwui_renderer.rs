//! How Android apps draw: HWUI on OpenGL or on Vulkan. Without a choice the
//! boot probe makes Vulkan the default where its requirements are met
//! (`ro.hwui.use_vulkan`). A choice is kept in a persistent property that the
//! cell's init copies to `debug.hwui.renderer` at every start, which HWUI
//! reads over the default. Each app takes it when it starts.

use std::process::Stdio;

use super::{ControlError, HwuiRenderer, diagnostics};

const CHOICE: &str = "persist.vendor.droidloom.hwui_renderer";
const OVERRIDE: &str = "debug.hwui.renderer";
const PROBED: &str = "ro.hwui.use_vulkan";

/// The choice, and whether apps starting now draw with Vulkan.
pub(super) fn read(pid: u32) -> Result<(HwuiRenderer, bool), ControlError> {
    let choice = choice_of(&in_cell(pid, &["/system/bin/getprop", CHOICE])?);
    let renderer = in_cell(pid, &["/system/bin/getprop", OVERRIDE])?;
    let probed = in_cell(pid, &["/system/bin/getprop", PROBED])?;
    Ok((choice, vulkan(&renderer, &probed)))
}

/// Keeps `choice` from now on, across restarts.
pub(super) fn set(pid: u32, choice: HwuiRenderer) -> Result<bool, ControlError> {
    in_cell(pid, &["/system/bin/setprop", CHOICE, name(choice)])?;
    // Init copies the choice when the property changes; wait for its copy.
    let wanted = match choice {
        HwuiRenderer::Automatic => "",
        HwuiRenderer::Opengl => "skiagl",
        HwuiRenderer::Vulkan => "skiavk",
    };
    let mut now = String::new();
    for _ in 0..20 {
        now = in_cell(pid, &["/system/bin/getprop", OVERRIDE])?;
        if now.trim() == wanted {
            let probed = in_cell(pid, &["/system/bin/getprop", PROBED])?;
            return Ok(vulkan(&now, &probed));
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    Err(ControlError::Invalid(format!(
        "Android's init kept {OVERRIDE} at \"{}\" for {}",
        now.trim(),
        name(choice)
    )))
}

pub(super) fn name(choice: HwuiRenderer) -> &'static str {
    match choice {
        HwuiRenderer::Automatic => "automatic",
        HwuiRenderer::Opengl => "opengl",
        HwuiRenderer::Vulkan => "vulkan",
    }
}

fn choice_of(value: &str) -> HwuiRenderer {
    match value.trim() {
        "opengl" => HwuiRenderer::Opengl,
        "vulkan" => HwuiRenderer::Vulkan,
        _ => HwuiRenderer::Automatic,
    }
}

/// HWUI's own rule: the override when set, else the Vulkan default.
fn vulkan(renderer: &str, probed: &str) -> bool {
    match renderer.trim() {
        "" => probed.trim() == "true",
        renderer => renderer == "skiavk",
    }
}

pub(super) fn in_cell(pid: u32, command: &[&str]) -> Result<String, ControlError> {
    let mut nsenter = droidloom_cpu_placement::command("timeout");
    nsenter
        .args(["--kill-after=1s", "10s", "nsenter", "--target"])
        .arg(pid.to_string())
        .args([
            "--mount", "--uts", "--ipc", "--net", "--pid", "--cgroup", "--root", "--wd", "--env",
            "--",
        ])
        .args(command);
    diagnostics::capture_with_stdin(&mut nsenter, Stdio::null())
}

#[cfg(test)]
mod tests {
    use super::{HwuiRenderer, choice_of, vulkan};

    #[test]
    fn no_choice_is_automatic() {
        assert_eq!(choice_of("\n"), HwuiRenderer::Automatic);
        assert_eq!(choice_of("automatic\n"), HwuiRenderer::Automatic);
        assert_eq!(choice_of("opengl\n"), HwuiRenderer::Opengl);
        assert_eq!(choice_of("vulkan\n"), HwuiRenderer::Vulkan);
    }

    #[test]
    fn the_override_wins_over_the_probe() {
        assert!(vulkan("\n", "true\n"));
        assert!(!vulkan("\n", "\n"));
        assert!(!vulkan("skiagl\n", "true\n"));
        assert!(vulkan("skiavk\n", "\n"));
    }
}
