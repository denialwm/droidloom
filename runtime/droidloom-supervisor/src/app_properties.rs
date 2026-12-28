//! Keep development-image properties out of the Android application view.
//!
//! Project the files before init loads its immutable property area, so Java
//! Build fields, getprop and direct build.prop reads agree. This is metadata
//! compatibility, not release signing or hardware-backed attestation.

use std::{
    fs, io,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
};

use crate::identity::Identity;

const DIRECTORY: &str = "android-properties";
// Include both current and legacy paths used by the pinned init property loader,
// including canonical targets behind *_dlkm/etc symlinks.
const FILES: &[&str] = &[
    "system/build.prop",
    "system/etc/prop.default",
    "system/system_dlkm/etc/build.prop",
    "system_ext/etc/build.prop",
    "system_ext/default.prop",
    "system_ext/build.prop",
    "vendor/default.prop",
    "vendor/build.prop",
    "vendor/etc/build.prop",
    "vendor/vendor_dlkm/etc/build.prop",
    "odm/etc/build.prop",
    "odm/default.prop",
    "odm/build.prop",
    "odm/odm_dlkm/etc/build.prop",
    "product/etc/build.prop",
    "product/default.prop",
    "product/build.prop",
    "system_dlkm/etc/build.prop",
    "vendor_dlkm/etc/build.prop",
    "odm_dlkm/etc/build.prop",
];
const PARTITIONS: &[&str] = &[
    "bootimage",
    "system",
    "system_ext",
    "vendor",
    "odm",
    "product",
    "system_dlkm",
    "vendor_dlkm",
    "odm_dlkm",
];
const DEFAULTS: &[(&str, &str)] = &[
    ("ro.debuggable", "0"),
    ("ro.force.debuggable", "0"),
    ("ro.secure", "1"),
    ("ro.adb.secure", "1"),
    ("ro.build.type", "user"),
    ("ro.build.tags", "release-keys"),
];

fn build_field(key: &str) -> Option<&str> {
    key.strip_prefix("ro.build.").or_else(|| {
        let (partition, field) = key.strip_prefix("ro.")?.split_once(".build.")?;
        PARTITIONS.contains(&partition).then_some(field)
    })
}

fn build_words(value: &str, product: &str) -> String {
    value
        .split_whitespace()
        .map(|word| match word {
            "userdebug" | "eng" => "user".to_owned(),
            "test-keys" | "dev-keys" => "release-keys".to_owned(),
            _ if word.ends_with("-user")
                || word.ends_with("-userdebug")
                || word.ends_with("-eng") =>
            {
                format!("{product}-user")
            }
            _ => word.to_owned(),
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn find_build_id(original: &str) -> Option<&str> {
    original.lines().find_map(|line| {
        let (key, value) = line.split_once('=')?;
        let field = build_field(key.trim())?;
        (field == "id").then(|| value.trim()).filter(|v| !v.is_empty())
    })
}

fn is_eng_incremental(value: &str) -> bool {
    value == "eng" || value.starts_with("eng.")
}

fn normalize_fingerprint(
    value: &str,
    identity: &Identity,
    fallback_incremental: Option<&str>,
) -> Option<String> {
    let (left, variant) = value.rsplit_once(':')?;
    let (kind, _) = variant.split_once('/')?;
    if !matches!(kind, "user" | "userdebug" | "eng") {
        return None;
    }
    let (_, version_part) = left.split_once(':')?;
    let cleaned_version = match version_part.split('/').collect::<Vec<_>>().as_slice() {
        [release, build_id, incremental] if is_eng_incremental(incremental) => {
            let replacement = fallback_incremental.unwrap_or(build_id);
            format!("{release}/{build_id}/{replacement}")
        }
        _ => version_part.to_owned(),
    };
    Some(format!(
        "{}/{}/{}:{cleaned_version}:user/release-keys",
        identity.brand(),
        identity.product,
        identity.device
    ))
}

fn release_properties(original: &str, identity: &Identity) -> String {
    let fallback_incremental = find_build_id(original);
    let mut output = String::with_capacity(original.len());
    for line in original.lines() {
        let replacement = line.split_once('=').and_then(|(key, value)| {
            let key = key.trim();
            let value = value.trim();
            let replacement =
                if let Some((_, replacement)) = DEFAULTS.iter().find(|(name, _)| *name == key) {
                    (*replacement).to_owned()
                } else if let Some(val) = crate::identity::partition_property(key, identity) {
                    val.to_owned()
                } else {
                    match build_field(key)? {
                        "type" => "user".to_owned(),
                        "tags" => "release-keys".to_owned(),
                        "version.incremental" if is_eng_incremental(value) => {
                            fallback_incremental?.to_owned()
                        }
                        "fingerprint" => {
                            normalize_fingerprint(value, identity, fallback_incremental)?
                        }
                        "flavor" | "description" | "display.id" => {
                            build_words(value, &identity.product)
                        }
                        _ => return None,
                    }
                };
            Some(format!("{key}={replacement}"))
        });
        output.push_str(replacement.as_deref().unwrap_or(line));
        output.push('\n');
    }
    output
}

/// Product properties load last. Enforce defaults even when absent from the base.
pub(crate) fn product_properties(original: &str, identity: &Identity) -> String {
    let mut output = String::new();
    for line in release_properties(original, identity).lines() {
        if line
            .split_once('=')
            .is_some_and(|(key, _)| DEFAULTS.iter().any(|(name, _)| *name == key.trim()))
        {
            continue;
        }
        output.push_str(line);
        output.push('\n');
    }
    for (key, value) in DEFAULTS {
        output.push_str(&format!("{key}={value}\n"));
    }
    output
}

/// Prepare private overlays after package overrides, without modifying images.
pub(crate) fn prepare(
    root: &Path,
    runtime: &Path,
    identity: &Identity,
) -> io::Result<Vec<(PathBuf, PathBuf)>> {
    let directory = runtime.join(DIRECTORY);
    fs::create_dir(&directory)?;
    fs::set_permissions(&directory, fs::Permissions::from_mode(0o755))?;
    let mut overlays = Vec::new();
    for (index, relative) in FILES.iter().enumerate() {
        let target = root.join(relative);
        let metadata = match fs::symlink_metadata(&target) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        // Do not follow an image's absolute symlink into the host filesystem.
        // Its canonical property file is projected separately.
        if metadata.file_type().is_symlink() {
            continue;
        }
        if !metadata.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "{} is not a regular Android property file",
                    target.display()
                ),
            ));
        }
        let original = fs::read_to_string(&target)?;
        let properties = release_properties(&original, identity);
        if properties == original {
            continue;
        }
        let source = directory.join(format!("{index}.prop"));
        fs::write(&source, properties)?;
        fs::set_permissions(&source, fs::Permissions::from_mode(0o644))?;
        overlays.push((source, target));
    }
    Ok(overlays)
}

pub(crate) fn cleanup(runtime: &Path) -> io::Result<()> {
    let directory = runtime.join(DIRECTORY);
    for index in 0..FILES.len() {
        match fs::remove_file(directory.join(format!("{index}.prop"))) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    match fs::remove_dir(directory) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    fn test_identity() -> Identity {
        Identity {
            model: "Nubia RedMagic 11 Pro".into(),
            maker: Some("Nubia".into()),
            device: "nx809j".into(),
            product: "droidloom_nx809j".into(),
            name: Some("nx809j".into()),
            chassis: Some("handset".into()),
        }
    }

    #[test]
    fn normalizes_all_partition_metadata_with_host_device_identity() {
        let identity = test_identity();
        let mut input = String::from(
            "# pinned image\nro.build.version.sdk=37\nro.build.version.security_patch=2026-06-05\nro.boot.verifiedbootstate=green\nro.boot.flash.locked=1\nro.build.id=CP2A.260605.016\ncustom.build.tags=test-keys\n",
        );
        let unchanged = input.clone();
        for prefix in std::iter::once("ro.build".to_owned()).chain(
            PARTITIONS
                .iter()
                .map(|partition| format!("ro.{partition}.build")),
        ) {
            input.push_str(&format!("{prefix}.type=userdebug\n{prefix}.tags=test-keys\n{prefix}.fingerprint=generic/aosp_cf_arm64_only_phone/vsoc_arm64_only:17/CP2A.260605.016/123:userdebug/test-keys\n"));
        }
        input.push_str(
            "ro.product.system_ext.model=Cuttlefish arm64 phone 64-bit only\n\
             ro.product.system_ext.device=vsoc_arm64_only\n\
             ro.product.system_ext.name=aosp_cf_arm64_only_phone\n\
             ro.vendor.build.version.incremental=eng.logix\n\
             ro.vendor.build.fingerprint=Droidloom/droidloom_arm64/droidloom_arm64:17/CP2A.260605.016/eng.logix:userdebug/test-keys\n\
             ro.build.flavor=aosp_cf_arm64_only_phone-eng\n\
             ro.build.description=aosp_cf_arm64_only_phone-userdebug 17 CP2A.260605.016 123 test-keys\n\
             ro.build.display.id=aosp_cf_arm64_only_phone-eng 17 CP2A.260605.016 dev-keys\n\
             ro.debuggable=1\nro.force.debuggable=1\nro.secure=0\nro.adb.secure=0\n",
        );
        let result = release_properties(&input, &identity);
        for unchanged in unchanged.lines() {
            assert!(result.lines().any(|line| line == unchanged));
        }
        assert!(!result.contains("userdebug"));
        assert!(!result.contains("dev-keys"));
        assert!(!result.contains("aosp_cf"));
        assert!(!result.contains("vsoc"));
        assert!(!result.contains("Cuttlefish"));
        assert!(!result.contains("eng.logix"));
        assert_eq!(
            result
                .matches("Nubia/droidloom_nx809j/nx809j:17/CP2A.260605.016/123:user/release-keys")
                .count(),
            PARTITIONS.len() + 1
        );
        assert!(result.contains(
            "ro.vendor.build.fingerprint=Nubia/droidloom_nx809j/nx809j:17/CP2A.260605.016/CP2A.260605.016:user/release-keys\n"
        ));
        assert!(result.contains("ro.vendor.build.version.incremental=CP2A.260605.016\n"));
        assert!(result.contains("ro.product.system_ext.model=Nubia RedMagic 11 Pro\n"));
        assert!(result.contains("ro.product.system_ext.device=nx809j\n"));
        assert!(result.contains("ro.product.system_ext.name=droidloom_nx809j\n"));
        assert!(result.contains("ro.build.flavor=droidloom_nx809j-user\n"));
        assert!(result.contains(
            "ro.build.description=droidloom_nx809j-user 17 CP2A.260605.016 123 release-keys\n"
        ));
        assert!(result.contains(
            "ro.build.display.id=droidloom_nx809j-user 17 CP2A.260605.016 release-keys\n"
        ));
        assert_eq!(release_properties(&result, &identity), result);
    }

    #[test]
    fn normalizes_bare_eng_vendor_incremental_from_qpr2() {
        let identity = test_identity();
        let input = "\
ro.vendor.build.id=CP4A.261205.010
ro.vendor.build.version.incremental=eng
ro.vendor.build.fingerprint=Droidloom/droidloom_x86_64/droidloom_x86_64:17/CP4A.261205.010/eng:userdebug/test-keys
ro.vendor_dlkm.build.version.incremental=eng
ro.vendor_dlkm.build.fingerprint=Droidloom/droidloom_x86_64/droidloom_x86_64:17/CP4A.261205.010/eng:userdebug/test-keys
ro.build.version.incremental=english
";
        let result = release_properties(input, &identity);
        assert!(result.contains("ro.vendor.build.version.incremental=CP4A.261205.010\n"));
        assert!(result.contains(
            "ro.vendor.build.fingerprint=Nubia/droidloom_nx809j/nx809j:17/CP4A.261205.010/CP4A.261205.010:user/release-keys\n"
        ));
        assert!(result.contains("ro.vendor_dlkm.build.version.incremental=CP4A.261205.010\n"));
        assert!(result.contains(
            "ro.vendor_dlkm.build.fingerprint=Nubia/droidloom_nx809j/nx809j:17/CP4A.261205.010/CP4A.261205.010:user/release-keys\n"
        ));
        assert!(result.contains("ro.build.version.incremental=english\n"));
        assert!(!result.contains("/eng:"));
        assert!(!result.contains("=eng\n"));
    }

    #[test]
    fn product_defaults_apply_without_adb_and_replace_duplicates() {
        let identity = Identity {
            model: "Droidloom".into(),
            maker: None,
            device: "droidloom".into(),
            product: "droidloom".into(),
            name: None,
            chassis: None,
        };
        let input = "# identity\nro.product.model=Droidloom\nro.debuggable=1\n ro.debuggable = 1\nro.secure=0\ntraced.relay_producer_port=\n";
        let result = product_properties(input, &identity);
        for (key, value) in DEFAULTS {
            let entries: Vec<_> = result
                .lines()
                .filter(|line| line.starts_with(&format!("{key}=")))
                .collect();
            assert_eq!(entries, [format!("{key}={value}")]);
        }
        assert!(result.contains("ro.product.model=Droidloom\n"));
        assert!(result.contains("traced.relay_producer_port=\n"));
        assert_eq!(product_properties(&result, &identity), result);
        assert!(product_properties("", &identity).contains("ro.debuggable=0\n"));
    }

    #[test]
    fn overlays_preserve_base_files_and_skip_absolute_links() {
        let identity = Identity {
            model: "Droidloom".into(),
            maker: None,
            device: "droidloom".into(),
            product: "droidloom".into(),
            name: None,
            chassis: None,
        };
        let temporary = tempfile::tempdir().unwrap();
        let root = temporary.path().join("root");
        let runtime = temporary.path().join("runtime");
        fs::create_dir_all(root.join("system")).unwrap();
        fs::create_dir_all(root.join("product/etc")).unwrap();
        fs::create_dir(&runtime).unwrap();
        let original = "ro.debuggable=1\nro.build.tags=test-keys\nro.product.model=Droidloom\n";
        fs::write(root.join("system/build.prop"), original).unwrap();
        fs::write(
            root.join("product/etc/build.prop"),
            "ro.product.model=Droidloom\n",
        )
        .unwrap();
        symlink("/etc/build.prop", root.join("product/build.prop")).unwrap();
        let overlays = prepare(&root, &runtime, &identity).unwrap();
        assert_eq!(overlays.len(), 1);
        let (source, target) = &overlays[0];
        assert_eq!(target, &root.join("system/build.prop"));
        assert_eq!(
            fs::read_to_string(source).unwrap(),
            release_properties(original, &identity)
        );
        assert_eq!(
            fs::metadata(source).unwrap().permissions().mode() & 0o777,
            0o644
        );
        assert_eq!(fs::read_to_string(target).unwrap(), original);
        cleanup(&runtime).unwrap();
        cleanup(&runtime).unwrap();
        assert!(!runtime.join(DIRECTORY).exists());
    }
}
