//! Explicit, pre-boot selection of optional, base-bound service add-on images
//! (`droidloom-gapps` or `droidloom-microg`).
use crate::CellSpec;
pub use droidloom_contracts::gapps::{MICROG_DIRECTORY, PACKAGE_DIRECTORY, Variant};
use droidloom_contracts::{
    TARGET_ARCHITECTURE,
    gapps::{
        ADDON_ROLES, CORE_APPS, CORE_MICROG_APPS, FileDigest, ImageLayout, Manifest, SYNC_APPS,
    },
};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs,
    io::{Read, Write},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;
/// Marker file below Android's `/data` recording the service add-on that
/// initialized the storage.
pub const STATE: &str = ".droidloom-gapps.json";
/// The images the last successful verification covered. Hashing them takes
/// seconds on every start, and Android cannot boot before they are checked.
const VERIFIED: &str = "/var/cache/droidloom/gapps-verified.json";

/// Infer the variant of an add-on directory from its manifest, falling back to
/// the standard package directory path when the manifest is not present.
pub fn variant_of_dir(directory: &Path) -> Variant {
    if let Ok(manifest) = Manifest::load(&directory.join("manifest.json")) {
        return manifest.variant;
    }
    if directory == Path::new(MICROG_DIRECTORY) {
        Variant::Microg
    } else {
        Variant::Gapps
    }
}

/// Which add-on variant `spec` selects, if any.
pub fn active_variant(spec: &CellSpec) -> Option<Variant> {
    spec.gapps_dir.as_deref().map(variant_of_dir)
}

/// Read the add-on variant recorded in initialized Android storage, if any.
/// Returns `None` for uninitialized storage, bare AOSP storage, or symlinks.
pub fn storage_variant(data_dir: &Path) -> Option<Variant> {
    let android_data = data_dir.join("data");
    if !fs::symlink_metadata(&android_data).is_ok_and(|meta| meta.is_dir()) {
        return None;
    }
    let state_path = android_data.join(STATE);
    let meta = fs::symlink_metadata(&state_path).ok()?;
    if !meta.is_file() || meta.len() > 65_536 {
        return None;
    }
    let mut bytes = Vec::new();
    fs::File::open(&state_path)
        .ok()?
        .take(65_537)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() > 65_536 {
        return None;
    }
    // Existing pre-microG markers have no `variant` field, which means GApps.
    let parsed: Option<DataState> = serde_json::from_slice(&bytes).ok();
    Some(
        parsed
            .and_then(|state| state.variant)
            .unwrap_or(Variant::Gapps),
    )
}

/// Choose derived partitions provided by the add-on; system always uses the base,
/// and roles the add-on does not derive (such as `system_ext` for microG) also
/// use the base.
pub(crate) fn partition_image(spec: &CellSpec, role: &str) -> PathBuf {
    let directory = if ADDON_ROLES.contains(&role) {
        spec.gapps_dir
            .as_ref()
            .filter(|dir| variant_of_dir(dir).addon_roles().contains(&role))
            .unwrap_or(&spec.image_dir)
    } else {
        &spec.image_dir
    };
    directory.join("images").join(format!("{role}.img"))
}

fn trusted_file(path: &Path) -> Result<()> {
    // Every ancestor must be root-owned and not writable by another identity.
    // Reject symlinks in the add-on tree so validation and mount select the
    // same package-owned names throughout the pre-boot transaction.
    for entry in path.ancestors() {
        let meta = fs::symlink_metadata(entry)?;
        if meta.file_type().is_symlink() || meta.uid() != 0 || meta.mode() & 0o022 != 0 {
            return Err(format!(
                "add-on path must be root-owned, without writable ancestors or symlinks: {}",
                entry.display()
            )
            .into());
        }
    }
    if !fs::metadata(path)?.is_file() {
        return Err("add-on input must be a regular file".into());
    }
    Ok(())
}

/// Check immutable add-on ownership, architecture and exact base/output hashes.
///
/// # Errors
/// Rejects missing, mutable or incompatible add-on inputs before Android starts.
pub fn validate(spec: &CellSpec) -> Result<()> {
    validated_addon(spec).map(|_| ())
}

/// Validate the configured add-on and return its variant and partition layout when enabled.
pub(crate) fn validated_addon(spec: &CellSpec) -> Result<Option<(Variant, ImageLayout)>> {
    let Some(directory) = &spec.gapps_dir else {
        return Ok(None);
    };
    if !directory.exists() {
        let expected = variant_of_dir(directory);
        let other = expected.other();
        if Path::new(other.package_directory()).is_dir() {
            return Err(format!(
                "Android's storage started with {}, but {} is installed instead. Run droidloomctl reset-data to start over on new storage with {} (the current storage is kept beside it), or install {} again",
                expected.label(),
                other.package_name(),
                other.label(),
                expected.package_name(),
            )
            .into());
        }
        return Err(format!(
            "Android's storage started with {}, and it is not installed any more. Install {} again, or start over on new storage without it with droidloomctl reset-data (the current storage is kept beside it)",
            expected.label(),
            expected.package_name(),
        )
        .into());
    }
    trusted_file(&directory.join("manifest.json"))?;
    let manifest = Manifest::load(&directory.join("manifest.json"))?;
    for role in manifest.variant.addon_roles() {
        trusted_file(&directory.join("images").join(format!("{role}.img")))?;
    }
    // Taken before hashing, so an image rewritten meanwhile no longer matches.
    let checked = Verified::now(spec, directory, &manifest)?;
    let record = Path::new(VERIFIED);
    if trusted_file(record).is_ok() && Verified::read(record).ok().as_ref() == Some(&checked) {
        return Ok(Some((manifest.variant, manifest.layout)));
    }
    manifest.verify_images(&spec.image_dir, directory, TARGET_ARCHITECTURE)?;
    if let Err(error) = checked.write(record) {
        eprintln!("droidloom-supervisor: add-on verification not recorded: {error}");
    }
    Ok(Some((manifest.variant, manifest.layout)))
}

/// The manifest and the image files a verification covered, as the kernel
/// identifies them: rewriting a file changes its ctime, which no caller sets.
#[derive(Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Verified {
    manifest: FileDigest,
    images: Vec<FileIdentity>,
}

#[derive(Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct FileIdentity {
    path: PathBuf,
    device: u64,
    inode: u64,
    size: u64,
    modified: (i64, i64),
    changed: (i64, i64),
}

impl FileIdentity {
    fn of(path: &Path) -> Result<Self> {
        let meta = fs::metadata(path)?;
        Ok(Self {
            path: path.to_owned(),
            device: meta.dev(),
            inode: meta.ino(),
            size: meta.len(),
            modified: (meta.mtime(), meta.mtime_nsec()),
            changed: (meta.ctime(), meta.ctime_nsec()),
        })
    }
}

impl Verified {
    /// The same image paths `Manifest::verify_images` hashes.
    fn now(spec: &CellSpec, addon: &Path, manifest: &Manifest) -> Result<Self> {
        let mut images = Vec::new();
        for (directory, roles) in [
            (spec.image_dir.as_path(), &manifest.base_images),
            (addon, &manifest.images),
        ] {
            for role in roles.keys() {
                images.push(FileIdentity::of(
                    &directory.join("images").join(format!("{role}.img")),
                )?);
            }
        }
        Ok(Self {
            manifest: FileDigest::read(&addon.join("manifest.json"))?,
            images,
        })
    }

    fn read(path: &Path) -> Result<Self> {
        let mut bytes = Vec::new();
        fs::File::open(path)?.take(65_537).read_to_end(&mut bytes)?;
        if bytes.len() > 65_536 {
            return Err("GApps verification record exceeds limit".into());
        }
        Ok(serde_json::from_slice(&bytes)?)
    }

    fn write(&self, path: &Path) -> Result<()> {
        let directory = path.parent().ok_or("record without a directory")?;
        fs::create_dir_all(directory)?;
        let temporary = directory.join(format!(".gapps-verified-{}.tmp", std::process::id()));
        let result = (|| -> Result<()> {
            let mut file = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o644)
                .open(&temporary)?;
            file.write_all(&serde_json::to_vec(self)?)?;
            file.sync_all()?;
            fs::rename(&temporary, path)?;
            Ok(())
        })();
        if result.is_err() {
            let _ = fs::remove_file(&temporary);
        }
        result
    }
}

#[derive(Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct DataState {
    schema_version: u32,
    /// Add-on variant; absent in pre-microG markers, which means GApps.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    variant: Option<Variant>,
    manifest: FileDigest,
    signers: BTreeMap<String, Vec<String>>,
}

impl DataState {
    fn variant(&self) -> Variant {
        self.variant.unwrap_or(Variant::Gapps)
    }
}

/// Guard data transitions and refresh only the selected add-on's parser caches.
/// Called after mounting cell-owned /data and before Android init executes.
pub(crate) fn prepare_data(spec: &CellSpec, root: &Path) -> Result<()> {
    let current = spec
        .gapps_dir
        .as_ref()
        .map(|directory| -> Result<DataState> {
            let path = directory.join("manifest.json");
            let manifest = Manifest::load(&path)?;
            Ok(DataState {
                schema_version: 1,
                variant: match manifest.variant {
                    Variant::Gapps => None,
                    Variant::Microg => Some(Variant::Microg),
                },
                manifest: FileDigest::read(&path)?,
                signers: manifest
                    .apks
                    .into_iter()
                    .map(|apk| (apk.package, apk.signer_sha256))
                    .collect(),
            })
        })
        .transpose()?;
    reconcile_data(&root.join("data"), current)
}

fn reconcile_data(data: &Path, current: Option<DataState>) -> Result<()> {
    let state = data.join(STATE);
    let previous: Option<DataState> = match fs::symlink_metadata(&state) {
        Ok(meta) => {
            if !meta.is_file() || meta.len() > 65_536 {
                return Err("invalid add-on data state".into());
            }
            let mut bytes = Vec::new();
            fs::File::open(&state)?
                .take(65_537)
                .read_to_end(&mut bytes)?;
            if bytes.len() > 65_536 {
                return Err("add-on data state exceeds limit".into());
            }
            Some(serde_json::from_slice(&bytes)?)
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => return Err(error.into()),
    };
    if previous.as_ref().is_some_and(|s| s.schema_version != 1) {
        return Err("unsupported add-on data state".into());
    }
    if previous.is_none() && current.is_none() {
        return Ok(());
    }
    // Intermediate symlinks must not redirect cache work outside the mounted
    // data filesystem before chroot. Android is stopped throughout this step.
    match fs::symlink_metadata(data.join("system")) {
        Ok(meta) if !meta.is_dir() => {
            return Err("Android /data/system must be a real directory".into());
        }
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    let initialized = match fs::symlink_metadata(data.join("system/packages.xml")) {
        Ok(_) => true,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
        Err(error) => return Err(error.into()),
    };
    match (&previous, &current) {
        (None, None) => return Ok(()),
        (Some(previous), None) => {
            let label = previous.variant().label();
            return Err(format!(
                "this Android data was initialized with {label}; restore a clean backup or run droidloomctl reset-data before disabling it. Removing the image package does not remove app updates or accounts from /data"
            )
            .into());
        }
        (None, Some(current)) if initialized => {
            let label = current.variant().label();
            return Err(format!(
                "first {label} activation requires fresh Android data; existing accounts and applications were preserved. Run droidloomctl reset-data to start on fresh storage"
            )
            .into());
        }
        (Some(previous), Some(current))
            if previous.variant() != current.variant() || previous.signers != current.signers =>
        {
            return Err(format!(
                "add-on selection or signing certificates changed ({} vs {}); run droidloomctl reset-data for fresh storage or restore a matching backup",
                previous.variant().label(),
                current.variant().label(),
            )
            .into());
        }
        _ => {}
    }
    let current = current.ok_or("missing current add-on state")?;
    if previous.as_ref() == Some(&current) {
        return Ok(());
    }
    invalidate_cache(&data.join("system/package_cache"))?;
    let temporary = data.join(format!(".droidloom-gapps-{}.tmp", std::process::id()));
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&temporary)?;
    let result = (|| -> Result<()> {
        file.write_all(&serde_json::to_vec(&current)?)?;
        file.sync_all()?;
        fs::rename(&temporary, &state)?;
        fs::File::open(data)?.sync_all()?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(temporary);
    }
    result
}

fn invalidate_cache(directory: &Path) -> Result<()> {
    let meta = match fs::symlink_metadata(directory) {
        Ok(meta) => meta,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    if !meta.is_dir() {
        return Ok(());
    }
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        let kind = entry.file_type()?;
        if kind.is_dir() {
            invalidate_cache(&entry.path())?;
        } else if kind.is_file()
            && entry.file_name().to_str().is_some_and(|name| {
                CORE_APPS
                    .into_iter()
                    .chain(SYNC_APPS)
                    .chain(CORE_MICROG_APPS)
                    .any(|(_, path)| {
                        let apk = Path::new(path).file_name().unwrap().to_str().unwrap();
                        let stem = apk.strip_suffix(".apk").unwrap();
                        name.starts_with(&format!("{stem}-"))
                            || name.starts_with(&format!("{apk}-"))
                    })
            })
        {
            fs::remove_file(entry.path())?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    fn state(hash: char) -> DataState {
        DataState {
            schema_version: 1,
            variant: None,
            manifest: FileDigest {
                size: 1,
                sha256: hash.to_string().repeat(64),
            },
            signers: [("com.google.android.gms".into(), vec!["a".repeat(64)])].into(),
        }
    }
    fn microg_state(hash: char) -> DataState {
        DataState {
            schema_version: 1,
            variant: Some(Variant::Microg),
            manifest: FileDigest {
                size: 1,
                sha256: hash.to_string().repeat(64),
            },
            signers: [("com.google.android.gms".into(), vec!["m".repeat(64)])].into(),
        }
    }
    #[test]
    fn fresh_only_data_preserves_existing_users_and_rejects_implicit_disable() {
        let root = tempfile::tempdir().unwrap();
        fs::create_dir(root.path().join("system")).unwrap();
        fs::write(root.path().join("system/packages.xml"), "existing user").unwrap();
        assert!(reconcile_data(root.path(), Some(state('a'))).is_err());
        assert!(!root.path().join(STATE).exists());
        assert_eq!(
            fs::read_to_string(root.path().join("system/packages.xml")).unwrap(),
            "existing user"
        );
        let fresh = tempfile::tempdir().unwrap();
        reconcile_data(fresh.path(), Some(state('a'))).unwrap();
        reconcile_data(fresh.path(), Some(state('a'))).unwrap();
        assert!(reconcile_data(fresh.path(), None).is_err());
        let mut changed = state('b');
        changed.signers.clear();
        assert!(reconcile_data(fresh.path(), Some(changed)).is_err());
        // Switching between GApps and microG on initialized storage is refused.
        assert!(reconcile_data(fresh.path(), Some(microg_state('c'))).is_err());
    }
    #[test]
    fn storage_variant_identifies_gapps_and_microg_markers() {
        let root = tempfile::tempdir().unwrap();
        let storage = root.path().join("storage");
        fs::create_dir_all(storage.join("data")).unwrap();
        assert_eq!(storage_variant(&storage), None);
        reconcile_data(&storage.join("data"), Some(state('a'))).unwrap();
        assert_eq!(storage_variant(&storage), Some(Variant::Gapps));

        let microg = root.path().join("microg");
        fs::create_dir_all(microg.join("data")).unwrap();
        reconcile_data(&microg.join("data"), Some(microg_state('a'))).unwrap();
        assert_eq!(storage_variant(&microg), Some(Variant::Microg));
        // Updating microG with the same signer invalidates Companion and GmsCore caches.
        let cache = microg.join("data/system/package_cache/37");
        fs::create_dir_all(&cache).unwrap();
        for name in ["GmsCore-1", "Companion-2", "Settings-3"] {
            fs::write(cache.join(name), "cache").unwrap();
        }
        reconcile_data(&microg.join("data"), Some(microg_state('b'))).unwrap();
        assert!(!cache.join("GmsCore-1").exists());
        assert!(!cache.join("Companion-2").exists());
        assert!(cache.join("Settings-3").exists());
    }
    #[test]
    fn update_invalidates_only_google_parser_cache_without_following_links() {
        use std::os::unix::fs::symlink;
        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        reconcile_data(root.path(), Some(state('a'))).unwrap();
        let cache = root.path().join("system/package_cache/37");
        fs::create_dir_all(&cache).unwrap();
        for name in ["GmsCore-1", "Phonesky.apk-2", "Settings-3"] {
            fs::write(cache.join(name), "cache").unwrap();
        }
        fs::write(outside.path().join("GmsCore-1"), "outside").unwrap();
        symlink(outside.path(), cache.join("link")).unwrap();
        reconcile_data(root.path(), Some(state('b'))).unwrap();
        assert!(!cache.join("GmsCore-1").exists());
        assert!(!cache.join("Phonesky.apk-2").exists());
        assert!(cache.join("Settings-3").exists());
        assert!(outside.path().join("GmsCore-1").exists());
        let redirected = tempfile::tempdir().unwrap();
        reconcile_data(redirected.path(), Some(state('a'))).unwrap();
        symlink(outside.path(), redirected.path().join("system")).unwrap();
        assert!(reconcile_data(redirected.path(), Some(state('b'))).is_err());
    }

    #[test]
    fn verification_record_matches_only_unchanged_images() {
        let root = tempfile::tempdir().unwrap();
        let image = root.path().join("system.img");
        fs::write(&image, "image").unwrap();
        let record = root.path().join("cache/verified.json");
        let verified = || Verified {
            manifest: state('a').manifest,
            images: vec![FileIdentity::of(&image).unwrap()],
        };
        verified().write(&record).unwrap();
        assert_eq!(Verified::read(&record).unwrap(), verified());
        // Same size and contents, written again: a new ctime.
        std::thread::sleep(std::time::Duration::from_millis(10));
        fs::write(&image, "image").unwrap();
        assert_ne!(Verified::read(&record).unwrap(), verified());
    }
}
