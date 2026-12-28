//! Optional service add-ons (`droidloom-gapps` and `droidloom-microg`) for each
//! release: both are bound to the Android base images, not to a Droidloom
//! release. The worker holds each architecture's add-ons and caches; a release
//! reuses them while the base and add-on inputs stay unchanged, builds them
//! again when either moves, and packs them with the base's release as pkgrel,
//! so a newer base always upgrades them.
use super::{
    Architecture, Result, Version,
    base::{Decision, sha256},
    run,
    shipping::DOWNLOADS,
};
use serde::Deserialize;
use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    process::Command,
};

const ROLES: [&str; 3] = ["product", "system", "system_ext"];

/// `inputs.json` in the worker's Google apps folder. Relative paths are
/// resolved against that folder.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Inputs {
    /// Package version, for example 4.9.20260513.
    version: String,
    /// The LiteGapps archive and its reviewed SHA-256.
    archive: PathBuf,
    sha256: String,
    aapt2: PathBuf,
    apksigner: PathBuf,
    /// The architectures that get droidloom-gapps, with their native APKs.
    architectures: BTreeMap<String, Native>,
}

/// Pinned official microG APKs in `android/manifest/microg-lock.json`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct MicrogLock {
    schema_version: u32,
    version: String,
    #[allow(dead_code)]
    release_tag: String,
    #[allow(dead_code)]
    signer_sha256: String,
    gms_apk: LockedApk,
    companion_apk: LockedApk,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LockedApk {
    file: String,
    url: String,
    #[allow(dead_code)]
    size: u64,
    sha256: String,
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct Native {
    play_services_apk: Option<PathBuf>,
    play_store_apk: Option<PathBuf>,
    #[serde(default)]
    sync_adapters: bool,
}

/// The add-on manifest fields a release checks.
#[derive(Deserialize)]
struct Manifest {
    schema_version: u32,
    #[serde(default)]
    variant: Option<String>,
    #[serde(default)]
    layout: Option<String>,
    architecture: String,
    #[serde(default)]
    upstream_version: Option<String>,
    base_images: BTreeMap<String, Digest>,
    #[serde(default)]
    apks: Vec<ManifestApk>,
}

#[derive(Deserialize)]
struct ManifestApk {
    package: String,
    digest: Digest,
}

#[derive(Deserialize)]
struct Digest {
    sha256: String,
}

/// The worker folder named by `DROIDLOOM_GAPPS`.
pub fn folder() -> Result<PathBuf> {
    let root = std::env::var_os("DROIDLOOM_GAPPS")
        .map(PathBuf::from)
        .ok_or("DROIDLOOM_GAPPS names no Google apps folder (docs/BUILDING.md, \"Google apps in releases\")")?;
    if !root.is_absolute() || !root.join("inputs.json").is_file() {
        return Err(format!(
            "{} is not an absolute folder with inputs.json",
            root.display()
        )
        .into());
    }
    Ok(root)
}

/// The base release a pkgrel follows: 49 of base 0.1.0-49.
fn base_release(version: &str) -> Result<&str> {
    version
        .rsplit_once('-')
        .map(|(_, release)| release)
        .filter(|r| !r.is_empty() && r.bytes().all(|b| b.is_ascii_digit() || b == b'.'))
        .ok_or_else(|| format!("base version {version} has no release").into())
}

/// Whether the add-on in `addon` was built as an overlay for exactly these base images.
fn matches(addon: &Path, architecture: &str, images: &BTreeMap<String, String>) -> bool {
    let Ok(bytes) = fs::read(addon.join("manifest.json")) else {
        return false;
    };
    let Ok(manifest) = serde_json::from_slice::<Manifest>(&bytes) else {
        return false;
    };
    manifest.schema_version == 2
        && manifest.layout.as_deref() == Some("overlay")
        && manifest.variant.as_deref().unwrap_or("gapps") == "gapps"
        && manifest.architecture == architecture
        && ROLES.iter().all(|role| {
            manifest.base_images.get(*role).map(|d| &d.sha256) == images.get(&format!("{role}.img"))
        })
}

/// Whether the microG add-on in `addon` was built as an overlay for these base images and locked APKs.
fn matches_microg(
    addon: &Path,
    architecture: &str,
    images: &BTreeMap<String, String>,
    lock: &MicrogLock,
) -> bool {
    let Ok(bytes) = fs::read(addon.join("manifest.json")) else {
        return false;
    };
    let Ok(manifest) = serde_json::from_slice::<Manifest>(&bytes) else {
        return false;
    };
    let apk_hash = |package: &str| {
        manifest
            .apks
            .iter()
            .find(|apk| apk.package == package)
            .map(|apk| apk.digest.sha256.as_str())
    };
    manifest.schema_version == 2
        && manifest.layout.as_deref() == Some("overlay")
        && manifest.variant.as_deref() == Some("microg")
        && manifest.architecture == architecture
        && manifest.upstream_version.as_deref() == Some(lock.version.as_str())
        && apk_hash("com.google.android.gms") == Some(lock.gms_apk.sha256.as_str())
        && apk_hash("com.android.vending") == Some(lock.companion_apk.sha256.as_str())
        && ROLES.iter().all(|role| {
            manifest.base_images.get(*role).map(|d| &d.sha256) == images.get(&format!("{role}.img"))
        })
}

fn ensure_locked_apk(cache_dir: &Path, apk: &LockedApk) -> Result<PathBuf> {
    fs::create_dir_all(cache_dir)?;
    let path = cache_dir.join(&apk.file);
    if path.is_file() && sha256(&path)? == apk.sha256 {
        return Ok(path);
    }
    println!("Downloading {}...", apk.file);
    if !download(&apk.url, &path)? {
        return Err(format!("cannot download {}", apk.url).into());
    }
    if sha256(&path)? != apk.sha256 {
        let _ = fs::remove_file(&path);
        return Err(format!("{} checksum does not match microg-lock.json", apk.file).into());
    }
    Ok(path)
}

fn gapps_tool(repo: &Path) -> Command {
    let mut command = Command::new("cargo");
    command
        .current_dir(repo)
        .args(["run", "--locked", "-j", "1", "-p", "droidloom-gapps", "--"]);
    command
}

pub(crate) fn download(url: &str, path: &Path) -> Result<bool> {
    let partial = path.with_extension("partial");
    let status = Command::new("curl")
        .args([
            "--fail",
            "--silent",
            "--show-error",
            "--location",
            "--retry",
            "3",
        ])
        .arg("--output")
        .arg(&partial)
        .arg(url)
        .status()?;
    if !status.success() {
        let _ = fs::remove_file(&partial);
        return Ok(false);
    }
    fs::rename(&partial, path)?;
    Ok(true)
}

/// Builds the add-on again for the release's base images.
fn rebuild(
    repo: &Path,
    root: &Path,
    inputs: &Inputs,
    native: &Native,
    output: &Path,
    decision: &Decision,
    addon: &Path,
) -> Result<()> {
    let architecture = &decision.base.architecture;
    println!(
        "The {architecture} Android base moved to {}; building the Google apps add-on for it.",
        decision.base.version
    );
    let work = tempfile::Builder::new()
        .prefix("gapps-base-")
        .tempdir_in(root)?;
    let package = if decision.packed {
        output.join(decision.file())
    } else {
        let path = work.path().join(decision.file());
        if !download(&format!("{DOWNLOADS}/{}", decision.file()), &path)? {
            return Err(format!("cannot download the published {}", decision.file()).into());
        }
        path
    };
    run(Command::new("bsdtar")
        .arg("-xf")
        .arg(&package)
        .arg("-C")
        .arg(work.path())
        .args(ROLES.map(|role| format!("usr/lib/droidloom/images/images/{role}.img"))))?;
    let fresh = root.join("addons").join(format!("{architecture}.new"));
    if fresh.exists() {
        fs::remove_dir_all(&fresh)?;
    }
    let mut build = gapps_tool(repo);
    build
        .arg("build")
        .arg("--archive")
        .arg(root.join(&inputs.archive))
        .arg("--sha256")
        .arg(&inputs.sha256)
        .arg("--base")
        .arg(work.path().join("usr/lib/droidloom/images"))
        .arg("--output")
        .arg(&fresh)
        .arg("--aapt2")
        .arg(root.join(&inputs.aapt2))
        .arg("--apksigner")
        .arg(root.join(&inputs.apksigner));
    if let Some(apk) = &native.play_services_apk {
        build.arg("--play-services-apk").arg(root.join(apk));
    }
    if let Some(apk) = &native.play_store_apk {
        build.arg("--play-store-apk").arg(root.join(apk));
    }
    if native.sync_adapters {
        build.arg("--sync-adapters");
    }
    run(&mut build)?;
    if !matches(&fresh, architecture, &decision.base.images) {
        return Err("the rebuilt Google apps add-on names other base images".into());
    }
    if addon.exists() {
        fs::remove_dir_all(addon)?;
    }
    fs::rename(&fresh, addon)?;
    Ok(())
}

/// Builds the microG add-on again for the release's base images and locked APKs.
fn rebuild_microg(
    repo: &Path,
    root: &Path,
    inputs: &Inputs,
    lock: &MicrogLock,
    gms_apk: &Path,
    companion_apk: &Path,
    output: &Path,
    decision: &Decision,
    addon: &Path,
) -> Result<()> {
    let architecture = &decision.base.architecture;
    println!(
        "Building the {architecture} microG {} add-on for Android base {}.",
        lock.version, decision.base.version
    );
    let work = tempfile::Builder::new()
        .prefix("microg-base-")
        .tempdir_in(root)?;
    let package = if decision.packed {
        output.join(decision.file())
    } else {
        let path = work.path().join(decision.file());
        if !download(&format!("{DOWNLOADS}/{}", decision.file()), &path)? {
            return Err(format!("cannot download the published {}", decision.file()).into());
        }
        path
    };
    run(Command::new("bsdtar")
        .arg("-xf")
        .arg(&package)
        .arg("-C")
        .arg(work.path())
        .args(ROLES.map(|role| format!("usr/lib/droidloom/images/images/{role}.img"))))?;
    let fresh = root.join("microg/addons").join(format!("{architecture}.new"));
    if fresh.exists() {
        fs::remove_dir_all(&fresh)?;
    }
    fs::create_dir_all(fresh.parent().ok_or("addon path has no parent")?)?;
    run(gapps_tool(repo)
        .arg("build-microg")
        .arg("--gms-apk")
        .arg(gms_apk)
        .arg("--gms-sha256")
        .arg(&lock.gms_apk.sha256)
        .arg("--companion-apk")
        .arg(companion_apk)
        .arg("--companion-sha256")
        .arg(&lock.companion_apk.sha256)
        .arg("--version")
        .arg(&lock.version)
        .arg("--base")
        .arg(work.path().join("usr/lib/droidloom/images"))
        .arg("--output")
        .arg(&fresh)
        .arg("--aapt2")
        .arg(root.join(&inputs.aapt2))
        .arg("--apksigner")
        .arg(root.join(&inputs.apksigner)))?;
    if !matches_microg(&fresh, architecture, &decision.base.images, lock) {
        return Err("the rebuilt microG add-on does not match the base images or lock".into());
    }
    if addon.exists() {
        fs::remove_dir_all(addon)?;
    }
    fs::rename(&fresh, addon)?;
    Ok(())
}

/// Puts this release's droidloom-gapps and droidloom-microg beside its packages,
/// for every architecture.
pub fn release(repo: &Path) -> Result<()> {
    let root = folder()?;
    let inputs: Inputs = serde_json::from_slice(&fs::read(root.join("inputs.json"))?)?;
    let lock_path = repo.join("android/manifest/microg-lock.json");
    let microg_lock: Option<MicrogLock> = if lock_path.is_file() {
        let lock: MicrogLock = serde_json::from_slice(&fs::read(&lock_path)?)?;
        if lock.schema_version != 1 {
            return Err("unsupported android/manifest/microg-lock.json schema_version".into());
        }
        Some(lock)
    } else {
        None
    };
    let microg_apks = if let Some(lock) = &microg_lock {
        let cache = root.join("microg/apks");
        let gms = ensure_locked_apk(&cache, &lock.gms_apk)?;
        let companion = ensure_locked_apk(&cache, &lock.companion_apk)?;
        Some((lock, gms, companion))
    } else {
        None
    };

    for architecture in Architecture::ALL {
        let name = architecture.name();
        let output = Version::read(repo, architecture)?.output(repo);
        let decision = Decision::read(&output.join("base.json"))?;
        if decision.base.architecture != name {
            return Err("the base decision names another architecture".into());
        }
        let release_num = base_release(&decision.base.version)?;

        if let Some(native) = inputs.architectures.get(name) {
            let file = format!("droidloom-gapps-{}-{release_num}-{name}.pkg.tar.zst", inputs.version);
            let addon = root.join("addons").join(name);
            let packages = root.join("packages").join(name);
            fs::create_dir_all(&packages)?;
            if !matches(&addon, name, &decision.base.images) {
                rebuild(repo, &root, &inputs, native, &output, &decision, &addon)?;
                // Packages of the old add-on.
                fs::remove_dir_all(&packages)?;
                fs::create_dir_all(&packages)?;
            }
            // One package per add-on: the one packed or published before, else a new one.
            let cached = packages.join(&file);
            if !cached.is_file() && !download(&format!("{DOWNLOADS}/{file}"), &cached)? {
                println!("{file} is not published yet; packing it.");
                let partial = packages.join(format!("{file}.new"));
                if partial.exists() {
                    fs::remove_file(&partial)?;
                }
                run(gapps_tool(repo)
                    .arg("package")
                    .arg("--addon")
                    .arg(&addon)
                    .arg("--version")
                    .arg(&inputs.version)
                    .arg("--release")
                    .arg(release_num)
                    .arg("--output")
                    .arg(&partial))?;
                fs::rename(&partial, &cached)?;
            }
            for entry in fs::read_dir(&packages)? {
                let entry = entry?;
                if entry.file_name() != file.as_str() {
                    fs::remove_file(entry.path())?;
                }
            }
            for entry in fs::read_dir(&output)? {
                let entry = entry?;
                if entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with("droidloom-gapps-")
                {
                    fs::remove_file(entry.path())?;
                }
            }
            if fs::hard_link(&cached, output.join(&file)).is_err() {
                fs::copy(&cached, output.join(&file))?;
            }
            println!("Google apps for {name}: {file}");
        } else {
            println!("inputs.json lists no {name} Google apps; this release has none for {name}.");
        }

        if let Some((lock, gms_apk, companion_apk)) = &microg_apks {
            let file = format!("droidloom-microg-{}-{release_num}-{name}.pkg.tar.zst", lock.version);
            let addon = root.join("microg/addons").join(name);
            let packages = root.join("microg/packages").join(name);
            fs::create_dir_all(&packages)?;
            if !matches_microg(&addon, name, &decision.base.images, lock) {
                rebuild_microg(
                    repo,
                    &root,
                    &inputs,
                    lock,
                    gms_apk,
                    companion_apk,
                    &output,
                    &decision,
                    &addon,
                )?;
                fs::remove_dir_all(&packages)?;
                fs::create_dir_all(&packages)?;
            }
            let cached = packages.join(&file);
            if !cached.is_file() && !download(&format!("{DOWNLOADS}/{file}"), &cached)? {
                println!("{file} is not published yet; packing it.");
                let partial = packages.join(format!("{file}.new"));
                if partial.exists() {
                    fs::remove_file(&partial)?;
                }
                run(gapps_tool(repo)
                    .arg("package")
                    .arg("--addon")
                    .arg(&addon)
                    .arg("--version")
                    .arg(&lock.version)
                    .arg("--release")
                    .arg(release_num)
                    .arg("--output")
                    .arg(&partial))?;
                fs::rename(&partial, &cached)?;
            }
            for entry in fs::read_dir(&packages)? {
                let entry = entry?;
                if entry.file_name() != file.as_str() {
                    fs::remove_file(entry.path())?;
                }
            }
            for entry in fs::read_dir(&output)? {
                let entry = entry?;
                if entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with("droidloom-microg-")
                {
                    fs::remove_file(entry.path())?;
                }
            }
            if fs::hard_link(&cached, output.join(&file)).is_err() {
                fs::copy(&cached, output.join(&file))?;
            }
            println!("microG for {name}: {file}");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pkgrel_follows_the_base_release() {
        assert_eq!(base_release("0.1.0-49").unwrap(), "49");
        assert_eq!(base_release("0.1.0-52.3").unwrap(), "52.3");
        assert!(base_release("0.1.0").is_err());
        assert!(base_release("0.1.0-").is_err());
    }

    #[test]
    fn an_addon_matches_only_its_own_base_images() {
        let temp = tempfile::tempdir().unwrap();
        let mut images: BTreeMap<String, String> = [
            ("product.img", "a"),
            ("system.img", "b"),
            ("system_ext.img", "c"),
        ]
        .into_iter()
        .map(|(k, v)| (k.into(), v.into()))
        .collect();
        fs::write(
            temp.path().join("manifest.json"),
            r#"{"schema_version":1,"architecture":"aarch64","base_images":{"product":{"size":1,"sha256":"a"},"system":{"size":1,"sha256":"b"},"system_ext":{"size":1,"sha256":"c"}}}"#,
        )
        .unwrap();
        assert!(!matches(temp.path(), "aarch64", &images));
        fs::write(
            temp.path().join("manifest.json"),
            r#"{"schema_version":2,"layout":"overlay","architecture":"aarch64","base_images":{"product":{"size":1,"sha256":"a"},"system":{"size":1,"sha256":"b"},"system_ext":{"size":1,"sha256":"c"}}}"#,
        )
        .unwrap();
        assert!(matches(temp.path(), "aarch64", &images));
        assert!(!matches(temp.path(), "x86_64", &images));
        images.insert("system.img".into(), "d".into());
        assert!(!matches(temp.path(), "aarch64", &images));
        assert!(!matches(&temp.path().join("missing"), "aarch64", &images));
    }

    #[test]
    fn microg_addon_matches_base_images_and_locked_apks() {
        let temp = tempfile::tempdir().unwrap();
        fs::write(
            temp.path().join("manifest.json"),
            r#"{"schema_version":1,"variant":"microg","architecture":"aarch64","upstream_version":"0.3.19","base_images":{"product":{"size":1,"sha256":"a"},"system":{"size":1,"sha256":"b"},"system_ext":{"size":1,"sha256":"c"}},"apks":[{"package":"com.google.android.gms","digest":{"size":1,"sha256":"gms1"}},{"package":"com.android.vending","digest":{"size":1,"sha256":"comp1"}}]}"#,
        )
        .unwrap();
        let images: BTreeMap<String, String> = [
            ("product.img", "a"),
            ("system.img", "b"),
            ("system_ext.img", "c"),
        ]
        .into_iter()
        .map(|(k, v)| (k.into(), v.into()))
        .collect();
        let mut lock = MicrogLock {
            schema_version: 1,
            version: "0.3.19".into(),
            release_tag: "v0.3.19".into(),
            signer_sha256: "s".into(),
            gms_apk: LockedApk {
                file: "gms.apk".into(),
                url: "https://example/gms.apk".into(),
                size: 1,
                sha256: "gms1".into(),
            },
            companion_apk: LockedApk {
                file: "comp.apk".into(),
                url: "https://example/comp.apk".into(),
                size: 1,
                sha256: "comp1".into(),
            },
        };
        assert!(!matches_microg(temp.path(), "aarch64", &images, &lock));
        fs::write(
            temp.path().join("manifest.json"),
            r#"{"schema_version":2,"layout":"overlay","variant":"microg","architecture":"aarch64","upstream_version":"0.3.19","base_images":{"product":{"size":1,"sha256":"a"},"system":{"size":1,"sha256":"b"},"system_ext":{"size":1,"sha256":"c"}},"apks":[{"package":"com.google.android.gms","digest":{"size":1,"sha256":"gms1"}},{"package":"com.android.vending","digest":{"size":1,"sha256":"comp1"}}]}"#,
        )
        .unwrap();
        assert!(!matches(temp.path(), "aarch64", &images));
        assert!(matches_microg(temp.path(), "aarch64", &images, &lock));
        lock.gms_apk.sha256 = "gms2".into();
        assert!(!matches_microg(temp.path(), "aarch64", &images, &lock));
    }
}
