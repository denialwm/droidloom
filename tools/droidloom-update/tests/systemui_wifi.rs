//! Run SystemUI's Wi-Fi rules against a model of Android's Wi-Fi on the host.
use std::{path::Path, process::Command};

fn checked(command: &mut Command) {
    let result = command.output().expect("test build tool is installed");
    assert!(
        result.status.success(),
        "{}{}",
        String::from_utf8_lossy(&result.stdout),
        String::from_utf8_lossy(&result.stderr)
    );
}

#[test]
#[ignore = "requires a host JDK"]
fn droidloom_network_survives_host_offline_at_boot() {
    let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let systemui = repo.join("android/framework/droidloom-systemui");
    let temp = tempfile::tempdir().unwrap();
    checked(
        Command::new("javac")
            .args(["-Xlint:all", "-Werror", "-d"])
            .arg(temp.path())
            .arg(systemui.join("src/com/android/systemui/wifi/DroidloomNetwork.java"))
            .arg(systemui.join("tests/wifi/DroidloomNetworkTest.java")),
    );
    checked(
        Command::new("timeout")
            .args(["10s", "java", "-cp"])
            .arg(temp.path())
            .arg("com.android.systemui.wifi.DroidloomNetworkTest"),
    );
}
