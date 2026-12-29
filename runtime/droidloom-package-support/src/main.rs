//! Package setup, and what a package manager runs around a transaction. No shell interpreter is used.
use clap::{Args, Parser, Subcommand, ValueEnum};
use droidloom_denial_ipc::identity::AndroidIds;
use droidloom_supervisor::gapps::{MICROG_DIRECTORY, PACKAGE_DIRECTORY, Variant};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use droidloom_supervisor::host_gpu::{GpuChoice, Graphics, HostGpu};
use std::{
    fs,
    io::Write,
    os::fd::AsRawFd,
    os::unix::fs::{MetadataExt, PermissionsExt},
    path::{Component, Path, PathBuf},
    process::Command,
};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;
const BASE: &str = "/etc/droidloom";
const SPEC: &str = "/etc/droidloom/cell.json";
const STATE: &str = "/etc/droidloom/package-state.json";
const ENVIRONMENT: &str = "/etc/droidloom/runtime.env";
const RULE: &str = "/etc/polkit-1/rules.d/49-droidloom.rules";
/// This helper runs as root for a desktop user, so it finds programs here and
/// never in the caller's PATH. The last two directories are NixOS's.
const PATH: &str = "/usr/bin:/usr/sbin:/run/wrappers/bin:/run/current-system/sw/bin";
/// The user unit: the package's, or on NixOS the one its module links into /etc.
const USER_UNITS: [&str; 2] = ["/usr/lib/systemd/user/droidloom.service", "/etc/systemd/user/droidloom.service"];
const HELPER: &str = "/usr/lib/droidloom/droidloom-package-helper";
const RECIPE: &str = "/usr/share/droidloom/cell-template.json";
const VERSION: &str = "/usr/share/droidloom/package.json";
const GAPPS: &str = PACKAGE_DIRECTORY;
const MICROG: &str = MICROG_DIRECTORY;

/// Host locations of the mutually exclusive service add-ons.
struct Addons {
    gapps: PathBuf,
    microg: PathBuf,
}

impl Addons {
    fn system() -> Self {
        Self {
            gapps: PathBuf::from(GAPPS),
            microg: PathBuf::from(MICROG),
        }
    }

    fn installed(&self) -> Result<Option<Variant>> {
        match (self.gapps.is_dir(), self.microg.is_dir()) {
            (true, true) => Err(
                "both droidloom-gapps and droidloom-microg add-on directories exist; remove one package"
                    .into(),
            ),
            (true, false) => Ok(Some(Variant::Gapps)),
            (false, true) => Ok(Some(Variant::Microg)),
            (false, false) => Ok(None),
        }
    }
}

#[derive(Parser)]
#[command(
    version,
    about = "Configure and maintain a packaged Droidloom installation"
)]
struct Cli {
    #[command(subcommand)]
    action: Action,
}
#[derive(Subcommand)]
enum Action {
    /// Perform missing setup as the calling desktop user, explaining authentication.
    Prepare,
    /// List the host's GPUs, or choose the one Android renders on.
    Gpu {
        /// auto, amd, intel, nvidia, qualcomm, mali or a PCI address.
        choice: Option<GpuChoice>,
    },
    /// Show or choose whether Android's root is an ordinary user of the host.
    Isolation {
        choice: Option<Switch>,
        /// Print the state for a program.
        #[arg(long, conflicts_with = "choice")]
        json: bool,
    },
    /// Show or choose whether Android's contacts are the ones on the host.
    Contacts {
        choice: Option<Switch>,
        /// Print the state for a program.
        #[arg(long, conflicts_with = "choice")]
        json: bool,
    },
    /// Start Android over on new storage; the current storage is kept beside it.
    ResetData,
    #[command(hide = true)]
    ResetStorage {
        #[arg(long)]
        uid: u32,
    },
    #[command(hide = true)]
    Setup {
        #[arg(long)]
        uid: u32,
        #[command(flatten)]
        choices: Choices,
        #[arg(long)]
        data_home: Option<PathBuf>,
        #[arg(long)]
        state_home: Option<PathBuf>,
    },
    #[command(hide = true)]
    BeforeUpgrade,
    #[command(hide = true)]
    BeforeRemove,
    #[command(hide = true)]
    AfterInstall,
    #[command(hide = true)]
    BeforeStart,
}
/// What setup changes; what is left out stays as it is.
#[derive(Args, Default)]
struct Choices {
    #[arg(long)]
    gpu: Option<GpuChoice>,
    #[arg(long)]
    isolation: Option<Switch>,
    #[arg(long)]
    contacts: Option<Switch>,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq, ValueEnum)]
enum Switch {
    On,
    Off,
}
/// The administrator's rights were not given: pkexec's exit code, and why.
#[derive(Debug)]
struct NotAllowed(i32, &'static str);
impl std::fmt::Display for NotAllowed {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.1)
    }
}
impl std::error::Error for NotAllowed {}
#[derive(Clone, Deserialize, Serialize)]
struct SetupState {
    uid: u32,
    version: Value,
    data_home: PathBuf,
    state_home: PathBuf,
}
struct User {
    name: String,
    home: PathBuf,
}
fn read_json(path: &Path) -> Result<Value> {
    Ok(serde_json::from_slice(&fs::read(path)?)?)
}
fn optional_json(path: &Path) -> Result<Option<Value>> {
    match fs::read(path) {
        Ok(data) => Ok(Some(serde_json::from_slice(&data)?)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}
fn run(command: &mut Command) -> Result<()> {
    let status = command.status()?;
    if !status.success() {
        return Err(format!("{command:?} failed: {status}").into());
    }
    Ok(())
}
/// Runs pkexec; 126 and 127 are its own answers, when the command did not run.
fn run_as_administrator(command: &mut Command) -> Result<()> {
    match command.status()?.code() {
        Some(0) => Ok(()),
        Some(126) => Err(NotAllowed(126, "the administrator prompt was dismissed; nothing was changed").into()),
        Some(127) => Err(NotAllowed(127, "administrator rights were refused, or this session has no prompt to ask for them; nothing was changed").into()),
        _ => Err("setup failed; the reason is above".into()),
    }
}
fn user(uid: u32) -> Result<User> {
    if uid == 0 {
        return Err("Droidloom's desktop owner must be an ordinary user".into());
    }
    let record = Command::new("getent")
        .args(["passwd", &uid.to_string()])
        .output()?;
    if !record.status.success() {
        return Err(format!("no desktop user exists for UID {uid}").into());
    }
    let record = String::from_utf8(record.stdout)?;
    let fields: Vec<_> = record.trim_end().split(':').collect();
    if fields.len() != 7 || fields[2].parse::<u32>()? != uid || !Path::new(fields[5]).is_absolute()
    {
        return Err("invalid desktop user record".into());
    }
    Ok(User {
        name: fields[0].into(),
        home: fields[5].into(),
    })
}
fn require_root() -> Result<()> {
    if unsafe { libc::geteuid() } != 0 {
        return Err("this operation writes root-owned Droidloom configuration or controls its system service; run through the package manager or the authenticated setup operation".into());
    }
    Ok(())
}
fn root_directory(path: &Path, mode: u32) -> Result<()> {
    if path == Path::new("/") {
        return Ok(());
    }
    if !path.is_absolute() || path.components().any(|c| matches!(c, Component::ParentDir)) {
        return Err(
            "administrator-owned directory must be an absolute path without parent traversal"
                .into(),
        );
    }
    if let Some(parent) = path.parent() {
        root_directory(parent, 0o755)?;
    }
    match fs::symlink_metadata(path) {
        Ok(m) if m.is_dir() && m.uid() == 0 && m.mode() & 0o022 == 0 => Ok(()),
        Ok(_) => Err(format!(
            "refusing non-directory, symlink, or writable/non-root-owned setup path {}",
            path.display()
        )
        .into()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            fs::create_dir(path)?;
            fs::set_permissions(path, fs::Permissions::from_mode(mode))?;
            Ok(())
        }
        Err(error) => Err(error.into()),
    }
}
fn atomic_write(path: &Path, value: &[u8], mode: u32) -> Result<()> {
    let parent = path.parent().ok_or("configuration path has no parent")?;
    root_directory(parent, 0o755)?;
    if let Ok(metadata) = fs::symlink_metadata(path) {
        if !metadata.is_file() || metadata.uid() != 0 || metadata.mode() & 0o022 != 0 {
            return Err(format!(
                "refusing to replace unsafe configuration {}",
                path.display()
            )
            .into());
        }
    }
    let mut temporary = tempfile::NamedTempFile::new_in(parent)?;
    temporary.write_all(value)?;
    temporary
        .as_file()
        .set_permissions(fs::Permissions::from_mode(mode))?;
    temporary.as_file().sync_all()?;
    temporary.persist(path)?;
    fs::File::open(parent)?.sync_all()?;
    Ok(())
}
/// The GPU choice in a cell specification; none means auto.
fn chosen_gpu(spec: Option<&Value>) -> Result<GpuChoice> {
    Ok(match spec.and_then(|s| s.get("gpu")) {
        Some(value) => serde_json::from_value(value.clone())?,
        None => GpuChoice::Auto,
    })
}
/// The rendering `choice` names among the GPUs `sys` lists.
fn graphics(sys: &Path, choice: &GpuChoice) -> Result<Graphics> {
    Graphics::resolve(choice, &HostGpu::list(sys)?).map_err(|error| {
        format!("Droidloom needs an AMD, Intel, NVIDIA, Qualcomm Adreno or Arm Mali GPU: {error}. Configuration was not changed.").into()
    })
}
/// What the GPU server reads: the forwarded GPU, if any.
fn environment(graphics: &Graphics) -> String {
    let mut text = format!("DROIDLOOM_RENDER_NODE={}\n", graphics.render_node);
    if let Some(pci) = graphics.forwarded() {
        text.push_str(&format!("DROIDLOOM_GPU={pci}\n"));
    }
    text
}
/// Whether Android has never booted on the storage in `data`.
fn fresh_storage(data: &Path) -> bool {
    fs::read_dir(data.join("data")).map_or(true, |mut entries| entries.next().is_none())
}
/// Which add-on `spec` selects, if any.
fn configured_addon(spec: &Value) -> Option<Variant> {
    spec.get("gapps_dir")
        .and_then(Value::as_str)
        .map(|dir| droidloom_supervisor::gapps::variant_of_dir(Path::new(dir)))
}
/// Service add-ons (Google apps or microG) start with Android's storage and can
/// neither join nor switch nor leave it later: on storage where Android never
/// started the installed add-on decides; on storage initialized with an add-on
/// that variant stays selected; on bare AOSP storage this is `None` and the
/// choice stays.
fn wanted_addon(addons: &Addons, data: &Path) -> Result<Option<Option<Variant>>> {
    if fresh_storage(data) {
        Ok(Some(addons.installed()?))
    } else if let Some(variant) = droidloom_supervisor::gapps::storage_variant(data) {
        Ok(Some(Some(variant)))
    } else {
        Ok(None)
    }
}
/// Update `spec`'s service add-on selection for `data` and return any mismatch
/// notice for the caller to print.
fn apply_addon(spec: &mut Value, addons: &Addons, data: &Path) -> Result<Option<String>> {
    let installed = addons.installed()?;
    match wanted_addon(addons, data)? {
        Some(Some(variant)) => {
            if configured_addon(spec) != Some(variant) {
                spec["gapps_dir"] = json!(variant.package_directory());
            }
        }
        Some(None) => {
            if let Some(spec) = spec.as_object_mut() {
                spec.remove("gapps_dir");
            }
        }
        None => {}
    }
    let notice = match (configured_addon(spec), installed) {
        (None, Some(installed)) => Some(format!(
            "{} is installed but not active: Android already started on {} without it, and it needs new storage. To start over with {}: droidloomctl reset-data (the current storage is kept beside it)",
            installed.label(),
            data.display(),
            installed.label(),
        )),
        (Some(configured), None) => Some(format!(
            "{} is not installed, but Android started on {} with it and cannot start without it. Install {} again, or start over without it: droidloomctl reset-data (the current storage is kept beside it)",
            configured.label(),
            data.display(),
            configured.package_name(),
        )),
        (Some(configured), Some(installed)) if configured != installed => Some(format!(
            "{} is installed, but Android started on {} with {}. Switching requires new storage: run droidloomctl reset-data to start over with {} (the current storage is kept beside it), or install {} again",
            installed.label(),
            data.display(),
            configured.label(),
            installed.label(),
            configured.package_name(),
        )),
        _ => None,
    };
    Ok(notice)
}
/// Setup has work to do before a start: storage is missing, or the storage
/// wants a different service add-on than the spec holds.
fn storage_needs_setup(spec: &Value, addons: &Addons, data: &Path) -> Result<bool> {
    if droidloom_supervisor::host_storage::DIRECTORIES
        .iter()
        .any(|name| !data.join(name).is_dir())
    {
        return Ok(true);
    }
    Ok(wanted_addon(addons, data)?.is_some_and(|wanted| wanted != configured_addon(spec)))
}
fn configuration(
    mut recipe: Value,
    previous: Option<&Value>,
    uid: u32,
    choice: &GpuChoice,
    graphics: &Graphics,
) -> Result<Value> {
    if uid == 0 {
        return Err("desktop UID must be nonzero".into());
    }
    recipe["host_uid"] = json!(uid);
    if !choice.is_auto() {
        recipe["gpu"] = json!(choice);
    }
    recipe["render_node"] = json!(graphics.render_node);
    recipe["graphics_backend"] = json!(graphics.backend);
    recipe["data_dir"] = json!(format!("/var/lib/droidloom/users/{uid}/data"));
    recipe["runtime_dir"] = json!(format!("/run/droidloom/cells/u{uid}"));
    recipe["denial_socket"] = json!(format!("/run/user/{uid}/droidloom/native-bridge.sock"));
    if let Some(previous) = previous {
        if previous["host_uid"].as_u64() != Some(u64::from(uid)) {
            return Err("this Droidloom installation belongs to another desktop user; existing data and configuration were preserved".into());
        }
        for key in [
            "data_dir",
            "gapps_dir",
            "shared_storage_directories",
            "share_user_folders",
            "isolated_root",
            "host_contacts",
            "subordinate_uids",
            "subordinate_gids",
        ] {
            if let Some(value) = previous.get(key) {
                recipe[key] = value.clone();
            }
        }
    }
    let data = Path::new(
        recipe["data_dir"]
            .as_str()
            .ok_or("missing Android data path")?,
    );
    if !data.starts_with("/var/lib/droidloom")
        || data.components().any(|c| matches!(c, Component::ParentDir))
    {
        return Err("Android data must remain below /var/lib/droidloom".into());
    }
    let spec: droidloom_supervisor::CellSpec = serde_json::from_value(recipe.clone())?;
    spec.validate()?;
    Ok(recipe)
}
/// Whether the configuration renders as `wanted`.
fn is_current(spec: &Value, wanted: &Graphics) -> bool {
    fs::read_to_string(ENVIRONMENT).ok().as_deref() == Some(environment(wanted).as_str())
        && spec["render_node"] == json!(wanted.render_node)
        && spec["graphics_backend"] == json!(wanted.backend)
}
/// The first start makes Droidloom start with the session from then on: the
/// link Settings' Android switch sets. Done once, so turning it off lasts.
fn start_at_login(home: &Path) -> Result<()> {
    let folder = |variable: &str, default: &str| {
        std::env::var_os(variable).map(PathBuf::from).filter(|p| p.is_absolute()).unwrap_or_else(|| home.join(default))
    };
    let done = folder("XDG_STATE_HOME", ".local/state").join("droidloom/starts-at-login");
    let Some(unit) = USER_UNITS.into_iter().find(|unit| Path::new(unit).exists()) else {
        return Ok(());
    };
    if done.exists() {
        return Ok(());
    }
    let wants = folder("XDG_CONFIG_HOME", ".config").join("systemd/user/graphical-session.target.wants");
    fs::create_dir_all(&wants)?;
    match std::os::unix::fs::symlink(unit, wants.join("droidloom.service")) {
        Ok(()) => eprintln!("Droidloom now starts with your session. To turn that off: systemctl --user disable droidloom.service"),
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error.into()),
    }
    fs::create_dir_all(done.parent().ok_or("state folder has no parent")?)?;
    fs::write(done, "")?;
    Ok(())
}
/// Render nodes can trade numbers between boots when there are several GPUs.
/// rpm-ostree and NixOS change the package without running `after_install`,
/// nor the Google apps add-on's: setup also runs when the add-on is there for
/// storage it can still join, and when setup never finished (no state).
fn before_start() -> Result<()> {
    require_root()?;
    let sys = Path::new("/sys/class/drm");
    let Some(spec) = optional_json(Path::new(SPEC))? else {
        return Ok(());
    };
    let version = read_json(Path::new(VERSION))?;
    let updated =
        optional_json(Path::new(STATE))?.is_none_or(|state| state["version"] != version);
    let addons = Addons::system();
    let storage = match spec["data_dir"].as_str() {
        Some(data) => storage_needs_setup(&spec, &addons, Path::new(data))?,
        None => false,
    };
    if !updated
        && !storage
        && (HostGpu::list(sys)?.len() < 2
            || is_current(&spec, &graphics(sys, &chosen_gpu(Some(&spec))?)?))
    {
        return Ok(());
    }
    setup(owner(&spec)?, Choices::default(), None, None, true)
}
fn prepare() -> Result<()> {
    let uid = unsafe { libc::getuid() };
    let account = user(uid)?;
    if unsafe { libc::geteuid() } == 0 {
        return Err("run droidloomctl start as your desktop user, without sudo".into());
    }
    let previous = optional_json(Path::new(SPEC))?;
    if previous
        .as_ref()
        .is_some_and(|s| s["host_uid"].as_u64() != Some(u64::from(uid)))
    {
        return Err("Droidloom is configured for a different desktop user".into());
    }
    let version = read_json(Path::new(VERSION))?;
    let state: Option<SetupState> = optional_json(Path::new(STATE))?
        .map(serde_json::from_value)
        .transpose()?;
    let wanted = graphics(Path::new("/sys/class/drm"), &chosen_gpu(previous.as_ref())?)?;
    let configured = fs::read_to_string(ENVIRONMENT).ok();
    let current = previous.as_ref().is_some_and(|spec| is_current(spec, &wanted));
    if state
        .as_ref()
        .is_some_and(|s| s.uid == uid && s.version == version)
        && current
    {
        // Polkit's rules directory is intentionally not traversable by an
        // ordinary user. The root-owned state is published after the rule.
        eprintln!("Droidloom graphics: {wanted}.");
        return start_at_login(&account.home);
    }
    if previous.is_some() && configured.is_some() && !current {
        eprintln!("The host's GPUs changed since Droidloom was set up. Now: {wanted}.");
    }
    let data_home = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .unwrap_or_else(|| account.home.join(".local/share"));
    let state_home = std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .unwrap_or_else(|| account.home.join(".local/state"));
    let data = previous
        .as_ref()
        .and_then(|s| s["data_dir"].as_str())
        .map(str::to_owned)
        .unwrap_or_else(|| format!("/var/lib/droidloom/users/{uid}/data"));
    eprintln!(
        "Administrator authentication is needed to configure Droidloom for {} (UID {uid}).",
        account.name
    );
    eprintln!(
        "The installed helper will write {SPEC}, {ENVIRONMENT}, {STATE}, and {RULE}. These files are administrator-owned."
    );
    eprintln!(
        "It will create missing Android data and metadata directories in {data}, use host filesystem capacity directly, and preserve existing Android data. Legacy images require explicit offline migration. It authorizes only start/stop of droidloomd.service for this user."
    );
    eprintln!(
        "That system service needs root to create Android namespaces, mount the image files, and configure Droidloom's network connection."
    );
    run_as_administrator(Command::new("pkexec")
        .arg(HELPER)
        .args(["setup", "--uid"])
        .arg(uid.to_string())
        .arg("--data-home")
        .arg(data_home)
        .arg("--state-home")
        .arg(state_home))?;
    start_at_login(&account.home)
}
/// Through pkexec or sudo, the authenticated caller must be `uid`.
fn check_invoker(uid: u32) -> Result<()> {
    if let Ok(invoker) = std::env::var("PKEXEC_UID").or_else(|_| std::env::var("SUDO_UID")) {
        if invoker.parse::<u32>()? != uid {
            return Err("setup owner differs from the authenticated caller".into());
        }
    }
    Ok(())
}
fn setup(
    uid: u32,
    choices: Choices,
    data_home: Option<PathBuf>,
    state_home: Option<PathBuf>,
    hook: bool,
) -> Result<()> {
    require_root()?;
    if !hook {
        check_invoker(uid)?;
    }
    let account = user(uid)?;
    root_directory(Path::new(BASE), 0o755)?;
    let lock = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(Path::new(BASE).join("setup.lock"))?;
    if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX) } != 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    let previous = optional_json(Path::new(SPEC))?;
    let choice = match choices.gpu {
        Some(choice) => choice,
        None => chosen_gpu(previous.as_ref())?,
    };
    let graphics = graphics(Path::new("/sys/class/drm"), &choice)?;
    let mut spec = configuration(
        read_json(Path::new(RECIPE))?,
        previous.as_ref(),
        uid,
        &choice,
        &graphics,
    )?;
    let data = PathBuf::from(spec["data_dir"].as_str().unwrap());
    if let Some(notice) = apply_addon(&mut spec, &Addons::system(), &data)? {
        println!("{notice}");
    }
    let data = data.as_path();
    root_directory(data, 0o700)?;
    droidloom_supervisor::host_storage::prepare(data)?;
    if let Some(isolation) = choices.isolation {
        if isolation == Switch::On {
            droidloom_supervisor::isolated_root::check_host(data)?;
        }
        turn(&mut spec, ISOLATED_ROOT, isolation);
    }
    if let Some(contacts) = choices.contacts {
        turn(&mut spec, HOST_CONTACTS, contacts);
    }
    let old_state: Option<SetupState> = optional_json(Path::new(STATE))?
        .map(serde_json::from_value)
        .transpose()?;
    let state = SetupState {
        uid,
        version: read_json(Path::new(VERSION))?,
        data_home: data_home
            .or_else(|| old_state.as_ref().map(|s| s.data_home.clone()))
            .unwrap_or_else(|| account.home.join(".local/share")),
        state_home: state_home
            .or_else(|| old_state.as_ref().map(|s| s.state_home.clone()))
            .unwrap_or_else(|| account.home.join(".local/state")),
    };
    if !state.data_home.is_absolute() || !state.state_home.is_absolute() {
        return Err("XDG paths must be absolute".into());
    }
    let username = serde_json::to_string(&account.name)?;
    let rule = format!(
        "// Generated for Droidloom's configured desktop user.\npolkit.addRule(function(action, subject) {{\n  if (action.id === \"org.freedesktop.systemd1.manage-units\" && subject.user === {username} && action.lookup(\"unit\") === \"droidloomd.service\" && (action.lookup(\"verb\") === \"start\" || action.lookup(\"verb\") === \"stop\")) return polkit.Result.YES;\n}});\n"
    );
    atomic_write(Path::new(SPEC), &serde_json::to_vec_pretty(&spec)?, 0o644)?;
    atomic_write(Path::new(ENVIRONMENT), environment(&graphics).as_bytes(), 0o644)?;
    atomic_write(Path::new(RULE), rule.as_bytes(), 0o644)?;
    atomic_write(Path::new(STATE), &serde_json::to_vec_pretty(&state)?, 0o644)?;
    println!("Droidloom is configured for {}.", account.name);
    println!("Droidloom graphics (GPU choice {choice}): {graphics}.");
    Ok(())
}
/// List the GPUs, or set the choice through setup.
fn gpu(choice: Option<GpuChoice>) -> Result<()> {
    let sys = Path::new("/sys/class/drm");
    let spec = optional_json(Path::new(SPEC))?;
    let current = chosen_gpu(spec.as_ref())?;
    let Some(choice) = choice else {
        for gpu in HostGpu::list(sys)? {
            println!("{gpu}");
        }
        match graphics(sys, &current) {
            Ok(graphics) => println!("GPU choice {current}: {graphics}."),
            Err(error) => println!("GPU choice {current}: {error}"),
        }
        println!("Choose with: droidloomctl gpu auto|amd|intel|nvidia|qualcomm|mali|PCI-ADDRESS");
        return Ok(());
    };
    let graphics = graphics(sys, &choice)?;
    let uid = unsafe { libc::getuid() };
    if spec.as_ref().is_some_and(|s| s["host_uid"].as_u64() != Some(u64::from(uid))) {
        return Err("Droidloom is configured for a different desktop user".into());
    }
    eprintln!("GPU choice {choice}: {graphics}.");
    eprintln!("Administrator authentication is needed to write {SPEC} and {ENVIRONMENT}.");
    run_as_administrator(Command::new("pkexec")
        .arg(HELPER)
        .args(["setup", "--uid"])
        .arg(uid.to_string())
        .arg("--gpu")
        .arg(choice.to_string()))?;
    println!("Restart Droidloom to use it: droidloomctl restart");
    Ok(())
}
/// A root of Android's own.
const ISOLATED_ROOT: &str = "isolated_root";
/// The host's contacts in Android.
const HOST_CONTACTS: &str = "host_contacts";
/// Whether the specification asks for `choice`.
fn asks_for(spec: &Value, choice: &str) -> Switch {
    if spec[choice] == json!(true) { Switch::On } else { Switch::Off }
}
fn turn(spec: &mut Value, choice: &str, switch: Switch) {
    if let Some(spec) = spec.as_object_mut() {
        match switch {
            Switch::On => spec.insert(choice.into(), json!(true)),
            Switch::Off => spec.remove(choice),
        };
    }
}
/// Whether the last Android that started had a root of its own.
fn last_isolation() -> Switch {
    if AndroidIds::of_cell() == AndroidIds::ISOLATED { Switch::On } else { Switch::Off }
}
/// Show the isolation, or set it through setup.
fn isolation(choice: Option<Switch>, json: bool) -> Result<()> {
    let spec = optional_json(Path::new(SPEC))?
        .ok_or("Droidloom is not set up yet; droidloomctl start does that")?;
    let current = asks_for(&spec, ISOLATED_ROOT);
    let pending = current != last_isolation();
    if json {
        println!("{}", json!({ "isolated": current == Switch::On, "pending": pending }));
        return Ok(());
    }
    let state = match current {
        Switch::On => "Isolation is on: Android's root is an ordinary user of this device",
        Switch::Off => "Isolation is off",
    };
    let Some(choice) = choice else {
        println!("{state}{}.", if pending { ", from Android's next start" } else { "" });
        println!("Choose with: droidloomctl isolation on|off");
        return Ok(());
    };
    if choice == current {
        println!("{state} already.");
        return Ok(());
    }
    eprintln!("Administrator authentication is needed to write {SPEC}. Android's apps and data stay as they are.");
    choose(&spec, "--isolation", choice)
}
/// Write a choice to the specification, through setup.
fn choose(spec: &Value, option: &str, choice: Switch) -> Result<()> {
    let uid = unsafe { libc::getuid() };
    if owner(spec)? != uid {
        return Err("Droidloom is configured for a different desktop user".into());
    }
    run_as_administrator(Command::new("pkexec")
        .arg(HELPER)
        .args(["setup", "--uid"])
        .arg(uid.to_string())
        .args([option, if choice == Switch::On { "on" } else { "off" }]))?;
    println!("Restart Droidloom to use it: droidloomctl restart");
    Ok(())
}
/// Show whose contacts Android has, or set it through setup.
fn contacts(choice: Option<Switch>, json: bool) -> Result<()> {
    let spec = optional_json(Path::new(SPEC))?
        .ok_or("Droidloom is not set up yet; droidloomctl start does that")?;
    let current = asks_for(&spec, HOST_CONTACTS);
    if json {
        println!("{}", json!({ "host_contacts": current == Switch::On }));
        return Ok(());
    }
    let state = match current {
        Switch::On => "Android apps use the contacts of this device",
        Switch::Off => "Android has contacts of its own",
    };
    let Some(choice) = choice else {
        println!("{state}.");
        println!("Choose with: droidloomctl contacts on|off");
        return Ok(());
    };
    if choice == current {
        println!("{state} already.");
        return Ok(());
    }
    if choice == Switch::On {
        eprintln!("Android apps allowed to read contacts will see the ones of this device, except those marked private. Android's own contacts are kept, and come back with droidloomctl contacts off.");
    }
    eprintln!("Administrator authentication is needed to write {SPEC}.");
    choose(&spec, "--contacts", choice)
}
/// Explain the reset, then do it through pkexec as the caller.
fn reset_data() -> Result<()> {
    let uid = unsafe { libc::getuid() };
    if unsafe { libc::geteuid() } == 0 {
        return Err("run droidloomctl reset-data as your desktop user, without sudo".into());
    }
    let spec = optional_json(Path::new(SPEC))?
        .ok_or("Droidloom is not set up yet; droidloomctl start sets it up on new storage")?;
    if owner(&spec)? != uid {
        return Err("Droidloom is configured for a different desktop user".into());
    }
    let data = spec["data_dir"].as_str().ok_or("missing Android data path")?;
    eprintln!(
        "Droidloom stops, and Android starts over on new, empty storage. The current storage is not deleted: it is renamed beside {data}."
    );
    match Addons::system().installed()? {
        Some(variant) => {
            eprintln!(
                "The new storage starts with {}, because {} is installed.",
                variant.label(),
                variant.package_name(),
            );
        }
        None => {
            eprintln!(
                "The new storage starts without Google apps or microG, because neither droidloom-gapps nor droidloom-microg is installed."
            );
        }
    }
    eprintln!("Administrator authentication is needed to move Android's storage.");
    run_as_administrator(
        Command::new("pkexec")
            .arg(HELPER)
            .args(["reset-storage", "--uid"])
            .arg(uid.to_string()),
    )
}
/// Stop Droidloom, rename its storage aside and set up new storage, where
/// Google apps follow the add-on's presence.
fn reset_storage(uid: u32) -> Result<()> {
    require_root()?;
    check_invoker(uid)?;
    let spec = optional_json(Path::new(SPEC))?.ok_or("Droidloom is not set up yet")?;
    if owner(&spec)? != uid {
        return Err("Droidloom is configured for a different desktop user".into());
    }
    let data = Path::new(spec["data_dir"].as_str().ok_or("missing Android data path")?);
    if !data.starts_with("/var/lib/droidloom")
        || data.components().any(|c| matches!(c, Component::ParentDir))
    {
        return Err("Android data must remain below /var/lib/droidloom".into());
    }
    stop_runtime(Some(&spec))?;
    let previous = droidloom_supervisor::storage_backup::set_aside(data, "before-reset")?;
    setup(uid, Choices::default(), None, None, true)?;
    match previous {
        Some(previous) => println!(
            "Android starts on new storage. The previous storage is kept at {0} and still takes its space; once nothing in it is needed, delete it with: sudo rm -r {0}",
            previous.display()
        ),
        None => println!("Android starts on new storage."),
    }
    Ok(())
}
fn user_command(uid: u32, executable: &str) -> Result<Command> {
    let account = user(uid)?;
    let mut command = Command::new("runuser");
    command
        .args(["-u", &account.name, "--", "env"])
        .arg(format!("XDG_RUNTIME_DIR=/run/user/{uid}"))
        .arg(format!(
            "DBUS_SESSION_BUS_ADDRESS=unix:path=/run/user/{uid}/bus"
        ))
        .arg(executable);
    Ok(command)
}
fn stop_runtime(spec: Option<&Value>) -> Result<()> {
    if !Path::new("/run/systemd/system").exists() {
        return Ok(());
    }
    if let Some(uid) = spec
        .and_then(|s| s["host_uid"].as_u64())
        .and_then(|v| u32::try_from(v).ok())
    {
        if Path::new(&format!("/run/user/{uid}/bus")).exists() {
            run(user_command(uid, "systemctl")?.args([
                "--user",
                "stop",
                "droidloom.service",
                "droidloom-applications.service",
            ]))?;
        }
    }
    run(Command::new("systemctl").args(["stop", "droidloomd.service"]))?;
    let result = Command::new("systemctl")
        .args([
            "show",
            "--property=ActiveState",
            "--value",
            "droidloomd.service",
        ])
        .output()?;
    let state = String::from_utf8(result.stdout)?;
    if !result.status.success() || !matches!(state.trim(), "inactive" | "failed") {
        return Err("Droidloom has not stopped; refusing to replace mounted Android images".into());
    }
    Ok(())
}
fn before(remove: bool) -> Result<()> {
    require_root()?;
    let spec = optional_json(Path::new(SPEC))?;
    stop_runtime(spec.as_ref())?;
    if remove {
        if let Some(value) = optional_json(Path::new(STATE))? {
            let state: SetupState = serde_json::from_value(value)?;
            let account = user(state.uid)?;
            run(Command::new("runuser")
                .args(["-u", &account.name, "--", "env"])
                .arg(format!("XDG_DATA_HOME={}", state.data_home.display()))
                .arg(format!("XDG_STATE_HOME={}", state.state_home.display()))
                .args(["/usr/bin/droidloom-applications", "--remove-managed"]))?;
        }
        for path in [RULE, ENVIRONMENT, STATE] {
            match fs::remove_file(path) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e.into()),
            }
        }
        println!(
            "Droidloom stopped. Android application data and personal configuration were retained."
        );
    }
    Ok(())
}
fn owner(spec: &Value) -> Result<u32> {
    Ok(u32::try_from(
        spec["host_uid"]
            .as_u64()
            .ok_or("invalid existing desktop owner")?,
    )?)
}
fn after_install() -> Result<()> {
    require_root()?;
    if let Some(spec) = optional_json(Path::new(SPEC))? {
        setup(owner(&spec)?, Choices::default(), None, None, true)?;
    }
    println!("Droidloom is installed and stopped. Run droidloomctl start as your desktop user.");
    println!(
        "First start may request administrator authentication to create /etc/droidloom configuration, the service authorization rule, and Android data files under /var/lib/droidloom. Builds and subsequent starts do not need sudo."
    );
    Ok(())
}
fn execute() -> Result<()> {
    match Cli::parse().action {
        Action::Prepare => prepare(),
        Action::Gpu { choice } => gpu(choice),
        Action::Isolation { choice, json } => isolation(choice, json),
        Action::Contacts { choice, json } => contacts(choice, json),
        Action::ResetData => reset_data(),
        Action::ResetStorage { uid } => reset_storage(uid),
        Action::Setup {
            uid,
            choices,
            data_home,
            state_home,
        } => setup(uid, choices, data_home, state_home, false),
        Action::BeforeUpgrade => before(false),
        Action::BeforeRemove => before(true),
        Action::AfterInstall => after_install(),
        Action::BeforeStart => before_start(),
    }
}
fn main() {
    // SAFETY: no other thread exists yet.
    unsafe { std::env::set_var("PATH", PATH) };
    if let Err(error) = execute() {
        eprintln!("Droidloom package setup failed: {error}");
        std::process::exit(error.downcast_ref::<NotAllowed>().map_or(1, |refused| refused.0));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn recipe() -> Value {
        let mut recipe: Value = serde_json::from_str(include_str!(
            "../../../packaging/cell-spec-x86_64-u1000.json"
        ))
        .unwrap();
        recipe["image_dir"] = json!("/usr/lib/droidloom/images");
        recipe["vendor_image"] = json!("/usr/lib/droidloom/images/images/vendor.raw.img");
        recipe["shared_storage_directories"] = json!([]);
        recipe
    }
    fn drm(node: u32) -> Graphics {
        let gpu = HostGpu { render_node: format!("/dev/dri/renderD{node}"), device: "0000:0a:00.0".into(), driver: "amdgpu".into() };
        Graphics::resolve(&GpuChoice::Auto, &[gpu]).unwrap()
    }
    #[test]
    fn setup_uses_target_user_and_retains_personal_state_during_upgrade() {
        let mut previous = configuration(recipe(), None, 1234, &GpuChoice::Auto, &drm(129)).unwrap();
        assert_eq!(
            previous["denial_socket"],
            "/run/user/1234/droidloom/native-bridge.sock"
        );
        assert_eq!(previous["runtime_dir"], "/run/droidloom/cells/u1234");
        assert_eq!(previous["data_dir"], "/var/lib/droidloom/users/1234/data");
        previous["data_dir"] = json!("/var/lib/droidloom/preserved-data");
        previous["gapps_dir"] = json!("/usr/lib/droidloom/addons/gapps");
        previous["android_file_overrides"] = json!([]);
        previous["share_user_folders"] = json!(false);
        assert_eq!(previous.get("isolated_root"), None);
        previous["isolated_root"] = json!(true);
        previous["host_contacts"] = json!(true);
        let updated =
            configuration(recipe(), Some(&previous), 1234, &GpuChoice::Auto, &drm(128)).unwrap();
        assert_eq!(updated["data_dir"], previous["data_dir"]);
        assert_eq!(updated["gapps_dir"], previous["gapps_dir"]);
        // Turned off, home folders stay out of Android through updates (#178).
        assert_eq!(updated["share_user_folders"], json!(false));
        assert_eq!(updated["isolated_root"], json!(true));
        assert_eq!(updated["host_contacts"], json!(true));
        assert!(
            !updated["android_file_overrides"]
                .as_array()
                .unwrap()
                .is_empty()
        );
        assert!(configuration(recipe(), Some(&previous), 1000, &GpuChoice::Auto, &drm(128)).is_err());
    }
    #[test]
    fn addons_follow_package_on_fresh_storage_and_marker_on_migrated_storage() {
        let root = tempfile::tempdir().unwrap();
        let addons = Addons {
            gapps: root.path().join("gapps"),
            microg: root.path().join("microg"),
        };
        let data = root.path().join("storage");
        assert_eq!(wanted_addon(&addons, &data).unwrap(), Some(None));
        fs::create_dir(&addons.gapps).unwrap();
        assert_eq!(
            wanted_addon(&addons, &data).unwrap(),
            Some(Some(Variant::Gapps))
        );
        fs::create_dir_all(data.join("data")).unwrap();
        assert_eq!(
            wanted_addon(&addons, &data).unwrap(),
            Some(Some(Variant::Gapps))
        );
        fs::remove_dir(&addons.gapps).unwrap();
        fs::create_dir(&addons.microg).unwrap();
        assert_eq!(
            wanted_addon(&addons, &data).unwrap(),
            Some(Some(Variant::Microg))
        );
        // Both add-ons at once is rejected.
        fs::create_dir(&addons.gapps).unwrap();
        assert!(wanted_addon(&addons, &data).is_err());
        fs::remove_dir(&addons.microg).unwrap();

        // Non-addon existing storage never enables an add-on.
        fs::create_dir(data.join("data/system")).unwrap();
        assert_eq!(wanted_addon(&addons, &data).unwrap(), None);
        // Non-regular marker files are ignored.
        let marker = data.join("data").join(droidloom_supervisor::gapps::STATE);
        fs::create_dir(&marker).unwrap();
        assert_eq!(wanted_addon(&addons, &data).unwrap(), None);
        fs::remove_dir(&marker).unwrap();
        let target = root.path().join("target.json");
        fs::write(&target, "{}").unwrap();
        std::os::unix::fs::symlink(&target, &marker).unwrap();
        assert_eq!(wanted_addon(&addons, &data).unwrap(), None);
        fs::remove_file(&marker).unwrap();
        // Regular legacy marker file keeps GApps selected whether or not the add-on is present.
        fs::write(&marker, "{}").unwrap();
        assert_eq!(
            wanted_addon(&addons, &data).unwrap(),
            Some(Some(Variant::Gapps))
        );
        fs::remove_dir(&addons.gapps).unwrap();
        assert_eq!(
            wanted_addon(&addons, &data).unwrap(),
            Some(Some(Variant::Gapps))
        );
        // Regular microG marker file keeps microG selected.
        fs::write(
            &marker,
            r#"{"schema_version":1,"variant":"microg","manifest":{"size":1,"sha256":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"},"signers":{}}"#,
        )
        .unwrap();
        assert_eq!(
            wanted_addon(&addons, &data).unwrap(),
            Some(Some(Variant::Microg))
        );
        // A symlinked data/data directory is not trusted as add-on storage.
        let linked = root.path().join("linked");
        fs::create_dir(&linked).unwrap();
        std::os::unix::fs::symlink(data.join("data"), linked.join("data")).unwrap();
        assert_eq!(wanted_addon(&addons, &linked).unwrap(), None);
    }
    #[test]
    fn start_sets_up_missing_storage_and_a_changed_addon_choice() {
        let root = tempfile::tempdir().unwrap();
        let addons = Addons {
            gapps: root.path().join("gapps"),
            microg: root.path().join("microg"),
        };
        let data = root.path().join("storage");
        let with_gapps = json!({"gapps_dir": GAPPS});
        let with_microg = json!({"gapps_dir": MICROG});
        let without = json!({});
        // Storage removed by hand: setup makes it again.
        assert!(storage_needs_setup(&without, &addons, &data).unwrap());
        fs::create_dir_all(data.join("data")).unwrap();
        fs::create_dir_all(data.join("metadata")).unwrap();
        assert!(!storage_needs_setup(&without, &addons, &data).unwrap());
        // Fresh storage follows whichever add-on is installed.
        assert!(storage_needs_setup(&with_gapps, &addons, &data).unwrap());
        fs::create_dir(&addons.gapps).unwrap();
        assert!(storage_needs_setup(&without, &addons, &data).unwrap());
        assert!(!storage_needs_setup(&with_gapps, &addons, &data).unwrap());
        assert!(storage_needs_setup(&with_microg, &addons, &data).unwrap());
        fs::remove_dir(&addons.gapps).unwrap();
        fs::create_dir(&addons.microg).unwrap();
        assert!(storage_needs_setup(&without, &addons, &data).unwrap());
        assert!(storage_needs_setup(&with_gapps, &addons, &data).unwrap());
        assert!(!storage_needs_setup(&with_microg, &addons, &data).unwrap());
        // Once Android started without an add-on, the choice stays.
        fs::create_dir(data.join("data/system")).unwrap();
        assert!(!storage_needs_setup(&without, &addons, &data).unwrap());
        fs::remove_dir(&addons.microg).unwrap();
        assert!(!storage_needs_setup(&with_gapps, &addons, &data).unwrap());
        // Migrated GApps storage catches a missing gapps_dir, with or without the add-on.
        fs::write(data.join("data").join(droidloom_supervisor::gapps::STATE), "{}").unwrap();
        assert!(storage_needs_setup(&without, &addons, &data).unwrap());
        assert!(!storage_needs_setup(&with_gapps, &addons, &data).unwrap());
        fs::create_dir(&addons.gapps).unwrap();
        assert!(storage_needs_setup(&without, &addons, &data).unwrap());
        assert!(!storage_needs_setup(&with_gapps, &addons, &data).unwrap());
    }
    #[test]
    fn apply_addon_handles_fresh_migrated_switching_and_bare_storage() {
        let root = tempfile::tempdir().unwrap();
        let addons = Addons {
            gapps: root.path().join("gapps"),
            microg: root.path().join("microg"),
        };
        let data = root.path().join("storage");
        fs::create_dir_all(data.join("data")).unwrap();

        // Fresh storage follows whichever add-on is installed without warnings.
        let mut spec = json!({});
        assert_eq!(apply_addon(&mut spec, &addons, &data).unwrap(), None);
        assert!(spec.get("gapps_dir").is_none());

        fs::create_dir(&addons.gapps).unwrap();
        assert_eq!(apply_addon(&mut spec, &addons, &data).unwrap(), None);
        assert_eq!(spec["gapps_dir"], GAPPS);

        fs::remove_dir(&addons.gapps).unwrap();
        fs::create_dir(&addons.microg).unwrap();
        assert_eq!(apply_addon(&mut spec, &addons, &data).unwrap(), None);
        assert_eq!(spec["gapps_dir"], MICROG);

        fs::remove_dir(&addons.microg).unwrap();
        assert_eq!(apply_addon(&mut spec, &addons, &data).unwrap(), None);
        assert!(spec.get("gapps_dir").is_none());

        // Non-addon existing storage never enables microG and warns when installed.
        fs::create_dir(data.join("data/system")).unwrap();
        assert_eq!(apply_addon(&mut spec, &addons, &data).unwrap(), None);
        assert!(spec.get("gapps_dir").is_none());

        fs::create_dir(&addons.microg).unwrap();
        let notice = apply_addon(&mut spec, &addons, &data).unwrap().unwrap();
        assert!(notice.contains("microG"));
        assert!(notice.contains("droidloomctl reset-data"));
        assert!(spec.get("gapps_dir").is_none());

        // Existing GApps storage warns clearly when switched to droidloom-microg.
        let mut existing_gapps = json!({"gapps_dir": GAPPS});
        let notice = apply_addon(&mut existing_gapps, &addons, &data).unwrap().unwrap();
        assert!(notice.contains("microG"));
        assert!(notice.contains("Google apps"));
        assert!(notice.contains("droidloomctl reset-data"));
        assert!(notice.contains("droidloom-gapps"));
        assert_eq!(existing_gapps["gapps_dir"], GAPPS);

        // Existing GApps spec warns when neither add-on is installed.
        fs::remove_dir(&addons.microg).unwrap();
        let notice = apply_addon(&mut existing_gapps, &addons, &data).unwrap().unwrap();
        assert!(notice.contains("not installed"));
        assert!(notice.contains("droidloom-gapps"));
        assert!(notice.contains("droidloomctl reset-data"));
        assert_eq!(existing_gapps["gapps_dir"], GAPPS);

        // Migrated GApps storage with add-on installed enables gapps_dir cleanly.
        fs::write(data.join("data").join(droidloom_supervisor::gapps::STATE), "{}").unwrap();
        fs::create_dir(&addons.gapps).unwrap();
        let mut migrated = json!({});
        assert_eq!(apply_addon(&mut migrated, &addons, &data).unwrap(), None);
        assert_eq!(migrated["gapps_dir"], GAPPS);

        let mut null_gapps = json!({"gapps_dir": null});
        assert_eq!(apply_addon(&mut null_gapps, &addons, &data).unwrap(), None);
        assert_eq!(null_gapps["gapps_dir"], GAPPS);

        // Migrated microG storage enables MICROG cleanly and warns if removed.
        fs::remove_dir(&addons.gapps).unwrap();
        fs::create_dir(&addons.microg).unwrap();
        fs::write(
            data.join("data").join(droidloom_supervisor::gapps::STATE),
            r#"{"schema_version":1,"variant":"microg","manifest":{"size":1,"sha256":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"},"signers":{}}"#,
        )
        .unwrap();
        let mut migrated_microg = json!({});
        assert_eq!(apply_addon(&mut migrated_microg, &addons, &data).unwrap(), None);
        assert_eq!(migrated_microg["gapps_dir"], MICROG);

        fs::remove_dir(&addons.microg).unwrap();
        let notice = apply_addon(&mut migrated_microg, &addons, &data).unwrap().unwrap();
        assert!(notice.contains("microG"));
        assert!(notice.contains("droidloom-microg"));
        assert!(notice.contains("droidloomctl reset-data"));
        assert_eq!(migrated_microg["gapps_dir"], MICROG);
    }
    #[test]
    fn gpu_choice_reaches_the_spec_and_the_server() {
        let sys = tempfile::tempdir().unwrap();
        let node = |name: &str, pci: &str, driver: &str| {
            let device = sys.path().join("devices").join(pci);
            fs::create_dir_all(&device).unwrap();
            fs::create_dir_all(sys.path().join("drivers").join(driver)).unwrap();
            std::os::unix::fs::symlink(sys.path().join("drivers").join(driver), device.join("driver")).unwrap();
            fs::create_dir_all(sys.path().join(name)).unwrap();
            std::os::unix::fs::symlink(&device, sys.path().join(name).join("device")).unwrap();
        };
        assert!(graphics(sys.path(), &GpuChoice::Auto).is_err());
        node("renderD128", "0000:04:00.0", "nvidia");
        node("renderD129", "0000:0a:00.0", "amdgpu");
        let auto = graphics(sys.path(), &GpuChoice::Auto).unwrap();
        assert!(environment(&auto).ends_with("DROIDLOOM_RENDER_NODE=/dev/dri/renderD129\nDROIDLOOM_GPU=0000:04:00.0\n"));
        let spec = configuration(recipe(), None, 1000, &GpuChoice::Auto, &auto).unwrap();
        assert_eq!((&spec["graphics_backend"], spec.get("gpu")), (&json!("forwarding"), None));
        let amd: GpuChoice = "amd".parse().unwrap();
        let native = graphics(sys.path(), &amd).unwrap();
        assert!(!environment(&native).contains("DROIDLOOM_GPU"));
        let spec = configuration(recipe(), Some(&spec), 1000, &amd, &native).unwrap();
        assert_eq!((&spec["graphics_backend"], &spec["gpu"]), (&json!("drm"), &json!("amd")));
        assert_eq!(chosen_gpu(Some(&spec)).unwrap(), amd);
        assert_eq!(chosen_gpu(None).unwrap(), GpuChoice::Auto);
    }
    #[test]
    fn a_choice_stays_until_it_is_turned_off() {
        for choice in [ISOLATED_ROOT, HOST_CONTACTS] {
            let mut spec = configuration(recipe(), None, 1000, &GpuChoice::Auto, &drm(128)).unwrap();
            assert_eq!(asks_for(&spec, choice), Switch::Off);
            turn(&mut spec, choice, Switch::On);
            let mut kept = configuration(recipe(), Some(&spec), 1000, &GpuChoice::Auto, &drm(128)).unwrap();
            assert_eq!(asks_for(&kept, choice), Switch::On);
            turn(&mut kept, choice, Switch::Off);
            assert!(kept.get(choice).is_none());
        }
    }
    #[test]
    fn setup_takes_both_choices_or_none() {
        for arguments in [&[][..], &["--isolation", "on", "--gpu", "amd"]] {
            let line = ["helper", "setup", "--uid", "1000"].iter().chain(arguments);
            let Action::Setup { choices, .. } = Cli::parse_from(line).action else {
                panic!("not setup");
            };
            let given = !arguments.is_empty();
            assert_eq!(choices.isolation, given.then_some(Switch::On));
            assert_eq!(choices.gpu.is_some(), given);
        }
    }
    #[test]
    fn setup_rejects_root_and_data_path_escape() {
        assert!(configuration(recipe(), None, 0, &GpuChoice::Auto, &drm(128)).is_err());
        let mut previous = configuration(recipe(), None, 1000, &GpuChoice::Auto, &drm(128)).unwrap();
        previous["data_dir"] = json!("/var/lib/droidloom/../../../home/test");
        assert!(configuration(recipe(), Some(&previous), 1000, &GpuChoice::Auto, &drm(128)).is_err());
    }
}
