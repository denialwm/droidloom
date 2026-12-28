//! Small release interface shared by local runs and GitHub Actions.
use super::{
    Architecture, Result, Version,
    base::{Decision, PAGES, sha256},
    build_workspace, repository, run,
};
use clap::Subcommand;
use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
};

const REPOSITORY: &str = "denialwm/droidloom";
const RELEASE: &str = "packages";
/// Where the package archives are published.
pub(crate) const DOWNLOADS: &str =
    "https://github.com/denialwm/droidloom/releases/download/packages";

#[derive(Subcommand)]
pub enum Action {
    /// Put droidloom-gapps beside each architecture's packages, built again
    /// only when the Android base moved (DROIDLOOM_GAPPS names the inputs).
    Gapps,
    /// Make the x86_64 Debian and RPM packages from the pacman packages.
    Distros,
    /// Build droidloom-gui, Droidloom's window, beside each architecture's
    /// packages, with gui/tool at the release's version. droidloom-runtime
    /// depends on it; pacman only for now, so `distros` passes it by.
    Gui {
        /// ARM64 root filesystem the aarch64 program links against.
        #[arg(long)]
        sysroot: PathBuf,
    },
    /// Write the Pages databases and installer from the current package pairs.
    Prepare,
    /// Upload immutable package archives before deploying the Pages database.
    Publish,
}

/// One architecture's packages: runtime, image and gui, then the base when
/// this release packed one and droidloom-gapps when `ship gapps` put one
/// beside them, with the build's base decision.
struct Release {
    packages: Vec<PathBuf>,
    decision: Decision,
}

fn checked(path: PathBuf) -> Result<PathBuf> {
    if !path.is_file() {
        return Err(format!("missing {}", path.display()).into());
    }
    if fs::metadata(&path)?.len() >= 2 * 1024 * 1024 * 1024 {
        return Err("GitHub Release assets must be smaller than 2 GiB".into());
    }
    Ok(path)
}

fn packages(repo: &Path, version: &Version) -> Result<Release> {
    let output = version.output(repo);
    let mut packages = ["runtime", "image", "gui"]
        .iter()
        .map(|component| {
            checked(output.join(format!(
                "droidloom-{component}-{}-{}.pkg.tar.zst",
                version.directory(),
                version.architecture
            )))
        })
        .collect::<Result<Vec<_>>>()?;
    let decision = Decision::read(&output.join("base.json"))?;
    if decision.base.architecture != version.architecture {
        return Err("the base decision names another architecture".into());
    }
    if decision.packed {
        packages.push(checked(output.join(decision.file()))?);
    }
    let suffix = format!("-{}.pkg.tar.zst", version.architecture);
    for prefix in ["droidloom-gapps-", "droidloom-microg-"] {
        let mut addons = Vec::new();
        for entry in fs::read_dir(&output)? {
            let name = entry?.file_name().to_string_lossy().into_owned();
            if name.starts_with(prefix) && name.ends_with(&suffix) {
                addons.push(name);
            }
        }
        match addons.as_slice() {
            [] => {}
            [name] => packages.push(checked(output.join(name))?),
            _ => {
                return Err(format!("more than one {prefix} package in {}", output.display()).into());
            }
        }
    }
    Ok(Release { packages, decision })
}

/// Starts a database from the published one when this release reuses the
/// published base: its entry stays, and repo-add replaces runtime and image.
fn published_database(database: &Path, decision: &Decision) -> Result<()> {
    for name in ["droidloom.db.tar.gz", "droidloom.files.tar.gz"] {
        run(Command::new("curl")
            .args(["--fail", "--silent", "--show-error", "--location"])
            .args(["--max-time", "60", "--output"])
            .arg(database.join(name))
            .arg(format!("{PAGES}/{}/{name}", decision.base.architecture)))?;
    }
    let entries = Command::new("bsdtar")
        .arg("-tf")
        .arg(database.join("droidloom.db.tar.gz"))
        .output()?;
    let entry = format!("droidloom-base-{}/", decision.base.version);
    if !entries.status.success()
        || !String::from_utf8(entries.stdout)?
            .lines()
            .any(|line| line == entry)
    {
        return Err(format!(
            "the published {} database does not list droidloom-base {}",
            decision.base.architecture, decision.base.version
        )
        .into());
    }
    Ok(())
}

/// The `nixos` branch: packaging/nixos with this release's files and hashes.
fn publish_flake(
    repo: &Path,
    version: &Version,
    release: &Release,
    metadata: &serde_json::Value,
) -> Result<()> {
    let mut files = release
        .packages
        .iter()
        .filter_map(|path| path.file_name()?.to_str())
        // NixOS has no package of the GUI yet.
        .filter(|name| !name.starts_with("droidloom-gui-"))
        .map(str::to_owned)
        .collect::<Vec<_>>();
    files.push(release.decision.file());
    let mut tree = vec![blob("release.json", &flake_release(&files, metadata)?)];
    for name in [
        "dma-heap.c",
        "dma-heap.nix",
        "flake.nix",
        "module.nix",
        "package.nix",
    ] {
        tree.push(blob(
            name,
            &fs::read_to_string(repo.join("packaging/nixos").join(name))?,
        ));
    }
    let tree = api("POST", "git/trees", &serde_json::json!({"tree": tree}))?;
    let head = gh()
        .args(["api", "repos/denialwm/droidloom/git/ref/heads/nixos"])
        .output()?;
    let parent = head
        .status
        .success()
        .then(|| serde_json::from_slice::<serde_json::Value>(&head.stdout))
        .transpose()?;
    let commit = api(
        "POST",
        "git/commits",
        &serde_json::json!({
            "message": format!("Droidloom {}", version.directory()),
            "tree": tree["sha"],
            "parents": parent.iter().map(|head| &head["object"]["sha"]).collect::<Vec<_>>(),
        }),
    )?;
    if parent.is_some() {
        api(
            "PATCH",
            "git/refs/heads/nixos",
            &serde_json::json!({"sha": commit["sha"]}),
        )?;
    } else {
        api(
            "POST",
            "git/refs",
            &serde_json::json!({"ref": "refs/heads/nixos", "sha": commit["sha"]}),
        )?;
    }
    Ok(())
}

fn blob(path: &str, content: &str) -> serde_json::Value {
    serde_json::json!({"path": path, "mode": "100644", "type": "blob", "content": content})
}

/// release.json: each package's version, address and hash.
fn flake_release(files: &[String], metadata: &serde_json::Value) -> Result<String> {
    let mut release = serde_json::Map::new();
    for file in files {
        let (name, version) = file
            .strip_prefix("droidloom-")
            .and_then(|name| name.strip_suffix("-x86_64.pkg.tar.zst"))
            .and_then(|name| name.split_once('-'))
            .ok_or_else(|| format!("{file} is not an x86_64 package"))?;
        let hash = metadata["assets"]
            .as_array()
            .and_then(|assets| {
                assets
                    .iter()
                    .find(|asset| asset["name"].as_str() == Some(file))
            })
            .and_then(|asset| asset["digest"].as_str())
            .ok_or_else(|| format!("{file} is not published"))?;
        release.insert(
            name.into(),
            serde_json::json!({"version": version, "url": format!("{DOWNLOADS}/{file}"), "hash": hash}),
        );
    }
    Ok(serde_json::to_string_pretty(&release)?)
}

fn api(method: &str, endpoint: &str, body: &serde_json::Value) -> Result<serde_json::Value> {
    let input = tempfile::NamedTempFile::new()?;
    fs::write(input.path(), serde_json::to_vec(body)?)?;
    let output = gh()
        .args(["api", "--method", method, "--input"])
        .arg(input.path())
        .arg(format!("repos/denialwm/droidloom/{endpoint}"))
        .output()?;
    if !output.status.success() {
        return Err(String::from_utf8_lossy(&output.stderr).into_owned().into());
    }
    Ok(serde_json::from_slice(&output.stdout)?)
}

fn gh() -> Command {
    let mut command = Command::new("gh");
    command.env("GH_REPO", REPOSITORY);
    command
}

/// Builds droidloom-gui into each architecture's output with gui/tool, whose
/// own toolchain and locked denial-apps and gpui it keeps. Its Cargo output
/// stays in the build workspace, so a release builds it incrementally.
fn gui(repo: &Path, sysroot: &Path) -> Result<()> {
    let target = build_workspace(repo)?.join("gui-target");
    for architecture in Architecture::ALL {
        let version = Version::read(repo, architecture)?;
        let output = version.output(repo);
        let mut command = Command::new("cargo");
        command
            .current_dir(repo)
            .env("CARGO_TARGET_DIR", &target)
            .args([
                "run",
                "--locked",
                "--manifest-path",
                "gui/tool/Cargo.toml",
                "--",
            ])
            .args([
                "package",
                "--architecture",
                architecture.name(),
                "--destination",
            ])
            .arg(&output);
        if architecture == Architecture::Aarch64 {
            command.arg("--sysroot").arg(sysroot);
        }
        run(&mut command)?;
        checked(output.join(format!(
            "droidloom-gui-{}-{}.pkg.tar.zst",
            version.directory(),
            version.architecture
        )))?;
    }
    Ok(())
}

pub fn execute(action: Action) -> Result<()> {
    let repo = repository(None)?;
    if let Action::Gapps = action {
        return super::gapps::release(&repo);
    }
    if let Action::Distros = action {
        return super::distros::release(&repo);
    }
    if let Action::Gui { sysroot } = &action {
        return gui(&repo, sysroot);
    }
    // Every architecture ships the same release, or none does.
    let mut releases = Vec::new();
    for architecture in Architecture::ALL {
        let version = Version::read(&repo, architecture)?;
        releases.push((packages(&repo, &version)?, version));
    }
    let version = &releases[0].1;
    let packages: Vec<_> = releases
        .iter()
        .flat_map(|(release, _)| &release.packages)
        .collect();
    let site = repo.join("dist/pages");
    match action {
        Action::Prepare => {
            if site.exists() {
                fs::remove_dir_all(&site)?;
            }
            for (release, version) in &releases {
                let database = site.join(&version.architecture);
                fs::create_dir_all(&database)?;
                if !release.decision.packed {
                    published_database(&database, &release.decision)?;
                }
                run(Command::new("repo-add")
                    .arg(database.join("droidloom.db.tar.gz"))
                    .args(&release.packages))?;
                // The next release compares its base images with this record.
                fs::write(
                    database.join("base.json"),
                    serde_json::to_vec_pretty(&release.decision.base)?,
                )?;
                // Pages artifacts cannot contain symlinks. Publish the actual bytes.
                for name in ["droidloom.db", "droidloom.files"] {
                    fs::remove_file(database.join(name))?;
                    fs::copy(database.join(format!("{name}.tar.gz")), database.join(name))?;
                }
            }
            // Phones flash optional add-ons before Android first starts: this page
            // is where they find the current files.
            let addon_links = |prefix: &str| -> Vec<String> {
                packages
                    .iter()
                    .filter_map(|path| path.file_name()?.to_str())
                    .filter(|name| name.starts_with(prefix))
                    .map(|name| format!("<a href=\"{DOWNLOADS}/{name}\">{name}</a>"))
                    .collect()
            };
            let gapps = addon_links("droidloom-gapps-");
            let microg = addon_links("droidloom-microg-");
            let mut addons_html = String::new();
            if !gapps.is_empty() {
                addons_html.push_str(&format!(
                    "<p>Google apps, to flash on a phone with its image: {}</p>\n",
                    gapps.join(" · ")
                ));
            }
            if !microg.is_empty() {
                addons_html.push_str(&format!(
                    "<p>microG, to flash on a phone with its image: {}</p>\n",
                    microg.join(" · ")
                ));
            }
            fs::copy(repo.join("install.sh"), site.join("install.sh"))?;
            fs::write(site.join(".nojekyll"), "")?;
            // The workflow signs these APT and DNF indexes before it publishes them.
            run(Command::new("cp")
                .arg("-r")
                .arg(super::distros::output(&repo, version).join("index/apt"))
                .arg(super::distros::output(&repo, version).join("index/rpm"))
                .arg(&site))?;
            fs::write(
                site.join("index.html"),
                format!(
                    "<!doctype html><html lang=\"en\"><meta charset=\"utf-8\"><title>Droidloom packages</title>\n<h1>Droidloom {}</h1><p>Arch Linux, Ubuntu, Debian, Fedora, openSUSE and NixOS on x86_64, Arch Linux ARM on aarch64.</p>\n<p>Download and review <a href=\"install.sh\">install.sh</a>, then run <code>sh install.sh</code> to install or update, <code>sh install.sh --gapps</code> to add Google apps, or <code>sh install.sh --microg</code> to add microG.</p>\n{}<p>The pacman, APT and DNF repositories are signed; the installer adds the key for the Droidloom repository only.</p>\n<p><a href=\"https://github.com/denialwm/droidloom/blob/main/docs/INSTALL.md\">Installation guide</a> · <a href=\"https://github.com/denialwm/droidloom/releases/tag/packages\">Packages and source</a></p></html>\n",
                    version.directory(),
                    addons_html
                ),
            )?;
        }
        Action::Gapps | Action::Distros | Action::Gui { .. } => unreachable!(),
        Action::Publish => {
            let metadata = gh()
                .args(["api", "repos/denialwm/droidloom/releases/tags/packages"])
                .output()?;
            let release: serde_json::Value = if metadata.status.success() {
                serde_json::from_slice(&metadata.stdout)?
            } else {
                // A failed create remains an error (including authentication failures).
                run(gh().args(["release", "create", RELEASE, "--title", "Droidloom pacman packages", "--notes", "Pacman package archives and matching source snapshots. Install using https://denialwm.github.io/droidloom/install.sh. Older archives are retained for clients with cached databases."]))?;
                serde_json::json!({"assets": []})
            };
            let source = repo
                .join("dist")
                .join(format!("droidloom-source-{}.tar.gz", version.directory()));
            run(Command::new("git")
                .current_dir(&repo)
                .args(["archive", "--format=tar.gz", "--prefix=droidloom/"])
                .arg("-o")
                .arg(&source)
                .arg("HEAD"))?;
            // Preflight every asset before any upload. Same-version rebuilds may
            // resume only when their bytes match; never replace published files.
            let distros = super::distros::packages(&repo, version)?;
            let mut pending = Vec::new();
            for path in packages
                .into_iter()
                .chain(&distros)
                .chain(std::iter::once(&source))
            {
                let name = path
                    .file_name()
                    .unwrap()
                    .to_str()
                    .ok_or("non-UTF8 filename")?;
                let published = release["assets"]
                    .as_array()
                    .and_then(|assets| assets.iter().find(|a| a["name"].as_str() == Some(name)));
                match published {
                    None => pending.push(path),
                    Some(asset) if asset["digest"].as_str() == Some(&format!("sha256:{}", sha256(path)?)) => {}
                    Some(_) => return Err(format!("{name} is already published with different bytes; increase packaging/arch/version.json release").into()),
                }
            }
            for path in pending {
                run(gh().args(["release", "upload", RELEASE]).arg(path))?;
            }
            // Teto goes up once per commit and Android base: a release that
            // keeps the pin finds its archive published and uploads nothing.
            let mut teto = None;
            for (_, version) in &releases {
                if let Some(path) = super::teto::archive(&version.output(&repo))? {
                    teto = Some(path);
                }
            }
            if let Some(path) = teto {
                let name = path.file_name().unwrap().to_string_lossy();
                if release["assets"]
                    .as_array()
                    .is_some_and(|assets| assets.iter().any(|a| a["name"].as_str() == Some(&name)))
                {
                    eprintln!("{name} is already published");
                } else {
                    run(gh().args(["release", "upload", RELEASE]).arg(&path))?;
                }
            }
            let metadata = gh()
                .args(["api", "repos/denialwm/droidloom/releases/tags/packages"])
                .output()?;
            if !metadata.status.success() {
                return Err("could not read the packages release back for the Teto list".into());
            }
            let metadata = serde_json::from_slice(&metadata.stdout)?;
            super::teto::page(&metadata, DOWNLOADS, &site)?;
            // Architecture::ALL starts with x86_64, the one NixOS gets.
            publish_flake(&repo, version, &releases[0].0, &metadata)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn the_flake_names_published_files_by_their_hash() {
        let file = "droidloom-base-0.1.0-49-x86_64.pkg.tar.zst";
        let metadata = serde_json::json!({"assets": [{"name": file, "digest": "sha256:ab"}]});
        let release: serde_json::Value =
            serde_json::from_str(&flake_release(&[file.into()], &metadata).unwrap()).unwrap();
        assert_eq!(release["base"]["version"], "0.1.0-49");
        assert_eq!(release["base"]["hash"], "sha256:ab");
        assert!(
            flake_release(
                &["droidloom-image-1-1-x86_64.pkg.tar.zst".into()],
                &metadata
            )
            .is_err()
        );
    }
    #[test]
    fn publication_requires_runtime_image_gui_and_a_packed_base_and_carries_gapps() {
        let temp = tempfile::tempdir().unwrap();
        let version = Version {
            version: "1.2.3".into(),
            release: 4,
            architecture: "x86_64".into(),
        };
        let output = temp.path().join("dist/arch/1.2.3-4/x86_64");
        fs::create_dir_all(&output).unwrap();
        let decision = |packed: bool| Decision {
            base: crate::base::Base {
                version: if packed { "1.2.3-4" } else { "1.2.3-2" }.into(),
                architecture: "x86_64".into(),
                images: Default::default(),
            },
            packed,
        };
        fs::write(
            output.join("base.json"),
            serde_json::to_vec(&decision(false)).unwrap(),
        )
        .unwrap();
        fs::write(
            output.join("droidloom-runtime-1.2.3-4-x86_64.pkg.tar.zst"),
            "runtime",
        )
        .unwrap();
        assert!(packages(temp.path(), &version).is_err());
        fs::write(
            output.join("droidloom-image-1.2.3-4-x86_64.pkg.tar.zst"),
            "image",
        )
        .unwrap();
        assert!(packages(temp.path(), &version).is_err());
        fs::write(
            output.join("droidloom-gui-1.2.3-4-x86_64.pkg.tar.zst"),
            "gui",
        )
        .unwrap();
        assert_eq!(packages(temp.path(), &version).unwrap().packages.len(), 3);
        fs::write(
            output.join("droidloom-gapps-4.9-2-x86_64.pkg.tar.zst"),
            "addon",
        )
        .unwrap();
        assert_eq!(packages(temp.path(), &version).unwrap().packages.len(), 4);
        fs::write(
            output.join("droidloom-microg-0.3.19-2-x86_64.pkg.tar.zst"),
            "microg",
        )
        .unwrap();
        assert_eq!(packages(temp.path(), &version).unwrap().packages.len(), 5);
        fs::write(
            output.join("droidloom-gapps-4.9-1-x86_64.pkg.tar.zst"),
            "old",
        )
        .unwrap();
        assert!(packages(temp.path(), &version).is_err());
        fs::remove_file(output.join("droidloom-gapps-4.9-1-x86_64.pkg.tar.zst")).unwrap();
        fs::remove_file(output.join("droidloom-gapps-4.9-2-x86_64.pkg.tar.zst")).unwrap();
        fs::remove_file(output.join("droidloom-microg-0.3.19-2-x86_64.pkg.tar.zst")).unwrap();
        fs::write(
            output.join("base.json"),
            serde_json::to_vec(&decision(true)).unwrap(),
        )
        .unwrap();
        assert!(packages(temp.path(), &version).is_err());
        fs::write(
            output.join("droidloom-base-1.2.3-4-x86_64.pkg.tar.zst"),
            "base",
        )
        .unwrap();
        assert_eq!(packages(temp.path(), &version).unwrap().packages.len(), 4);
    }
}
