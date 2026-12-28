//! Rust orchestration around makepkg's standard package interface.
mod base;
mod components;
mod distros;
mod gapps;
mod runner;
mod shipping;
mod teto;
mod validation;
use clap::{Parser, Subcommand};
use serde::{Deserialize, Serialize};
use std::{
    ffi::OsStr,
    fs,
    io::{Read, Write},
    os::fd::AsRawFd,
    os::unix::fs::{PermissionsExt, symlink},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{Arc, Mutex},
    time::Instant,
};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

#[derive(Parser)]
#[command(
    version,
    about = "Build Droidloom pacman packages without installing them"
)]
struct Cli {
    #[command(subcommand)]
    action: Action,
}

#[derive(Subcommand)]
enum Action {
    /// Prepare or publish the pacman repository used by GitHub Actions.
    Ship {
        #[command(subcommand)]
        action: shipping::Action,
    },
    /// Manually control the one-job GitHub runner on this build machine.
    Runner {
        #[command(subcommand)]
        action: runner::Action,
    },
    /// Compile the complete runtime and produce packages in a rootless Arch builder.
    Build {
        #[arg(long, value_enum, default_value = "x86_64")]
        architecture: Architecture,
        /// ARM64 root filesystem providing the native libraries aarch64 links against.
        #[arg(long, required_if_eq("architecture", "aarch64"))]
        sysroot: Option<PathBuf>,
        /// Rebuild only selected host components; omitted builds everything.
        #[arg(long, value_enum, conflicts_with_all = ["clean", "source_cache"])]
        component: Vec<components::Component>,
        #[arg(long)]
        source: Option<PathBuf>,
        #[arg(long)]
        jobs: Option<usize>,
        /// Pin the container to a CPU subset (requires rootless cpuset delegation).
        #[arg(long)]
        cpuset: bool,
        /// Remove this workflow's compiler outputs while retaining downloaded inputs.
        #[arg(long)]
        clean: bool,
        /// Seed the source cache from an existing sparse AOSP checkout (never binaries).
        #[arg(long)]
        source_cache: Option<PathBuf>,
        /// Build Teto directly from a local Git checkout, including edits.
        #[arg(long, conflicts_with = "component")]
        native_bridge_source: Option<PathBuf>,
        /// Candidate number (pkgrel R.N) for phone test builds outside a release.
        #[arg(long, conflicts_with = "component")]
        candidate: Option<u32>,
        /// Write built packages into this directory instead of dist/arch/...
        #[arg(long)]
        destination: Option<PathBuf>,
    },
    /// Pack a phone test payload (droidloom-update candidate-stage) as the
    /// package pair, with the release's recipe in the same Arch builder.
    Candidate {
        #[arg(long)]
        payload: PathBuf,
        /// Folder the two packages are written to.
        #[arg(long)]
        destination: PathBuf,
        /// The package workflow's folder: Podman storage and build/ cache.
        #[arg(long)]
        work: PathBuf,
        #[arg(long)]
        source: Option<PathBuf>,
    },
    /// Exercise package install, setup, reinstall and removal in disposable Arch.
    Check {
        /// Directory containing the matching runtime and image packages.
        #[arg(long)]
        packages: PathBuf,
        /// Optional older package pair for real upgrade/downgrade transactions.
        #[arg(long)]
        previous: Option<PathBuf>,
    },
    #[command(hide = true)]
    InContainer {
        #[arg(long, value_enum, default_value = "x86_64")]
        architecture: Architecture,
        #[arg(long, value_enum)]
        component: Vec<components::Component>,
        #[arg(long)]
        jobs: usize,
        #[arg(long)]
        clean: bool,
    },
    /// Make Debian and RPM packages from the mounted pacman packages.
    #[command(hide = true)]
    Convert,
    #[command(hide = true)]
    Compile {
        #[arg(long)]
        source: PathBuf,
        #[arg(long)]
        work: PathBuf,
        #[arg(long)]
        destination: PathBuf,
        #[arg(long)]
        jobs: usize,
    },
    #[command(hide = true)]
    InstallTree {
        #[arg(long)]
        source: PathBuf,
        #[arg(long)]
        destination: PathBuf,
    },
    /// Print the droidloom-base version a staged payload's image depends on.
    #[command(hide = true)]
    BaseVersion {
        #[arg(long)]
        payload: PathBuf,
    },
    /// Install a staged payload's base tree when this build packs it.
    #[command(hide = true)]
    InstallBase {
        #[arg(long)]
        payload: PathBuf,
        #[arg(long)]
        destination: PathBuf,
    },
}

/// Pacman architectures the package pair is built for, each from its own
/// Android product. aarch64 is cross-compiled on the x86_64 builder.
#[derive(Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
enum Architecture {
    #[value(name = "x86_64")]
    X86_64,
    Aarch64,
}
impl Architecture {
    const ALL: [Self; 2] = [Self::X86_64, Self::Aarch64];
    fn name(self) -> &'static str {
        match self {
            Self::X86_64 => "x86_64",
            Self::Aarch64 => "aarch64",
        }
    }
    fn product(self) -> &'static str {
        match self {
            Self::X86_64 => "droidloom_x86_64",
            Self::Aarch64 => "droidloom_arm64",
        }
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Version {
    version: String,
    release: u32,
    architecture: String,
}
impl Version {
    /// packaging/arch/version.json names one release for every architecture.
    fn read(repo: &Path, architecture: Architecture) -> Result<Self> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Release {
            version: String,
            release: u32,
        }
        let Release { version, release } =
            serde_json::from_slice(&fs::read(repo.join("packaging/arch/version.json"))?)?;
        if version.is_empty()
            || !version
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"._+".contains(&c))
            || release == 0
        {
            return Err("invalid package version".into());
        }
        Ok(Self {
            version,
            release,
            architecture: architecture.name().into(),
        })
    }
    fn directory(&self) -> String {
        format!("{}-{}", self.version, self.release)
    }
    /// One release's package pairs sit side by side, one directory per architecture.
    fn output(&self, repo: &Path) -> PathBuf {
        repo.join("dist/arch")
            .join(self.directory())
            .join(&self.architecture)
    }
}

fn run(command: &mut Command) -> Result<()> {
    eprintln!("+ {command:?}");
    let status = command.stdin(Stdio::null()).status()?;
    if !status.success() {
        return Err(format!("command failed ({status}): {command:?}").into());
    }
    Ok(())
}

fn run_logged(command: &mut Command, log: &fs::File) -> Result<()> {
    eprintln!("+ {command:?}");
    let mut record = log.try_clone()?;
    writeln!(record, "+ {command:?}")?;
    let record = Arc::new(Mutex::new(record));
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let streams: Vec<Box<dyn Read + Send>> = vec![
        Box::new(child.stdout.take().unwrap()),
        Box::new(child.stderr.take().unwrap()),
    ];
    let readers: Vec<_> = streams
        .into_iter()
        .map(|mut stream| {
            let record = Arc::clone(&record);
            std::thread::spawn(move || -> std::io::Result<()> {
                let mut buffer = [0_u8; 8192];
                loop {
                    let size = stream.read(&mut buffer)?;
                    if size == 0 {
                        return Ok(());
                    }
                    record.lock().unwrap().write_all(&buffer[..size])?;
                    // A closed terminal must not discard the saved build log.
                    let _ = std::io::stderr().write_all(&buffer[..size]);
                }
            })
        })
        .collect();
    let status = child.wait()?;
    for reader in readers {
        reader.join().map_err(|_| "build log reader failed")??;
    }
    if !status.success() {
        return Err(format!("command failed ({status}): {command:?}").into());
    }
    Ok(())
}
fn require_user() -> Result<()> {
    if unsafe { libc::geteuid() } == 0 {
        return Err("Build as your normal user, without sudo. Only installing the finished packages requires administrator access.".into());
    }
    Ok(())
}
fn repository(explicit: Option<PathBuf>) -> Result<PathBuf> {
    let directory = explicit
        .unwrap_or(std::env::current_dir()?)
        .canonicalize()?;
    directory
        .ancestors()
        .find(|p| p.join("packaging/arch/PKGBUILD.in").is_file())
        .map(Path::to_path_buf)
        .ok_or_else(|| "run inside the Droidloom checkout or use --source".into())
}
fn compiler_cpus() -> Result<Vec<usize>> {
    let mut mask: libc::cpu_set_t = unsafe { std::mem::zeroed() };
    if unsafe { libc::sched_getaffinity(0, std::mem::size_of_val(&mask), &mut mask) } != 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    let mut cpus: Vec<_> = (0..libc::CPU_SETSIZE as usize)
        .filter(|&cpu| unsafe { libc::CPU_ISSET(cpu, &mask) })
        .collect();
    if cpus.len() < 3 {
        return Err(
            "At least three available logical CPUs are needed to keep two free while compiling."
                .into(),
        );
    }
    cpus.truncate(cpus.len() - 2);
    Ok(cpus)
}
fn podman(work: &Path) -> Command {
    let mut command = Command::new("podman");
    command
        .arg("--root")
        .arg(work.join("containers"))
        .arg("--runroot")
        .arg(work.join("container-run"));
    command
}
/// Builds may use the memory nobody is using, less 4 GiB, and no swap. One that
/// needs more is killed in its own group: without this, systemd-oomd kills the
/// desktop session when an Android build fills memory and swap.
fn limit_memory() -> Result<()> {
    const SLICE: &str = "builds.slice";
    const SPARE: u64 = 4 << 30;
    let available = fs::read_to_string("/proc/meminfo")?
        .lines()
        .find_map(|line| line.strip_prefix("MemAvailable:")?.trim().strip_suffix(" kB")?.parse::<u64>().ok())
        .ok_or("/proc/meminfo has no MemAvailable")?
        * 1024;
    let held = Command::new("systemctl")
        .args(["--user", "show", "--property=MemoryCurrent", "--value", SLICE])
        .output()?;
    // Unset is shown as text, or as the largest 64-bit number.
    let held = String::from_utf8_lossy(&held.stdout).trim().parse::<u64>().ok();
    let held = held.filter(|bytes| *bytes < 1 << 50).unwrap_or(0);
    let limit = (available + held).saturating_sub(SPARE);
    if limit < 2 << 30 {
        return Err(format!("only {} MiB of memory is free; a build now could take the desktop down", available >> 20).into());
    }
    run(Command::new("systemctl")
        .args(["--user", "set-property", "--runtime", SLICE])
        .arg(format!("MemoryMax={limit}"))
        .arg("MemorySwapMax=0"))
}
fn build_workspace(repo: &Path) -> Result<PathBuf> {
    let work = std::env::var_os("DROIDLOOM_PACKAGE_WORK")
        .map(PathBuf::from)
        .unwrap_or_else(|| repo.join(".work/arch"));
    if !work.is_absolute() {
        return Err("DROIDLOOM_PACKAGE_WORK must be an absolute path".into());
    }
    Ok(work.canonicalize().unwrap_or(work))
}
fn copy_inputs(repo: &Path, snapshot: &Path) -> Result<()> {
    fs::create_dir_all(snapshot)?;
    let mut command = Command::new("rsync");
    command.args(["-a", "--delete"]);
    for exclusion in [
        ".work",
        "/work/",
        ".git",
        "target/",
        "dist/",
        "apks/",
        "downloads/",
        ".codex/",
        ".agents/",
    ] {
        command.arg("--exclude").arg(exclusion);
    }
    run(command.arg(format!("{}/", repo.display())).arg(snapshot))
}
struct Target {
    architecture: Architecture,
    sysroot: Option<PathBuf>,
}

#[allow(clippy::too_many_arguments)]
fn build(
    explicit: Option<PathBuf>,
    target: Target,
    requested: Option<usize>,
    cpuset: bool,
    clean: bool,
    source_cache: Option<PathBuf>,
    components: Vec<components::Component>,
    native_bridge_source: Option<PathBuf>,
    candidate: Option<u32>,
    destination: Option<PathBuf>,
) -> Result<()> {
    let started = Instant::now();
    require_user()?;
    if std::env::consts::ARCH != "x86_64" {
        return Err("This package build currently requires an x86_64 Linux host.".into());
    }
    let Target {
        architecture,
        sysroot,
    } = target;
    let sysroot = match (architecture, sysroot) {
        (Architecture::X86_64, None) => None,
        (Architecture::Aarch64, Some(sysroot)) => {
            if !components.is_empty() || native_bridge_source.is_some() {
                return Err("component and native bridge builds are x86_64 only".into());
            }
            Some(sysroot.canonicalize()?)
        }
        _ => return Err("only aarch64 builds take --sysroot, and they need it".into()),
    };
    let repo = repository(explicit)?;
    let version = Version::read(&repo, architecture)?;
    let cpus = compiler_cpus()?;
    let jobs = requested.unwrap_or(cpus.len()).min(cpus.len());
    if jobs == 0 {
        return Err("--jobs must be positive".into());
    }
    if !Command::new("podman")
        .arg("--version")
        .stdout(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
    {
        return Err("Podman is missing. Install it with sudo pacman -S --needed podman. Sudo is needed to write Podman's system files, its container runtime/networking dependencies, and pacman's database. Droidloom compilation and packaging need no sudo.".into());
    }
    if !Command::new("rsync")
        .arg("--version")
        .stdout(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
    {
        return Err("rsync is missing. It copies the source snapshot into the isolated build directory. Install it with sudo pacman -S --needed rsync; sudo is needed to write /usr/bin/rsync and update pacman's database. The source copy itself runs without sudo.".into());
    }
    let work = build_workspace(&repo)?;
    fs::create_dir_all(&work)?;
    // One build per architecture; x86_64 and aarch64 may build together.
    // A phone candidate waits politely if a release build is using the cache.
    let _lock = lock(&work, architecture, candidate.is_some())?;
    let snapshot = work.join(format!("source-{}", architecture.name()));
    let baseline = if components.is_empty() {
        None
    } else {
        Some(components::baseline(&repo, &version)?)
    };
    copy_inputs(&repo, &snapshot)?;
    let cache = work.join("build");
    fs::create_dir_all(&cache)?;
    if let Some(seed) = source_cache {
        let seed = seed.canonicalize()?;
        let destination = cache.join("aosp-source");
        if destination.exists() {
            return Err("source cache already initialized; omit --source-cache".into());
        }
        if !seed.join(".droidloom-source-manifest.json").is_file() {
            return Err("--source-cache requires a sparse Droidloom AOSP source checkout".into());
        }
        let seed_lock_path = seed
            .parent()
            .ok_or("source cache has no parent")?
            .join("aosp-source-update.lock");
        let _seed_lock = if seed_lock_path.exists() {
            let lock = fs::File::open(seed_lock_path)?;
            if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_SH | libc::LOCK_NB) } != 0 {
                return Err("the source checkout is being updated; finish that build before seeding this cache".into());
            }
            Some(lock)
        } else {
            None
        };
        let temporary = tempfile::Builder::new()
            .prefix("source-seed-")
            .tempdir_in(&cache)?;
        eprintln!(
            "Seeding sparse sources from {}; mutable working files are copied and immutable Git objects may share storage.",
            seed.display()
        );
        seed_sources(&seed, temporary.path(), Path::new(""))?;
        fs::rename(temporary.path(), &destination)?;
    }
    // Download archives are inputs, not installed runtime artifacts. Copy them only
    // when absent; the existing upstream-input preparation handles their cache.
    fs::create_dir_all(snapshot.join(".work"))?;
    if let Ok(entries) = fs::read_dir(repo.join(".work")) {
        for entry in entries {
            let entry = entry?;
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if entry.file_type()?.is_file()
                && ((name.starts_with("aosp_cf_") && name.ends_with(".zip"))
                    || (name.starts_with("mesa-") && name.ends_with(".tar.xz")))
            {
                let destination = snapshot.join(".work").join(entry.file_name());
                if !destination.exists() {
                    fs::copy(entry.path(), destination)?;
                }
            }
        }
    }
    let output = destination.unwrap_or_else(|| version.output(&repo));
    fs::create_dir_all(&output)?;
    let output = output.canonicalize()?;
    if fs::read_dir(&output)?
        .any(|e| e.is_ok_and(|e| e.path().extension() == Some(OsStr::new("zst"))))
    {
        return Err(format!("{} already contains packages; increase packaging/arch/version.json release or move the previous artifacts before rebuilding", output.display()).into());
    }
    eprintln!(
        "Building {} for {} with {jobs} jobs; job limit leaves capacity for two CPUs. No host sudo is used.",
        version.directory(),
        version.architecture
    );
    let timestamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_secs();
    let log_path = work.join(format!("build-{}-{timestamp}.log", architecture.name()));
    let log = fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(&log_path)?;
    eprintln!("Build log: {}", log_path.display());
    {
        // The other architecture's build may update the builder too.
        let _image = wait_for(&work.join("builder-image.lock"))?;
        run_logged(
            podman(&work)
                .args([
                    "build",
                    "--tag",
                    "localhost/droidloom-arch-builder",
                    "--file",
                ])
                .arg(repo.join("packaging/arch/Containerfile"))
                .arg(repo.join("packaging/arch")),
            &log,
        )?;
        // This storage belongs only to this checkout's package workflow. Drop
        // superseded builder layers so dependency fixes do not fill the host disk.
        run(podman(&work).args(["image", "prune", "--force"]))?;
    }
    let published = format!("published-base-{}.json", architecture.name());
    base::fetch_published(architecture.name(), &cache.join(&published))?;
    let uid = unsafe { libc::getuid() };
    let gid = unsafe { libc::getgid() };
    limit_memory()?;
    let mut container = podman(&work);
    if let Some(baseline) = &baseline {
        eprintln!(
            "Reusing unchanged package files from {}",
            baseline.display()
        );
    }
    container
        .args(["run", "--rm", "--cgroup-parent=builds.slice"])
        .args(["--userns=keep-id", "--user"])
        .arg(format!("{uid}:{gid}"));
    if cpuset {
        container.arg("--cpuset-cpus").arg(
            cpus.iter()
                .map(usize::to_string)
                .collect::<Vec<_>>()
                .join(","),
        );
    }
    container
        .args([
            "--env",
            if cpuset {
                "DROIDLOOM_COMPILER_CPUS_RESERVED=1"
            } else {
                "DROIDLOOM_COMPILER_CPUS_RESERVED=0"
            },
            "--env",
            "CARGO_TARGET_DIR=/build/driver",
            "--env",
        ])
        .arg(format!("DROIDLOOM_PUBLISHED_BASE=/build/{published}"))
        .arg("--volume")
        .arg(format!("{}:/source:rw", snapshot.display()))
        .arg("--volume")
        .arg(format!("{}:/build:rw", cache.display()))
        .arg("--volume")
        .arg(format!("{}:/output:rw", output.display()));
    if let Some(number) = candidate.filter(|&n| n > 0) {
        container
            .arg("--env")
            .arg(format!("DROIDLOOM_CANDIDATE={number}"));
    }
    if let Some(sysroot) = &sysroot {
        container
            .arg("--volume")
            .arg(format!("{}:/sysroot:ro", sysroot.display()));
    }
    if let Some(baseline) = &baseline {
        container
            .arg("--volume")
            .arg(format!("{}:/baseline:ro", baseline.display()));
    }
    if let Some(checkout) = native_bridge_source {
        let checkout = checkout.canonicalize()?;
        if !checkout.join(".git").exists() {
            return Err("--native-bridge-source requires a Teto Git checkout".into());
        }
        container
            .args([
                "--env",
                "DROIDLOOM_NATIVE_BRIDGE_SOURCE=/native-bridge-source",
            ])
            .arg("--volume")
            .arg(format!("{}:/native-bridge-source:ro", checkout.display()));
    }
    container
        .arg("localhost/droidloom-arch-builder")
        .args([
            "cargo",
            "run",
            "--locked",
            "--release",
            "-j",
            "1",
            "-p",
            "droidloom-package",
            "--",
            "in-container",
            "--architecture",
            architecture.name(),
            "--jobs",
        ])
        .arg(jobs.to_string());
    if clean {
        container.arg("--clean");
    }
    for component in &components {
        container.arg("--component").arg(component.name());
    }
    run_logged(&mut container, &log)?;
    // A full x86_64 build just compiled Teto into its image; a component
    // build may not have, so its product can be older.
    if architecture == Architecture::X86_64 && components.is_empty() {
        teto::pack(&repo, &cache, &output)?;
    }
    let mut packages = fs::read_dir(&output)?
        .map(|e| e.map(|e| e.path()))
        .collect::<std::io::Result<Vec<_>>>()?;
    packages.retain(|p| p.to_string_lossy().ends_with(".pkg.tar.zst"));
    packages.sort();
    let decision = base::Decision::read(&output.join("base.json"))?;
    if packages.len() != 2 + usize::from(decision.packed) {
        return Err("build did not produce the runtime and image packages, with the base it decided to pack".into());
    }
    fs::write(
        output.join("build-summary.json"),
        serde_json::to_vec_pretty(&serde_json::json!({
            "version":version,"elapsed_seconds":started.elapsed().as_secs(),"jobs":jobs,
            "components": components.iter().map(|c| c.name()).collect::<Vec<_>>(),
            "baseline": baseline,
            "packages":packages.iter().map(|p| Ok(serde_json::json!({"file":p.file_name().map(|n| n.to_string_lossy()),"bytes":fs::metadata(p)?.len()}))).collect::<Result<Vec<_>>>()?
        }))?,
    )?;
    components::record_inputs(&snapshot, &output)?;
    println!("Packages ready in {}", output.display());
    if version.architecture != std::env::consts::ARCH {
        return Ok(());
    }
    println!(
        "Administrator access is needed only to install these files under /usr, install their runtime dependencies, and update /var/lib/pacman:"
    );
    println!(
        "sudo pacman -U {}",
        packages
            .iter()
            .map(|p| quote_path(p))
            .collect::<Vec<_>>()
            .join(" ")
    );
    Ok(())
}
/// The payload's package.json names its release and candidate; the packages
/// get the same names, built by the recipe the published release uses.
fn candidate(
    explicit: Option<PathBuf>,
    payload: &Path,
    destination: &Path,
    work: &Path,
) -> Result<()> {
    require_user()?;
    let repo = repository(explicit)?;
    let payload = payload.canonicalize()?;
    let work = work.canonicalize()?;
    let identity: serde_json::Value = serde_json::from_slice(&fs::read(
        payload.join("runtime/usr/share/droidloom/package.json"),
    )?)?;
    let architecture = match identity["architecture"].as_str() {
        Some("aarch64") => Architecture::Aarch64,
        Some("x86_64") => Architecture::X86_64,
        _ => return Err("candidate payload names no architecture".into()),
    };
    let version = Version::read(&repo, architecture)?;
    if identity["version"].as_str() != Some(version.version.as_str())
        || identity["release"].as_u64() != Some(u64::from(version.release))
    {
        return Err("candidate payload comes from another release".into());
    }
    let number = identity["candidate"]
        .as_u64()
        .ok_or("payload is not a candidate")?;
    fs::create_dir_all(destination)?;
    let destination = destination.canonicalize()?;
    // The builder's makepkg folder for this architecture is the package
    // build's too.
    let _lock = lock(&work, architecture, true)?;
    let image = "localhost/droidloom-arch-builder";
    {
        let _image = wait_for(&work.join("builder-image.lock"))?;
        match podman(&work).args(["image", "exists", image]).status()?.code() {
            Some(0) => {}
            Some(1) => run(podman(&work)
                .args(["build", "--tag", image, "--file"])
                .arg(repo.join("packaging/arch/Containerfile"))
                .arg(repo.join("packaging/arch")))?,
            _ => return Err("cannot access rootless Podman package storage".into()),
        }
    }
    let published = format!("published-base-{}.json", architecture.name());
    base::fetch_published(architecture.name(), &work.join("build").join(&published))?;
    let uid = unsafe { libc::getuid() };
    let gid = unsafe { libc::getgid() };
    limit_memory()?;
    run(podman(&work)
        .args(["run", "--rm", "--cgroup-parent=builds.slice"])
        .args(["--userns=keep-id", "--user"])
        .arg(format!("{uid}:{gid}"))
        .args([
            "--env",
            "CARGO_TARGET_DIR=/build/driver",
            "--env",
            "DROIDLOOM_PREBUILT_PAYLOAD=/payload",
            "--env",
        ])
        .arg(format!("DROIDLOOM_PUBLISHED_BASE=/build/{published}"))
        .arg("--env")
        .arg(format!("DROIDLOOM_CANDIDATE={number}"))
        .arg("--volume")
        .arg(format!("{}:/source:ro", repo.display()))
        .arg("--volume")
        .arg(format!("{}:/build:rw", work.join("build").display()))
        .arg("--volume")
        .arg(format!("{}:/payload:ro", payload.display()))
        .arg("--volume")
        .arg(format!("{}:/output:rw", destination.display()))
        .arg(image)
        .args([
            "cargo",
            "run",
            "--locked",
            "--release",
            "-j",
            "1",
            "-p",
            "droidloom-package",
            "--",
            "in-container",
            "--architecture",
            architecture.name(),
            "--jobs",
            "1",
        ]))?;
    println!("Candidate packages in {}", destination.display());
    Ok(())
}
/// The lock of one architecture's package build in `work`: a build fails
/// while another of the same architecture runs, a candidate waits for it.
fn lock(work: &Path, architecture: Architecture, wait: bool) -> Result<fs::File> {
    let file = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(work.join(format!("build-{}.lock", architecture.name())))?;
    let mode = if wait {
        libc::LOCK_EX
    } else {
        libc::LOCK_EX | libc::LOCK_NB
    };
    if unsafe { libc::flock(file.as_raw_fd(), mode) } != 0 {
        if wait {
            return Err(std::io::Error::last_os_error().into());
        }
        return Err(format!(
            "another Droidloom {} package build is already using this checkout",
            architecture.name()
        )
        .into());
    }
    Ok(file)
}
fn wait_for(path: &Path) -> Result<fs::File> {
    let file = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path)?;
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) } != 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    Ok(file)
}
fn quote_path(path: &Path) -> String {
    format!("'{}'", path.to_string_lossy().replace('\'', "'\\''"))
}

fn seed_sources(source: &Path, destination: &Path, relative: &Path) -> Result<()> {
    fs::create_dir_all(destination)?;
    for entry in fs::read_dir(source)? {
        let entry = entry?;
        let relative = relative.join(entry.file_name());
        if relative == Path::new("out") || relative == Path::new("vendor/droidloom") {
            continue;
        }
        let target = destination.join(entry.file_name());
        let kind = entry.file_type()?;
        if kind.is_dir() {
            seed_sources(&entry.path(), &target, &relative)?;
        } else if kind.is_symlink() {
            symlink(fs::read_link(entry.path())?, target)?;
        } else if kind.is_file() {
            let parts: Vec<_> = relative.components().collect();
            let immutable_object = parts.windows(3).any(|p| {
                p[0].as_os_str() == ".git"
                    && p[1].as_os_str() == "objects"
                    && p[2].as_os_str().to_str().is_some_and(|s| {
                        s == "pack" || (s.len() == 2 && s.bytes().all(|b| b.is_ascii_hexdigit()))
                    })
            });
            if !immutable_object || fs::hard_link(entry.path(), &target).is_err() {
                fs::copy(entry.path(), &target)?;
            }
            fs::set_permissions(&target, entry.metadata()?.permissions())?;
        }
    }
    Ok(())
}

fn in_container(
    architecture: Architecture,
    jobs: usize,
    clean: bool,
    components: Vec<components::Component>,
) -> Result<()> {
    require_user()?;
    let repo = Path::new("/source");
    let work = Path::new("/build");
    let version = Version::read(repo, architecture)?;
    // The Android build shares /build; makepkg's folder is the architecture's.
    let packaging = work.join(architecture.name()).join("makepkg");
    fs::create_dir_all(&packaging)?;
    remove_staging(&packaging.join("src/payload"))?;
    remove_staging(&packaging.join("pkg"))?;
    // A phone test build is candidate N of its release: pkgrel R.N sorts
    // after the published R and before R + 1.
    let release = match std::env::var("DROIDLOOM_CANDIDATE") {
        Ok(candidate) if candidate != "0" => format!("{}.{candidate}", version.release),
        _ => version.release.to_string(),
    };
    let recipe = fs::read_to_string(repo.join("packaging/arch/PKGBUILD.in"))?
        .replace("@VERSION@", &version.version)
        .replace("@RELEASE@", &release);
    fs::write(packaging.join("PKGBUILD"), recipe)?;
    let temporary = tempfile::Builder::new()
        .prefix(".packages-")
        .tempdir_in("/output")?;
    let mut command = Command::new("makepkg");
    command
        .current_dir(&packaging)
        .args(["--force", "--noconfirm", "--nocheck"])
        .env("PKGDEST", temporary.path())
        // makepkg takes the target from the environment over makepkg.conf.
        .env("CARCH", architecture.name())
        .env("DROIDLOOM_PRODUCT", architecture.product())
        .env("DROIDLOOM_PACKAGE_TOOL", std::env::current_exe()?)
        .env("DROIDLOOM_SOURCE", repo)
        .env("DROIDLOOM_WORK", work)
        .env("DROIDLOOM_JOBS", jobs.to_string())
        .env(
            "DROIDLOOM_CLEAN_PACKAGE_BUILD",
            if clean { "1" } else { "0" },
        );
    command.env("DROIDLOOM_COMPONENTS", serde_json::to_string(&components)?);
    if architecture == Architecture::Aarch64 {
        command.env("DROIDLOOM_SYSROOT", "/sysroot");
    }
    // A candidate's payload is built already: makepkg only packs it.
    if std::env::var_os("DROIDLOOM_PREBUILT_PAYLOAD").is_some() {
        command.arg("--nodeps");
    }
    if let Err(error) = run(&mut command) {
        cleanup_package_staging(&packaging);
        return Err(error);
    }
    let decision = base::Decision::read(&packaging.join("src/payload/base.json"));
    cleanup_package_staging(&packaging);
    let decision = decision?;
    let packages = fs::read_dir(temporary.path())?
        .collect::<std::io::Result<Vec<_>>>()?
        .into_iter()
        .filter(|entry| entry.path().extension() == Some(OsStr::new("zst")))
        .collect::<Vec<_>>();
    if packages.len() != 3 {
        return Err("makepkg did not produce the runtime, image and base packages".into());
    }
    for entry in packages {
        let name = entry.file_name();
        let base = name.to_string_lossy().starts_with("droidloom-base-");
        if base && !decision.packed {
            // An empty stand-in: the image depends on the published base.
            fs::remove_file(entry.path())?;
        } else if base && name.to_string_lossy() != decision.file() {
            return Err("the packed base does not carry its decided version".into());
        } else {
            fs::rename(entry.path(), Path::new("/output").join(&name))?;
        }
    }
    fs::write("/output/base.json", serde_json::to_vec_pretty(&decision)?)?;
    Ok(())
}

fn cleanup_package_staging(packaging: &Path) {
    for path in [packaging.join("src/payload"), packaging.join("pkg")] {
        if let Err(error) = remove_staging(&path) {
            eprintln!(
                "Temporary staging cleanup failed for {}: {error}",
                path.display()
            );
        }
    }
}

fn remove_staging(path: &Path) -> Result<()> {
    match fs::symlink_metadata(path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
        Ok(metadata) if metadata.is_dir() => {}
        Ok(_) => {
            return Err(format!("unexpected staging directory type: {}", path.display()).into());
        }
    }
    // makepkg deliberately leaves some temporary package directories mode 0111.
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    for entry in fs::read_dir(path)? {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            remove_staging(&entry.path())?;
        } else {
            fs::remove_file(entry.path())?;
        }
    }
    fs::remove_dir(path)?;
    Ok(())
}
/// Stages the payload makepkg packs, then decides whether its base is packed.
fn compile(source: &Path, work: &Path, destination: &Path, jobs: usize) -> Result<()> {
    stage_payload(source, work, destination, jobs)?;
    let published = std::env::var_os("DROIDLOOM_PUBLISHED_BASE").map(PathBuf::from);
    // A component build's baseline records the base its images came from.
    let reused = Path::new("/baseline/base.json");
    base::decide(
        destination,
        published.as_deref(),
        reused.is_file().then_some(reused),
    )
}

fn stage_payload(source: &Path, work: &Path, destination: &Path, jobs: usize) -> Result<()> {
    require_user()?;
    if let Some(payload) = std::env::var_os("DROIDLOOM_PREBUILT_PAYLOAD") {
        return install_tree(Path::new(&payload), destination);
    }
    let selected: Vec<components::Component> = serde_json::from_str(
        &std::env::var("DROIDLOOM_COMPONENTS").unwrap_or_else(|_| "[]".into()),
    )?;
    if !selected.is_empty() {
        return components::compile(source, work, destination, jobs, &selected);
    }
    run(Command::new("cargo")
        .current_dir(source)
        .env("CARGO_TARGET_DIR", work.join("cargo"))
        .args([
            "build",
            "--locked",
            "--release",
            "-p",
            "droidloom-update",
            "--jobs",
        ])
        .arg(jobs.to_string()))?;
    let mut command = Command::new(work.join("cargo/release/droidloom-update"));
    command
        .arg("--source")
        .arg(source)
        .arg("package-stage")
        .arg("--work")
        .arg(work)
        .arg("--destination")
        .arg(destination)
        .arg("--jobs")
        .arg(jobs.to_string())
        .arg("--product")
        .arg(std::env::var("DROIDLOOM_PRODUCT").unwrap_or_else(|_| "droidloom_x86_64".into()));
    if let Some(sysroot) = std::env::var_os("DROIDLOOM_SYSROOT") {
        command.arg("--sysroot").arg(sysroot);
    }
    if std::env::var("DROIDLOOM_CLEAN_PACKAGE_BUILD").as_deref() == Ok("1") {
        command.arg("--clean");
    }
    run(&mut command)
}

fn install_tree(source: &Path, destination: &Path) -> Result<()> {
    if !source.is_dir() {
        return Err(format!("package staging directory missing: {}", source.display()).into());
    }
    fs::create_dir_all(destination)?;
    fs::set_permissions(destination, fs::metadata(source)?.permissions())?;
    for entry in fs::read_dir(source)? {
        let entry = entry?;
        let target = destination.join(entry.file_name());
        let kind = entry.file_type()?;
        if kind.is_dir() {
            install_tree(&entry.path(), &target)?;
        } else if kind.is_symlink() {
            symlink(fs::read_link(entry.path())?, target)?;
        } else if kind.is_file() {
            // These files are a fresh, immutable staging copy, separate from
            // compiler outputs. Sharing them with makepkg's temporary tree
            // avoids another multi-gigabyte copy; stripping is disabled.
            if fs::hard_link(entry.path(), &target).is_err() {
                fs::copy(entry.path(), &target)?;
                fs::set_permissions(target, entry.metadata()?.permissions())?;
            }
        } else {
            return Err("package staging contains a non-file object".into());
        }
    }
    Ok(())
}
fn execute() -> Result<()> {
    match Cli::parse().action {
        Action::Ship { action } => shipping::execute(action),
        Action::Runner { action } => runner::execute(action),
        Action::Build {
            architecture,
            sysroot,
            component,
            source,
            jobs,
            cpuset,
            clean,
            source_cache,
            native_bridge_source,
            candidate,
            destination,
        } => build(
            source,
            Target {
                architecture,
                sysroot,
            },
            jobs,
            cpuset,
            clean,
            source_cache,
            component,
            native_bridge_source,
            candidate,
            destination,
        ),
        Action::Candidate {
            payload,
            destination,
            work,
            source,
        } => candidate(source, &payload, &destination, &work),
        Action::Check { packages, previous } => validation::check(&packages, previous.as_deref()),
        Action::InContainer {
            architecture,
            jobs,
            clean,
            component,
        } => in_container(architecture, jobs, clean, component),
        Action::Convert => distros::in_container(
            Path::new("/packages"),
            Path::new("/build"),
            Path::new("/output"),
        ),
        Action::Compile {
            source,
            work,
            destination,
            jobs,
        } => compile(&source, &work, &destination, jobs),
        Action::InstallTree {
            source,
            destination,
        } => install_tree(&source, &destination),
        Action::BaseVersion { payload } => base::version(&payload),
        Action::InstallBase {
            payload,
            destination,
        } => base::install(&payload, &destination),
    }
}
fn main() {
    if let Err(error) = execute() {
        eprintln!("Droidloom package build failed: {error}");
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    #[test]
    fn package_copy_preserves_executable_permissions_and_relative_links() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("source");
        fs::create_dir_all(source.join("runtime")).unwrap();
        fs::write(source.join("runtime/helper"), b"test fixture").unwrap();
        fs::set_permissions(
            source.join("runtime/helper"),
            fs::Permissions::from_mode(0o755),
        )
        .unwrap();
        symlink("runtime", source.join("current")).unwrap();
        let target = temp.path().join("package");
        install_tree(&source, &target).unwrap();
        assert_eq!(
            fs::read_link(target.join("current")).unwrap(),
            Path::new("runtime")
        );
        assert_eq!(
            fs::metadata(target.join("runtime/helper"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o755
        );
    }
    #[test]
    fn printed_paths_cannot_be_interpreted_as_shell_programs() {
        assert_eq!(
            quote_path(Path::new("a'b $(id).pkg.tar.zst")),
            "'a'\\''b $(id).pkg.tar.zst'"
        );
    }
    #[test]
    fn source_seed_never_shares_mutable_working_files_or_old_build_outputs() {
        use std::os::unix::fs::MetadataExt;
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("source");
        fs::create_dir_all(source.join("project/.git/objects/ab")).unwrap();
        fs::create_dir_all(source.join("out")).unwrap();
        fs::write(source.join("project/code"), "original").unwrap();
        fs::write(source.join("project/.git/objects/ab/object"), "git object").unwrap();
        fs::write(source.join("out/binary"), "old build").unwrap();
        let destination = temp.path().join("seed");
        seed_sources(&source, &destination, Path::new("")).unwrap();
        fs::write(destination.join("project/code"), "changed").unwrap();
        assert_eq!(
            fs::read_to_string(source.join("project/code")).unwrap(),
            "original"
        );
        assert_eq!(
            fs::metadata(source.join("project/.git/objects/ab/object"))
                .unwrap()
                .ino(),
            fs::metadata(destination.join("project/.git/objects/ab/object"))
                .unwrap()
                .ino()
        );
        assert!(!destination.join("out").exists());
    }
}
