//! Count known Android framework diagnostics in a UID-filtered logcat stream.
//! No app instrumentation, arguments, or return values. See tools/README.md.
use std::collections::BTreeMap;
use std::io::{self, BufRead, Read};
use std::process::ExitCode;

type Counts = BTreeMap<&'static str, u64>;

// Match the pinned TelephonyManager.java and SubscriptionManager.java log sites.
// Keep labels static. Even text under a framework tag can be app-controlled.
fn diagnostic(tag: &str, message: &str) -> Option<&'static str> {
    match tag {
        "TelephonyManager" => {
            if message.starts_with("getDataNetworkType: ") {
                Some("TelephonyManager.getDataNetworkType")
            } else if message.starts_with("getSimState: default sim:") {
                Some("TelephonyManager.getSimState")
            } else if message.starts_with("Error in getSimStateForSlotIndex: ") {
                Some("TelephonyManager.getSimStateForSlotIndex")
            } else if message.starts_with("Error in getUiccCardsInfo: ") {
                Some("TelephonyManager.getUiccCardsInfo")
            } else if message.starts_with("getCarrierPrivilegeStatus RemoteException") {
                Some("TelephonyManager.getCarrierPrivilegeStatus")
            } else {
                None
            }
        }
        "SubscriptionManager" => {
            if message.starts_with("addOnSubscriptionsChangedListener: ") {
                Some("SubscriptionManager.addOnSubscriptionsChangedListener")
            } else if message.starts_with("[getActiveSubscriptionInfo]") {
                Some("SubscriptionManager.getActiveSubscriptionInfo")
            } else if message.starts_with("[getActiveSubscriptionInfoForSimSlotIndex]") {
                Some("SubscriptionManager.getActiveSubscriptionInfoForSimSlotIndex")
            } else {
                None
            }
        }
        _ => None,
    }
}

// logcat -v threadtime -v epoch -v uid. Verify the UID again here, even
// when the collector was asked for only one Android application.
fn event(line: &str, uid: u32) -> Option<&'static str> {
    let (header, message) = line.split_once(": ")?;
    let mut fields = header.split_ascii_whitespace();
    let (seconds, fraction) = fields.next()?.split_once('.')?;
    seconds.parse::<u64>().ok()?;
    fraction.parse::<u32>().ok()?;
    if fields.next()?.parse::<u32>().ok()? != uid {
        return None;
    }
    fields.next()?.parse::<u32>().ok()?; // PID
    fields.next()?.parse::<u32>().ok()?; // TID
    let level = fields.next()?;
    let tag = fields.next()?;
    if fields.next().is_some() || !matches!(level, "E" | "W" | "I" | "D" | "V") {
        return None;
    }
    diagnostic(tag, message.trim_start())
}

fn summarize(mut input: impl BufRead, uid: u32) -> io::Result<Counts> {
    // Android log entries are at most 5 KiB plus the logcat header.
    const LIMIT: u64 = 8192;
    let mut counts = Counts::new();
    let mut line = Vec::new();
    loop {
        line.clear();
        let length = input.by_ref().take(LIMIT).read_until(b'\n', &mut line)?;
        if length == 0 {
            return Ok(counts);
        }
        if length as u64 == LIMIT && !line.ends_with(b"\n") {
            input.skip_until(b'\n')?;
            continue;
        }
        if let Ok(text) = std::str::from_utf8(&line) {
            if let Some(name) = event(text, uid) {
                *counts.entry(name).or_default() += 1;
            }
        }
    }
}

fn main() -> ExitCode {
    let mut args = std::env::args().skip(1);
    let Some(uid) = args
        .next()
        .and_then(|v| v.parse::<u32>().ok())
        .filter(|uid| (10_000..=19_999).contains(&(uid % 100_000)) && args.next().is_none())
    else {
        eprintln!("usage: droidloom-telephony-report ANDROID_APP_UID < filtered-logcat");
        return ExitCode::FAILURE;
    };
    let Ok(counts) = summarize(io::stdin().lock(), uid) else {
        eprintln!("could not read diagnostic stream");
        return ExitCode::FAILURE;
    };
    println!("Framework log entries by method (silent calls are unobservable)");
    if counts.is_empty() {
        println!("No matching diagnostics observed");
    }
    for (name, count) in counts {
        println!("{name}\t{count}");
    }
    ExitCode::SUCCESS
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_across_process_restarts_without_retaining_values() {
        let data = b"--------- beginning of main\n\
            1797037317.567 10123 1130 1144 E TelephonyManager: getDataNetworkType: ITelephony interface is not up yet\n\
            1797037317.569 10123 2030 2044 E TelephonyManager: getDataNetworkType: private text\n\
            --------- beginning of radio\n\
            1797037318.045 10123 2030 2044 D TelephonyManager: getSimState: default sim:private value\n\
            1797037319.112 10123 2030 2044 E SubscriptionManager: addOnSubscriptionsChangedListener: private data\n";
        assert_eq!(
            summarize(&data[..], 10123).unwrap(),
            BTreeMap::from([
                ("TelephonyManager.getDataNetworkType", 2),
                ("TelephonyManager.getSimState", 1),
                ("SubscriptionManager.addOnSubscriptionsChangedListener", 1),
            ])
        );
    }

    #[test]
    fn skips_overlong_records_and_resumes_at_next_line() {
        let mut data = b"100.000 10123 1 1 E TelephonyManager: getDataNetworkType: ".to_vec();
        data.resize(10_000, b'x');
        data.extend_from_slice(
            b"\n100.001 10123 1 1 E TelephonyManager: Error in getUiccCardsInfo: failed\n",
        );
        assert_eq!(
            summarize(&data[..], 10123).unwrap(),
            BTreeMap::from([("TelephonyManager.getUiccCardsInfo", 1)])
        );
    }

    #[test]
    fn ignores_other_uids_tags_continuations_and_unknown_fields() {
        let data =
            b"1797037317.567 110123 1130 1144 E TelephonyManager: getDataNetworkType: failed\n\
            1797037317.567 10123 1130 1144 E AnyApp: getDataNetworkType: failed\n\
            getSimState: default sim:private\n\
            1797037317.567 10123 1130 1144 E TelephonyManager: unknownMethod: private\n\
            1797037317.567 10123 1130 1144 E TelephonyManager: getSimStateOther: private\n\
            \xffbad input\n";
        assert!(summarize(&data[..], 10123).unwrap().is_empty());
    }
}
