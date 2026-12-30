//! Droidloom as this window reaches it: droidloomd's control socket, one
//! JSON request and one JSON answer per connection, and `droidloomctl` to
//! start and stop the whole runtime, as a user does from a terminal. Every
//! call blocks: the window makes them off its main thread.

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use serde_json::{Value, json};
use sha2::{Digest, Sha256};

const SOCKET: &str = "/run/droidloom/control.sock";
const SPEC: &str = "/etc/droidloom/cell.json";
/// Google's uncertified-device registration page.
pub const GOOGLE_UNCERTIFIED_URL: &str = "https://www.google.com/android/uncertified";
/// braun's D-Bus activation file: braun serves the cameras, not the webcams.
const BRAUN_SERVICE: &str = "/usr/share/dbus-1/system-services/org.braun.service";
/// droidloomd answers one request at a time, and reading the apps or
/// opening one may wait for Android to start.
const ANSWER: Duration = Duration::from_secs(150);
const MAX_ANSWER: u64 = 8 << 20;

/// Android, as droidloomd says.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum State {
    /// droidloomd does not run: Droidloom is off.
    Off,
    /// Not running; why it ended, when it did not end on request.
    Stopped(Option<String>),
    /// Running, apps not ready to open yet.
    Starting,
    /// Apps can be opened; Android's version, as "17".
    Ready(Option<String>),
}

/// Figures about a running Android, for the status line.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Figures {
    /// Since Android started.
    pub up: Option<Duration>,
    /// From its start until apps could open; None while it boots.
    pub boot: Option<Duration>,
    /// Memory charged to Android, without the file cache.
    pub memory: Option<u64>,
    /// The processes Android runs for apps.
    pub app_processes: Option<u64>,
}

/// The OpenGL driver Android games start with.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GamesDriver {
    /// ANGLE, over the Vulkan driver.
    Angle,
    /// Mesa's own OpenGL driver.
    Mesa,
}

/// How Android apps draw.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Renderer {
    /// Vulkan where the GPU meets its requirements, else OpenGL.
    Automatic,
    Opengl,
    Vulkan,
}

/// The renderer chosen, and whether apps starting now draw with Vulkan.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RendererState {
    pub choice: Renderer,
    pub vulkan: bool,
}

/// Google Play uncertified-device registration state for the running Android.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GoogleRegistration {
    /// Google apps are active and Google assigned this check-in ID.
    Ready(String),
    /// Google apps are installed, waiting for Play services to check in.
    Waiting,
    /// Bare AOSP, microG, or an older daemon: registration does not apply.
    NotApplicable,
}

/// One app in Android's launcher.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct App {
    pub name: String,
    pub package: String,
    /// The launcher activity, `package/class`.
    pub component: String,
}

/// What Droidloom says about one app.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Details {
    pub version: String,
    /// Part of Android itself.
    pub system: bool,
    /// It may run in the background; None when Droidloom does not say.
    pub background: Option<bool>,
    /// Android keeps it running in the background: it cannot be restricted.
    pub background_fixed: bool,
    /// Its task keeps running while its window is hidden; None when this
    /// Droidloom is too old to say.
    pub keep_running: Option<bool>,
    /// Milliseconds since the epoch.
    pub installed_ms: i64,
    pub updated_ms: i64,
    /// Bytes of code, of data without the cache, and of cache.
    pub app_bytes: u64,
    pub data_bytes: u64,
    pub cache_bytes: u64,
}

/// A package action droidloomd takes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    AllowBackground,
    RestrictBackground,
    KeepRunning,
    StopWhenHidden,
    /// Stops all of its processes, as Android's Force stop.
    Stop,
    ClearCache,
    /// Deletes all of its data, as if newly installed.
    ClearData,
    Uninstall,
    /// Opens Android's own App info for it in a window.
    Settings,
}

impl Action {
    fn wire(self) -> &'static str {
        match self {
            Action::AllowBackground => "allow_background",
            Action::RestrictBackground => "restrict_background",
            Action::KeepRunning => "keep_running",
            Action::StopWhenHidden => "stop_when_hidden",
            Action::Stop => "stop",
            Action::ClearCache => "clear_cache",
            Action::ClearData => "clear_data",
            Action::Uninstall => "uninstall",
            Action::Settings => "settings",
        }
    }
}

/// Asks droidloomd and waits for its answer.
fn ask(request: &Value) -> Result<Value, String> {
    let mut stream =
        UnixStream::connect(SOCKET).map_err(|_| "Droidloom does not run".to_owned())?;
    let text = (|| {
        stream.set_read_timeout(Some(ANSWER))?;
        stream.write_all(&serde_json::to_vec(request)?)?;
        stream.shutdown(std::net::Shutdown::Write)?;
        let mut text = String::new();
        (&mut stream).take(MAX_ANSWER).read_to_string(&mut text)?;
        Ok::<_, std::io::Error>(text)
    })()
    .map_err(|error| error.to_string())?;
    let answer: Value = serde_json::from_str(text.trim()).map_err(|error| error.to_string())?;
    if answer["ok"] == true {
        Ok(answer)
    } else {
        Err(answer["message"]
            .as_str()
            .unwrap_or("Droidloom did not answer")
            .to_owned())
    }
}

/// Whether Android runs, and how. Cheap: droidloomd only reads files for
/// it.
pub fn state() -> (State, Figures) {
    match ask(&json!({"command": "stats"})) {
        Err(_) => (State::Off, Figures::default()),
        Ok(answer) => (state_of(&answer), figures_of(&answer)),
    }
}

fn figures_of(answer: &Value) -> Figures {
    let stats = &answer["stats"];
    Figures {
        up: stats["uptime_ms"].as_u64().map(Duration::from_millis),
        boot: stats["ready_ms"].as_u64().map(Duration::from_millis),
        memory: stats["memory_bytes"].as_u64(),
        app_processes: stats["app_processes"].as_u64(),
    }
}

fn state_of(answer: &Value) -> State {
    let Some(stats) = answer.get("stats") else {
        // "cell is stopped" when nothing ended it.
        let why = answer["message"]
            .as_str()
            .filter(|message| *message != "cell is stopped")
            .map(str::to_owned);
        return State::Stopped(why);
    };
    if stats["ready"] == true {
        State::Ready(stats["android_version"].as_str().map(str::to_owned))
    } else {
        State::Starting
    }
}

/// Android's launcher apps, by name.
pub fn apps() -> Result<Vec<App>, String> {
    let answer = ask(&json!({"command": "list_applications", "user": 0}))?;
    Ok(apps_of(&answer))
}

fn apps_of(answer: &Value) -> Vec<App> {
    let mut apps: Vec<App> = answer["applications"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|app| {
            Some(App {
                name: app["name"].as_str()?.to_owned(),
                package: app["package"].as_str()?.to_owned(),
                component: app["component"].as_str()?.to_owned(),
            })
        })
        .collect();
    apps.sort_by_cached_key(|app| (app.name.to_lowercase(), app.component.clone()));
    apps
}

/// What Droidloom says about `package`.
pub fn details(package: &str) -> Result<Details, String> {
    let answer = ask(&json!({
        "command": "application_details",
        "package": package,
        "user": 0,
    }))?;
    Ok(details_of(&answer["application"]))
}

fn details_of(app: &Value) -> Details {
    Details {
        version: app["version"].as_str().unwrap_or_default().to_owned(),
        system: app["system"] == true,
        background: app["background"].as_bool(),
        background_fixed: app["background_fixed"] == true,
        keep_running: app["keep_running"].as_bool(),
        installed_ms: app["installed_ms"].as_i64().unwrap_or(0),
        updated_ms: app["updated_ms"].as_i64().unwrap_or(0),
        app_bytes: app["app_bytes"].as_u64().unwrap_or(0),
        data_bytes: app["data_bytes"].as_u64().unwrap_or(0),
        cache_bytes: app["cache_bytes"].as_u64().unwrap_or(0),
    }
}

/// The OpenGL driver games start with; Android must run.
pub fn games_driver() -> Result<GamesDriver, String> {
    let answer = ask(&json!({"command": "games_driver"}))?;
    match answer["games_driver"].as_str() {
        Some("angle") => Ok(GamesDriver::Angle),
        Some("mesa") => Ok(GamesDriver::Mesa),
        _ => Err("Droidloom did not say the driver".to_owned()),
    }
}

/// Starts games on `driver` from now on; open games keep theirs until they
/// start again.
pub fn set_games_driver(driver: GamesDriver) -> Result<(), String> {
    let driver = match driver {
        GamesDriver::Angle => "angle",
        GamesDriver::Mesa => "mesa",
    };
    ask(&json!({"command": "set_games_driver", "driver": driver})).map(drop)
}

/// How apps draw; Android must run.
pub fn renderer() -> Result<RendererState, String> {
    renderer_of(&ask(&json!({"command": "renderer"}))?)
}

/// Apps draw with `choice` from their next start.
pub fn set_renderer(choice: Renderer) -> Result<RendererState, String> {
    let renderer = match choice {
        Renderer::Automatic => "automatic",
        Renderer::Opengl => "opengl",
        Renderer::Vulkan => "vulkan",
    };
    renderer_of(&ask(
        &json!({"command": "set_renderer", "renderer": renderer}),
    )?)
}

fn renderer_of(answer: &Value) -> Result<RendererState, String> {
    let state = &answer["renderer"];
    let choice = match state["choice"].as_str() {
        Some("automatic") => Renderer::Automatic,
        Some("opengl") => Renderer::Opengl,
        Some("vulkan") => Renderer::Vulkan,
        _ => return Err("Droidloom did not say the renderer".to_owned()),
    };
    Ok(RendererState {
        choice,
        vulkan: state["vulkan"].as_bool().unwrap_or(false),
    })
}

/// Takes `action` on `package`.
pub fn act(package: &str, action: Action) -> Result<(), String> {
    ask(&json!({
        "command": "application_action",
        "package": package,
        "user": 0,
        "action": action.wire(),
    }))
    .map(drop)
}

/// Reads Google's uncertified-device registration ID from the running Android.
pub fn google_id() -> GoogleRegistration {
    google_id_of(ask(&json!({"command": "google_id"})))
}

fn google_id_of(answer: Result<Value, String>) -> GoogleRegistration {
    match answer {
        Ok(answer) => match answer["google_id"].as_str().filter(|id| !id.is_empty()) {
            Some(id) => GoogleRegistration::Ready(id.to_owned()),
            None => GoogleRegistration::NotApplicable,
        },
        Err(why) if why.contains("not given this Android an ID yet") => GoogleRegistration::Waiting,
        Err(_) => GoogleRegistration::NotApplicable,
    }
}

/// Clears only Google Play Store and Google Play services storage so they pick
/// up a new registration, then restarts Android.
pub fn clear_google_play_and_restart() -> Result<(), String> {
    act("com.android.vending", Action::ClearData)?;
    act("com.google.android.gms", Action::ClearData)?;
    restart()
}

/// Opens `app` in its window.
pub fn open(app: &App) -> Result<(), String> {
    ask(&json!({
        "command": "launch",
        "spec": SPEC,
        "package": app.package,
        "component": app.component,
        "user": 0,
    }))
    .map(drop)
}

/// Starts the whole runtime, as `droidloomctl start`, without waiting for
/// Android: the window follows it starting.
pub fn start() -> Result<(), String> {
    droidloomctl(&["start", "--no-wait"])
}

/// Starts Android afresh, as `droidloomctl restart`: its apps close, and
/// open again on a tap.
pub fn restart() -> Result<(), String> {
    droidloomctl(&["restart", "--no-wait"])
}

/// Stops the whole runtime, as `droidloomctl stop`.
pub fn stop() -> Result<(), String> {
    droidloomctl(&["stop"])
}

fn droidloomctl(args: &[&str]) -> Result<(), String> {
    let output = Command::new("droidloomctl")
        .args(args)
        .stdin(Stdio::null())
        .output()
        .map_err(|error| format!("droidloomctl: {error}"))?;
    if output.status.success() {
        return Ok(());
    }
    let said = String::from_utf8_lossy(&output.stderr);
    let line = said.lines().rev().find(|line| !line.trim().is_empty());
    Err(line
        .map(|line| line.trim_start_matches("droidloomctl: ").to_owned())
        .unwrap_or_else(|| format!("droidloomctl ended with {}", output.status)))
}

/// Droidloom's own settings file for the presenter:
/// `$XDG_CONFIG_HOME/droidloom/density-v1.json`. It watches it, so open
/// apps follow a change at once.
fn densities_file() -> Option<PathBuf> {
    config_file("density-v1.json")
}

/// The switch the device broker reads before it serves a webcam:
/// `$XDG_CONFIG_HOME/droidloom/camera-v1.json`. It reads it every few
/// seconds, so Android hears of the change at once.
fn webcams_file() -> Option<PathBuf> {
    config_file("camera-v1.json")
}

fn config_file(name: &str) -> Option<PathBuf> {
    std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".config")))
        .map(|config| config.join("droidloom").join(name))
}

/// Writes `value` to `file` whole, through a file beside it.
fn write_json(file: &Path, value: &Value) -> Result<(), String> {
    let written = (|| {
        if let Some(folder) = file.parent() {
            std::fs::create_dir_all(folder)?;
        }
        let temporary = file.with_extension("json.tmp");
        std::fs::write(&temporary, serde_json::to_vec_pretty(value)?)?;
        std::fs::rename(&temporary, file)
    })();
    written.map_err(|error| error.to_string())
}

/// Whether Android apps may use this computer's webcams; off until the
/// user turns it on. `None` where braun serves the cameras: phones keep
/// theirs without this switch.
pub fn webcams() -> Option<bool> {
    if Path::new(BRAUN_SERVICE).is_file() {
        return None;
    }
    Some(webcams_in(&webcams_file()?))
}

fn webcams_in(file: &Path) -> bool {
    std::fs::read(file)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
        .and_then(|switch| switch["webcams"].as_bool())
        .unwrap_or(false)
}

/// Lets Android apps use the webcams, or takes them away, open ones too.
pub fn set_webcams(on: bool) -> Result<(), String> {
    write_json(
        &webcams_file().ok_or("No home folder")?,
        &json!({"webcams": on}),
    )
}

/// The densities the presenter lays apps out at by the screen they are on,
/// in dots per inch per unit of the screen's scale: one for every screen,
/// and one for some screens by connector.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Densities {
    /// None while nothing is chosen.
    pub every: Option<f64>,
    pub outputs: BTreeMap<String, f64>,
}

pub fn densities() -> Densities {
    densities_file()
        .map(|file| densities_in(&file))
        .unwrap_or_default()
}

fn densities_in(file: &Path) -> Densities {
    let file = read_densities(file);
    Densities {
        every: file["dpiPerScale"].as_f64(),
        outputs: file["outputs"]
            .as_object()
            .into_iter()
            .flatten()
            .filter_map(|(name, value)| Some((name.clone(), value.as_f64()?)))
            .collect(),
    }
}

fn read_densities(file: &Path) -> Value {
    std::fs::read(file)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
        .filter(Value::is_object)
        .unwrap_or_else(|| json!({}))
}

/// Lays apps out at `per_scale` on every screen, or with `output` on that
/// one alone; None for a screen drops its own, so it takes every screen's.
pub fn set_density(output: Option<&str>, per_scale: Option<f64>) -> Result<(), String> {
    let file = densities_file().ok_or("No home folder")?;
    set_density_in(&file, output, per_scale)
}

fn set_density_in(file: &Path, output: Option<&str>, per_scale: Option<f64>) -> Result<(), String> {
    let mut densities = read_densities(file);
    match (output, per_scale) {
        (None, per_scale) => densities["dpiPerScale"] = json!(per_scale),
        (Some(name), Some(per_scale)) => {
            if !densities["outputs"].is_object() {
                densities["outputs"] = json!({});
            }
            densities["outputs"][name] = json!(per_scale);
        }
        (Some(name), None) => {
            if let Some(outputs) = densities["outputs"].as_object_mut() {
                outputs.remove(name);
            }
        }
    }
    write_json(file, &densities)
}

/// The icon Droidloom's catalog put on the host for `component`:
/// `droidloom-<id>.png` among the user's 128 px hicolor icons.
pub fn icon(component: &str) -> Option<PathBuf> {
    let data = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .or_else(|| {
            std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".local/share"))
        })?;
    let path = data
        .join("icons/hicolor/128x128/apps")
        .join(format!("droidloom-{}.png", application_id(0, component)));
    path.is_file().then_some(path)
}

/// The ID Droidloom's catalog names a launcher activity of an Android user
/// by, as `droidloom_contracts::applications::application_id` makes it.
fn application_id(user: u32, component: &str) -> String {
    let mut digest = Sha256::new();
    digest.update(user.to_le_bytes());
    digest.update([0]);
    digest.update(component.as_bytes());
    digest.finalize()[..16]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn webcams_stay_off_until_turned_on() {
        let folder =
            std::env::temp_dir().join(format!("droidloom-gui-webcams-{}", std::process::id()));
        let file = folder.join("droidloom/camera-v1.json");
        assert!(!webcams_in(&file));
        write_json(&file, &json!({"webcams": true})).unwrap();
        assert!(webcams_in(&file));
        write_json(&file, &json!({"webcams": false})).unwrap();
        assert!(!webcams_in(&file));
        std::fs::write(&file, "{").unwrap();
        assert!(!webcams_in(&file));
        std::fs::remove_dir_all(&folder).unwrap();
    }

    #[test]
    fn a_screen_has_a_density_of_its_own_until_it_is_dropped() {
        let folder =
            std::env::temp_dir().join(format!("droidloom-gui-density-{}", std::process::id()));
        let file = folder.join("droidloom/density-v1.json");
        assert_eq!(densities_in(&file), Densities::default());

        set_density_in(&file, Some("DSI-1"), Some(140.0)).unwrap();
        let densities = densities_in(&file);
        assert_eq!(densities.every, None);
        assert_eq!(densities.outputs["DSI-1"], 140.0);

        set_density_in(&file, None, Some(264.5)).unwrap();
        let densities = densities_in(&file);
        assert_eq!(densities.every, Some(264.5));
        assert_eq!(densities.outputs["DSI-1"], 140.0);

        set_density_in(&file, Some("DSI-1"), None).unwrap();
        let densities = densities_in(&file);
        assert_eq!(densities.every, Some(264.5));
        assert!(densities.outputs.is_empty());
        std::fs::remove_dir_all(&folder).unwrap();
    }

    #[test]
    fn icons_carry_the_catalogs_id() {
        assert_eq!(
            application_id(0, "org.mozilla.firefox/org.mozilla.fenix.HomeActivity"),
            "9051d914308e4ce692296d67fbb969a2"
        );
    }

    #[test]
    fn states_read_as_droidloomd_says_them() {
        assert_eq!(
            state_of(&json!({"ok": true, "message": "cell is stopped"})),
            State::Stopped(None)
        );
        assert_eq!(
            state_of(&json!({"ok": true, "message": "Android exited: out of memory"})),
            State::Stopped(Some("Android exited: out of memory".into()))
        );
        assert_eq!(
            state_of(&json!({"ok": true, "stats": {"ready": false, "uptime_ms": 10}})),
            State::Starting
        );
        assert_eq!(
            state_of(&json!({"ok": true, "stats": {"ready": true, "android_version": "17"}})),
            State::Ready(Some("17".into()))
        );
    }

    #[test]
    fn apps_come_by_name() {
        let apps = apps_of(&json!({"applications": [
            {"name": "zoo", "package": "a.z", "component": "a.z/.Main", "icon_key": ""},
            {"name": "Alpha", "package": "a.a", "component": "a.a/.Main", "icon_key": ""},
            {"name": "broken"}
        ]}));
        let names: Vec<_> = apps.iter().map(|app| app.name.as_str()).collect();
        assert_eq!(names, ["Alpha", "zoo"]);
    }

    #[test]
    fn an_older_droidloom_does_not_say_keep_running() {
        let details = details_of(&json!({"version": "1.0", "background": true}));
        assert_eq!(details.keep_running, None);
        assert_eq!(details.background, Some(true));
        let details = details_of(&json!({"keep_running": true, "background_fixed": true}));
        assert_eq!(details.keep_running, Some(true));
        assert!(details.background_fixed);
    }

    #[test]
    fn figures_come_only_while_running() {
        assert_eq!(
            figures_of(&json!({"ok": true, "message": "cell is stopped"})),
            Figures::default()
        );
        let figures = figures_of(&json!({"ok": true, "stats": {
            "ready": true, "uptime_ms": 90_000, "memory_bytes": 2_500_000_000_u64,
            "app_processes": 12, "ready_ms": 8_400
        }}));
        assert_eq!(figures.boot, Some(Duration::from_millis(8_400)));
        assert_eq!(figures.up, Some(Duration::from_secs(90)));
        assert_eq!(figures.memory, Some(2_500_000_000));
        assert_eq!(figures.app_processes, Some(12));
    }

    #[test]
    fn google_registration_distinguishes_ready_waiting_and_absent() {
        assert_eq!(
            google_id_of(Ok(json!({
                "ok": true,
                "google_id": "1234567890123456789"
            }))),
            GoogleRegistration::Ready("1234567890123456789".into())
        );
        assert_eq!(
            google_id_of(Err(
                "Google has not given this Android an ID yet. Open the Play Store".into()
            )),
            GoogleRegistration::Waiting
        );
        assert_eq!(
            google_id_of(Err(
                "microG is active in Android; Google uncertified-device registration is only needed with droidloom-gapps".into()
            )),
            GoogleRegistration::NotApplicable
        );
        assert_eq!(
            google_id_of(Err(
                "Google Play services is not installed in Android".into()
            )),
            GoogleRegistration::NotApplicable
        );
        assert_eq!(
            google_id_of(Err("unknown variant `google_id`".into())),
            GoogleRegistration::NotApplicable
        );
    }
}
