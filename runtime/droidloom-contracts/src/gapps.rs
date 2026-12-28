//! Optional Android service add-on images (`droidloom-gapps` or `droidloom-microg`),
//! bound to the exact base partitions they extend.
//!
//! For GApps, this manifest records locally imported proprietary inputs; a checksum
//! proves identity, not permission to redistribute the payload or Google certification.
//! For microG, it records official open-source microG Services and Companion APKs.

use std::{collections::BTreeMap, fs, io::Read, path::Path};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::Architecture;

/// Current add-on integration policy and manifest revision.
pub const SCHEMA_VERSION: u32 = 2;
/// First supported Android API level.
pub const SDK: u32 = 37;
/// Baseline partitions that must match, including the unmodified framework.
pub const BASE_ROLES: [&str; 3] = ["system", "system_ext", "product"];
/// Add-on partitions selected before Android init starts for GApps.
pub const ADDON_ROLES: [&str; 2] = ["system_ext", "product"];
/// Add-on partitions selected before Android init starts for microG.
pub const MICROG_ADDON_ROLES: [&str; 1] = ["product"];
/// Default package-owned GApps add-on directory; activation is separately explicit.
pub const PACKAGE_DIRECTORY: &str = "/usr/lib/droidloom/addons/gapps";
/// Default package-owned microG add-on directory; mutually exclusive with GApps.
pub const MICROG_DIRECTORY: &str = "/usr/lib/droidloom/addons/microg";
/// Official microG release signing certificate SHA-256 (`O=NOGAPPS Project, C=DE`).
pub const MICROG_SIGNER_SHA256: &str =
    "9bd06727e62796c0130eb6dab39b73157451582cbd138e86c468acc395d14165";

/// Which mutually exclusive Android service add-on a manifest describes.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Variant {
    /// Proprietary Google apps (Google Services Framework, Play Services, Play Store).
    #[default]
    Gapps,
    /// Open-source microG Services and microG Companion.
    Microg,
}

impl Variant {
    /// Short identifier used in paths, CLI flags and JSON.
    pub const fn name(self) -> &'static str {
        match self {
            Self::Gapps => "gapps",
            Self::Microg => "microg",
        }
    }

    /// Human-readable name for user messages.
    pub const fn label(self) -> &'static str {
        match self {
            Self::Gapps => "Google apps",
            Self::Microg => "microG",
        }
    }

    /// Pacman / Debian / RPM package name.
    pub const fn package_name(self) -> &'static str {
        match self {
            Self::Gapps => "droidloom-gapps",
            Self::Microg => "droidloom-microg",
        }
    }

    /// Default root-owned package directory on the host.
    pub const fn package_directory(self) -> &'static str {
        match self {
            Self::Gapps => PACKAGE_DIRECTORY,
            Self::Microg => MICROG_DIRECTORY,
        }
    }

    /// Derived partition roles supplied by this variant.
    pub const fn addon_roles(self) -> &'static [&'static str] {
        match self {
            Self::Gapps => &ADDON_ROLES,
            Self::Microg => &MICROG_ADDON_ROLES,
        }
    }

    /// The other mutually exclusive variant.
    pub const fn other(self) -> Self {
        match self {
            Self::Gapps => Self::Microg,
            Self::Microg => Self::Gapps,
        }
    }

    /// Used by serde to keep legacy GApps manifest JSON unchanged.
    pub const fn is_gapps(&self) -> bool {
        matches!(self, Self::Gapps)
    }
}

/// How the add-on's partition images apply to the base.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ImageLayout {
    /// Complete replacement partition images containing base and added files.
    #[default]
    Full,
    /// Small read-only images containing only added files and parent
    /// directories, laid over the base partitions with a read-only overlay.
    Overlay,
}

/// Exact identity of an image or APK file.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FileDigest {
    /// Bytes in the file.
    pub size: u64,
    /// Lowercase SHA-256 digest.
    pub sha256: String,
}

impl FileDigest {
    /// Hash one regular file without loading it into memory.
    ///
    /// # Errors
    /// Returns an error for a missing/non-regular file or an I/O failure.
    pub fn read(path: &Path) -> Result<Self, std::io::Error> {
        let mut file = fs::File::open(path)?;
        let meta = file.metadata()?;
        if !meta.is_file() {
            return Err(std::io::Error::other(format!(
                "not a regular file: {}",
                path.display()
            )));
        }
        let mut hash = Sha256::new();
        let mut buffer = vec![0; 131_072];
        let mut size = 0;
        loop {
            let count = file.read(&mut buffer)?;
            if count == 0 {
                break;
            }
            hash.update(&buffer[..count]);
            size += count as u64;
        }
        if size != meta.len() {
            return Err(std::io::Error::other("file size changed while hashing"));
        }
        Ok(Self {
            size,
            sha256: hex::encode(hash.finalize()),
        })
    }

    /// Check the bounded digest shape.
    pub fn is_valid(&self) -> bool {
        self.size > 0 && is_sha256(&self.sha256)
    }
}

/// Check a canonical SHA-256 string.
pub fn is_sha256(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// One unmodified, signature-verified APK in its Android partition.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Apk {
    /// Android application ID.
    pub package: String,
    /// Relative path including the partition name.
    pub path: String,
    /// Numeric Android version code.
    pub version_code: u64,
    /// API requirement read from the APK manifest.
    pub min_sdk: u32,
    /// Native ABIs advertised by the APK; empty for Java-only packages.
    pub native_abis: Vec<String>,
    /// Certificate digests returned by apksigner after successful verification.
    pub signer_sha256: Vec<String>,
    /// Digest of the APK bytes, which are never resigned.
    pub digest: FileDigest,
}

/// Relative paths and identities of the supported core GApps applications.
pub const CORE_APPS: [(&str, &str); 3] = [
    (
        "com.google.android.gsf",
        "system_ext/priv-app/GoogleServicesFramework/GoogleServicesFramework.apk",
    ),
    (
        "com.google.android.gms",
        "product/priv-app/GmsCore/GmsCore.apk",
    ),
    (
        "com.android.vending",
        "product/priv-app/Phonesky/Phonesky.apk",
    ),
];
/// Relative paths and identities of the supported core microG applications.
pub const CORE_MICROG_APPS: [(&str, &str); 2] = [
    (
        "com.google.android.gms",
        "product/priv-app/GmsCore/GmsCore.apk",
    ),
    (
        "com.android.vending",
        "product/priv-app/Companion/Companion.apk",
    ),
];
/// Optional synchronization adapters imported only when explicitly selected.
pub const SYNC_APPS: [(&str, &str); 2] = [
    (
        "com.google.android.syncadapters.calendar",
        "product/app/GoogleCalendarSyncAdapter/GoogleCalendarSyncAdapter.apk",
    ),
    (
        "com.google.android.syncadapters.contacts",
        "product/app/GoogleContactsSyncAdapter/GoogleContactsSyncAdapter.apk",
    ),
];

/// Provenance and compatibility contract for a complete optional add-on image set.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    /// Must equal `1` (legacy full-copy images) or [`SCHEMA_VERSION`].
    pub schema_version: u32,
    /// Add-on variant; omitted in legacy GApps manifests, which means [`Variant::Gapps`].
    #[serde(default, skip_serializing_if = "Variant::is_gapps")]
    pub variant: Variant,
    /// How the add-on's partition images combine with the base images.
    #[serde(default)]
    pub layout: ImageLayout,
    /// Guest architecture, independent of the machine that builds the package.
    pub architecture: Architecture,
    /// Android API level.
    pub sdk: u32,
    /// Upstream version (`LiteGapps` `module.prop` version or microG release version).
    pub upstream_version: String,
    /// Original, locally supplied ZIP identity for GApps; omitted for microG.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub archive: Option<FileDigest>,
    /// Exact system, `system_ext` and product inputs, keyed by role.
    pub base_images: BTreeMap<String, FileDigest>,
    /// Derived add-on outputs, keyed by role (`system_ext` + `product` for GApps,
    /// `product` for microG).
    pub images: BTreeMap<String, FileDigest>,
    /// Imported applications and verified signers.
    pub apks: Vec<Apk>,
    /// Whether the two Google synchronization adapters were selected (GApps only).
    #[serde(default)]
    pub sync_adapters: bool,
}

impl Manifest {
    /// Parse a size-bounded manifest and enforce the current policy.
    ///
    /// # Errors
    /// Rejects malformed, oversized or incompatible documents.
    pub fn load(path: &Path) -> Result<Self, Box<dyn std::error::Error>> {
        let mut bytes = Vec::new();
        fs::File::open(path)?.take(65_537).read_to_end(&mut bytes)?;
        if bytes.len() > 65_536 {
            return Err("add-on manifest exceeds 64 KiB".into());
        }
        let manifest: Self = serde_json::from_slice(&bytes)?;
        manifest.validate()?;
        Ok(manifest)
    }

    /// Validate exact roles, identities, APK paths and architecture requirements.
    ///
    /// # Errors
    /// Returns the first incompatible contract value.
    pub fn validate(&self) -> Result<(), Box<dyn std::error::Error>> {
        if !matches!(self.schema_version, 1 | SCHEMA_VERSION) || self.sdk != SDK {
            return Err("unsupported add-on manifest or Android SDK".into());
        }
        if self.schema_version == 1 && self.layout != ImageLayout::Full {
            return Err("add-on schema v1 supports only full partition images".into());
        }
        if self.upstream_version.is_empty() || self.upstream_version.len() > 64 {
            return Err("invalid add-on upstream identity".into());
        }
        match self.variant {
            Variant::Gapps => {
                if !self.archive.as_ref().is_some_and(FileDigest::is_valid) {
                    return Err("invalid GApps upstream archive identity".into());
                }
            }
            Variant::Microg => {
                if self.archive.is_some() || self.sync_adapters {
                    return Err("invalid microG manifest fields".into());
                }
            }
        }
        let addon_roles = self.variant.addon_roles();
        for (images, roles) in [
            (&self.base_images, BASE_ROLES.as_slice()),
            (&self.images, addon_roles),
        ] {
            if images.len() != roles.len()
                || roles
                    .iter()
                    .any(|role| !images.get(*role).is_some_and(FileDigest::is_valid))
            {
                return Err(
                    "add-on manifest must contain exactly the required image roles and hashes"
                        .into(),
                );
            }
        }
        let expected: BTreeMap<_, _> = match self.variant {
            Variant::Gapps => CORE_APPS
                .into_iter()
                .chain(SYNC_APPS.into_iter().filter(|_| self.sync_adapters))
                .collect(),
            Variant::Microg => CORE_MICROG_APPS.into_iter().collect(),
        };
        let mut seen = std::collections::BTreeSet::new();
        let abi = match self.architecture {
            Architecture::Aarch64 => "arm64-v8a",
            Architecture::X86_64 => "x86_64",
        };
        for apk in &self.apks {
            if expected.get(apk.package.as_str()) != Some(&apk.path.as_str())
                || !seen.insert(apk.package.as_str())
                || apk.min_sdk == 0
                || apk.min_sdk > SDK
                || apk.version_code == 0
                || !apk.digest.is_valid()
                || apk.signer_sha256.is_empty()
                || apk.signer_sha256.len() > 8
                || apk.signer_sha256.iter().any(|s| !is_sha256(s))
                || (!apk.native_abis.is_empty() && !apk.native_abis.iter().any(|s| s == abi))
                || (self.variant == Variant::Microg
                    && (apk.signer_sha256.len() != 1
                        || apk.signer_sha256[0] != MICROG_SIGNER_SHA256))
            {
                return Err(format!("incompatible or duplicate add-on APK: {}", apk.package).into());
            }
        }
        if seen.len() != expected.len() {
            return Err("add-on manifest is missing selected applications".into());
        }
        Ok(())
    }

    /// Verify both the installed base and derived images before activation.
    ///
    /// Paths are derived from fixed roles, never supplied by the manifest.
    /// # Errors
    /// Rejects any wrong architecture, missing image or digest mismatch.
    pub fn verify_images(
        &self,
        base: &Path,
        addon: &Path,
        architecture: Architecture,
    ) -> Result<(), Box<dyn std::error::Error>> {
        self.validate()?;
        if self.architecture != architecture {
            return Err("add-on architecture does not match the Android runtime".into());
        }
        for (directory, images) in [(base, &self.base_images), (addon, &self.images)] {
            for (role, expected) in images {
                let path = directory.join("images").join(format!("{role}.img"));
                if FileDigest::read(&path)? != *expected {
                    return Err(format!("add-on image identity mismatch: {}; rebuild the add-on for the installed base", path.display()).into());
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn fixture(root: &Path) -> Manifest {
        let base = root.join("base/images");
        let addon = root.join("addon/images");
        fs::create_dir_all(&base).unwrap();
        fs::create_dir_all(&addon).unwrap();
        let mut manifest = Manifest {
            schema_version: SCHEMA_VERSION,
            variant: Variant::Gapps,
            layout: ImageLayout::Overlay,
            architecture: Architecture::Aarch64,
            sdk: SDK,
            upstream_version: "v4.9".into(),
            archive: Some(FileDigest {
                size: 1,
                sha256: "a".repeat(64),
            }),
            base_images: BTreeMap::new(),
            images: BTreeMap::new(),
            sync_adapters: false,
            apks: CORE_APPS
                .into_iter()
                .map(|(package, path)| Apk {
                    package: package.into(),
                    path: path.into(),
                    version_code: 1,
                    min_sdk: 28,
                    native_abis: vec![],
                    signer_sha256: vec!["b".repeat(64)],
                    digest: FileDigest {
                        size: 1,
                        sha256: "c".repeat(64),
                    },
                })
                .collect(),
        };
        for (directory, roles, map) in [
            (&base, BASE_ROLES.as_slice(), &mut manifest.base_images),
            (&addon, ADDON_ROLES.as_slice(), &mut manifest.images),
        ] {
            for role in roles {
                let path = directory.join(format!("{role}.img"));
                fs::write(&path, role).unwrap();
                map.insert((*role).into(), FileDigest::read(&path).unwrap());
            }
        }
        manifest
    }
    fn microg_fixture(root: &Path) -> Manifest {
        let base = root.join("base/images");
        let addon = root.join("microg/images");
        fs::create_dir_all(&base).unwrap();
        fs::create_dir_all(&addon).unwrap();
        let mut manifest = Manifest {
            schema_version: SCHEMA_VERSION,
            variant: Variant::Microg,
            layout: ImageLayout::Overlay,
            architecture: Architecture::Aarch64,
            sdk: SDK,
            upstream_version: "0.3.19.252432".into(),
            archive: None,
            base_images: BTreeMap::new(),
            images: BTreeMap::new(),
            sync_adapters: false,
            apks: CORE_MICROG_APPS
                .into_iter()
                .map(|(package, path)| Apk {
                    package: package.into(),
                    path: path.into(),
                    version_code: 1,
                    min_sdk: 19,
                    native_abis: if package == "com.google.android.gms" {
                        vec!["arm64-v8a".into(), "x86_64".into()]
                    } else {
                        vec![]
                    },
                    signer_sha256: vec![MICROG_SIGNER_SHA256.into()],
                    digest: FileDigest {
                        size: 1,
                        sha256: "c".repeat(64),
                    },
                })
                .collect(),
        };
        for (directory, roles, map) in [
            (&base, BASE_ROLES.as_slice(), &mut manifest.base_images),
            (&addon, MICROG_ADDON_ROLES.as_slice(), &mut manifest.images),
        ] {
            for role in roles {
                let path = directory.join(format!("{role}.img"));
                fs::write(&path, role).unwrap();
                map.insert((*role).into(), FileDigest::read(&path).unwrap());
            }
        }
        manifest
    }
    #[test]
    fn rejects_changed_base_output_architecture_and_manifest_paths() {
        let root = tempfile::tempdir().unwrap();
        let manifest = fixture(root.path());
        let base = root.path().join("base");
        let addon = root.path().join("addon");
        manifest
            .verify_images(&base, &addon, Architecture::Aarch64)
            .unwrap();
        assert!(
            manifest
                .verify_images(&base, &addon, Architecture::X86_64)
                .is_err()
        );
        fs::write(base.join("images/system.img"), "changed").unwrap();
        assert!(
            manifest
                .verify_images(&base, &addon, Architecture::Aarch64)
                .is_err()
        );
        let manifest = fixture(root.path());
        fs::write(addon.join("images/product.img"), "changed").unwrap();
        assert!(
            manifest
                .verify_images(&base, &addon, Architecture::Aarch64)
                .is_err()
        );
        let mut manifest = fixture(root.path());
        manifest
            .images
            .insert("../../escape".into(), manifest.archive.clone().unwrap());
        assert!(manifest.validate().is_err());
        let mut manifest = fixture(root.path());
        manifest.apks[0].path = "../escape.apk".into();
        assert!(manifest.validate().is_err());
        let mut manifest = fixture(root.path());
        manifest.apks[1].native_abis = vec!["x86_64".into()];
        assert!(manifest.validate().is_err());
        let mut manifest = fixture(root.path());
        manifest.apks[1].signer_sha256.clear();
        assert!(manifest.validate().is_err());
        let mut manifest = fixture(root.path());
        manifest.schema_version = 1;
        assert!(manifest.validate().is_err());
        manifest.layout = ImageLayout::Full;
        manifest.validate().unwrap();
        manifest.schema_version = SCHEMA_VERSION + 1;
        assert!(manifest.validate().is_err());
    }

    #[test]
    fn legacy_schema_v1_manifest_defaults_to_full_layout() {
        let root = tempfile::tempdir().unwrap();
        let mut manifest = fixture(root.path());
        manifest.schema_version = 1;
        manifest.layout = ImageLayout::Full;
        let mut value = serde_json::to_value(&manifest).unwrap();
        value.as_object_mut().unwrap().remove("layout");
        let parsed: Manifest = serde_json::from_value(value).unwrap();
        assert_eq!(parsed.layout, ImageLayout::Full);
        parsed.validate().unwrap();
    }
    #[test]
    fn validates_microg_manifest_and_pins_signer_and_product_only_role() {
        let root = tempfile::tempdir().unwrap();
        let manifest = microg_fixture(root.path());
        let base = root.path().join("base");
        let addon = root.path().join("microg");
        manifest
            .verify_images(&base, &addon, Architecture::Aarch64)
            .unwrap();
        let json = serde_json::to_string(&manifest).unwrap();
        assert!(json.contains("\"variant\":\"microg\""));
        assert!(!json.contains("\"archive\""));
        let mut wrong_signer = manifest.clone();
        wrong_signer.apks[0].signer_sha256 = vec!["a".repeat(64)];
        assert!(wrong_signer.validate().is_err());
        let mut with_system_ext = manifest.clone();
        with_system_ext
            .images
            .insert("system_ext".into(), manifest.base_images["system_ext"].clone());
        assert!(with_system_ext.validate().is_err());
        let mut with_sync = manifest.clone();
        with_sync.sync_adapters = true;
        assert!(with_sync.validate().is_err());
        let mut legacy_overlay = manifest.clone();
        legacy_overlay.schema_version = 1;
        assert!(legacy_overlay.validate().is_err());
        legacy_overlay.layout = ImageLayout::Full;
        legacy_overlay.validate().unwrap();
        // Legacy GApps manifest without a variant field still loads as Gapps.
        let legacy = fixture(root.path());
        let legacy_json = serde_json::to_string(&legacy).unwrap();
        assert!(!legacy_json.contains("\"variant\""));
        let decoded: Manifest = serde_json::from_str(&legacy_json).unwrap();
        assert_eq!(decoded.variant, Variant::Gapps);
    }
}
