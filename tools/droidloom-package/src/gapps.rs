//! droidloom-gapps for each release: the Google apps add-on is bound to the
//! Android base images, not to a release. The worker holds the add-on of each
//! architecture and the inputs it is built from; a release reuses the add-on
//! while the base stays, builds it again when the base moved, and packs it with
//! the base's release as its pkgrel, so a newer base always upgrades it.
use super::{Architecture, Result, Version, base::Decision, run};
use serde::Deserialize;
use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    process::Command,
};

/// Where the package archives are published.
const DOWNLOADS: &str = "https://github.com/denialwm/droidloom/releases/download/packages";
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
    /// The architectures that get the package, with their native APKs.
    architectures: BTreeMap<String, Native>,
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
    architecture: String,
    base_images: BTreeMap<String, Digest>,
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

/// Whether the add-on in `addon` was built for exactly these base images.
fn matches(addon: &Path, architecture: &str, images: &BTreeMap<String, String>) -> bool {
    let Ok(bytes) = fs::read(addon.join("manifest.json")) else {
        return false;
    };
    let Ok(manifest) = serde_json::from_slice::<Manifest>(&bytes) else {
        return false;
    };
    manifest.architecture == architecture
        && ROLES.iter().all(|role| {
            manifest.base_images.get(*role).map(|d| &d.sha256) == images.get(&format!("{role}.img"))
        })
}

fn gapps_tool(repo: &Path) -> Command {
    let mut command = Command::new("cargo");
    command
        .current_dir(repo)
        .args(["run", "--locked", "-j", "1", "-p", "droidloom-gapps", "--"]);
    command
}

fn download(url: &str, path: &Path) -> Result<bool> {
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

/// Puts this release's droidloom-gapps beside its packages, for every
/// architecture `inputs.json` lists.
pub fn release(repo: &Path) -> Result<()> {
    let root = folder()?;
    let inputs: Inputs = serde_json::from_slice(&fs::read(root.join("inputs.json"))?)?;
    for architecture in Architecture::ALL {
        let name = architecture.name();
        let Some(native) = inputs.architectures.get(name) else {
            println!("inputs.json lists no {name} Google apps; this release has none for {name}.");
            continue;
        };
        let output = Version::read(repo, architecture)?.output(repo);
        let decision = Decision::read(&output.join("base.json"))?;
        if decision.base.architecture != name {
            return Err("the base decision names another architecture".into());
        }
        let file = format!(
            "droidloom-gapps-{}-{}-{name}.pkg.tar.zst",
            inputs.version,
            base_release(&decision.base.version)?
        );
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
                .arg(base_release(&decision.base.version)?)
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
        fs::write(
            temp.path().join("manifest.json"),
            r#"{"architecture":"aarch64","base_images":{"product":{"size":1,"sha256":"a"},"system":{"size":1,"sha256":"b"},"system_ext":{"size":1,"sha256":"c"}}}"#,
        )
        .unwrap();
        let mut images: BTreeMap<String, String> = [
            ("product.img", "a"),
            ("system.img", "b"),
            ("system_ext.img", "c"),
        ]
        .into_iter()
        .map(|(k, v)| (k.into(), v.into()))
        .collect();
        assert!(matches(temp.path(), "aarch64", &images));
        assert!(!matches(temp.path(), "x86_64", &images));
        images.insert("system.img".into(), "d".into());
        assert!(!matches(temp.path(), "aarch64", &images));
        assert!(!matches(&temp.path().join("missing"), "aarch64", &images));
    }
}
