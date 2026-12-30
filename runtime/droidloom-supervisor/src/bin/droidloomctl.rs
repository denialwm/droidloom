//! User-facing control client for the one warm Droidloom Android cell.

#![forbid(unsafe_code)]

use std::{
    env, fs,
    io::Write,
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt},
    path::PathBuf,
    thread,
    time::{Duration, Instant},
};

use clap::{Parser, Subcommand, ValueEnum};
use droidloom_supervisor::boot_notice::{BootNotice, notify};
use droidloom_supervisor::control::{
    ControlError, ControlRequest, ControlResponse, DEFAULT_CELL_SPEC, DEFAULT_CONTROL_SOCKET,
    HwuiRenderer, found_stopped, install_apk_with_progress, request, request_with_progress,
    validate_display_density,
};
use droidloom_window_policy::{
    LogicalSize, SessionMode, WindowPolicyPaths, WindowPolicyStore, WindowPreference,
};

#[derive(Debug, Parser)]
#[command(name = "droidloomctl", version, about)]
struct Cli {
    /// Droidloom lifecycle socket.
    #[arg(long, global = true, default_value = DEFAULT_CONTROL_SOCKET)]
    socket: PathBuf,
    /// Control only the Android cell (internal service/recovery operation).
    #[arg(long, global = true, hide = true)]
    cell: bool,
    /// Emit the complete machine-readable response.
    #[arg(long, global = true)]
    json: bool,
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Install a standalone APK, updating an existing app while retaining its data.
    /// Starts Droidloom first when it is stopped.
    Install {
        /// Host path to a standalone APK (split APK bundles are unsupported).
        apk: PathBuf,
        /// Android user identifier.
        #[arg(long, default_value_t = 0)]
        user: u32,
        /// Show the progress and the result as a desktop notification.
        #[arg(long)]
        notify: bool,
    },
    /// Write Android's whole storage to FILE, or to standard output for -.
    /// Android stops while it runs and starts again after.
    Backup {
        /// New archive file (never overwritten), or - for standard output.
        file: PathBuf,
        /// Cell specification.
        #[arg(long, default_value = DEFAULT_CELL_SPEC)]
        spec: PathBuf,
    },
    /// Replace Android's storage with a backup from FILE, or from standard
    /// input for -. Needs root. The replaced storage stays on disk beside it.
    Restore {
        /// Archive written by backup, or - for standard input.
        file: PathBuf,
        /// Cell specification.
        #[arg(long, default_value = DEFAULT_CELL_SPEC)]
        spec: PathBuf,
    },
    /// Start Android over on new, empty storage. The current storage is
    /// renamed beside it, not deleted. Google apps or microG come with the
    /// new storage when droidloom-gapps or droidloom-microg is installed.
    /// Asks for administrator rights.
    ResetData,
    /// Update a source installation.
    Update {
        /// Discard updater-owned build outputs before rebuilding.
        #[arg(long)]
        clean: bool,
        /// Build and verify without activating the result.
        #[arg(long)]
        build_only: bool,
    },
    /// Start Droidloom, including Android, native windows, and the app catalog.
    Start {
        /// Return after starting the services, without waiting for Android readiness.
        #[arg(long)]
        no_wait: bool,
        /// Window mode: desktop (default) or mobile (fill available space).
        #[arg(long, default_value = "desktop")]
        mode: SessionMode,
        /// Cell specification.
        #[arg(long, default_value = DEFAULT_CELL_SPEC)]
        spec: PathBuf,
    },
    /// Stop Droidloom and release its runtime resources.
    Stop,
    /// Restart the complete Droidloom runtime.
    Restart {
        /// Return after restarting the services, without waiting for Android readiness.
        #[arg(long)]
        no_wait: bool,
        /// Window mode; omitted preserves the current session mode.
        #[arg(long)]
        mode: Option<SessionMode>,
        /// Cell specification.
        #[arg(long, default_value = DEFAULT_CELL_SPEC)]
        spec: PathBuf,
    },
    /// Keep the cell running for the session recovery service.
    #[command(hide = true)]
    Supervise {
        /// Authorized cell specification.
        #[arg(long, default_value = DEFAULT_CELL_SPEC)]
        spec: PathBuf,
    },
    /// Report whether the cell is running.
    Status,
    /// Wait for Android boot, showing progress and a deadline without restarting it.
    Wait,
    /// Show recent Android logs, optionally filtered by an installed app's UID.
    Logs {
        /// Android package, including retained logs after its process exits.
        /// System apps share UID 1000 with system_server and the HALs, so
        /// their logs include those too.
        package: Option<String>,
        /// Number of recent logcat entries (output is also byte bounded).
        #[arg(short = 'n', long, default_value_t = 200, value_parser = clap::value_parser!(u32).range(1..=2000))]
        lines: u32,
        /// Android user whose package UID should be selected.
        #[arg(long, default_value_t = 0)]
        user: u32,
    },
    /// Show the global crash buffer and recorded exits for an optional package.
    Crashes {
        /// Select this installed package's exit history; crash traces still include all apps.
        package: Option<String>,
        /// Number of recent crash logcat entries (output is also byte bounded).
        #[arg(short = 'n', long, default_value_t = 1000, value_parser = clap::value_parser!(u32).range(1..=2000))]
        lines: u32,
    },
    /// Launch one Android application, starting Droidloom first when it is stopped.
    Launch {
        /// Android package name.
        package: String,
        /// Link to open in the app, as tg://resolve?domain=NAME.
        uri: Option<String>,
        /// Optional flattened PACKAGE/ACTIVITY component.
        #[arg(long)]
        component: Option<String>,
        /// Restart this app with initial Android task size WIDTHxHEIGHT pixels.
        #[arg(long, value_parser = droidloom_supervisor::control::parse_launch_resolution)]
        resolution: Option<String>,
        /// Android user identifier.
        #[arg(long, default_value_t = 0)]
        user: u32,
        /// Expected cell specification.
        #[arg(long, default_value = DEFAULT_CELL_SPEC)]
        spec: PathBuf,
    },
    /// List Android applications exported to the native launcher.
    Applications {
        /// Android user identifier.
        #[arg(long, default_value_t = 0)]
        user: u32,
    },
    /// Persist Android's density per unit of output scale, for its display
    /// and every window, warming the runtime if needed.
    Dpi {
        /// Android density in dots per inch at output scale 1.
        dpi: u32,
        /// Apply only to windows on this output, by its connector (DP-1),
        /// instead of changing the default.
        #[arg(long)]
        output: Option<String>,
        /// Cell specification used when the runtime is cold.
        #[arg(long, default_value = DEFAULT_CELL_SPEC)]
        spec: PathBuf,
    },
    /// List the host's GPUs, or choose the one Android renders on. An NVIDIA
    /// GPU renders through GPU forwarding, AMD and Intel natively.
    Gpu {
        /// auto (NVIDIA when present), amd, intel, nvidia, qualcomm, mali or a PCI address.
        choice: Option<droidloom_supervisor::host_gpu::GpuChoice>,
    },
    /// Show or choose whether Android's root is an ordinary user of this
    /// device. Off unless you turn it on; Android's data stays as it is.
    Isolation {
        /// on or off; it takes effect when Droidloom restarts.
        choice: Option<Switch>,
    },
    /// Show or choose whether Android apps use the contacts of this device
    /// instead of ones Android keeps. Off unless you turn it on; Android's own
    /// contacts come back when you turn it off.
    Contacts {
        /// on or off; it takes effect when Droidloom restarts.
        choice: Option<Switch>,
    },
    /// Show or choose how Android apps draw. Automatic picks Vulkan where
    /// the GPU meets its requirements; apps take a choice when they next start.
    Renderer {
        /// automatic, opengl or vulkan.
        choice: Option<Renderer>,
    },
    /// Print the ID to register this Android with Google by, when the Play
    /// Store says the device is not certified, and how to do it.
    GoogleId,
    /// Persist how size-less initial Wayland configures are resolved.
    WindowMode {
        /// Mobile work-area or fixed windowed policy.
        mode: WindowMode,
        /// Logical width required by windowed mode.
        #[arg(long)]
        width: Option<u32>,
        /// Logical height required by windowed mode.
        #[arg(long)]
        height: Option<u32>,
        /// Apply only to this Android package instead of changing the default.
        #[arg(long)]
        package: Option<String>,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, ValueEnum)]
enum Switch {
    On,
    Off,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, ValueEnum)]
enum Renderer {
    /// Vulkan where the GPU meets its requirements, else OpenGL.
    Automatic,
    /// OpenGL.
    Opengl,
    /// Vulkan.
    Vulkan,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, ValueEnum)]
enum WindowMode {
    /// Fill the standard XDG bounds or logical output extent.
    FitOutput,
    /// Use an explicit logical size, constrained by XDG bounds.
    Windowed,
}

/// The steps that worked for people whose Play Store refused the device.
const GOOGLE_REGISTRATION: &str = "
If the Play Store says the device is not certified:
1. Register the ID at https://www.google.com/android/uncertified
   Google can take from a few minutes to a few hours to accept it.
2. In Android's Settings, under Apps, clear the storage of Google Play Store and
   Google Play services.
3. Run droidloomctl restart and open the Play Store.
4. If it still refuses, run this command again. If the ID changed, register the
   new one.";

fn main() {
    if let Err(error) = run() {
        eprintln!("droidloomctl: {error}");
        std::process::exit(1);
    }
}

fn run() -> Result<(), Box<dyn std::error::Error>> {
    let cli = Cli::parse();
    if let Command::Gpu { choice } = &cli.command {
        return gpu(choice.as_ref());
    }
    if let Command::Isolation { choice } = &cli.command {
        return switch("isolation", *choice, cli.json);
    }
    if let Command::Contacts { choice } = &cli.command {
        return switch("contacts", *choice, cli.json);
    }
    if matches!(cli.command, Command::ResetData) {
        return reset_data(cli.json);
    }
    if !cli.cell && cli.socket == PathBuf::from(DEFAULT_CONTROL_SOCKET) {
        let operation = match &cli.command {
            Command::Start {
                spec,
                mode,
                no_wait,
            } if spec == &PathBuf::from(DEFAULT_CELL_SPEC) => {
                Some(("start", Some(*mode), *no_wait))
            }
            Command::Stop => Some(("stop", None, true)),
            Command::Restart {
                spec,
                mode,
                no_wait,
            } if spec == &PathBuf::from(DEFAULT_CELL_SPEC) => Some(("restart", *mode, *no_wait)),
            _ => None,
        };
        if let Some((operation, mode, no_wait)) = operation {
            let message = session_lifecycle(operation, cli.json, mode, no_wait)?;
            if cli.json {
                println!(
                    "{}",
                    serde_json::json!({"ok": true, "message": message, "state": if operation == "stop" { "stopped" } else { "running" }})
                );
            } else {
                println!("{message}");
            }
            return Ok(());
        }
        if matches!(cli.command, Command::Status) && !cli.socket.exists() {
            if cli.json {
                println!(
                    "{}",
                    serde_json::json!({"ok": true, "message": "Droidloom is stopped", "state": "stopped"})
                );
            } else {
                println!("Droidloom is stopped");
            }
            return Ok(());
        }
    }
    let mut report = |message: &str| {
        if !cli.json {
            eprintln!("{message}");
        }
    };
    if let Command::Backup { file, spec } | Command::Restore { file, spec } = &cli.command {
        return storage(&cli, file, spec, &mut report);
    }
    let window_dpi = match cli.command {
        Command::Dpi {
            dpi, output: None, ..
        } => Some(dpi),
        _ => None,
    };
    let wait_after_start = !cli.cell
        && matches!(
            cli.command,
            Command::Start { no_wait: false, .. } | Command::Restart { no_wait: false, .. }
        );
    // Only the session's own Droidloom is started for a request.
    let start_stopped = !cli.cell && cli.socket == PathBuf::from(DEFAULT_CONTROL_SOCKET);
    let mut response = if let Command::Install { apk, user, notify } = &cli.command {
        let notice = notify.then(|| InstallNotice::new(apk));
        let answer = with_android(start_stopped, cli.json, &mut || {
            install_apk_with_progress(&cli.socket, apk, *user, &mut report)
        });
        if let Some(notice) = notice {
            notice.finish(&answer);
        }
        answer?
    } else {
        let control_request = match cli.command {
            Command::Install { .. } => unreachable!("handled with its APK file descriptor"),
            Command::Backup { .. } | Command::Restore { .. } => {
                unreachable!("handled with the archive's file descriptor")
            }
            Command::Gpu { .. } | Command::Isolation { .. } | Command::Contacts { .. } | Command::ResetData => unreachable!("handled by package setup"),
            Command::Update { clean, build_only } => {
                if PathBuf::from("/usr/share/droidloom/package.json").is_file() {
                    return Err("Droidloom came as a package; your package manager updates it.".into());
                }
                let mut command = droidloom_cpu_placement::command("/usr/bin/droidloom-update");
                if clean {
                    command.arg("--clean");
                }
                if build_only {
                    command.arg("--build-only");
                }
                let status = command.status()?;
                if !status.success() {
                    return Err(format!("update failed: {status}").into());
                }
                return Ok(());
            }
            Command::Start { spec, .. } => ControlRequest::Start { spec },
            Command::Stop => ControlRequest::Stop,
            Command::Restart { spec, .. } => ControlRequest::Restart { spec },
            Command::Supervise { spec } => {
                return Ok(droidloom_supervisor::control::supervise_cell(
                    &cli.socket,
                    &spec,
                    BootNotice::current(),
                )?);
            }
            Command::Status => ControlRequest::Status,
            Command::Wait => ControlRequest::WaitReady,
            Command::Logs {
                package,
                lines,
                user,
            } => ControlRequest::Diagnostics {
                package,
                lines,
                user,
                crashes: false,
            },
            Command::Crashes { package, lines } => ControlRequest::Diagnostics {
                package,
                lines,
                user: 0,
                crashes: true,
            },
            Command::Launch {
                package,
                uri,
                component,
                resolution,
                user,
                spec,
            } => ControlRequest::Launch {
                spec,
                package,
                component,
                resolution,
                uri,
                user,
            },
            Command::Applications { user } => ControlRequest::ListApplications { user },
            // The presenter's alone: Android's display keeps its density.
            Command::Dpi {
                dpi,
                output: Some(output),
                ..
            } => {
                validate_display_density(dpi)?;
                let file = own_density_file()?;
                set_dpi_per_scale(&file, Some(&output), dpi)?;
                if cli.json {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&serde_json::json!({
                            "ok": true,
                            "output": output,
                            "dpi_per_scale": dpi,
                        }))?
                    );
                } else {
                    println!(
                        "windows on {output} get {dpi} dpi per unit of output scale ({})",
                        file.display()
                    );
                }
                return Ok(());
            }
            Command::Dpi {
                dpi,
                output: None,
                spec,
            } => ControlRequest::SetDpi { spec, dpi },
            Command::GoogleId => ControlRequest::GoogleId,
            Command::Renderer { choice: None } => ControlRequest::Renderer,
            Command::Renderer {
                choice: Some(choice),
            } => ControlRequest::SetRenderer {
                renderer: match choice {
                    Renderer::Automatic => HwuiRenderer::Automatic,
                    Renderer::Opengl => HwuiRenderer::Opengl,
                    Renderer::Vulkan => HwuiRenderer::Vulkan,
                },
            },
            Command::WindowMode {
                mode,
                width,
                height,
                package,
            } => {
                let preference = match (mode, width, height) {
                    (WindowMode::FitOutput, None, None) => WindowPreference::fit_output(),
                    (WindowMode::Windowed, Some(width), Some(height)) => {
                        WindowPreference::windowed(LogicalSize::new(width, height)?)
                    }
                    (WindowMode::FitOutput, _, _) => {
                        return Err("fit-output mode does not accept --width or --height".into());
                    }
                    (WindowMode::Windowed, _, _) => {
                        return Err("windowed mode requires both --width and --height".into());
                    }
                };
                let paths = WindowPolicyPaths::from_environment(
                    env::var_os("XDG_CONFIG_HOME"),
                    env::var_os("XDG_STATE_HOME"),
                    env::var_os("HOME"),
                )?;
                let mut store = WindowPolicyStore::load(paths)?;
                store.set_preference(package.as_deref(), preference)?;
                if cli.json {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&serde_json::json!({
                            "ok": true,
                            "mode": match mode {
                                WindowMode::FitOutput => "fit_output",
                                WindowMode::Windowed => "windowed",
                            },
                            "width": width,
                            "height": height,
                            "package": package,
                        }))?
                    );
                } else if let Some(package) = package {
                    println!("set persistent Droidloom window policy for {package}");
                } else {
                    println!("set persistent default Droidloom window policy");
                }
                return Ok(());
            }
        };
        if cli.cell {
            // The session's start shows the boot notice; recovery closes it.
            let notice = matches!(control_request, ControlRequest::Start { .. })
                .then(BootNotice::starting);
            let response = request(&cli.socket, &control_request);
            if let Some(notice) = notice {
                match &response {
                    Ok(response) if response.ok => {}
                    Ok(response) => notice.failed(&response.message),
                    Err(error) => notice.failed(&error.to_string()),
                }
            }
            response?
        } else {
            let launch = matches!(&control_request, ControlRequest::Launch { spec, .. }
                if spec == &PathBuf::from(DEFAULT_CELL_SPEC));
            with_android(start_stopped && launch, cli.json, &mut || {
                request_with_progress(&cli.socket, &control_request, &mut report)
            })?
        }
    };
    if response.ok && wait_after_start {
        response = request_with_progress(&cli.socket, &ControlRequest::WaitReady, &mut report)?;
    }
    if response.ok
        && let Some(dpi) = window_dpi
    {
        let file = own_density_file()?;
        set_dpi_per_scale(&file, None, dpi)?;
        response.message = format!(
            "{}; Android's display and windows get {dpi} dpi per unit of output scale ({})",
            response.message,
            file.display()
        );
    }
    if cli.json {
        println!("{}", serde_json::to_string_pretty(&response)?);
    } else if response.ok {
        if let Some(diagnostics) = &response.diagnostics {
            print!("{diagnostics}");
            if !diagnostics.ends_with('\n') {
                println!();
            }
        } else {
            println!("{}", response.message);
        }
        if response.google_id.is_some() {
            println!("{GOOGLE_REGISTRATION}");
        }
        if let Some(launch) = &response.launch
            && !launch.is_empty()
        {
            println!("{launch}");
        }
        if let Some(applications) = &response.applications {
            for application in applications {
                println!("{}\t{}", application.name, application.component);
            }
        }
    }
    if response.ok {
        Ok(())
    } else {
        Err(response.message.into())
    }
}

/// The archive travels as a descriptor this client opened, so droidloomd
/// writes or reads only what the caller may. Standard output carries the
/// archive for `backup -`, so every message goes to standard error.
fn storage(
    cli: &Cli,
    path: &std::path::Path,
    spec: &std::path::Path,
    report: &mut dyn FnMut(&str),
) -> Result<(), Box<dyn std::error::Error>> {
    use std::io::IsTerminal;
    use std::os::fd::AsFd;
    let restore = matches!(cli.command, Command::Restore { .. });
    let stream = path == std::path::Path::new("-");
    let file = match (restore, stream) {
        (false, true) => {
            if std::io::stdout().is_terminal() {
                return Err("refusing to write the backup to a terminal".into());
            }
            fs::File::from(std::io::stdout().as_fd().try_clone_to_owned()?)
        }
        (true, true) => fs::File::from(std::io::stdin().as_fd().try_clone_to_owned()?),
        (false, false) => fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path)
            .map_err(|error| format!("create {}: {error}", path.display()))?,
        (true, false) => {
            fs::File::open(path).map_err(|error| format!("open {}: {error}", path.display()))?
        }
    };
    let request = if restore {
        ControlRequest::Restore { spec: spec.into() }
    } else {
        ControlRequest::Backup { spec: spec.into() }
    };
    let response =
        droidloom_supervisor::control::storage_with_progress(&cli.socket, &request, &file, report)?;
    if cli.json {
        eprintln!("{}", serde_json::to_string_pretty(&response)?);
    } else if response.ok {
        eprintln!("{}", response.message);
    }
    if response.ok {
        Ok(())
    } else {
        Err(response.message.into())
    }
}

/// The presenter's density file, as `droidloom-wayland` finds it.
fn density_file(
    config_home: Option<std::ffi::OsString>,
    home: Option<std::ffi::OsString>,
) -> Option<PathBuf> {
    config_home
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .or_else(|| {
            home.map(PathBuf::from)
                .filter(|path| path.is_absolute())
                .map(|home| home.join(".config"))
        })
        .map(|config| config.join("droidloom/density-v1.json"))
}

/// The density file of the user running this.
fn own_density_file() -> Result<PathBuf, &'static str> {
    density_file(env::var_os("XDG_CONFIG_HOME"), env::var_os("HOME"))
        .ok_or("neither XDG_CONFIG_HOME nor HOME is an absolute path")
}

/// Every window is laid out at the density the presenter gives it, which
/// overrides Android's display density, so `dpi` sets the presenter's
/// density for every screen too, per unit of output scale. A size set for
/// one screen (`outputs`) stays, and `output` sets that one alone. The
/// presenter watches the file.
fn set_dpi_per_scale(
    file: &std::path::Path,
    output: Option<&str>,
    dpi: u32,
) -> Result<(), Box<dyn std::error::Error>> {
    let mut densities = match fs::read(file) {
        Ok(bytes) => serde_json::from_slice::<serde_json::Value>(&bytes)
            .ok()
            .filter(serde_json::Value::is_object)
            .ok_or_else(|| format!("{} is not a JSON object; fix or remove it", file.display()))?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => serde_json::json!({}),
        Err(error) => return Err(format!("read {}: {error}", file.display()).into()),
    };
    match output {
        None => densities["dpiPerScale"] = serde_json::json!(dpi),
        Some(output) => {
            if !densities["outputs"].is_object() {
                densities["outputs"] = serde_json::json!({});
            }
            densities["outputs"][output] = serde_json::json!(dpi);
        }
    }
    if let Some(folder) = file.parent() {
        fs::create_dir_all(folder)?;
    }
    let temporary = file.with_extension("tmp");
    fs::write(&temporary, serde_json::to_vec_pretty(&densities)?)?;
    fs::rename(&temporary, file)?;
    Ok(())
}

/// GPU choice is package setup's: it rewrites the root-owned configuration.
fn gpu(choice: Option<&droidloom_supervisor::host_gpu::GpuChoice>) -> Result<(), Box<dyn std::error::Error>> {
    if !PathBuf::from("/usr/share/droidloom/package.json").is_file() {
        return Err("choosing the GPU needs the installed package; a source installation reads \"gpu\" from /etc/droidloom/cell.json at droidloomctl update".into());
    }
    let mut command = droidloom_cpu_placement::command("/usr/lib/droidloom/droidloom-package-helper");
    command.arg("gpu");
    if let Some(choice) = choice {
        command.arg(choice.to_string());
    }
    if !command.status()?.success() {
        return Err("the GPU choice was not changed".into());
    }
    Ok(())
}

/// Package setup's as well. The helper says what went wrong, and its exit code
/// is pkexec's where the administrator's rights were not given.
fn switch(name: &str, choice: Option<Switch>, json: bool) -> Result<(), Box<dyn std::error::Error>> {
    if !PathBuf::from("/usr/share/droidloom/package.json").is_file() {
        return Err(format!("droidloomctl {name} needs the installed package; a source installation reads \"isolated_root\" and \"host_contacts\" from /etc/droidloom/cell.json").into());
    }
    let mut command = droidloom_cpu_placement::command("/usr/lib/droidloom/droidloom-package-helper");
    command.arg(name);
    match choice {
        Some(Switch::On) => command.arg("on"),
        Some(Switch::Off) => command.arg("off"),
        None if json => command.arg("--json"),
        None => &mut command,
    };
    let status = command.status()?;
    if !status.success() {
        std::process::exit(status.code().unwrap_or(1));
    }
    Ok(())
}

/// The package helper stops Droidloom and resets the storage as root; a
/// Droidloom that was running starts again on the new storage.
fn reset_data(json: bool) -> Result<(), Box<dyn std::error::Error>> {
    if !PathBuf::from("/usr/share/droidloom/package.json").is_file() {
        return Err("reset-data needs the installed package".into());
    }
    let running = droidloom_cpu_placement::command("systemctl")
        .args(["--user", "is-active", "--quiet", "droidloom.service"])
        .status()?
        .success();
    let status = droidloom_cpu_placement::command("/usr/lib/droidloom/droidloom-package-helper")
        .arg("reset-data")
        .status()?;
    if !status.success() {
        return Err("Android's storage was not reset".into());
    }
    if running {
        println!("{}", session_lifecycle("start", json, None, false)?);
    } else {
        println!("Start Android on it with: droidloomctl start");
    }
    Ok(())
}

/// Says before Android starts that the disk with its data is almost full.
fn warn_low_storage() {
    let spec = fs::read(DEFAULT_CELL_SPEC)
        .ok()
        .and_then(|spec| serde_json::from_slice::<droidloom_supervisor::CellSpec>(&spec).ok());
    if let Some(shortage) =
        spec.and_then(|spec| droidloom_supervisor::host_storage::shortage(&spec.data_dir))
    {
        eprintln!("Warning: {shortage}.");
    }
}

/// Sends a request. With `start`, a stopped Droidloom starts first, as
/// `droidloomctl start` does it, and the request goes out again.
fn with_android(
    start: bool,
    json: bool,
    send: &mut dyn FnMut() -> Result<ControlResponse, ControlError>,
) -> Result<ControlResponse, Box<dyn std::error::Error>> {
    let answer = send();
    if !start || !found_stopped(&answer) {
        return Ok(answer?);
    }
    // Requests at the same time join one systemd start job.
    session_lifecycle("start", json, None, false)?;
    Ok(send()?)
}

/// The notification of an APK opened on the desktop.
struct InstallNotice {
    id: u32,
    file: String,
}

impl InstallNotice {
    fn new(apk: &std::path::Path) -> Self {
        let file = apk.file_name().unwrap_or(apk.as_os_str());
        let file = file.to_string_lossy().into_owned();
        let body = "Android starts first if it is not running.";
        let id = notify(0, &format!("Installing {file}"), body, 0).unwrap_or(0);
        Self { id, file }
    }

    fn finish(self, answer: &Result<ControlResponse, Box<dyn std::error::Error>>) {
        let failure = match answer {
            Ok(response) if response.ok => None,
            Ok(response) => Some(response.message.clone()),
            Err(error) => Some(error.to_string()),
        };
        let (summary, body, timeout) = match &failure {
            None => (format!("Installed {}", self.file), "", 10_000),
            Some(reason) => (
                format!("Could not install {}", self.file),
                reason.lines().next().unwrap_or_default(),
                0,
            ),
        };
        let _ = notify(self.id, &summary, body, timeout);
    }
}

/// The user units a start may find failed or at their start limit.
const USER_UNITS: [&str; 6] = [
    "droidloom.service",
    "droidloom-applications.service",
    "droidloom-recovery.service",
    "droidloom-gpu.service",
    "droidloom-audio.service",
    "droidloom-devices.service",
];

/// The middle of a failed start's message: the main unit's last log lines
/// since `since` (Unix seconds), so it names its reason, then the words that
/// lead to journalctl.
fn failure_lines(since: u64) -> String {
    let none = String::from("; see");
    let Ok(output) = droidloom_cpu_placement::command("journalctl")
        .args(["--user", "-u", "droidloom.service", "-o", "cat", "-n", "12", "--no-pager"])
        .arg(format!("--since=@{since}"))
        .output()
    else {
        return none;
    };
    let text = String::from_utf8_lossy(&output.stdout);
    let lines: Vec<_> = text.lines().filter(|line| !line.trim().is_empty()).collect();
    if lines.is_empty() {
        return none;
    }
    format!(":\n  {}\nMore in", lines.join("\n  "))
}

/// Starts, stops or restarts the session's Droidloom; what to tell the user.
fn session_lifecycle(
    operation: &str,
    json: bool,
    requested_mode: Option<SessionMode>,
    no_wait: bool,
) -> Result<&'static str, Box<dyn std::error::Error>> {
    if operation != "stop" && PathBuf::from("/usr/share/droidloom/package.json").is_file() {
        let status =
            droidloom_cpu_placement::command("/usr/lib/droidloom/droidloom-package-helper")
                .arg("prepare")
                .status()?;
        if !status.success() {
            return Err("Droidloom setup did not complete; the runtime was not started".into());
        }
        let status = droidloom_cpu_placement::command("systemctl")
            .args(["--user", "daemon-reload"])
            .status()?;
        if !status.success() {
            return Err("could not reload the installed Droidloom user service".into());
        }
    }
    if operation != "stop" {
        warn_low_storage();
    }
    let mut operation = operation;
    if operation != "stop"
        && env::var_os("WAYLAND_DISPLAY").is_none()
        && env::var_os("XDG_SESSION_TYPE").is_some_and(|session| session == "x11")
    {
        return Err("this desktop session uses X11, and Android's windows need Wayland; log out and choose a Wayland session at the login screen".into());
    }
    if operation != "stop" {
        let runtime =
            PathBuf::from(env::var_os("XDG_RUNTIME_DIR").ok_or("XDG_RUNTIME_DIR is missing")?);
        if !runtime.is_absolute() {
            return Err("XDG_RUNTIME_DIR must be absolute".into());
        }
        let directory = runtime.join("droidloom");
        match fs::DirBuilder::new().mode(0o700).create(&directory) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error.into()),
        }
        let metadata = fs::symlink_metadata(&directory)?;
        if !metadata.is_dir() || metadata.uid() != fs::metadata(&runtime)?.uid() {
            return Err("Droidloom runtime directory must be a session-owned directory".into());
        }
        // Older clients created this directory with the default 0755 mode.
        // Keep the presenter's private-socket directory invariant on every start.
        fs::set_permissions(&directory, fs::Permissions::from_mode(0o700))?;
        let path = directory.join("session.env");
        let previous = match fs::read_to_string(&path) {
            Ok(value) => value
                .trim()
                .strip_prefix("DROIDLOOM_MODE=")
                .ok_or("invalid session mode file")?
                .parse::<SessionMode>()?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => SessionMode::Desktop,
            Err(error) => return Err(error.into()),
        };
        let mode = requested_mode.unwrap_or(previous);
        // A start with a different mode must actually change the running service.
        if operation == "start"
            && mode != previous
            && droidloom_cpu_placement::command("systemctl")
                .args(["--user", "is-active", "--quiet", "droidloom.service"])
                .status()?
                .success()
        {
            operation = "restart";
        }
        let temporary = directory.join(format!(".session-{}.env", std::process::id()));
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&temporary)?;
        writeln!(file, "DROIDLOOM_MODE={mode}")?;
        file.sync_all()?;
        fs::rename(&temporary, path)?;
    }
    // Import the caller's live session without requiring a logout after install.
    if operation != "stop" {
        let variables: Vec<_> = ["WAYLAND_DISPLAY", "DISPLAY", "XDG_CURRENT_DESKTOP"]
            .into_iter()
            .filter(|name| env::var_os(name).is_some())
            .collect();
        if !variables.is_empty() {
            let status = droidloom_cpu_placement::command("systemctl")
                .args(["--user", "import-environment"])
                .args(variables)
                .status()?;
            if !status.success() {
                return Err("could not import the graphical session environment".into());
            }
        }
    }
    if operation != "stop" {
        // A start asked for by the user is a fresh try: a failed unit, or one
        // whose earlier failures hit systemd's start limit, would refuse it.
        let _ = droidloom_cpu_placement::command("systemctl")
            .args(["--user", "reset-failed"])
            .args(USER_UNITS)
            .stderr(std::process::Stdio::null())
            .status();
    }
    if !json {
        eprintln!("Waiting for Droidloom services to {operation} (up to 160 seconds)...");
    }
    let since = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |time| time.as_secs());
    let mut child = droidloom_cpu_placement::command("systemctl")
        .args(["--user", operation, "droidloom.service"])
        .spawn()?;
    let started = Instant::now();
    let mut next_update = Duration::from_secs(10);
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if started.elapsed() >= Duration::from_secs(160) {
            let _ = child.kill();
            let _ = child.wait();
            return Err(format!("Droidloom services did not {operation} within 160 seconds. The systemd job may still be running. Check the logs with:\n  journalctl --user -b -u droidloom.service -n 100 --no-pager\n  journalctl -b -u droidloomd.service -n 200 --no-pager").into());
        }
        if started.elapsed() >= next_update {
            if !json {
                eprintln!(
                    "Waiting for Droidloom services to {operation} ({} seconds elapsed; {} seconds remaining)...",
                    started.elapsed().as_secs(),
                    160 - started.elapsed().as_secs()
                );
            }
            next_update += Duration::from_secs(10);
        }
        thread::sleep(Duration::from_millis(100));
    };
    if !status.success() {
        return Err(format!(
            "{operation} failed{} journalctl --user -u droidloom.service",
            failure_lines(since)
        )
        .into());
    }
    let message = if operation == "stop" {
        "Droidloom is stopped"
    } else if no_wait {
        "Droidloom services are running; Android readiness has not been checked. Use `droidloomctl wait` to follow boot progress."
    } else {
        let response = request_with_progress(
            &PathBuf::from(DEFAULT_CONTROL_SOCKET),
            &ControlRequest::WaitReady,
            &mut |message| {
                if !json {
                    eprintln!("{message}");
                }
            },
        )?;
        if !response.ok {
            return Err(response.message.into());
        }
        "Droidloom is running; Android is ready"
    };
    Ok(message)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn density_file_follows_xdg_config_home_then_home() {
        assert_eq!(
            density_file(Some("/x".into()), Some("/h".into())),
            Some(PathBuf::from("/x/droidloom/density-v1.json"))
        );
        assert_eq!(
            density_file(Some("relative".into()), Some("/h".into())),
            Some(PathBuf::from("/h/.config/droidloom/density-v1.json"))
        );
        assert_eq!(density_file(None, Some("relative".into())), None);
    }

    #[test]
    fn dpi_takes_an_output() {
        let parsed = Cli::try_parse_from(["droidloomctl", "dpi", "140", "--output", "DSI-1"]);
        assert!(matches!(
            parsed.unwrap().command,
            Command::Dpi { dpi: 140, output: Some(output), .. } if output == "DSI-1"
        ));
    }

    #[test]
    fn dpi_creates_the_file_and_keeps_screens_of_their_own() {
        let folder = env::temp_dir().join(format!("droidloomctl-density-{}", std::process::id()));
        let _ = fs::remove_dir_all(&folder);
        let file = folder.join("droidloom/density-v1.json");

        set_dpi_per_scale(&file, None, 176).unwrap();
        let written: serde_json::Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
        assert_eq!(written, serde_json::json!({"dpiPerScale": 176}));

        fs::write(&file, r#"{"dpiPerScale": 230, "outputs": {"DP-1": 200}}"#).unwrap();
        set_dpi_per_scale(&file, None, 160).unwrap();
        let written: serde_json::Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
        assert_eq!(
            written,
            serde_json::json!({"dpiPerScale": 160, "outputs": {"DP-1": 200}})
        );

        set_dpi_per_scale(&file, Some("DSI-1"), 140).unwrap();
        let written: serde_json::Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
        assert_eq!(
            written,
            serde_json::json!({"dpiPerScale": 160, "outputs": {"DP-1": 200, "DSI-1": 140}})
        );

        fs::write(&file, "not json").unwrap();
        assert!(set_dpi_per_scale(&file, None, 160).is_err());
        assert!(set_dpi_per_scale(&file, Some("DSI-1"), 140).is_err());
        assert_eq!(fs::read(&file).unwrap(), b"not json");

        fs::remove_dir_all(&folder).unwrap();
    }
}
