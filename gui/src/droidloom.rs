//! Droidloom as this window reaches it: droidloomd's control socket, one
//! JSON request and one JSON answer per connection, and `droidloomctl` to
//! start and stop the whole runtime, as a user does from a terminal. Every
//! call blocks: the window makes them off its main thread.

use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::Duration;

use serde_json::{Value, json};
use sha2::{Digest, Sha256};

const SOCKET: &str = "/run/droidloom/control.sock";
const SPEC: &str = "/etc/droidloom/cell.json";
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
}

/// A package action droidloomd takes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    AllowBackground,
    RestrictBackground,
    KeepRunning,
    StopWhenHidden,
}

impl Action {
    fn wire(self) -> &'static str {
        match self {
            Action::AllowBackground => "allow_background",
            Action::RestrictBackground => "restrict_background",
            Action::KeepRunning => "keep_running",
            Action::StopWhenHidden => "stop_when_hidden",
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

/// Whether Android runs. Cheap: droidloomd only reads files for it.
pub fn state() -> State {
    match ask(&json!({"command": "stats"})) {
        Err(_) => State::Off,
        Ok(answer) => state_of(&answer),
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
    }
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
}
