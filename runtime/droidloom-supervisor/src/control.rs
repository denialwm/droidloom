//! Local lifecycle protocol shared by `droidloomd` and `droidloomctl`.
//!
//! The daemon owns the privileged Android cell. Its public socket may be
//! connectable by local users, but Linux `SO_PEERCRED` binds every mutating
//! request to root or to the exact host UID named by the cell specification.

#![deny(unsafe_op_in_unsafe_fn)]

use std::fs;
use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::thread;
use std::time::{Duration, Instant};

use droidloom_denial_ipc::identity::{self, AndroidIds, PeerCredentials, aid};
use droidloom_task_control::framework as framework_wire;
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::CellSpec;
use crate::development::{DevelopmentCell, recover_development_cell, start_development_cell};

#[path = "diagnostics.rs"]
mod diagnostics;

#[path = "apk.rs"]
mod apk;

#[path = "framework_control.rs"]
mod framework_control;
pub use framework_control::subscribe_applications;
use framework_control::{framework_request, launch_in_cell, set_dpi_in_cell, write_pending};

#[path = "app_list.rs"]
mod app_list;

#[path = "control_progress.rs"]
mod progress;

#[path = "lifecycle_wait.rs"]
mod lifecycle_wait;
pub use lifecycle_wait::Shutdown;
use lifecycle_wait::WaitSources;

#[path = "cell_watch.rs"]
mod cell_watch;
pub use cell_watch::supervise_cell;

#[path = "media_scan.rs"]
mod media_scan;

#[path = "host_lock.rs"]
mod host_lock;

#[path = "fprintd_relay.rs"]
mod fprintd_relay;
#[path = "keymint_relay.rs"]
mod keymint_relay;
#[path = "power_relay.rs"]
mod power_relay;
#[path = "wake_alarms.rs"]
mod wake_alarms;

#[path = "credential_prompt.rs"]
mod credential_prompt;

#[path = "ui_mode.rs"]
mod ui_mode;

#[path = "time_zone.rs"]
mod time_zone;

#[path = "cpu_floor.rs"]
mod cpu_floor;

#[path = "games_driver.rs"]
mod games_driver;

#[path = "google_registration.rs"]
mod google_registration;
#[path = "hwui_renderer.rs"]
mod hwui_renderer;

#[path = "keep_running.rs"]
mod keep_running;

use progress::{LOG_HINT, Reporter};

/// Default root-owned lifecycle socket.
pub const DEFAULT_CONTROL_SOCKET: &str = "/run/droidloom/control.sock";
/// Default package-installed cell specification.
pub const DEFAULT_CELL_SPEC: &str = "/etc/droidloom/cell.json";
/// Root-owned directory from which non-root users may select specifications.
pub const DEFAULT_SPEC_DIRECTORY: &str = "/etc/droidloom";
/// Default small namespace-entry executable.
pub const DEFAULT_SUPERVISOR: &str = "/usr/bin/droidloom-supervisor";

const MAX_MESSAGE_BYTES: u64 = 64 * 1024;
const MAX_RESPONSE_BYTES: u64 = 8 * 1024 * 1024;
const MAX_SPEC_BYTES: u64 = 1024 * 1024;
const CLIENT_TIMEOUT: Duration = Duration::from_secs(2);
const ANDROID_READY_TIMEOUT: Duration = Duration::from_secs(120);
/// How long a booted Android may still unlock its user before it counts as
/// ready. One with a credential Droidloom did not set stays locked for good.
const USER_UNLOCK_TIMEOUT: Duration = Duration::from_secs(20);
const USER_LOCKED: &str = "Android boot completed; waiting for Android to unlock its user";
const MIN_ICON_SIZE: u32 = 16;
const MAX_ICON_SIZE: u32 = 512;
const MAX_APPLICATIONS: usize = 1024;
const ANDROID_PER_USER_UID_RANGE: u32 = 100_000;
/// Paired direct framework launch/catalog transport.
pub const FRAMEWORK_CONTROL_ABI: &str = framework_wire::BUILD_ABI;

/// One control request. The externally tagged encoding is stable and easy to
/// inspect in traces without a bespoke binary parser.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "command", rename_all = "snake_case", deny_unknown_fields)]
pub enum ControlRequest {
    /// Delegate a direct, read-only framework catalog event subscription.
    WatchApplications,
    /// Render a bounded batch of launcher PNGs without starting ART processes.
    ApplicationIcons {
        /// Exact launcher components (at most 32).
        components: Vec<String>,
        /// Android user (currently zero).
        user: u32,
        /// Square PNG extent.
        size: u32,
    },
    /// Install a standalone APK supplied as a file descriptor on this connection.
    Install {
        /// Android user identifier.
        user: u32,
    },
    /// Write the cell's whole storage to the file descriptor supplied on this
    /// connection. Android stops while it runs and starts again after.
    Backup {
        /// Cell specification whose storage is written.
        spec: PathBuf,
    },
    /// Replace the cell's storage with the archive read from the file
    /// descriptor supplied on this connection. Root only.
    Restore {
        /// Cell specification whose storage is replaced.
        spec: PathBuf,
    },
    /// Start the cell if it is not already running.
    Start {
        /// Cell specification to validate and activate.
        spec: PathBuf,
    },
    /// Stop the current cell. Already-stopped is success.
    Stop,
    /// Stop and start the specified cell.
    Restart {
        /// Cell specification to validate and activate.
        spec: PathBuf,
    },
    /// Report daemon and cell state.
    Status,
    /// Wait for Android boot and Droidloom's input/task services to be ready.
    WaitReady,
    /// Read bounded Android logs or a crash report from the caller's cell.
    Diagnostics {
        /// Optional installed package; filters logs or selects exit history.
        package: Option<String>,
        /// Android user for package log UID lookup.
        user: u32,
        /// Maximum recent logcat entries (1 through 2000).
        lines: u32,
        /// Include the global crash buffer and recorded process exit reasons.
        crashes: bool,
    },
    /// Launch one Android package in the boot-managed cell.
    Launch {
        /// Expected boot-managed cell specification.
        spec: PathBuf,
        /// Android package name.
        package: String,
        /// Optional flattened `PACKAGE/ACTIVITY` component.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        component: Option<String>,
        /// Initial Android task extent as WIDTHxHEIGHT pixels; restarts this app.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        resolution: Option<String>,
        /// A link to open in the package, in place of its launcher activity.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        uri: Option<String>,
        /// Android user identifier.
        user: u32,
    },
    /// List enabled Android MAIN/LAUNCHER activities.
    ListApplications {
        /// Android user identifier.
        user: u32,
    },
    /// Render one exact launcher's adaptive icon as PNG.
    ApplicationIcon {
        /// Flattened `PACKAGE/ACTIVITY` component.
        component: String,
        /// Android user identifier.
        user: u32,
        /// Square output extent in pixels.
        size: u32,
    },
    /// Report cheap runtime figures without spawning anything in the cell.
    Stats,
    /// Give one package's threads the CPU floor Denial asks for the window
    /// they draw.
    CpuFloor {
        /// Android package name.
        package: String,
        /// Android user identifier.
        user: u32,
        /// Linux utilization floor, 0 to 1024; zero for none.
        utilization: u32,
    },
    /// Name one package's busy threads, and hand over cycle counters of
    /// those the caller does not hold yet, for Denial to count a game's
    /// frames by. The counters follow the JSON response as descriptors.
    ContentCounters {
        /// Android package name.
        package: String,
        /// Android user identifier.
        user: u32,
        /// Threads whose counters the caller already holds.
        #[serde(default)]
        known: Vec<u32>,
    },
    /// Give threads that `content_counters` named the CPU floor and ceiling
    /// Denial asks for each, or, with `clear`, take every one back.
    ThreadFloors {
        /// Android package name.
        package: String,
        /// Android user identifier.
        user: u32,
        /// (thread, Linux utilization floor and ceiling, 0 to 1024).
        #[serde(default)]
        floors: Vec<(u32, u32, u32)>,
        /// Take every thread floor back first.
        #[serde(default)]
        clear: bool,
    },
    /// Read one installed package's version and storage.
    ApplicationDetails {
        /// Android package name.
        package: String,
        /// Android user identifier.
        user: u32,
    },
    /// Act on one installed package.
    ApplicationAction {
        /// Android package name.
        package: String,
        /// Android user identifier.
        user: u32,
        /// What to do.
        action: ApplicationAction,
    },
    /// Read the density of Android's built-in display, while it runs.
    Display,
    /// Persist the density of Android's single built-in display.
    SetDpi {
        /// Cell specification used when the runtime is cold.
        spec: PathBuf,
        /// Android density in dots per inch.
        dpi: u32,
    },
    /// Turn Android's night mode on or off, to follow the host's theme.
    SetNightMode {
        /// Dark when true, light otherwise.
        night: bool,
    },
    /// Sync the host's sRGB accent color (`0xRRGGBB`) into Android's Material You palette.
    SetAccentColor {
        /// 24-bit sRGB color (`0x000000..=0xFFFFFF`).
        srgb: u32,
    },
    /// Read the OpenGL driver games start with.
    GamesDriver,
    /// Keep an OpenGL driver for games; each takes it when it next starts.
    SetGamesDriver {
        /// The driver.
        driver: GlDriver,
    },
    /// Read how apps draw.
    Renderer,
    /// Keep how apps draw; each takes it when it next starts.
    SetRenderer {
        /// The choice.
        renderer: HwuiRenderer,
    },
    /// Read the ID Google registers this Android by.
    GoogleId,
}

/// An OpenGL driver for Android apps.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GlDriver {
    /// ANGLE, over the Vulkan driver.
    Angle,
    /// Mesa's own OpenGL driver.
    Mesa,
}

/// How Android apps draw (HWUI).
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HwuiRenderer {
    /// Vulkan where the boot probe finds its requirements met, else OpenGL.
    Automatic,
    /// OpenGL.
    Opengl,
    /// Vulkan.
    Vulkan,
}

/// How apps draw: the choice and what it gives apps starting now.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct RendererState {
    /// The choice.
    pub choice: HwuiRenderer,
    /// Apps starting now draw with Vulkan, else with OpenGL.
    pub vulkan: bool,
}

/// Coarse lifecycle state exposed to users and session integration.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CellState {
    /// No cell is owned by the daemon.
    Stopped,
    /// The namespace owner is alive. Android services may still be booting.
    Running,
}

/// One enabled Android launcher activity exposed to the host application menu.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AndroidApplication {
    /// Localized Android label.
    pub name: String,
    /// Owning Android package.
    pub package: String,
    /// Exact flattened launcher component.
    pub component: String,
    /// Stable version/resource identity used to cache its rendered icon.
    pub icon_key: String,
    /// The URI schemes of links it opens, as Android declares them.
    #[serde(default)]
    pub schemes: Vec<String>,
}

/// What `ApplicationAction` does to a package.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApplicationAction {
    /// Stop all of its processes, as Android's Force stop does.
    Stop,
    /// Remove it. System packages cannot be removed.
    Uninstall,
    /// Delete its cache.
    ClearCache,
    /// Delete all of its data, as if newly installed.
    ClearData,
    /// Open Android's own settings screen for it.
    Settings,
    /// Let it run in the background, as Android's "Optimized".
    AllowBackground,
    /// Keep it from running in the background, as Android's "Restricted".
    RestrictBackground,
    /// Keep its task running while a compositor other than Denial hides its
    /// window, as Hyprland does on a hidden workspace. Droidloom keeps this
    /// on the host, not in Android.
    KeepRunning,
    /// Stop its task while its window is hidden, as by default.
    StopWhenHidden,
}

impl ApplicationAction {
    fn wire(self) -> &'static str {
        match self {
            Self::Stop => "stop",
            Self::Uninstall => "uninstall",
            Self::ClearCache => "clear_cache",
            Self::ClearData => "clear_data",
            Self::Settings => "settings",
            Self::AllowBackground => "allow_background",
            Self::RestrictBackground => "restrict_background",
            Self::KeepRunning => "keep_running",
            Self::StopWhenHidden => "stop_when_hidden",
        }
    }
}

/// Cheap figures about the running cell.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CellStats {
    /// Droidloom's framework endpoints answer: apps can be opened.
    pub ready: bool,
    /// Time since the cell started.
    pub uptime_ms: u64,
    /// Memory charged to the cell's control group, without the file cache.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_bytes: Option<u64>,
    /// Processor time used by the cell's control group since it started.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu_usec: Option<u64>,
    /// Android's release version, such as "17".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub android_version: Option<String>,
    /// Time from the cell's start until apps could be opened.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ready_ms: Option<u64>,
    /// Memory swapped out of the cell.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub swap_bytes: Option<u64>,
    /// Processes in the cell's control group, droidloomd left out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub processes: Option<u32>,
    /// Their threads.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub threads: Option<u32>,
    /// The processes Android runs for apps.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app_processes: Option<u32>,
    /// The model Android reports to apps.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// The device name Android shows, as on Bluetooth.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device_name: Option<String>,
}

/// The density of Android's built-in display.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DisplayDensity {
    /// What Android draws at now, in dots per inch.
    pub dpi: u32,
    /// What it started with, before any change.
    pub initial_dpi: u32,
}

/// One installed Android package.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ApplicationDetails {
    /// Localized Android label.
    pub name: String,
    /// Android package name.
    pub package: String,
    /// The version name the package declares.
    pub version: String,
    /// Part of the system image: it can be stopped and cleared, not removed.
    pub system: bool,
    /// First install, in milliseconds since the epoch.
    pub installed_ms: i64,
    /// Last update, in milliseconds since the epoch.
    pub updated_ms: i64,
    /// Bytes of code.
    pub app_bytes: u64,
    /// Bytes of data, without the cache.
    pub data_bytes: u64,
    /// Bytes of cache.
    pub cache_bytes: u64,
    /// It may run in the background.
    pub background: bool,
    /// Android keeps it running in the background; it cannot be restricted.
    pub background_fixed: bool,
    /// Its task keeps running while its window is hidden, as droidloomd
    /// keeps it on the host; Android does not say.
    #[serde(default)]
    pub keep_running: bool,
    /// The store that installed it, as Android records it (`com.android.vending`,
    /// `com.aurora.store`...); none for the system image, adb or an APK opened
    /// in the package installer.
    #[serde(default)]
    pub installer: Option<String>,
}

/// A package's busy threads, as the host numbers them, and the cycle
/// counters a `content_counters` response hands over: for each thread, how
/// many descriptors follow, in this order.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct ContentThreads {
    /// The busy threads, busiest first.
    pub busy: Vec<u32>,
    /// (thread, descriptors that follow for it).
    pub counters: Vec<(u32, u32)>,
}

/// One bounded control response.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ControlResponse {
    /// Whether the requested operation completed successfully.
    pub ok: bool,
    /// Cell state after the operation.
    pub state: CellState,
    /// Human-readable result or error.
    pub message: String,
    /// Exact host PID owned by the daemon when running.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_pid: Option<u32>,
    /// Successful task-launcher output, when applicable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub launch: Option<String>,
    /// Enabled MAIN/LAUNCHER activities, when requested.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub applications: Option<Vec<AndroidApplication>>,
    /// Base64-encoded PNG for one exact launcher component, when requested.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub application_icon: Option<String>,
    /// Component-to-base64 PNG batch, when requested.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub application_icons: Option<std::collections::BTreeMap<String, String>>,
    /// Android log snapshot or crash report, when requested.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diagnostics: Option<String>,
    /// Runtime figures, when requested.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stats: Option<CellStats>,
    /// A package's busy threads and the counters that follow, when
    /// requested.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content: Option<ContentThreads>,
    /// One package's details, when requested.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub application: Option<ApplicationDetails>,
    /// The display's density, when requested.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display: Option<DisplayDensity>,
    /// The OpenGL driver games start with.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub games_driver: Option<GlDriver>,
    /// How apps draw.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub renderer: Option<RendererState>,
    /// The ID Google registers this Android by.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub google_id: Option<String>,
}

impl ControlResponse {
    /// A successful response; a cell runs when its owner has a PID.
    fn new(host_pid: Option<u32>, message: impl Into<String>) -> Self {
        Self {
            ok: true,
            state: if host_pid.is_some() {
                CellState::Running
            } else {
                CellState::Stopped
            },
            message: message.into(),
            host_pid,
            launch: None,
            applications: None,
            application_icon: None,
            application_icons: None,
            diagnostics: None,
            stats: None,
            content: None,
            application: None,
            display: None,
            games_driver: None,
            renderer: None,
            google_id: None,
        }
    }
}

/// Daemon filesystem and executable configuration.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DaemonConfig {
    /// Unix lifecycle socket.
    pub socket: PathBuf,
    /// Executable exposing `development-enter`.
    pub supervisor: PathBuf,
    /// Root-owned specification directory available to non-root clients.
    pub spec_directory: PathBuf,
}

/// Control transport or daemon failure.
#[derive(Debug, Error)]
pub enum ControlError {
    /// Filesystem, socket, or process operation failed.
    #[error("{context}: {source}")]
    Io {
        /// Operation being attempted.
        context: String,
        /// Underlying failure.
        source: io::Error,
    },
    /// JSON protocol data was malformed or incompatible.
    #[error("invalid lifecycle protocol message: {0}")]
    Protocol(#[from] serde_json::Error),
    /// A bounded local contract was violated.
    #[error("{0}")]
    Invalid(String),
}

struct ActiveCell {
    spec_path: PathBuf,
    spec: CellSpec,
    cell: DevelopmentCell,
    ready_init: std::cell::Cell<Option<u32>>,
    started: Instant,
    /// Tells `MediaProvider` about host changes in the shared folders.
    _media: Option<media_scan::MediaWatch>,
    /// Tells Android's keyguard whether the host session is locked.
    _host_lock: Option<host_lock::Watch>,
    _fprintd_relay: Option<host_lock::Watch>,
    /// Relays KeyMint CBOR frames to the host TEE proxy when present.
    _keymint_relay: Option<host_lock::Watch>,
    /// Arms Android's wake alarms.
    _wake_alarms: Option<host_lock::Watch>,
    /// Gives the floors of Android's power HAL with Denial's.
    _power_relay: Option<host_lock::Watch>,
    /// Answers Android's credential prompts with the host's screen lock.
    _credential_prompts: Option<host_lock::Watch>,
    /// Answers log requests while the daemon waits for Android.
    _diagnostics: Option<host_lock::Watch>,
    /// Keeps Android's time zone on the host's.
    _time_zone: Option<time_zone::TimeZoneWatch>,
}
impl ActiveCell {
    fn ready_init(&self, progress: &Reporter) -> Result<u32, ControlError> {
        if let Some(pid) = self.ready_init.get() {
            return Ok(pid);
        }
        let pid = wait_for_android_init(&self.spec, self.cell.host_pid(), progress)?;
        self.ready_init.set(Some(pid));
        Ok(pid)
    }

    /// Android's processes are killed, so what it still holds back is written
    /// first, and the storage is on the disk before the stop is over: a host
    /// that loses power right after finds it complete.
    fn stop(&mut self) -> Result<(), ControlError> {
        if let Some(init) = self.ready_init.get()
            && let Err(error) = write_pending(init)
        {
            eprintln!("droidloomd: stopping Android without its last package changes: {error}");
        }
        self.cell.stop().map_err(development_error)?;
        fs::File::open(&self.spec.data_dir)
            .and_then(|storage| {
                // SAFETY: the descriptor stays open for the call.
                match unsafe { libc::syncfs(storage.as_raw_fd()) } {
                    0 => Ok(()),
                    _ => Err(io::Error::last_os_error()),
                }
            })
            .map_err(|source| io_error("write Android's storage to the disk", source))
    }
}

struct Daemon {
    config: DaemonConfig,
    active: Option<ActiveCell>,
    last_exit: Option<String>,
    /// Android stopped on a lost app list. It starts again only on other
    /// storage, or after a restart of droidloomd.
    app_list_lost: bool,
    progress: Reporter,
    /// CPU floors by package and Android user.
    floors: std::collections::HashMap<(String, u32), PackageFloors>,
}

/// What droidloomd knows of one package's game threads. Their floors are in
/// `cpu_floor`'s table, with the package floor and the power HAL's.
#[derive(Default)]
struct PackageFloors {
    /// Threads with a floor of their own from Denial.
    threads: std::collections::HashSet<u32>,
    /// The threads `content_counters` named busy last: the only ones that
    /// take a thread floor.
    busy: std::collections::HashSet<u32>,
    /// Each thread's runtime when `content_counters` last looked.
    runtimes: Option<(Instant, std::collections::HashMap<u32, u64>)>,
}

/// A thread busy for this share of the time gets a counter.
const CONTENT_BUSY: f64 = 0.03;
/// Threads counted at most for one package.
const CONTENT_THREADS: usize = 16;

impl Daemon {
    fn new(config: DaemonConfig) -> Self {
        Self {
            config,
            active: None,
            last_exit: None,
            app_list_lost: false,
            progress: Reporter::default(),
            floors: std::collections::HashMap::new(),
        }
    }

    fn poll(&mut self) -> Result<(), ControlError> {
        let Some(active) = self.active.as_mut() else {
            return Ok(());
        };
        match active.cell.try_wait().map_err(development_error) {
            Ok(Some(status)) => {
                self.last_exit = Some(format!("Android cell exited with {status}"));
                self.active = None;
            }
            Ok(None) => {}
            Err(error) => {
                self.last_exit = Some(format!("Android cell teardown failed: {error}"));
                self.active = None;
                return Err(error);
            }
        }
        Ok(())
    }

    fn handle(
        &mut self,
        peer_uid: u32,
        request: ControlRequest,
        file: Option<fs::File>,
    ) -> ControlResponse {
        if let Err(error) = self.poll() {
            return self.failure(error.to_string());
        }
        let result = match request {
            ControlRequest::WatchApplications => Err(ControlError::Invalid(
                "subscription requires descriptor transport".into(),
            )),
            ControlRequest::ApplicationIcons {
                components,
                user,
                size,
            } => self.application_icons(peer_uid, &components, user, size),
            ControlRequest::Install { user } => self.install(peer_uid, user, file),
            ControlRequest::Backup { spec } => self.storage(peer_uid, &spec, file, false),
            ControlRequest::Restore { spec } => self.storage(peer_uid, &spec, file, true),
            ControlRequest::Start { spec } => self.start(peer_uid, &spec),
            ControlRequest::Stop => self.stop(peer_uid),
            ControlRequest::Restart { spec } => self.restart(peer_uid, &spec),
            ControlRequest::Status => self.status(peer_uid),
            ControlRequest::WaitReady => {
                self.require_active_cell(peer_uid, None)
                    .and_then(|active| {
                        // Explicit readiness requests recheck a possible system_server restart.
                        active.ready_init.set(None);
                        active.ready_init(&self.progress)?;
                        Ok(self.success("Droidloom is running; Android is ready"))
                    })
                    .or_else(|error| self.stop_without_app_list(error))
            }
            ControlRequest::Diagnostics {
                package,
                user,
                lines,
                crashes,
            } => self.diagnostics(peer_uid, package.as_deref(), user, lines, crashes),
            ControlRequest::Launch {
                spec,
                package,
                component,
                resolution,
                uri,
                user,
            } => self.launch(
                peer_uid,
                &spec,
                &package,
                component.as_deref(),
                resolution.as_deref(),
                uri.as_deref(),
                user,
            ),
            ControlRequest::ListApplications { user } => self.list_applications(peer_uid, user),
            ControlRequest::ApplicationIcon {
                component,
                user,
                size,
            } => self.application_icon(peer_uid, &component, user, size),
            ControlRequest::Display => self.display(peer_uid),
            ControlRequest::SetDpi { spec, dpi } => self.set_dpi(peer_uid, &spec, dpi),
            ControlRequest::SetNightMode { night } => self.set_night_mode(peer_uid, night),
            ControlRequest::SetAccentColor { srgb } => self.set_accent_color(peer_uid, srgb),
            ControlRequest::GamesDriver => self.games_driver(peer_uid),
            ControlRequest::SetGamesDriver { driver } => self.set_games_driver(peer_uid, driver),
            ControlRequest::Renderer => self.renderer(peer_uid),
            ControlRequest::SetRenderer { renderer } => self.set_renderer(peer_uid, renderer),
            ControlRequest::GoogleId => self.google_id(peer_uid),
            ControlRequest::Stats => self.stats(peer_uid),
            ControlRequest::CpuFloor {
                package,
                user,
                utilization,
            } => self.cpu_floor(peer_uid, &package, user, utilization),
            ControlRequest::ContentCounters { .. } => Err(ControlError::Invalid(
                "content counters require descriptor transport".into(),
            )),
            ControlRequest::ThreadFloors {
                package,
                user,
                floors,
                clear,
            } => self.thread_floors(peer_uid, &package, user, &floors, clear),
            ControlRequest::ApplicationDetails { package, user } => {
                self.application_details(peer_uid, &package, user)
            }
            ControlRequest::ApplicationAction {
                package,
                user,
                action,
            } => self.application_action(peer_uid, &package, user, action),
        };
        result.unwrap_or_else(|error| self.failure(error.to_string()))
    }

    fn start(&mut self, peer_uid: u32, spec_path: &Path) -> Result<ControlResponse, ControlError> {
        let spec = load_authorized_spec(peer_uid, spec_path, &self.config.spec_directory)?;
        if let Some(active) = &self.active {
            if active.spec == spec {
                return Ok(self.success(format!("cell {} is already running", spec.id())));
            }
            return Err(ControlError::Invalid(format!(
                "cell {} is already running from {}",
                active.spec.id(),
                active.spec_path.display()
            )));
        }

        if self.app_list_lost
            && let Some(reason) = app_list::lost(&spec.data_dir)
        {
            return Err(ControlError::Invalid(reason));
        }
        self.app_list_lost = false;
        recover_development_cell(&spec).map_err(development_error)?;
        app_list::clear(&spec.data_dir)
            .map_err(|source| io_error("clear the last start's app list report", source))?;
        if let Some(folder) = app_list::set_aside(&spec.data_dir) {
            eprintln!(
                "droidloomd: apps or data Android did not recognize are kept in {}",
                folder.display()
            );
        }
        // The relays and the user's services ask for them.
        spec.android_ids()
            .publish()
            .map_err(|source| io_error("publish the numbers of Android's users", source))?;
        let keymint_relay = keymint_relay::start(&spec);
        let wake_alarms = wake_alarms::start(&spec);
        let cell = start_development_cell(spec_path, &spec, &self.config.supervisor)
            .map_err(development_error)?;
        let diagnostics = diagnostics::serve(&spec, cell.host_pid(), &self.config.socket);
        self.active = Some(ActiveCell {
            spec_path: spec_path.to_owned(),
            spec: spec.clone(),
            cell,
            ready_init: std::cell::Cell::new(None),
            started: Instant::now(),
            _media: media_scan::start(&spec, spec_path, &self.config.supervisor),
            _host_lock: host_lock::start(&spec),
            _fprintd_relay: fprintd_relay::start(&spec),
            _keymint_relay: keymint_relay,
            _wake_alarms: wake_alarms,
            _power_relay: power_relay::start(&spec),
            _credential_prompts: credential_prompt::start(&spec),
            _diagnostics: diagnostics,
            _time_zone: time_zone::start(&spec),
        });
        self.last_exit = None;
        Ok(self.success(format!("started cell {}", spec.id())))
    }

    fn stop(&mut self, peer_uid: u32) -> Result<ControlResponse, ControlError> {
        let Some(active) = self.active.as_ref() else {
            return Ok(self.success("cell is already stopped"));
        };
        authorize_uid(peer_uid, active.spec.host_uid)?;
        let mut active = self.active.take().expect("active cell was just checked");
        active.stop()?;
        self.last_exit = None;
        Ok(self.success(format!("stopped cell {}", active.spec.id())))
    }

    /// Android's core process ends its boot again and again on a lost app
    /// list, so the cell stops. Any other `error` stays as it is.
    fn stop_without_app_list(
        &mut self,
        error: ControlError,
    ) -> Result<ControlResponse, ControlError> {
        let lost = self
            .active
            .as_ref()
            .is_some_and(|active| app_list::lost(&active.spec.data_dir).is_some());
        if lost && let Some(mut active) = self.active.take() {
            self.app_list_lost = true;
            self.last_exit = Some(error.to_string());
            active.stop()?;
        }
        Err(error)
    }

    fn restart(
        &mut self,
        peer_uid: u32,
        spec_path: &Path,
    ) -> Result<ControlResponse, ControlError> {
        load_authorized_spec(peer_uid, spec_path, &self.config.spec_directory)?;
        if self.active.is_some() {
            self.stop(peer_uid)?;
        }
        self.start(peer_uid, spec_path)
    }

    /// A backup or restore runs on stopped storage, so it stops the cell
    /// first and starts it again once done, whatever the outcome.
    fn storage(
        &mut self,
        peer_uid: u32,
        spec_path: &Path,
        file: Option<fs::File>,
        restore: bool,
    ) -> Result<ControlResponse, ControlError> {
        let spec = load_authorized_spec(peer_uid, spec_path, &self.config.spec_directory)?;
        let job = if restore { "restore" } else { "backup" };
        if restore && peer_uid != 0 {
            return Err(ControlError::Invalid(
                "only root may restore Android storage".into(),
            ));
        }
        let file = file.ok_or_else(|| {
            ControlError::Invalid(format!(
                "{job} requires a file descriptor; update both droidloomctl and droidloomd"
            ))
        })?;
        let was_running = match &self.active {
            Some(active) if active.spec == spec => true,
            Some(active) => {
                return Err(ControlError::Invalid(format!(
                    "cell {} is running from {}",
                    active.spec.id(),
                    active.spec_path.display()
                )));
            }
            None => false,
        };
        if was_running {
            self.progress.report("Stopping Android...");
            self.stop(peer_uid)?;
        }
        self.progress.report(if restore {
            "Android is stopped. Unpacking and checking the backup..."
        } else {
            "Android is stopped. Writing the backup..."
        });
        let result = self.run_storage_job(spec_path, file, restore);
        if !was_running || self.progress.shutting_down() {
            return result.map(|message| self.success(message));
        }
        self.progress.report("Starting Android again...");
        match (result, self.start(peer_uid, spec_path)) {
            // A restore's warning about another release stays on its own line.
            (Ok(message), Ok(_)) => Ok(self.success(match message.split_once('\n') {
                Some((done, warning)) => format!("{done}; Android started again\n{warning}"),
                None => format!("{message}; Android started again"),
            })),
            (Err(error), Ok(_)) => Err(ControlError::Invalid(format!(
                "{job} failed: {error}; Android started again on the storage it had"
            ))),
            (Ok(message), Err(error)) => Err(ControlError::Invalid(format!(
                "{message}, but Android did not start again: {error}"
            ))),
            (Err(error), Err(start)) => Err(ControlError::Invalid(format!(
                "{job} failed: {error}; Android did not start again: {start}"
            ))),
        }
    }

    fn run_storage_job(
        &self,
        spec_path: &Path,
        file: fs::File,
        restore: bool,
    ) -> Result<String, ControlError> {
        use std::os::unix::process::CommandExt;
        use std::process::Stdio;
        // droidloomd runs on the little cores; hashing and compressing the
        // whole storage gets every CPU.
        let mut command = droidloom_cpu_placement::command(&self.config.supervisor);
        command
            .arg(if restore {
                "storage-restore"
            } else {
                "storage-backup"
            })
            .arg("--spec")
            .arg(spec_path)
            .stderr(Stdio::inherit())
            // One group, so a cancelled job takes its tar and zstd with it.
            .process_group(0);
        if restore {
            command.stdin(file).stdout(Stdio::piped());
        } else {
            command.stdin(Stdio::null()).stdout(file);
        }
        let mut child = command
            .spawn()
            .map_err(|source| io_error("start the storage job", source))?;
        // The archive's end reaches the reader only once no copy stays open here.
        drop(command);
        let pid = libc::pid_t::try_from(child.id()).expect("child PIDs fit pid_t");
        let status = loop {
            if let Some(status) = child
                .try_wait()
                .map_err(|source| io_error("wait for the storage job", source))?
            {
                break status;
            }
            if let Err(error) = self.progress.check_cancelled() {
                // SAFETY: kill only signals the job's own process group.
                unsafe { libc::kill(-pid, libc::SIGKILL) };
                let _ = child.wait();
                return Err(io_error("storage job cancelled", error));
            }
            thread::sleep(Duration::from_millis(200));
        };
        let mut output = String::new();
        if let Some(mut stdout) = child.stdout.take() {
            stdout
                .read_to_string(&mut output)
                .map_err(|source| io_error("read the storage job's result", source))?;
        }
        if !status.success() {
            return Err(ControlError::Invalid(format!(
                "the storage job failed ({status}); the reason is in the droidloomd journal"
            )));
        }
        let output = output.trim();
        Ok(if output.is_empty() {
            "backup written".to_owned()
        } else {
            output.to_owned()
        })
    }

    fn status(&self, peer_uid: u32) -> Result<ControlResponse, ControlError> {
        if let Some(active) = &self.active {
            authorize_uid(peer_uid, active.spec.host_uid)?;
            let (_, phase) = android_boot_snapshot(&active.spec)?;
            Ok(self.success(format!(
                "cell {} is running from {}; {}",
                active.spec.id(),
                active.spec_path.display(),
                phase.map_or_else(
                    || "Android is ready".to_owned(),
                    |phase| format!("Android boot phase: {phase}")
                )
            )))
        } else {
            Ok(self.success(self.last_exit.as_deref().unwrap_or("cell is stopped")))
        }
    }

    fn launch(
        &mut self,
        peer_uid: u32,
        spec_path: &Path,
        package: &str,
        component: Option<&str>,
        resolution: Option<&str>,
        uri: Option<&str>,
        user: u32,
    ) -> Result<ControlResponse, ControlError> {
        validate_package(package)?;
        if let Some(resolution) = resolution {
            parse_launch_resolution(resolution)?;
        }
        if let Some(component) = component {
            validate_component(component)?;
            if component
                .split_once('/')
                .is_none_or(|(owner, _)| owner != package)
            {
                return Err(ControlError::Invalid(format!(
                    "launcher component {component} does not belong to package {package}"
                )));
            }
        }
        if let Some(uri) = uri {
            validate_link(uri)?;
        }
        validate_android_user(user)?;
        let active = self.require_active_cell(peer_uid, Some(spec_path))?;
        let started = Instant::now();
        let init_pid = active.ready_init(&self.progress)?;
        let ready_us = started.elapsed().as_micros();
        self.progress
            .report("Android is ready. Launching the application (up to 120 seconds)...");
        let output = launch_in_cell(
            init_pid,
            package,
            component,
            resolution,
            uri,
            user,
            &self.progress,
        )?;
        eprintln!(
            "droidloom-launch-host-timing package={package} user={user} ready_us={ready_us} total_us={}",
            started.elapsed().as_micros(),
        );
        Ok(ControlResponse {
            ok: true,
            state: CellState::Running,
            message: format!("launched {package}"),
            host_pid: Some(active.cell.host_pid()),
            launch: Some(output),
            applications: None,
            application_icon: None,
            application_icons: None,
            diagnostics: None,
            stats: None,
            content: None,
            application: None,
            display: None,
            games_driver: None,
            renderer: None,
            google_id: None,
        })
    }

    fn list_applications(&self, peer_uid: u32, user: u32) -> Result<ControlResponse, ControlError> {
        validate_android_user(user)?;
        let active = self.require_active_cell(peer_uid, None)?;
        self.progress
            .report("Android is ready. Reading the application list (up to 115 seconds)...");
        let init = active.ready_init(&self.progress)?;
        let output = framework_request(
            init,
            framework_wire::CATALOG,
            &self.progress,
            &serde_json::json!({"user":user}),
        )?;
        let applications: Vec<AndroidApplication> =
            serde_json::from_str(&output).map_err(|error| {
                ControlError::Invalid(format!(
                    "Android application catalog returned invalid JSON: {error}"
                ))
            })?;
        validate_application_catalog(&applications)?;
        Ok(ControlResponse {
            ok: true,
            state: CellState::Running,
            message: format!("listed {} Android applications", applications.len()),
            host_pid: Some(active.cell.host_pid()),
            launch: None,
            applications: Some(applications),
            application_icon: None,
            application_icons: None,
            diagnostics: None,
            stats: None,
            content: None,
            application: None,
            display: None,
            games_driver: None,
            renderer: None,
            google_id: None,
        })
    }

    fn install(
        &self,
        peer_uid: u32,
        user: u32,
        file: Option<fs::File>,
    ) -> Result<ControlResponse, ControlError> {
        validate_android_user(user)?;
        let active = self.require_active_cell(peer_uid, None)?;
        let file = file.ok_or_else(|| {
            ControlError::Invalid(
                "install requires an APK file descriptor; update both droidloomctl and droidloomd"
                    .into(),
            )
        })?;
        apk::validate(&file)?;
        let pid = active.ready_init(&self.progress)?;
        self.progress
            .report("Android is ready. Installing the APK (up to 115 seconds)...");
        apk::install(pid, user, file)?;
        Ok(self.success(
            "APK installed successfully; the application catalog will refresh automatically",
        ))
    }

    fn application_icon(
        &self,
        peer_uid: u32,
        component: &str,
        user: u32,
        size: u32,
    ) -> Result<ControlResponse, ControlError> {
        validate_component(component)?;
        validate_android_user(user)?;
        if !(MIN_ICON_SIZE..=MAX_ICON_SIZE).contains(&size) {
            return Err(ControlError::Invalid(format!(
                "application icon size must be between {MIN_ICON_SIZE} and {MAX_ICON_SIZE} pixels"
            )));
        }
        let active = self.require_active_cell(peer_uid, None)?;
        self.progress
            .report("Android is ready. Loading the application icon (up to 115 seconds)...");
        let init = active.ready_init(&self.progress)?;
        let output = framework_request(
            init,
            framework_wire::ICONS,
            &self.progress,
            &serde_json::json!({"user":user,"components":[component],"size":size}),
        )?;
        let icons: std::collections::BTreeMap<String, String> = serde_json::from_str(&output)?;
        let icon = icons
            .get(component)
            .ok_or_else(|| ControlError::Invalid("launcher icon unavailable".into()))?
            .clone();
        if icon.is_empty() || icon.len() as u64 > MAX_RESPONSE_BYTES / 2 {
            return Err(ControlError::Invalid(
                "Android application icon output has an invalid size".into(),
            ));
        }
        Ok(ControlResponse {
            ok: true,
            state: CellState::Running,
            message: format!("rendered Android application icon for {component}"),
            host_pid: Some(active.cell.host_pid()),
            launch: None,
            applications: None,
            application_icon: Some(icon),
            application_icons: None,
            diagnostics: None,
            stats: None,
            content: None,
            application: None,
            display: None,
            games_driver: None,
            renderer: None,
            google_id: None,
        })
    }

    fn application_icons(
        &self,
        peer_uid: u32,
        components: &[String],
        user: u32,
        size: u32,
    ) -> Result<ControlResponse, ControlError> {
        if user != 0
            || components.is_empty()
            || components.len() > 32
            || !(MIN_ICON_SIZE..=MAX_ICON_SIZE).contains(&size)
        {
            return Err(ControlError::Invalid(
                "invalid icon batch scope or size".into(),
            ));
        }
        for component in components {
            validate_component(component)?;
        }
        let active = self.require_active_cell(peer_uid, None)?;
        let init = active.ready_init(&self.progress)?;
        let result = framework_request(
            init,
            framework_wire::ICONS,
            &self.progress,
            &serde_json::json!({"user":user,"components":components,"size":size}),
        )?;
        let icons: std::collections::BTreeMap<String, String> = serde_json::from_str(&result)?;
        if icons.iter().any(|(name, png)| {
            !components.contains(name) || png.is_empty() || png.len() > 2 * 1024 * 1024
        }) {
            return Err(ControlError::Invalid(
                "framework returned invalid icon batch".into(),
            ));
        }
        let mut response = self.success("rendered Android launcher icon batch");
        response.application_icons = Some(icons);
        Ok(response)
    }

    fn watch_applications(&self, peer_uid: u32) -> Result<UnixStream, ControlError> {
        let active = self.require_active_cell(peer_uid, None)?;
        let init = match active.ready_init.get() {
            Some(pid) => pid,
            None => android_init_pid(&active.spec)?
                .ok_or_else(|| ControlError::Invalid("Android init unavailable".into()))?,
        };
        framework_control::connect(init, "catalog-events")
    }

    fn stats(&self, peer_uid: u32) -> Result<ControlResponse, ControlError> {
        let Some(active) = &self.active else {
            return Ok(self.success(self.last_exit.as_deref().unwrap_or("cell is stopped")));
        };
        authorize_uid(peer_uid, active.spec.host_uid)?;
        let init = match active.ready_init.get() {
            Some(pid) => Some(pid),
            None => android_init_pid(&active.spec)?,
        };
        let mut response = self.success(format!("cell {} is running", active.spec.id()));
        response.stats = Some(cell_stats(active.cell.host_pid(), init, active.started));
        Ok(response)
    }

    fn floor_init(&self, peer_uid: u32) -> Result<u32, ControlError> {
        let active = self.require_active_cell(peer_uid, None)?;
        match active.ready_init.get() {
            Some(pid) => Some(pid),
            None => android_init_pid(&active.spec)?,
        }
        .ok_or_else(|| ControlError::Invalid("Android is not running".into()))
    }

    fn cpu_floor(
        &mut self,
        peer_uid: u32,
        package: &str,
        user: u32,
        utilization: u32,
    ) -> Result<ControlResponse, ControlError> {
        validate_package(package)?;
        validate_android_user(user)?;
        if utilization > cpu_floor::UTIL_MAX {
            return Err(ControlError::Invalid("utilization exceeds 1024".into()));
        }
        let init = self.floor_init(peer_uid)?;
        let tids = cpu_floor::package_threads(init, package, user)
            .map_err(|source| io_error("find a package's threads", source))?;
        let mut threads = 0;
        for tid in tids {
            // A thread that exited meanwhile, or a realtime one, keeps what
            // its owner chose.
            if cpu_floor::ask(tid, cpu_floor::Asker::Package, utilization).unwrap_or(false) {
                threads += 1;
            }
        }
        Ok(self.success(format!(
            "{package}: CPU floor {utilization} on {threads} threads"
        )))
    }

    /// Names `package`'s busy threads and opens cycle counters of those
    /// not in `known`.
    fn content_counters(
        &mut self,
        peer_uid: u32,
        package: &str,
        user: u32,
        known: &[u32],
    ) -> Result<(ControlResponse, Vec<std::os::fd::OwnedFd>), ControlError> {
        validate_package(package)?;
        validate_android_user(user)?;
        let init = self.floor_init(peer_uid)?;
        let now = Instant::now();
        let runtimes: std::collections::HashMap<u32, u64> =
            cpu_floor::package_threads(init, package, user)
                .map_err(|source| io_error("find a package's threads", source))?
                .into_iter()
                .filter_map(|tid| Some((tid, cpu_floor::runtime(tid)?)))
                .collect();
        let floors = self.floors.entry((package.to_owned(), user)).or_default();
        // Threads seen for the first time may carry a floor their creator
        // handed down.
        let new = runtimes.keys().copied().filter(|tid| {
            floors
                .runtimes
                .as_ref()
                .is_none_or(|(_, before)| !before.contains_key(tid))
        });
        let released = cpu_floor::release_unasked(new);
        if released > 0 {
            eprintln!("droidloomd: took back {released} inherited CPU floors of {package}");
        }
        let mut busy: Vec<(u32, f64)> = Vec::new();
        if let Some((at, before)) = &floors.runtimes {
            let span = now.duration_since(*at).as_nanos().max(1) as f64;
            busy = runtimes
                .iter()
                .filter_map(|(tid, ran)| {
                    let share = ran.saturating_sub(*before.get(tid)?) as f64 / span;
                    (share >= CONTENT_BUSY).then_some((*tid, share))
                })
                .collect();
            busy.sort_unstable_by(|a, b| b.1.total_cmp(&a.1));
            busy.truncate(CONTENT_THREADS);
        }
        floors.runtimes = Some((now, runtimes));
        floors.busy = busy.iter().map(|(tid, _)| *tid).collect();
        // A thread no longer busy gives its own floor back.
        let busy_now = &floors.busy;
        floors.threads.retain(|tid| {
            let keep = busy_now.contains(tid);
            if !keep {
                let _ = cpu_floor::ask(*tid, cpu_floor::Asker::Content, 0);
            }
            keep
        });
        let pmus = cpu_floor::core_pmus();
        let mut content = ContentThreads::default();
        let mut descriptors = Vec::new();
        for (tid, _) in &busy {
            content.busy.push(*tid);
            if known.contains(tid) {
                continue;
            }
            match cpu_floor::cycle_counters(*tid, &pmus) {
                Ok(counters) => {
                    content.counters.push((*tid, counters.len() as u32));
                    descriptors.extend(counters);
                }
                Err(error) => {
                    eprintln!("droidloomd: no cycle counter for {package} thread {tid}: {error}");
                }
            }
        }
        let mut response = self.success(format!(
            "{package}: {} busy threads, {} new counters",
            content.busy.len(),
            descriptors.len()
        ));
        response.content = Some(content);
        Ok((response, descriptors))
    }

    fn thread_floors(
        &mut self,
        peer_uid: u32,
        package: &str,
        user: u32,
        requested: &[(u32, u32, u32)],
        clear: bool,
    ) -> Result<ControlResponse, ControlError> {
        validate_package(package)?;
        validate_android_user(user)?;
        self.require_active_cell(peer_uid, None)?;
        if requested
            .iter()
            .any(|(_, floor, ceiling)| *floor.max(ceiling) > cpu_floor::UTIL_MAX)
        {
            return Err(ControlError::Invalid("utilization exceeds 1024".into()));
        }
        let floors = self.floors.entry((package.to_owned(), user)).or_default();
        let mut applied = 0;
        if clear {
            for tid in std::mem::take(&mut floors.threads) {
                let _ = cpu_floor::ask(tid, cpu_floor::Asker::Content, 0);
            }
            floors.busy.clear();
            floors.runtimes = None;
        }
        for &(tid, floor, ceiling) in requested {
            // Only threads droidloomd named for this package take a floor;
            // one that has a floor may always change it.
            if !floors.busy.contains(&tid) && !floors.threads.contains(&tid) {
                continue;
            }
            if floor == 0 {
                floors.threads.remove(&tid);
            } else {
                floors.threads.insert(tid);
            }
            if cpu_floor::ask_clamps(tid, cpu_floor::Asker::Content, floor, ceiling)
                .unwrap_or(false)
            {
                applied += 1;
            }
        }
        Ok(self.success(format!("{package}: {applied} thread floors")))
    }

    fn application_details(
        &self,
        peer_uid: u32,
        package: &str,
        user: u32,
    ) -> Result<ControlResponse, ControlError> {
        validate_package(package)?;
        validate_android_user(user)?;
        let active = self.require_active_cell(peer_uid, None)?;
        let init = active.ready_init(&self.progress)?;
        let output = framework_request(
            init,
            framework_wire::PACKAGE,
            &self.progress,
            &serde_json::json!({"user":user,"package":package}),
        )?;
        let details: ApplicationDetails = serde_json::from_str(&output).map_err(|error| {
            ControlError::Invalid(format!("Android package details are invalid: {error}"))
        })?;
        if details.package != package {
            return Err(ControlError::Invalid(
                "Android described a different package".into(),
            ));
        }
        let mut details = details;
        details.keep_running = keep_running::read(active.spec.host_uid).keeps(package);
        let mut response = self.success(format!("read {package}"));
        response.application = Some(details);
        Ok(response)
    }

    fn application_action(
        &self,
        peer_uid: u32,
        package: &str,
        user: u32,
        action: ApplicationAction,
    ) -> Result<ControlResponse, ControlError> {
        validate_package(package)?;
        validate_android_user(user)?;
        let active = self.require_active_cell(peer_uid, None)?;
        if let Some(on) = match action {
            ApplicationAction::KeepRunning => Some(true),
            ApplicationAction::StopWhenHidden => Some(false),
            _ => None,
        } {
            if user != 0 {
                return Err(ControlError::Invalid(
                    "only Android user 0 keeps apps running while hidden".into(),
                ));
            }
            keep_running::set(active.spec.host_uid, package, on)?;
            return Ok(self.success(if on {
                format!("{package} keeps running while hidden")
            } else {
                format!("{package} stops while hidden")
            }));
        }
        let init = active.ready_init(&self.progress)?;
        let output = framework_request(
            init,
            framework_wire::PACKAGE_ACTION,
            &self.progress,
            &serde_json::json!({"user":user,"package":package,"action":action.wire()}),
        )?;
        Ok(self.success(output))
    }

    fn display(&self, peer_uid: u32) -> Result<ControlResponse, ControlError> {
        let active = self.require_active_cell(peer_uid, None)?;
        let init = active.ready_init(&self.progress)?;
        let output = framework_request(
            init,
            framework_wire::DISPLAY,
            &self.progress,
            &serde_json::json!({"user": 0}),
        )?;
        let display: DisplayDensity = serde_json::from_str(&output).map_err(|error| {
            ControlError::Invalid(format!("Android display density is invalid: {error}"))
        })?;
        let mut response = self.success(format!("display density is {} dpi", display.dpi));
        response.display = Some(display);
        Ok(response)
    }

    fn set_dpi(
        &mut self,
        peer_uid: u32,
        spec_path: &Path,
        dpi: u32,
    ) -> Result<ControlResponse, ControlError> {
        validate_display_density(dpi)?;
        self.ensure_active_cell(peer_uid, spec_path)?;
        let active = self
            .active
            .as_ref()
            .expect("density configuration ensured an active cell");
        let init_pid = active.ready_init(&self.progress)?;
        self.progress
            .report("Android is ready. Resetting its font scale (up to 120 seconds)...");
        set_dpi_in_cell(init_pid, dpi, &self.progress)?;
        Ok(ControlResponse {
            ok: true,
            state: CellState::Running,
            message: "reset Android's font scale".to_owned(),
            host_pid: Some(active.cell.host_pid()),
            launch: None,
            applications: None,
            application_icon: None,
            application_icons: None,
            diagnostics: None,
            stats: None,
            content: None,
            application: None,
            display: None,
            games_driver: None,
            renderer: None,
            google_id: None,
        })
    }

    fn set_night_mode(&self, peer_uid: u32, night: bool) -> Result<ControlResponse, ControlError> {
        let active = self.require_active_cell(peer_uid, None)?;
        ui_mode::set_night(active.ready_init(&self.progress)?, night)?;
        Ok(self.success(if night {
            "Android night mode is on"
        } else {
            "Android night mode is off"
        }))
    }

    fn set_accent_color(&self, peer_uid: u32, srgb: u32) -> Result<ControlResponse, ControlError> {
        if srgb > 0x00FF_FFFF {
            return Err(ControlError::Invalid(
                "accent color must be a 24-bit sRGB value".into(),
            ));
        }
        let active = self.require_active_cell(peer_uid, None)?;
        let init = active.ready_init(&self.progress)?;
        let reply = framework_control::framework_request(
            init,
            framework_wire::ACCENT_COLOR,
            &self.progress,
            &serde_json::json!({ "user": 0, "srgb": srgb }),
        )?;
        Ok(self.success(format!("Android accent color updated ({reply})")))
    }

    fn games_driver(&self, peer_uid: u32) -> Result<ControlResponse, ControlError> {
        let active = self.require_active_cell(peer_uid, None)?;
        let driver = games_driver::read(active.ready_init(&self.progress)?)?;
        let mut response = self.success(format!("games start on {driver:?}"));
        response.games_driver = Some(driver);
        Ok(response)
    }

    fn set_games_driver(
        &self,
        peer_uid: u32,
        driver: GlDriver,
    ) -> Result<ControlResponse, ControlError> {
        let active = self.require_active_cell(peer_uid, None)?;
        games_driver::set(active.ready_init(&self.progress)?, driver)?;
        let mut response = self.success(format!("games start on {driver:?} from now on"));
        response.games_driver = Some(driver);
        Ok(response)
    }

    fn renderer(&self, peer_uid: u32) -> Result<ControlResponse, ControlError> {
        let active = self.require_active_cell(peer_uid, None)?;
        let (choice, vulkan) = hwui_renderer::read(active.ready_init(&self.progress)?)?;
        let mut response = self.success(renderer_message(choice, vulkan, "draw"));
        response.renderer = Some(RendererState { choice, vulkan });
        Ok(response)
    }

    fn google_id(&self, peer_uid: u32) -> Result<ControlResponse, ControlError> {
        let active = self.require_active_cell(peer_uid, None)?;
        let id = google_registration::id(&active.spec, active.ready_init(&self.progress)?)?;
        let mut response = self.success(format!("Google registration ID: {id}"));
        response.google_id = Some(id);
        Ok(response)
    }

    fn set_renderer(
        &self,
        peer_uid: u32,
        choice: HwuiRenderer,
    ) -> Result<ControlResponse, ControlError> {
        let active = self.require_active_cell(peer_uid, None)?;
        let vulkan = hwui_renderer::set(active.ready_init(&self.progress)?, choice)?;
        let mut response = self.success(format!(
            "{}; running apps change when they next start",
            renderer_message(choice, vulkan, "start")
        ));
        response.renderer = Some(RendererState { choice, vulkan });
        Ok(response)
    }

    fn ensure_active_cell(&mut self, peer_uid: u32, spec_path: &Path) -> Result<(), ControlError> {
        if self.active.is_none() {
            self.start(peer_uid, spec_path)?;
            return Ok(());
        }
        let requested = load_authorized_spec(peer_uid, spec_path, &self.config.spec_directory)?;
        if self
            .active
            .as_ref()
            .is_some_and(|active| active.spec != requested)
        {
            return Err(ControlError::Invalid(
                "the running cell does not match the requested specification".into(),
            ));
        }
        Ok(())
    }

    fn require_active_cell(
        &self,
        peer_uid: u32,
        expected_spec: Option<&Path>,
    ) -> Result<&ActiveCell, ControlError> {
        let active = self.active.as_ref().ok_or_else(|| {
            ControlError::Invalid("Droidloom's boot-managed Android cell is not running".into())
        })?;
        authorize_uid(peer_uid, active.spec.host_uid)?;
        if let Some(expected_spec) = expected_spec {
            let requested =
                load_authorized_spec(peer_uid, expected_spec, &self.config.spec_directory)?;
            if active.spec != requested {
                return Err(ControlError::Invalid(
                    "the running cell does not match the requested specification".into(),
                ));
            }
        }
        Ok(active)
    }

    fn diagnostics(
        &self,
        peer_uid: u32,
        package: Option<&str>,
        user: u32,
        lines: u32,
        crashes: bool,
    ) -> Result<ControlResponse, ControlError> {
        let active = self.require_active_cell(peer_uid, None)?;
        diagnostics::respond(
            &active.spec,
            active.cell.host_pid(),
            package,
            user,
            lines,
            crashes,
        )
    }

    fn success(&self, message: impl Into<String>) -> ControlResponse {
        ControlResponse::new(
            self.active.as_ref().map(|active| active.cell.host_pid()),
            message,
        )
    }

    fn failure(&self, message: impl Into<String>) -> ControlResponse {
        let mut response = self.success(message);
        response.ok = false;
        response
    }

    fn shutdown(&mut self) -> Result<(), ControlError> {
        if let Some(mut active) = self.active.take() {
            active.stop()?;
        }
        Ok(())
    }
}

/// Run the lifecycle daemon until `shutdown` is requested by a signal handler.
///
/// # Errors
///
/// Returns socket setup, protocol I/O, cell lifecycle, or final cleanup
/// failures.
pub fn serve(config: &DaemonConfig, shutdown: &Shutdown) -> Result<(), ControlError> {
    let listener = bind_listener(&config.socket)?;
    listener
        .set_nonblocking(true)
        .map_err(|source| io_error("make lifecycle listener nonblocking", source))?;
    let mut daemon = Daemon::new(config.clone());
    let loop_result = run_loop(&listener, &mut daemon, shutdown);
    let shutdown_result = daemon.shutdown();
    drop(listener);
    let socket_result = remove_socket(&config.socket);
    loop_result.and(shutdown_result).and(socket_result)
}

fn run_loop(
    listener: &UnixListener,
    daemon: &mut Daemon,
    shutdown: &Shutdown,
) -> Result<(), ControlError> {
    let mut sources = WaitSources::default();
    loop {
        daemon.poll()?;
        sources
            .child(daemon.active.as_ref().map(|active| active.cell.host_pid()))
            .map_err(|source| io_error("watch lifecycle child", source))?;
        if !sources
            .wait(listener, shutdown)
            .map_err(|source| io_error("wait for lifecycle readiness", source))?
        {
            return Ok(());
        }
        daemon.poll()?;
        match listener.accept() {
            Ok((mut stream, _)) => {
                let mut delegated = None;
                let mut counted = None;
                let response = match receive_request(&mut stream) {
                    Ok((peer_uid, request, file, streaming)) => {
                        daemon.progress =
                            Reporter::new(&stream, streaming)?.with_shutdown(shutdown)?;
                        if let ControlRequest::ContentCounters {
                            package,
                            user,
                            known,
                        } = &request
                        {
                            match daemon.content_counters(peer_uid, package, *user, known) {
                                Ok((response, counters)) => {
                                    counted = Some(counters);
                                    response
                                }
                                Err(error) => daemon.failure(error.to_string()),
                            }
                        } else if matches!(request, ControlRequest::WatchApplications) {
                            match daemon.watch_applications(peer_uid) {
                                Ok(events) => {
                                    delegated =
                                        Some(fs::File::from(std::os::fd::OwnedFd::from(events)));
                                    daemon.success("subscribed to framework catalog events")
                                }
                                Err(error) => daemon.failure(error.to_string()),
                            }
                        } else {
                            daemon.handle(peer_uid, request, file)
                        }
                    }
                    Err(error) => daemon.failure(error.to_string()),
                };
                // Closing a diagnostic client must not tear down Android.
                let delivered = if let Some(file) = delegated {
                    apk::send_file(&stream, 1, &file)
                } else if let Some(counters) = counted {
                    send_response_with(&mut stream, &response, &counters)
                } else {
                    send_response(&mut stream, &response)
                };
                if let Err(error) = delivered {
                    eprintln!("could not deliver lifecycle response: {error}");
                }
                daemon.progress = Reporter::default();
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                continue;
            }
            Err(source) => return Err(io_error("accept lifecycle client", source)),
        }
    }
}

/// Send one request and wait for its bounded response.
///
/// # Errors
///
/// Returns connection, I/O, size-bound, or JSON failures.
pub fn request(socket: &Path, request: &ControlRequest) -> Result<ControlResponse, ControlError> {
    progress::request(socket, request, None, None)
}

/// Send a lifecycle request, reporting boot stages and elapsed waiting time.
///
/// # Errors
/// Returns bounded transport or protocol failures. Requires a progress-capable daemon.
pub fn request_with_progress(
    socket: &Path,
    request: &ControlRequest,
    report: &mut dyn FnMut(&str),
) -> Result<ControlResponse, ControlError> {
    progress::request(socket, request, None, Some(report))
}

/// Whether a request failed because Droidloom is stopped: no daemon answers,
/// or it has no Android yet.
#[must_use]
pub fn found_stopped(answer: &Result<ControlResponse, ControlError>) -> bool {
    match answer {
        Ok(response) => !response.ok && response.state == CellState::Stopped,
        Err(ControlError::Io { context, source }) => {
            context == progress::CONNECT
                && matches!(
                    source.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
                )
        }
        Err(_) => false,
    }
}

/// Install a standalone APK opened with the calling user's permissions.
///
/// # Errors
/// Returns invalid-file, transport, or protocol failures. Android failures are
/// returned in the control response.
pub fn install_apk(socket: &Path, path: &Path, user: u32) -> Result<ControlResponse, ControlError> {
    install_apk_reporting(socket, path, user, None)
}

/// Install an APK with boot and installation progress and a bounded wait.
///
/// # Errors
/// Returns invalid-file, transport, or protocol failures.
pub fn install_apk_with_progress(
    socket: &Path,
    path: &Path,
    user: u32,
    report: &mut dyn FnMut(&str),
) -> Result<ControlResponse, ControlError> {
    install_apk_reporting(socket, path, user, Some(report))
}

fn install_apk_reporting(
    socket: &Path,
    path: &Path,
    user: u32,
    report: Option<&mut dyn FnMut(&str)>,
) -> Result<ControlResponse, ControlError> {
    use std::os::unix::fs::OpenOptionsExt;
    validate_android_user(user)?;
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)
        .map_err(|source| io_error(&format!("open APK {}", path.display()), source))?;
    apk::validate(&file)?;
    progress::request(
        socket,
        &ControlRequest::Install { user },
        Some(&file),
        report,
    )
}

/// Back up or restore the cell's storage through `file`, which the caller
/// opened: an archive to write for `Backup`, one to read for `Restore`.
///
/// # Errors
/// Returns transport or protocol failures. Job failures are returned in the
/// control response.
pub fn storage_with_progress(
    socket: &Path,
    request: &ControlRequest,
    file: &fs::File,
    report: &mut dyn FnMut(&str),
) -> Result<ControlResponse, ControlError> {
    progress::request(socket, request, Some(file), Some(report))
}

fn bind_listener(socket: &Path) -> Result<UnixListener, ControlError> {
    let parent = socket.parent().ok_or_else(|| {
        ControlError::Invalid("lifecycle socket must have a parent directory".into())
    })?;
    fs::create_dir_all(parent)
        .map_err(|source| io_error("create lifecycle runtime directory", source))?;
    fs::set_permissions(parent, fs::Permissions::from_mode(0o755))
        .map_err(|source| io_error("set lifecycle runtime directory mode", source))?;

    match fs::symlink_metadata(socket) {
        Ok(metadata) => {
            if !metadata.file_type().is_socket() {
                return Err(ControlError::Invalid(format!(
                    "refusing to replace non-socket lifecycle path {}",
                    socket.display()
                )));
            }
            if UnixStream::connect(socket).is_ok() {
                return Err(ControlError::Invalid(format!(
                    "another droidloomd is listening on {}",
                    socket.display()
                )));
            }
            remove_socket(socket)?;
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(source) => return Err(io_error("inspect lifecycle socket", source)),
    }

    let listener =
        UnixListener::bind(socket).map_err(|source| io_error("bind lifecycle socket", source))?;
    // Authorization is enforced with unforgeable SO_PEERCRED. World-connect
    // avoids forcing a distribution-specific group or polkit policy merely to
    // let the owning interactive UID control its own cell.
    fs::set_permissions(socket, fs::Permissions::from_mode(0o666))
        .map_err(|source| io_error("set lifecycle socket mode", source))?;
    Ok(listener)
}

fn receive_request(
    stream: &mut UnixStream,
) -> Result<(u32, ControlRequest, Option<fs::File>, bool), ControlError> {
    stream
        .set_read_timeout(Some(CLIENT_TIMEOUT))
        .map_err(|source| io_error("set lifecycle request timeout", source))?;
    stream
        .set_write_timeout(Some(CLIENT_TIMEOUT))
        .map_err(|source| io_error("set lifecycle response write timeout", source))?;
    let peer_uid = peer_uid(stream)?;
    let (first, file) = apk::receive_file(stream)?;
    let mut encoded = vec![first];
    stream
        .take(MAX_MESSAGE_BYTES + 1)
        .read_to_end(&mut encoded)
        .map_err(|source| io_error("read lifecycle request", source))?;
    if encoded.len() as u64 > MAX_MESSAGE_BYTES {
        return Err(ControlError::Invalid(
            "lifecycle request is too large".into(),
        ));
    }
    let (request, streaming) = match serde_json::from_slice(&encoded)? {
        progress::IncomingRequest::Progress(envelope) => (envelope.request, true),
        progress::IncomingRequest::Legacy(request) => (request, false),
    };
    if file.is_some()
        && !matches!(
            request,
            ControlRequest::Install { .. }
                | ControlRequest::Backup { .. }
                | ControlRequest::Restore { .. }
        )
    {
        return Err(ControlError::Invalid(
            "only install, backup and restore accept a file descriptor".into(),
        ));
    }
    Ok((peer_uid, request, file, streaming))
}

/// A response whose first bytes carry `descriptors` (SCM_RIGHTS).
fn send_response_with(
    stream: &mut UnixStream,
    response: &ControlResponse,
    descriptors: &[std::os::fd::OwnedFd],
) -> Result<(), ControlError> {
    if descriptors.is_empty() {
        return send_response(stream, response);
    }
    let mut encoded = serde_json::to_vec(response)?;
    encoded.push(b'\n');
    let fds: Vec<libc::c_int> = descriptors.iter().map(AsRawFd::as_raw_fd).collect();
    let payload = std::mem::size_of_val(fds.as_slice()) as u32;
    // SAFETY: CMSG_SPACE only computes a size.
    let space = unsafe { libc::CMSG_SPACE(payload) } as usize;
    // u64 words keep the control buffer aligned for cmsghdr.
    let mut control = vec![0u64; space.div_ceil(8)];
    // SAFETY: zero is a valid initial representation for msghdr.
    let mut message: libc::msghdr = unsafe { std::mem::zeroed() };
    let mut vector = libc::iovec {
        iov_base: encoded.as_mut_ptr().cast(),
        iov_len: encoded.len(),
    };
    message.msg_iov = &raw mut vector;
    message.msg_iovlen = 1;
    message.msg_control = control.as_mut_ptr().cast();
    message.msg_controllen = space;
    // SAFETY: the control buffer is aligned and CMSG_SPACE(payload) long;
    // every referenced object outlives the synchronous sendmsg.
    let sent = unsafe {
        let header = libc::CMSG_FIRSTHDR(&message);
        (*header).cmsg_level = libc::SOL_SOCKET;
        (*header).cmsg_type = libc::SCM_RIGHTS;
        (*header).cmsg_len = libc::CMSG_LEN(payload) as usize;
        std::ptr::copy_nonoverlapping(
            fds.as_ptr(),
            libc::CMSG_DATA(header).cast::<libc::c_int>(),
            fds.len(),
        );
        libc::sendmsg(stream.as_raw_fd(), &message, libc::MSG_NOSIGNAL)
    };
    if sent < 0 {
        return Err(io_error(
            "send content counters",
            io::Error::last_os_error(),
        ));
    }
    stream
        .write_all(&encoded[sent as usize..])
        .map_err(|source| io_error("send lifecycle response", source))
}

fn send_response(stream: &mut UnixStream, response: &ControlResponse) -> Result<(), ControlError> {
    let mut encoded = serde_json::to_vec(response)?;
    encoded.push(b'\n');
    stream
        .write_all(&encoded)
        .map_err(|source| io_error("send lifecycle response", source))
}

fn peer_uid(stream: &UnixStream) -> Result<u32, ControlError> {
    peer_credentials(stream).map(|credentials| credentials.uid)
}

fn peer_credentials(stream: &UnixStream) -> Result<PeerCredentials, ControlError> {
    identity::peer_credentials(stream)
        .map_err(|source| io_error("read lifecycle peer credentials", source))
}

fn load_spec(path: &Path) -> Result<CellSpec, ControlError> {
    let metadata =
        fs::metadata(path).map_err(|source| io_error("stat cell specification", source))?;
    if metadata.len() > MAX_SPEC_BYTES {
        return Err(ControlError::Invalid(format!(
            "cell specification is {} bytes; maximum is {MAX_SPEC_BYTES}",
            metadata.len()
        )));
    }
    let spec: CellSpec = serde_json::from_slice(
        &fs::read(path).map_err(|source| io_error("read cell specification", source))?,
    )?;
    spec.validate()
        .map_err(|error| ControlError::Invalid(error.to_string()))?;
    Ok(spec)
}

fn load_authorized_spec(
    peer_uid: u32,
    path: &Path,
    spec_directory: &Path,
) -> Result<CellSpec, ControlError> {
    if peer_uid != 0 {
        let metadata = fs::symlink_metadata(path)
            .map_err(|source| io_error("inspect cell specification", source))?;
        let canonical = fs::canonicalize(path)
            .map_err(|source| io_error("resolve cell specification", source))?;
        let canonical_directory = fs::canonicalize(spec_directory)
            .map_err(|source| io_error("resolve trusted specification directory", source))?;
        if !metadata.file_type().is_file()
            || metadata.uid() != 0
            || metadata.mode() & 0o022 != 0
            || !canonical.starts_with(&canonical_directory)
        {
            return Err(ControlError::Invalid(format!(
                "non-root clients may use only root-owned, non-writable specifications below {}",
                spec_directory.display()
            )));
        }
    }
    let spec = load_spec(path)?;
    authorize_spec(peer_uid, &spec)?;
    Ok(spec)
}

fn authorize_spec(peer_uid: u32, spec: &CellSpec) -> Result<(), ControlError> {
    authorize_uid(peer_uid, spec.host_uid)
}

fn authorize_uid(peer_uid: u32, owner_uid: u32) -> Result<(), ControlError> {
    if peer_uid == 0 || peer_uid == owner_uid {
        Ok(())
    } else {
        Err(ControlError::Invalid(format!(
            "host UID {peer_uid} is not authorized for host UID {owner_uid}'s cell"
        )))
    }
}

fn validate_package(package: &str) -> Result<(), ControlError> {
    let valid = !package.is_empty()
        && package.len() <= 255
        && package.split('.').count() >= 2
        && package
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_'));
    if valid {
        Ok(())
    } else {
        Err(ControlError::Invalid(format!(
            "invalid Android package name {package:?}"
        )))
    }
}

/// An app's own link (`tg://resolve?domain=x`). Web addresses go to a browser,
/// and nothing else names host or app files to Android.
fn validate_link(uri: &str) -> Result<(), ControlError> {
    let scheme = uri.split_once(':').map_or("", |(scheme, _)| scheme);
    if uri.len() <= 8192 && link_scheme(scheme) && !uri.contains(char::is_control) {
        Ok(())
    } else {
        Err(ControlError::Invalid("not an app link".into()))
    }
}

/// Whether the host may hand links of this URI scheme to an Android app.
#[must_use]
pub fn link_scheme(scheme: &str) -> bool {
    const BROWSER: [&str; 12] = [
        "about",
        "android-app",
        "android.resource",
        "blob",
        "content",
        "data",
        "file",
        "ftp",
        "http",
        "https",
        "intent",
        "javascript",
    ];
    scheme.len() <= 64
        && scheme.starts_with(|c: char| c.is_ascii_lowercase())
        && scheme
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"+-.".contains(&b))
        && !BROWSER.contains(&scheme)
}

fn validate_component(component: &str) -> Result<(), ControlError> {
    if component.len() <= 511
        && component
            .split_once('/')
            .is_some_and(|(package, activity)| {
                validate_package(package).is_ok()
                    && !activity.is_empty()
                    && activity.bytes().all(|byte| {
                        byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'$')
                    })
            })
    {
        Ok(())
    } else {
        Err(ControlError::Invalid(format!(
            "invalid flattened Android component {component:?}"
        )))
    }
}

fn validate_android_user(user: u32) -> Result<(), ControlError> {
    if user <= i32::MAX as u32 / ANDROID_PER_USER_UID_RANGE {
        Ok(())
    } else {
        Err(ControlError::Invalid(format!(
            "Android user ID {user} exceeds the framework range"
        )))
    }
}

fn validate_application_catalog(applications: &[AndroidApplication]) -> Result<(), ControlError> {
    if applications.len() > MAX_APPLICATIONS {
        return Err(ControlError::Invalid(format!(
            "Android returned {} launchable activities; maximum is {MAX_APPLICATIONS}",
            applications.len()
        )));
    }
    let mut components = std::collections::BTreeSet::new();
    for application in applications {
        validate_package(&application.package)?;
        validate_component(&application.component)?;
        if application
            .component
            .split_once('/')
            .is_none_or(|(package, _)| package != application.package)
        {
            return Err(ControlError::Invalid(format!(
                "launcher component {} does not belong to package {}",
                application.component, application.package
            )));
        }
        if application.name.is_empty()
            || application.name.len() > 1024
            || application.name.contains('\0')
        {
            return Err(ControlError::Invalid(format!(
                "launcher {} has an invalid label",
                application.component
            )));
        }
        if application.icon_key.is_empty()
            || application.icon_key.len() > 128
            || !application.icon_key.bytes().all(|byte| {
                byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-' | b':')
            })
        {
            return Err(ControlError::Invalid(format!(
                "launcher {} has an invalid icon identity",
                application.component
            )));
        }
        if !components.insert(&application.component) {
            return Err(ControlError::Invalid(format!(
                "Android returned duplicate launcher {}",
                application.component
            )));
        }
    }
    Ok(())
}

fn wait_for_android_init(
    spec: &CellSpec,
    owner: u32,
    progress: &Reporter,
) -> Result<u32, ControlError> {
    let mut locked_since = None;
    wait_for_boot(
        ANDROID_READY_TIMEOUT,
        Duration::from_millis(100),
        || {
            progress
                .check_cancelled()
                .map_err(|e| io_error("cancel Android readiness wait", e))?;
            if owner_exited(owner) {
                return Err(ControlError::Invalid(format!(
                    "Android stopped before it was ready.\n{LOG_HINT}"
                )));
            }
            if let Some(reason) = app_list::lost(&spec.data_dir) {
                return Err(ControlError::Invalid(reason));
            }
            let (pid, phase) = android_boot_snapshot(spec)?;
            let given_up = phase.as_deref() == Some(USER_LOCKED)
                && locked_since.get_or_insert_with(Instant::now).elapsed() >= USER_UNLOCK_TIMEOUT;
            Ok((pid, phase.filter(|_| !given_up)))
        },
        |message| progress.report(message),
    )
    .map_err(
        |error| match crate::host_storage::shortage(&spec.data_dir) {
            Some(shortage) => ControlError::Invalid(format!("{shortage}.\n{error}")),
            None => error,
        },
    )
}

/// Whether the cell's owner has exited. The daemon reaps it only between
/// requests, so during a wait it stays a zombie and its PID is not reused.
fn owner_exited(pid: u32) -> bool {
    fs::read_to_string(format!("/proc/{pid}/stat"))
        .ok()
        .and_then(|stat| Some(stat.rsplit_once(") ")?.1.starts_with(['Z', 'X'])))
        .unwrap_or(true)
}

fn wait_for_boot(
    timeout: Duration,
    interval: Duration,
    mut observe: impl FnMut() -> Result<(Option<u32>, Option<String>), ControlError>,
    mut report: impl FnMut(&str),
) -> Result<u32, ControlError> {
    let deadline = Instant::now() + timeout;
    let mut last_phase = String::new();
    report(&format!(
        "Waiting for Android to complete boot (up to {} seconds)...",
        timeout.as_secs()
    ));
    while Instant::now() < deadline {
        let (pid, phase) = observe()?;
        let Some(phase) = phase else {
            return pid.ok_or_else(|| {
                ControlError::Invalid(
                    "Android readiness probe did not return its init process".into(),
                )
            });
        };
        if phase != last_phase {
            report(&format!("Android boot phase: {phase}."));
            last_phase = phase;
        }
        thread::sleep(interval.min(deadline.saturating_duration_since(Instant::now())));
    }
    Err(ControlError::Invalid(format!(
        "Android looks stuck: it did not become ready within {} seconds.\nLast boot phase: {last_phase}. First boot can take longer while Android initializes its data.\n{LOG_HINT}\nUse `droidloomctl wait` to check readiness again without restarting Android.",
        timeout.as_secs()
    )))
}

fn android_boot_snapshot(spec: &CellSpec) -> Result<(Option<u32>, Option<String>), ControlError> {
    let Some(pid) = android_init_pid(spec)? else {
        return Ok((None, Some("waiting for Android init".into())));
    };
    let launcher = PathBuf::from(format!(
        "/proc/{pid}/root/dev/socket/droidloom-framework/control"
    ));
    let task_control = PathBuf::from(format!(
        "/proc/{pid}/root/dev/socket/droidloom-task-control"
    ));
    let control_ready =
        fs::symlink_metadata(task_control).is_ok_and(|metadata| metadata.file_type().is_socket());
    let properties = android_properties(pid)?;
    Ok((
        Some(pid),
        properties.map_or_else(
            || Some("waiting for Android's property service to respond".into()),
            |properties| android_boot_phase(&properties, launcher.exists(), control_ready),
        ),
    ))
}

/// The start of a command that Android's root runs in the cell of `init`, with
/// `limits` for `timeout`. It leaves out the user namespace of a cell that has
/// none of its own.
fn in_cell(init: u32, limits: [&str; 2]) -> Command {
    let mut command = droidloom_cpu_placement::command("timeout");
    command
        .args(limits)
        .args(["nsenter", "--target", &init.to_string()])
        .args(["--all", "--root", "--wd", "--env", "--"]);
    command
}

fn android_properties(init_pid: u32) -> Result<Option<Vec<u8>>, ControlError> {
    let output = in_cell(init_pid, ["--kill-after=1s", "5s"])
        .arg("/system/bin/getprop")
        .output()
        .map_err(|source| io_error("read Android readiness properties", source))?;
    Ok(output.status.success().then_some(output.stdout))
}

fn android_boot_phase(properties: &[u8], launcher: bool, task_control: bool) -> Option<String> {
    let properties = String::from_utf8_lossy(properties);
    let property = |name: &str| {
        let prefix = format!("[{name}]: [");
        properties
            .lines()
            .find_map(|line| line.strip_prefix(&prefix)?.strip_suffix(']'))
    };
    // Show observed service states, not invented percentages or framework phases.
    let service = |name| {
        property(name)
            .filter(|value| matches!(*value, "running" | "stopped" | "restarting" | "stopping"))
            .unwrap_or("not reported")
    };
    if property("sys.boot_completed") != Some("1") {
        Some(format!(
            "waiting for Android to complete boot (Android runtime: {}; boot animation: {})",
            service("init.svc.zygote"),
            service("init.svc.bootanim")
        ))
    } else if property("sys.droidloom.framework_ready") != Some("1") {
        Some(format!(
            "Android boot completed; waiting for Droidloom framework input/channels ({})",
            property("sys.droidloom.framework_ready").unwrap_or("not reported")
        ))
    } else if !launcher {
        Some("Android boot completed; waiting for Droidloom native framework endpoint".into())
    } else if !task_control {
        Some("Android boot completed; waiting for Droidloom task control".into())
    } else if !matches!(
        property("sys.droidloom.credential"),
        Some("verified" | "none")
    ) {
        // Until then Android finds only the few apps that run before the unlock. "none":
        // the host user has no password, so Android has no lock and unlocked by itself.
        Some(USER_LOCKED.into())
    } else {
        None
    }
}

/// Reads files only: Settings asks for these every few seconds.
fn cell_stats(host_pid: u32, init: Option<u32>, started: Instant) -> CellStats {
    let socket = |init: u32, path: &str| {
        fs::symlink_metadata(format!("/proc/{init}/root/dev/socket/{path}"))
            .ok()
            .filter(|metadata| metadata.file_type().is_socket())
    };
    let group = fs::read_to_string(format!("/proc/{host_pid}/cgroup"))
        .ok()
        .and_then(|text| {
            text.lines()
                .find_map(|line| line.strip_prefix("0::").map(str::to_owned))
        })
        .map(|path| PathBuf::from("/sys/fs/cgroup").join(path.trim_start_matches('/')));
    let read = |name: &str| {
        group
            .as_ref()
            .and_then(|group| fs::read_to_string(group.join(name)).ok())
    };
    let number = |name: &str| read(name).and_then(|text| text.trim().parse::<u64>().ok());
    // Apps can be opened once both endpoints exist; the later one's
    // creation is when that happened.
    let endpoints = init.and_then(|init| {
        let framework = socket(init, "droidloom-framework/control")?;
        let tasks = socket(init, "droidloom-task-control")?;
        Some(framework.ctime().max(tasks.ctime()))
    });
    let uptime = started.elapsed();
    let started_s = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .map(|now| now.saturating_sub(uptime).as_secs_f64());
    let (own, own_threads) = (std::process::id(), own_threads());
    let processes = group.as_deref().map(|group| count_processes(group, own));
    let property = |file: &str, key: &str| {
        let root = PathBuf::from(format!("/proc/{}/root", init?));
        let properties = crate::android_files::read(&root, file).ok()?;
        properties.lines().find_map(|line| {
            line.strip_prefix(key)?
                .strip_prefix('=')
                .map(|value| value.trim().to_owned())
        })
    };
    CellStats {
        ready: endpoints.is_some(),
        uptime_ms: uptime.as_millis() as u64,
        // The page cache of Android's images is the kernel's to drop;
        // shared memory is counted in it but is not.
        memory_bytes: number("memory.current").map(|current| {
            let stat = read("memory.stat").unwrap_or_default();
            let field = |name: &str| {
                stat.lines()
                    .find_map(|line| line.strip_prefix(name)?.strip_prefix(' ')?.parse().ok())
                    .unwrap_or(0u64)
            };
            current.saturating_sub(field("file")) + field("shmem")
        }),
        cpu_usec: read("cpu.stat").and_then(|text| {
            text.lines()
                .find_map(|line| line.strip_prefix("usage_usec ")?.trim().parse().ok())
        }),
        android_version: property("/system/build.prop", "ro.build.version.release"),
        ready_ms: endpoints
            .zip(started_s)
            .map(|(ready, started)| ((ready as f64 - started).max(0.0) * 1000.0) as u64),
        swap_bytes: number("memory.swap.current"),
        processes: processes.map(|(all, _)| all),
        threads: number("pids.current")
            .map(|threads| threads.saturating_sub(u64::from(own_threads)) as u32),
        app_processes: processes.map(|(_, apps)| apps),
        model: property("/product/etc/build.prop", "ro.product.model"),
        device_name: property("/product/etc/build.prop", "ro.droidloom.device_name"),
    }
}

/// The processes in `group` and the groups under it, but `own`; and those
/// under Android's `apps` group.
fn count_processes(group: &Path, own: u32) -> (u32, u32) {
    let mut all = 0;
    let mut apps = 0;
    let mut pending = vec![(group.to_path_buf(), false)];
    while let Some((group, in_apps)) = pending.pop() {
        if let Ok(procs) = fs::read_to_string(group.join("cgroup.procs")) {
            let count = procs
                .lines()
                .filter(|pid| pid.trim().parse::<u32>().is_ok_and(|pid| pid != own))
                .count() as u32;
            all += count;
            if in_apps {
                apps += count;
            }
        }
        let Ok(entries) = fs::read_dir(&group) else {
            continue;
        };
        for entry in entries.flatten() {
            if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                let in_apps = in_apps || entry.file_name() == "apps";
                pending.push((entry.path(), in_apps));
            }
        }
    }
    (all, apps)
}

fn own_threads() -> u32 {
    fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|status| {
            status
                .lines()
                .find_map(|line| line.strip_prefix("Threads:")?.trim().parse().ok())
        })
        .unwrap_or(0)
}

/// "apps draw with Vulkan (automatic)".
fn renderer_message(choice: HwuiRenderer, vulkan: bool, verb: &str) -> String {
    format!(
        "apps {verb} with {} ({})",
        if vulkan { "Vulkan" } else { "OpenGL" },
        hwui_renderer::name(choice)
    )
}

fn android_init_pid(spec: &CellSpec) -> Result<Option<u32>, ControlError> {
    for pid in android_namespace_pids(spec)? {
        let status = match fs::read_to_string(format!("/proc/{pid}/status")) {
            Ok(status) => status,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(source) => return Err(io_error("read cell process namespace IDs", source)),
        };
        let is_init = status
            .lines()
            .find_map(|line| line.strip_prefix("NSpid:"))
            .and_then(|ids| ids.split_whitespace().last())
            == Some("1");
        if is_init {
            return Ok(Some(pid));
        }
    }
    Ok(None)
}

fn android_namespace_pids(spec: &CellSpec) -> Result<Vec<u32>, ControlError> {
    let namespace = format!("droidloom-u{}", spec.host_uid);
    let output = droidloom_cpu_placement::command("timeout")
        .args(["--kill-after=1s", "5s", "ip", "netns", "pids", &namespace])
        .output()
        .map_err(|source| io_error("list exact cell namespace processes", source))?;
    if !output.status.success() {
        return Ok(Vec::new());
    }
    Ok(String::from_utf8_lossy(&output.stdout)
        .split_whitespace()
        .filter_map(|pid| pid.parse::<u32>().ok())
        .collect())
}

/// Validate a launch extent in Android pixels, with no shell metacharacters.
///
/// # Errors
/// Rejects malformed, zero, or oversized dimensions.
pub fn parse_launch_resolution(value: &str) -> Result<String, ControlError> {
    let valid = value.split_once('x').is_some_and(|(width, height)| {
        [width, height].iter().all(|dimension| {
            !dimension.is_empty()
                && dimension.len() <= 5
                && dimension.bytes().all(|byte| byte.is_ascii_digit())
                && dimension
                    .parse::<u32>()
                    .is_ok_and(|size| (1..=16_384).contains(&size))
        })
    });
    if !valid {
        return Err(ControlError::Invalid(
            "resolution must be WIDTHxHEIGHT with each dimension in 1..=16384".into(),
        ));
    }
    Ok(value.to_owned())
}

fn android_operation_timeout(operation: &str) -> ControlError {
    ControlError::Invalid(format!(
        "Android looks stuck: {operation} did not finish before its deadline.\n{LOG_HINT}"
    ))
}

/// The display takes the densities a task may be given: any value Android
/// accepts above them shrinks the display to nothing and crashes the next app.
pub fn validate_display_density(dpi: u32) -> Result<(), ControlError> {
    let range = droidloom_task_control::TASK_DENSITY_DPI;
    if !range.contains(&dpi) {
        return Err(ControlError::Invalid(format!(
            "display density must be between {} and {} dpi; 160 is Android's baseline",
            range.start(),
            range.end()
        )));
    }
    Ok(())
}

fn remove_socket(socket: &Path) -> Result<(), ControlError> {
    match fs::remove_file(socket) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(source) => Err(io_error("remove lifecycle socket", source)),
    }
}

fn development_error(error: impl std::fmt::Display) -> ControlError {
    ControlError::Invalid(error.to_string())
}

fn io_error(context: &str, source: io::Error) -> ControlError {
    ControlError::Io {
        context: context.into(),
        source,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn install_transport_delivers_open_file_and_preserves_android_failure() {
        for use_progress in [false, true] {
            let directory = tempfile::tempdir().unwrap();
            let socket = directory.path().join("install.sock");
            let listener = UnixListener::bind(&socket).unwrap();
            let path = directory.path().join("app with spaces.apk");
            fs::write(&path, b"PK\x03\x04test payload").unwrap();
            let server = thread::spawn(move || {
                let (mut stream, _) = listener.accept().unwrap();
                let (_, request, file, streaming) = receive_request(&mut stream).unwrap();
                assert_eq!(streaming, use_progress);
                assert_eq!(request, ControlRequest::Install { user: 10 });
                assert_eq!(apk::validate(&file.unwrap()).unwrap(), 16);
                Reporter::new(&stream, streaming)
                    .unwrap()
                    .report("Android is ready. Installing the APK...");
                send_response(
                    &mut stream,
                    &ControlResponse {
                        ok: false,
                        state: CellState::Running,
                        message: "Failure [INSTALL_FAILED_NO_MATCHING_ABIS]".into(),
                        host_pid: None,
                        launch: None,
                        applications: None,
                        application_icon: None,
                        application_icons: None,
                        diagnostics: None,
                        stats: None,
                        content: None,
                        application: None,
                        display: None,
                        games_driver: None,
                        renderer: None,
                        google_id: None,
                    },
                )
                .unwrap();
            });
            let mut messages = Vec::new();
            let response = if use_progress {
                install_apk_with_progress(&socket, &path, 10, &mut |message| {
                    messages.push(message.to_owned());
                })
            } else {
                install_apk(&socket, &path, 10)
            }
            .unwrap();
            assert_eq!(
                messages
                    .iter()
                    .any(|message| message.contains("Installing the APK")),
                use_progress
            );
            assert!(!response.ok);
            assert!(response.message.contains("INSTALL_FAILED_NO_MATCHING_ABIS"));
            server.join().unwrap();
        }
    }

    #[test]
    fn install_missing_file_fails_before_connecting() {
        let directory = tempfile::tempdir().unwrap();
        let error = install_apk(
            &directory.path().join("absent.sock"),
            &directory.path().join("absent.apk"),
            0,
        )
        .unwrap_err();
        assert!(error.to_string().contains("open APK"));
    }

    #[test]
    fn protocol_round_trip_is_explicit() {
        let request = ControlRequest::Launch {
            spec: "/etc/droidloom/cell.json".into(),
            package: "org.mozilla.firefox".into(),
            component: Some("org.mozilla.firefox/.App".into()),
            resolution: Some("2560x1440".into()),
            uri: Some("tg://resolve?domain=x".into()),
            user: 0,
        };
        let encoded = serde_json::to_vec(&request).unwrap();
        assert_eq!(
            serde_json::from_slice::<ControlRequest>(&encoded).unwrap(),
            request
        );
    }

    #[test]
    fn only_app_links_reach_android() {
        assert!(validate_link("tg://resolve?domain=x").is_ok());
        assert!(validate_link("com.example.app:/oauth?code=1").is_ok());
        for link in [
            "",
            "plain",
            "https://example.com",
            "file:///etc/passwd",
            "intent://x#Intent;end",
            "TG://x",
            "tg://a\nb",
        ] {
            assert!(validate_link(link).is_err(), "{link}");
        }
    }

    #[test]
    fn settings_requests_parse() {
        let parse = |text: &str| serde_json::from_str::<ControlRequest>(text).unwrap();
        assert_eq!(parse(r#"{"command":"stats"}"#), ControlRequest::Stats);
        assert_eq!(
            parse(
                r#"{"command":"cpu_floor","package":"com.example.game","user":0,"utilization":512}"#
            ),
            ControlRequest::CpuFloor {
                package: "com.example.game".into(),
                user: 0,
                utilization: 512,
            }
        );
        assert_eq!(
            parse(r#"{"command":"content_counters","package":"com.example.game","user":0}"#),
            ControlRequest::ContentCounters {
                package: "com.example.game".into(),
                user: 0,
                known: Vec::new(),
            }
        );
        assert_eq!(
            parse(
                r#"{"command":"thread_floors","package":"com.example.game","user":0,"floors":[[41,384,448]]}"#
            ),
            ControlRequest::ThreadFloors {
                package: "com.example.game".into(),
                user: 0,
                floors: vec![(41, 384, 448)],
                clear: false,
            }
        );
        assert_eq!(
            parse(r#"{"command":"application_details","package":"org.example","user":0}"#),
            ControlRequest::ApplicationDetails {
                package: "org.example".into(),
                user: 0
            }
        );
        assert_eq!(
            parse(
                r#"{"command":"application_action","package":"org.example","user":0,"action":"clear_cache"}"#
            ),
            ControlRequest::ApplicationAction {
                package: "org.example".into(),
                user: 0,
                action: ApplicationAction::ClearCache,
            }
        );
        for action in [
            ApplicationAction::AllowBackground,
            ApplicationAction::RestrictBackground,
            ApplicationAction::KeepRunning,
            ApplicationAction::StopWhenHidden,
        ] {
            assert_eq!(
                parse(&format!(
                    r#"{{"command":"application_action","package":"org.example","user":0,"action":"{}"}}"#,
                    action.wire()
                )),
                ControlRequest::ApplicationAction {
                    package: "org.example".into(),
                    user: 0,
                    action,
                }
            );
        }
        assert_eq!(parse(r#"{"command":"display"}"#), ControlRequest::Display);
        let display = DisplayDensity {
            dpi: 360,
            initial_dpi: 408,
        };
        assert_eq!(
            serde_json::to_value(display).unwrap(),
            serde_json::json!({"dpi":360,"initial_dpi":408})
        );
        let stats = CellStats {
            ready: true,
            uptime_ms: 5,
            memory_bytes: Some(1),
            cpu_usec: None,
            android_version: Some("17".into()),
            processes: Some(3),
            ..CellStats::default()
        };
        let encoded = serde_json::to_value(&stats).unwrap();
        assert_eq!(
            encoded,
            serde_json::json!({"ready":true,"uptime_ms":5,"memory_bytes":1,"android_version":"17","processes":3})
        );
    }

    #[test]
    fn cell_processes_are_counted_through_android_groups() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let app = root.join("apps/uid_10050");
        fs::create_dir_all(&app).unwrap();
        fs::create_dir_all(root.join("system")).unwrap();
        fs::write(root.join("cgroup.procs"), "7\n8\n").unwrap();
        fs::write(root.join("system/cgroup.procs"), "9\n").unwrap();
        fs::write(root.join("apps/cgroup.procs"), "").unwrap();
        fs::write(app.join("cgroup.procs"), "10\n11\n").unwrap();
        assert_eq!(count_processes(root, 7), (4, 2));
    }

    #[test]
    fn launch_resolution_validation_and_old_clients() {
        assert_eq!(parse_launch_resolution("2560x1440").unwrap(), "2560x1440");
        for invalid in [
            "0x1440",
            "2560",
            "-1x1440",
            "2560x1440x2",
            "16385x1080",
            "1x+2",
            "1x2;id",
        ] {
            assert!(parse_launch_resolution(invalid).is_err(), "{invalid}");
        }
        let old = br#"{"command":"launch","spec":"/etc/droidloom/cell.json","package":"org.example.game","component":null,"user":0}"#;
        // Older clients omit the new optional field.
        let request: ControlRequest = serde_json::from_slice(old).unwrap();
        assert!(matches!(
            request,
            ControlRequest::Launch {
                resolution: None,
                ..
            }
        ));
    }

    #[test]
    fn persistent_density_protocol_round_trip_is_explicit() {
        let request = ControlRequest::SetDpi {
            spec: "/etc/droidloom/cell.json".into(),
            dpi: 175,
        };
        let encoded = serde_json::to_vec(&request).unwrap();
        assert_eq!(
            serde_json::from_slice::<ControlRequest>(&encoded).unwrap(),
            request
        );
        assert!(validate_display_density(175).is_ok());
        assert!(validate_display_density(71).is_err());
        assert!(validate_display_density(1280).is_ok());
        assert!(validate_display_density(1281).is_err());
        assert!(validate_display_density(999_999_999).is_err());
    }

    #[test]
    fn boot_complete_does_not_hide_a_failed_input_service() {
        assert!(android_boot_phase(b"[sys.boot_completed]: [1]\n", true, true).is_some());
        assert!(
            android_boot_phase(
                b"[sys.boot_completed]: [1]\n[sys.droidloom.framework_ready]: [0]\n",
                true,
                true
            )
            .unwrap()
            .contains("framework input/channels (0)")
        );
        assert!(
            android_boot_phase(
                b"[sys.boot_completed]: [1]\n[sys.droidloom.framework_ready]: [1]\n[sys.droidloom.credential]: [verified]\n",
                true,
                true
            )
            .is_none()
        );
    }

    #[test]
    fn boot_progress_uses_observed_services_and_checks_every_readiness_gate() {
        let booting = b"[init.svc.zygote]: [restarting]\n[init.svc.bootanim]: [running]\n";
        let phase = android_boot_phase(booting, true, true).unwrap();
        assert!(phase.contains("complete boot"));
        assert!(phase.contains("Android runtime: restarting"));
        assert!(phase.contains("boot animation: running"));
        let ready = b"[sys.boot_completed]: [1]\n[sys.droidloom.framework_ready]: [1]\n";
        assert!(
            android_boot_phase(ready, false, true)
                .unwrap()
                .contains("native framework endpoint")
        );
        assert!(
            android_boot_phase(ready, true, false)
                .unwrap()
                .contains("task control")
        );
        assert_eq!(
            android_boot_phase(ready, true, true).as_deref(),
            Some(USER_LOCKED)
        );
        let unlocked = [
            ready.as_slice(),
            b"[sys.droidloom.credential]: [verified]\n",
        ]
        .concat();
        assert!(android_boot_phase(&unlocked, true, true).is_none());
    }

    #[test]
    fn boot_wait_reports_changes_and_a_stall_has_the_last_phase_and_log_commands() {
        let mut observations = [
            (None, Some("waiting for Android init".into())),
            (
                Some(42),
                Some("waiting for Android to complete boot".into()),
            ),
            (
                Some(42),
                Some("waiting for Android to complete boot".into()),
            ),
            (Some(42), None),
        ]
        .into_iter();
        let mut messages = Vec::new();
        assert_eq!(
            wait_for_boot(
                Duration::from_secs(1),
                Duration::ZERO,
                || Ok(observations.next().unwrap()),
                |message| messages.push(message.to_owned())
            )
            .unwrap(),
            42
        );
        assert_eq!(
            messages.len(),
            3,
            "unchanged phases must not flood the terminal"
        );
        let error = wait_for_boot(
            Duration::from_millis(20),
            Duration::from_millis(1),
            || {
                Ok((
                    Some(42),
                    Some("waiting for Droidloom input service (restarting)".into()),
                ))
            },
            |_| {},
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("Android looks stuck"));
        assert!(
            error.contains("Last boot phase: waiting for Droidloom input service (restarting)")
        );
        assert!(error.contains("journalctl -b -u droidloomd.service"));
        assert!(error.contains("droidloomctl wait"));
    }
    #[test]
    fn application_catalog_protocol_round_trip_is_explicit() {
        let request = ControlRequest::ApplicationIcon {
            component: "org.mozilla.firefox/.App".into(),
            user: 0,
            size: 128,
        };
        let encoded = serde_json::to_vec(&request).unwrap();
        assert_eq!(
            serde_json::from_slice::<ControlRequest>(&encoded).unwrap(),
            request
        );
        assert!(
            validate_application_catalog(&[AndroidApplication {
                name: "Firefox".into(),
                package: "org.mozilla.firefox".into(),
                component: "org.mozilla.firefox/.App".into(),
                icon_key: "125:42:17301504".into(),
                schemes: vec!["firefox".into()],
            }])
            .is_ok()
        );
    }

    #[test]
    fn package_and_component_validation_reject_shell_syntax() {
        assert!(validate_package("org.mozilla.firefox").is_ok());
        assert!(validate_package("org.mozilla.firefox;reboot").is_err());
        assert!(validate_component("org.mozilla.firefox/.App").is_ok());
        assert!(validate_component("org.mozilla.firefox/.App --user 10").is_err());
    }

    #[test]
    fn only_root_or_the_exact_cell_owner_is_authorized() {
        assert!(authorize_uid(0, 1000).is_ok());
        assert!(authorize_uid(1000, 1000).is_ok());
        assert!(authorize_uid(1001, 1000).is_err());
    }

    #[test]
    fn local_daemon_status_and_stopped_teardown_are_idempotent() {
        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("control.sock");
        let config = DaemonConfig {
            socket: socket.clone(),
            supervisor: directory.path().join("unused-supervisor"),
            spec_directory: directory.path().join("unused-specifications"),
        };
        let shutdown = Arc::new(Shutdown::new().unwrap());
        let daemon_shutdown = Arc::clone(&shutdown);
        let thread = std::thread::spawn(move || serve(&config, &daemon_shutdown));

        let deadline = Instant::now() + Duration::from_secs(2);
        while !socket.exists() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        if !socket.exists() {
            shutdown.request().unwrap();
            let result = thread.join().unwrap();
            if matches!(
                result,
                Err(ControlError::Io {
                    ref source,
                    ..
                }) if source.kind() == io::ErrorKind::PermissionDenied
            ) {
                // Some build sandboxes deny AF_UNIX bind entirely. The same
                // test exercises the full exchange on ordinary Linux hosts.
                return;
            }
            panic!("daemon did not publish its socket: {result:?}");
        }

        let status = request(&socket, &ControlRequest::Status).unwrap();
        assert!(status.ok);
        assert!(!found_stopped(&Ok(status.clone())));
        assert_eq!(status.state, CellState::Stopped);
        let apk_path = directory.path().join("app.apk");
        fs::write(&apk_path, b"PK\x03\x04test payload").unwrap();
        let install = install_apk(&socket, &apk_path, 0).unwrap();
        assert!(!install.ok);
        assert!(install.message.contains("not running"));
        assert!(found_stopped(&Ok(install)));
        // A cancelled report does not stop the daemon, nor start a cold cell.
        let diagnostics = ControlRequest::Diagnostics {
            package: None,
            user: 0,
            lines: 200,
            crashes: true,
        };
        let mut cancelled = UnixStream::connect(&socket).unwrap();
        cancelled
            .write_all(&serde_json::to_vec(&diagnostics).unwrap())
            .unwrap();
        cancelled.shutdown(std::net::Shutdown::Both).unwrap();
        drop(cancelled);
        let report = request(&socket, &diagnostics).unwrap();
        assert!(!report.ok);
        assert_eq!(report.state, CellState::Stopped);
        assert!(report.message.contains("not running"));
        for _ in 0..2 {
            let stopped = request(&socket, &ControlRequest::Stop).unwrap();
            assert!(stopped.ok);
            assert_eq!(stopped.state, CellState::Stopped);
        }

        shutdown.request().unwrap();
        thread.join().unwrap().unwrap();
        assert!(!socket.exists());
        assert!(found_stopped(&install_apk(&socket, &apk_path, 0)));
        let missing = directory.path().join("none.apk");
        assert!(!found_stopped(&install_apk(&socket, &missing, 0)));
    }
}
