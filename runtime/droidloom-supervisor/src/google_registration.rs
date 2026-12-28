//! The ID Google asks for to register an uncertified Android.
//!
//! Play services keeps it in its check-in settings, the same value as
//! `android_id` in its `gservices.db`, once Google has assigned one.

use super::{ControlError, hwui_renderer::in_cell};
use crate::{CellSpec, gapps};
use droidloom_contracts::gapps::Variant;

const CHECKIN: &str = "/data/data/com.google.android.gms/shared_prefs/Checkin.xml";

pub(super) fn id(spec: &CellSpec, pid: u32) -> Result<String, ControlError> {
    if gapps::active_variant(spec) == Some(Variant::Microg) {
        return Err(ControlError::Invalid(
            "microG is active in Android; Google uncertified-device registration is only needed \
             with droidloom-gapps"
                .into(),
        ));
    }
    if let Some(id) = in_cell(pid, &["/system/bin/cat", CHECKIN])
        .ok()
        .and_then(|settings| parse(&settings))
    {
        return Ok(id);
    }
    let installed = in_cell(
        pid,
        &[
            "/system/bin/cmd",
            "package",
            "path",
            "com.google.android.gms",
        ],
    )
    .is_ok_and(|path| path.contains("package:"));
    Err(ControlError::Invalid(
        if installed {
            "Google has not given this Android an ID yet. Open the Play Store with a working \
             internet connection, wait a minute, and run this again"
        } else {
            "Google Play services is not installed in Android; it comes with the droidloom-gapps \
             package"
        }
        .into(),
    ))
}

fn parse(settings: &str) -> Option<String> {
    let (_, rest) = settings.split_once("<string name=\"android_id\">")?;
    let (id, _) = rest.split_once('<')?;
    // Zero means Play services has not checked in with Google.
    (id.bytes().all(|byte| byte.is_ascii_digit()) && id.bytes().any(|byte| byte != b'0'))
        .then(|| id.to_owned())
}

#[cfg(test)]
mod tests {
    use super::parse;

    #[test]
    fn reads_the_id_among_other_settings() {
        let settings = "<?xml version='1.0' encoding='utf-8' standalone='yes' ?>\n<map>\n    \
            <long name=\"CheckinService_last_checkin_ms_unspecified\" value=\"1798000000000\" />\n    \
            <string name=\"android_id\">1234567890123456789</string>\n</map>\n";
        assert_eq!(parse(settings).as_deref(), Some("1234567890123456789"));
    }

    #[test]
    fn no_id_before_the_first_check_in() {
        for settings in [
            "",
            "<map />",
            "<string name=\"android_id\"></string>",
            "<string name=\"android_id\">0</string>",
            "<string name=\"android_id\">none</string>",
        ] {
            assert_eq!(parse(settings), None);
        }
    }
}
