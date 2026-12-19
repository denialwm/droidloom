//! Android follows the host's dark or light theme and Material You accent color.
//! The desktop portal's `org.freedesktop.appearance` `color-scheme` is 1 when
//! the user prefers dark, and `accent-color` is an `(f64, f64, f64)` sRGB tuple
//! in `[0.0, 1.0]`. Both are synced at start and on each change.

use std::path::{Path, PathBuf};
use std::thread;
use std::time::Duration;

use async_io::Timer;
use droidloom_supervisor::control::{ControlRequest, request};
use futures_lite::{StreamExt, future};
use zbus::message::Type;
use zbus::zvariant::{OwnedValue, Value};
use zbus::{Connection, MatchRule, MessageStream, Proxy};

const PORTAL: &str = "org.freedesktop.portal.Desktop";
const PATH: &str = "/org/freedesktop/portal/desktop";
const SETTINGS: &str = "org.freedesktop.portal.Settings";
const NAMESPACE: &str = "org.freedesktop.appearance";
const COLOR_SCHEME_KEY: &str = "color-scheme";
const ACCENT_COLOR_KEY: &str = "accent-color";
/// Wait before trying again while the session bus, the portal or Android is
/// not there.
const RETRY: Duration = Duration::from_secs(2);

/// Follows the theme and accent color on its own thread for the life of the process.
pub fn follow(socket: PathBuf) {
    let spawned = thread::Builder::new()
        .name("droidloom-theme".into())
        .spawn(move || {
            future::block_on(async {
                loop {
                    if let Err(error) = watch(&socket).await {
                        eprintln!("droidloom-applications: theme follow deferred: {error}");
                    }
                    Timer::after(RETRY).await;
                }
            });
        });
    if let Err(error) = spawned {
        eprintln!("droidloom-applications: theme follow unavailable: {error}");
    }
}

async fn watch(socket: &Path) -> zbus::Result<()> {
    let bus = Connection::session().await?;
    let rule = MatchRule::builder()
        .msg_type(Type::Signal)
        .interface(SETTINGS)?
        .member("SettingChanged")?
        .path(PATH)?
        .build();
    let mut changes = MessageStream::for_match_rule(rule, &bus, Some(16)).await?;
    let portal = Proxy::new(&bus, PORTAL, PATH, SETTINGS).await?;
    let scheme: OwnedValue = portal.call("ReadOne", &(NAMESPACE, COLOR_SCHEME_KEY)).await?;
    let mut pending_night = Some(is_dark(&scheme));
    let mut pending_accent = match portal
        .call::<_, _, OwnedValue>("ReadOne", &(NAMESPACE, ACCENT_COLOR_KEY))
        .await
    {
        Ok(value) => accent_srgb(&value),
        // Non-Denial portals may not publish accent-color; never block color-scheme sync.
        Err(_) => None,
    };
    let mut reported_night = false;
    let mut reported_accent = false;
    loop {
        if let Some(night) = pending_night {
            match request(socket, &ControlRequest::SetNightMode { night }) {
                Ok(response) if response.ok => {
                    pending_night = None;
                    reported_night = false;
                }
                // Android is stopped or still booting: once in the log, then quietly.
                Ok(response) if !reported_night => {
                    eprintln!("droidloom-applications: theme deferred: {}", response.message);
                    reported_night = true;
                }
                Err(error) if !reported_night => {
                    eprintln!("droidloom-applications: theme deferred: {error}");
                    reported_night = true;
                }
                _ => {}
            }
        }
        if let Some(srgb) = pending_accent {
            match request(socket, &ControlRequest::SetAccentColor { srgb }) {
                Ok(response) if response.ok => {
                    pending_accent = None;
                    reported_accent = false;
                }
                Ok(response) if !reported_accent => {
                    eprintln!(
                        "droidloom-applications: accent deferred: {}",
                        response.message
                    );
                    reported_accent = true;
                }
                Err(error) if !reported_accent => {
                    eprintln!("droidloom-applications: accent deferred: {error}");
                    reported_accent = true;
                }
                _ => {}
            }
        }
        let has_pending = pending_night.is_some() || pending_accent.is_some();
        let next = async { Some(changes.next().await) };
        let message = if has_pending {
            future::or(next, async {
                Timer::after(RETRY).await;
                None
            })
            .await
        } else {
            next.await
        };
        let Some(message) = message else { continue };
        let message = message.ok_or_else(|| zbus::Error::Failure("session bus closed".into()))??;
        let (namespace, key, value): (String, String, OwnedValue) = message.body().deserialize()?;
        if namespace == NAMESPACE {
            if key == COLOR_SCHEME_KEY {
                pending_night = Some(is_dark(&value));
            } else if key == ACCENT_COLOR_KEY {
                if let Some(srgb) = accent_srgb(&value) {
                    pending_accent = Some(srgb);
                }
            }
        }
    }
}

fn is_dark(scheme: &Value<'_>) -> bool {
    match scheme {
        Value::U32(1) => true,
        Value::Value(inner) => is_dark(inner),
        _ => false,
    }
}

fn accent_srgb(value: &Value<'_>) -> Option<u32> {
    match value {
        Value::Value(inner) => accent_srgb(inner),
        Value::Structure(structure) => {
            let [Value::F64(r), Value::F64(g), Value::F64(b)] = structure.fields() else {
                return None;
            };
            let channel = |c: f64| -> Option<u32> {
                if !c.is_finite() || !(0.0..=1.0).contains(&c) {
                    return None;
                }
                #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                Some((c * 255.0).round() as u32)
            };
            let (r, g, b) = (channel(*r)?, channel(*g)?, channel(*b)?);
            Some((r << 16) | (g << 8) | b)
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::{accent_srgb, is_dark};
    use zbus::zvariant::{Structure, Value};

    #[test]
    fn only_prefer_dark_is_night() {
        assert!(is_dark(&Value::U32(1)));
        assert!(!is_dark(&Value::U32(0)));
        assert!(!is_dark(&Value::U32(2)));
        assert!(!is_dark(&Value::from("dark")));
    }

    #[test]
    fn portal_accent_tuple_converts_to_24_bit_srgb_and_rejects_out_of_range() {
        let blue = Value::from(Structure::from((0.0_f64, 0.5_f64, 1.0_f64)));
        assert_eq!(accent_srgb(&blue), Some(0x0080FF));

        let white = Value::from(Structure::from((1.0_f64, 1.0_f64, 1.0_f64)));
        assert_eq!(accent_srgb(&white), Some(0xFFFFFF));

        let invalid = Value::from(Structure::from((-0.1_f64, 0.5_f64, 0.5_f64)));
        assert_eq!(accent_srgb(&invalid), None);

        let nan = Value::from(Structure::from((f64::NAN, 0.5_f64, 0.5_f64)));
        assert_eq!(accent_srgb(&nan), None);

        assert_eq!(accent_srgb(&Value::U32(0x123456)), None);
    }
}
