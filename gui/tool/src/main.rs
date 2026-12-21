//! Builds Droidloom's GUI and its pacman package.
//!
//! The GUI reaches gpui and denial-apps as siblings of this repository, as
//! denial-look-gpui reaches gpui (`../../../gpui`). This tool lays out a root
//! where they are: `droidloom` links this repository, and `denial-apps` and
//! `gpui` link either checkouts of the commits `SOURCE_LOCK.json` names,
//! fetched once into the cache, or, with `--local`, checkouts as they are on
//! disk. Cargo keeps the paths as written, so the links never resolve to two
//! copies of gpui.
//!
//! ```text
//! cargo run --locked --manifest-path gui/tool/Cargo.toml -- build [--local [DIR]]
//! cargo run --locked --manifest-path gui/tool/Cargo.toml -- package [--local [DIR]]
//! cargo run --locked --manifest-path gui/tool/Cargo.toml -- lock
//! ```
//!
//! `--architecture aarch64 --sysroot ROOT` cross-builds for the phones
//! against an Arch Linux ARM root, as Denial builds Settings.

use std::env;
use std::ffi::OsString;
use std::fs;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

use serde_json::Value;

const PROGRAM: &str = "droidloom-gui";
const DESKTOP: &str = "org.droidloom.Droidloom.desktop";

type Result<T> = std::result::Result<T, String>;

struct Options {
    command: String,
    /// The folder holding denial-apps and gpui as they are on disk.
    local: Option<PathBuf>,
    architecture: String,
    sysroot: Option<PathBuf>,
    destination: Option<PathBuf>,
    jobs: usize,
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("droidloom-gui-tool: {error}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<()> {
    let options = options(env::args_os().skip(1).collect())?;
    let gui = gui_folder();
    match options.command.as_str() {
        "lock" => {
            for (name, source) in lock(&gui)? {
                println!("{name} {} {}", source.repository, source.revision);
            }
            Ok(())
        }
        "build" => {
            println!("{}", build(&gui, &options)?.display());
            Ok(())
        }
        "package" => {
            let program = build(&gui, &options)?;
            println!("{}", package(&gui, &options, &program)?.display());
            Ok(())
        }
        other => Err(format!("unknown command {other:?}: build, package or lock")),
    }
}

fn options(args: Vec<OsString>) -> Result<Options> {
    let args = args
        .into_iter()
        .map(|arg| {
            arg.into_string()
                .map_err(|arg| format!("not UTF-8: {}", arg.display()))
        })
        .collect::<Result<Vec<_>>>()?;
    let jobs = std::thread::available_parallelism()
        .map_or(1, |cores| cores.get())
        .saturating_sub(2)
        .max(1);
    let mut options = Options {
        command: args.first().cloned().unwrap_or_else(|| "build".into()),
        local: None,
        architecture: env::consts::ARCH.to_owned(),
        sysroot: None,
        destination: None,
        jobs,
    };
    let mut ix = 1;
    while let Some(arg) = args.get(ix) {
        let value = args.get(ix + 1).filter(|value| !value.starts_with("--"));
        let needed = || value.cloned().ok_or_else(|| format!("{arg} needs a value"));
        match arg.as_str() {
            "--local" => {
                options.local = Some(match value {
                    Some(folder) => PathBuf::from(folder),
                    None => repository()
                        .parent()
                        .map(Path::to_path_buf)
                        .ok_or("this repository has no parent folder")?,
                });
            }
            "--architecture" => options.architecture = needed()?,
            "--sysroot" => options.sysroot = Some(needed()?.into()),
            "--destination" => options.destination = Some(needed()?.into()),
            "--jobs" => {
                options.jobs = needed()?
                    .parse()
                    .map_err(|_| "--jobs takes a number".to_owned())?;
            }
            other => return Err(format!("unknown option {other:?}")),
        }
        ix += if value.is_some() { 2 } else { 1 };
    }
    if !matches!(options.architecture.as_str(), "x86_64" | "aarch64") {
        return Err(format!("unknown architecture {}", options.architecture));
    }
    Ok(options)
}

/// This tool's `gui` folder, from where Cargo built it.
fn gui_folder() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("the tool is inside gui/")
        .to_path_buf()
}

fn repository() -> PathBuf {
    gui_folder()
        .parent()
        .expect("gui/ is inside the repository")
        .to_path_buf()
}

fn cache() -> Result<PathBuf> {
    env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .or_else(|| env::var_os("HOME").map(|home| PathBuf::from(home).join(".cache")))
        .map(|cache| cache.join("droidloom-gui"))
        .ok_or_else(|| "no home folder for the cache".to_owned())
}

struct Source {
    repository: String,
    revision: String,
}

/// The commits SOURCE_LOCK.json names, as `(folder, source)`.
fn lock(gui: &Path) -> Result<Vec<(&'static str, Source)>> {
    let path = gui.join("SOURCE_LOCK.json");
    let text = fs::read_to_string(&path).map_err(|error| format!("{}: {error}", path.display()))?;
    let lock: Value =
        serde_json::from_str(&text).map_err(|error| format!("{}: {error}", path.display()))?;
    if lock["schema_version"] != 1 {
        return Err(format!("{}: unknown schema_version", path.display()));
    }
    [("denial-apps", "denial_apps"), ("gpui", "gpui")]
        .into_iter()
        .map(|(folder, key)| {
            let entry = &lock[key];
            let text = |field: &str| {
                entry[field]
                    .as_str()
                    .map(str::to_owned)
                    .ok_or_else(|| format!("{}: {key}.{field} is missing", path.display()))
            };
            let revision = text("revision")?;
            if revision.len() != 40 || !revision.bytes().all(|byte| byte.is_ascii_hexdigit()) {
                return Err(format!(
                    "{}: {key}.revision is not a full commit",
                    path.display()
                ));
            }
            Ok((
                folder,
                Source {
                    repository: text("repository")?,
                    revision,
                },
            ))
        })
        .collect()
}

fn git(args: &[&str], folder: &Path) -> Result<String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(folder)
        .args(args)
        .output()
        .map_err(|error| format!("git: {error}"))?;
    if output.status.success() {
        Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
    } else {
        Err(format!(
            "git {} in {}: {}",
            args.join(" "),
            folder.display(),
            String::from_utf8_lossy(&output.stderr).trim()
        ))
    }
}

/// A checkout of `source` in `folder`, fetched once: later builds of the
/// same commit touch nothing.
fn checkout(folder: &Path, source: &Source) -> Result<()> {
    if !folder.join(".git").exists() {
        fs::create_dir_all(folder).map_err(|error| format!("{}: {error}", folder.display()))?;
        git(&["init", "--quiet"], folder)?;
        git(&["remote", "add", "origin", &source.repository], folder)?;
    }
    if git(&["rev-parse", "--verify", "--quiet", "HEAD"], folder)
        .ok()
        .as_deref()
        == Some(source.revision.as_str())
    {
        return Ok(());
    }
    eprintln!("Fetching {} {}", source.repository, source.revision);
    git(&["remote", "set-url", "origin", &source.repository], folder)?;
    git(
        &[
            "fetch",
            "--quiet",
            "--depth",
            "1",
            "origin",
            &source.revision,
        ],
        folder,
    )?;
    git(
        &[
            "checkout",
            "--quiet",
            "--force",
            "--detach",
            &source.revision,
        ],
        folder,
    )?;
    Ok(())
}

/// Points `link` at `target`, replacing what was there.
fn link(target: &Path, link: &Path) -> Result<()> {
    if fs::read_link(link).ok().as_deref() == Some(target) {
        return Ok(());
    }
    if link.symlink_metadata().is_ok() {
        fs::remove_file(link).map_err(|error| format!("{}: {error}", link.display()))?;
    }
    symlink(target, link).map_err(|error| format!("{}: {error}", link.display()))
}

/// Lays out the root the GUI builds in, and returns its manifest.
fn lay_out(gui: &Path, options: &Options) -> Result<PathBuf> {
    let cache = cache()?;
    let (root, sources) = match &options.local {
        Some(folder) => {
            let sources = ["denial-apps", "gpui"].map(|name| (name, folder.join(name)));
            for (name, path) in &sources {
                if !path.join(".git").exists() {
                    return Err(format!("no {name} checkout in {}", folder.display()));
                }
            }
            (cache.join("root-local"), sources.to_vec())
        }
        None => {
            let mut sources = Vec::new();
            for (name, source) in lock(gui)? {
                let folder = cache.join("source").join(name);
                checkout(&folder, &source)?;
                sources.push((name, folder));
            }
            (cache.join("root-locked"), sources)
        }
    };
    fs::create_dir_all(&root).map_err(|error| format!("{}: {error}", root.display()))?;
    let repository = gui
        .parent()
        .ok_or("gui/ is inside the repository")?
        .canonicalize()
        .map_err(|error| error.to_string())?;
    link(&repository, &root.join("droidloom"))?;
    for (name, path) in sources {
        link(&path, &root.join(name))?;
    }
    Ok(root.join("droidloom/gui/Cargo.toml"))
}

/// Builds the program and returns where it is.
fn build(gui: &Path, options: &Options) -> Result<PathBuf> {
    let manifest = lay_out(gui, options)?;
    let target_dir = env::var_os("CARGO_TARGET_DIR")
        .map(PathBuf::from)
        .map_or_else(|| cache().map(|cache| cache.join("target")), Ok)?;
    let triple = format!("{}-unknown-linux-gnu", options.architecture);
    let mut cargo = Command::new("cargo");
    // The GUI's own toolchain: `cargo run` passes Droidloom's on to its
    // children through RUSTUP_TOOLCHAIN.
    cargo
        .env("RUSTUP_TOOLCHAIN", toolchain(gui)?)
        .env_remove("RUSTC")
        .arg("build")
        .arg("--release")
        .arg("--manifest-path")
        .arg(&manifest)
        .arg("--target")
        .arg(&triple)
        .arg("--jobs")
        .arg(options.jobs.to_string())
        .env("CARGO_TARGET_DIR", &target_dir);
    // The lock fits the locked commits; local checkouts may need others.
    if options.local.is_none() {
        cargo.arg("--locked");
    }
    if options.architecture != env::consts::ARCH {
        cross(&mut cargo, options)?;
    }
    let status = cargo.status().map_err(|error| format!("cargo: {error}"))?;
    if !status.success() {
        return Err(format!("cargo build ended with {status}"));
    }
    Ok(target_dir.join(triple).join("release").join(PROGRAM))
}

/// Cross-builds from x86_64 to aarch64 against an Arch Linux ARM root.
fn cross(cargo: &mut Command, options: &Options) -> Result<()> {
    if env::consts::ARCH != "x86_64" || options.architecture != "aarch64" {
        return Err(format!(
            "only x86_64 builds for aarch64, not {} for {}",
            env::consts::ARCH,
            options.architecture
        ));
    }
    let sysroot = options
        .sysroot
        .as_deref()
        .ok_or("--sysroot names the Arch Linux ARM root to build against")?;
    if !sysroot.join("usr/lib").is_dir() {
        return Err(format!("{} is no Arch Linux ARM root", sysroot.display()));
    }
    let root = sysroot.display();
    cargo
        .env("PKG_CONFIG_ALLOW_CROSS", "1")
        .env("PKG_CONFIG_SYSROOT_DIR", sysroot)
        .env(
            "PKG_CONFIG_LIBDIR",
            format!("{root}/usr/lib/pkgconfig:{root}/usr/share/pkgconfig"),
        )
        .env("CC_aarch64_unknown_linux_gnu", "aarch64-linux-gnu-gcc")
        .env("CXX_aarch64_unknown_linux_gnu", "aarch64-linux-gnu-g++")
        .env("AR_aarch64_unknown_linux_gnu", "aarch64-linux-gnu-ar")
        .env(
            "CFLAGS_aarch64_unknown_linux_gnu",
            format!("--sysroot={root}"),
        )
        .env(
            "CXXFLAGS_aarch64_unknown_linux_gnu",
            format!("--sysroot={root}"),
        )
        .env(
            "CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER",
            "aarch64-linux-gnu-gcc",
        )
        .env(
            "CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_RUSTFLAGS",
            format!(
                "-C link-arg=-fuse-ld=lld -C link-arg=--sysroot={root} \
                 -C link-arg=-L{root}/usr/lib -C link-arg=-Wl,-rpath-link,{root}/usr/lib"
            ),
        );
    Ok(())
}

/// The channel `gui/rust-toolchain.toml` names.
fn toolchain(gui: &Path) -> Result<String> {
    let path = gui.join("rust-toolchain.toml");
    let text = fs::read_to_string(&path).map_err(|error| format!("{}: {error}", path.display()))?;
    text.lines()
        .find_map(|line| {
            line.strip_prefix("channel = \"")
                .and_then(|rest| rest.strip_suffix('"'))
        })
        .map(str::to_owned)
        .ok_or_else(|| format!("{} names no channel", path.display()))
}

/// The package's version and release: Droidloom's, from
/// `packaging/arch/version.json`. Each Droidloom release ships the GUI too,
/// so a package name is never published twice.
fn version() -> Result<(String, u64)> {
    let path = repository().join("packaging/arch/version.json");
    let text = fs::read_to_string(&path).map_err(|error| format!("{}: {error}", path.display()))?;
    let json: Value =
        serde_json::from_str(&text).map_err(|error| format!("{}: {error}", path.display()))?;
    match (json["version"].as_str(), json["release"].as_u64()) {
        (Some(version), Some(release)) if !version.is_empty() => Ok((version.to_owned(), release)),
        _ => Err(format!("{} names no version and release", path.display())),
    }
}

/// Packs the built program with makepkg and returns the package.
fn package(gui: &Path, options: &Options, program: &Path) -> Result<PathBuf> {
    let cache = cache()?;
    let work = cache.join("package").join(&options.architecture);
    let payload = work.join("payload");
    let _ = fs::remove_dir_all(&work);
    fs::create_dir_all(&payload).map_err(|error| format!("{}: {error}", payload.display()))?;
    let copy = |from: &Path, name: &str| {
        fs::copy(from, payload.join(name))
            .map(drop)
            .map_err(|error| format!("{}: {error}", from.display()))
    };
    copy(program, PROGRAM)?;
    copy(&gui.join(DESKTOP), DESKTOP)?;
    copy(&gui.join("SOURCE_LOCK.json"), "SOURCE_LOCK.json")?;
    copy(&repository().join("LICENSE"), "LICENSE")?;
    let (version, release) = version()?;
    let template = fs::read_to_string(gui.join("packaging/arch/PKGBUILD.in"))
        .map_err(|error| error.to_string())?;
    let pkgbuild = template
        .replace("@VERSION@", &version)
        .replace("@RELEASE@", &release.to_string())
        .replace("@ARCH@", &options.architecture);
    fs::write(work.join("PKGBUILD"), pkgbuild).map_err(|error| error.to_string())?;
    let destination = match &options.destination {
        Some(folder) => folder.clone(),
        None => cache.join("packages"),
    };
    fs::create_dir_all(&destination)
        .map_err(|error| format!("{}: {error}", destination.display()))?;
    let destination = destination
        .canonicalize()
        .map_err(|error| error.to_string())?;
    // The system's settings, for the architecture packed: makepkg.conf
    // sets CARCH over the environment's.
    let config = work.join("makepkg.conf");
    fs::write(
        &config,
        format!(
            "source /etc/makepkg.conf\nCARCH={0}\nCHOST={0}-unknown-linux-gnu\n",
            options.architecture
        ),
    )
    .map_err(|error| error.to_string())?;
    let status = Command::new("makepkg")
        .args(["--force", "--nodeps", "--noconfirm", "--config"])
        .arg(&config)
        .current_dir(&work)
        .env("DROIDLOOM_GUI_PAYLOAD", &payload)
        .env("PKGDEST", &destination)
        .env("BUILDDIR", work.join("build"))
        .env("PKGEXT", ".pkg.tar.zst")
        .status()
        .map_err(|error| format!("makepkg: {error}"))?;
    if !status.success() {
        return Err(format!("makepkg ended with {status}"));
    }
    Ok(destination.join(format!(
        "{PROGRAM}-{version}-{release}-{}.pkg.tar.zst",
        options.architecture
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_lock_names_full_commits() {
        let sources = lock(&gui_folder()).unwrap();
        let names: Vec<_> = sources.iter().map(|(name, _)| *name).collect();
        assert_eq!(names, ["denial-apps", "gpui"]);
        for (_, source) in sources {
            assert!(
                source
                    .repository
                    .starts_with("https://github.com/denialwm/")
            );
            assert_eq!(source.revision.len(), 40);
        }
    }

    #[test]
    fn the_gui_names_its_toolchain() {
        assert!(toolchain(&gui_folder()).unwrap().starts_with("1."));
    }

    #[test]
    fn the_package_takes_droidloom_s_version() {
        let (version, release) = version().unwrap();
        assert!(!version.is_empty());
        assert!(release > 0);
    }
}
