//! Teto, the ARM64 translator the x86_64 image carries, as a download of its
//! own: the same files the build puts into system.img, packed beside the
//! packages and published once per Teto commit and Android base.
use super::{Result, run};
use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
};

const PREFIX: &str = "teto-";
const SUFFIX: &str = "-x86_64.tar.zst";
const SOURCE: &str = "https://github.com/denialwm/teto";

/// Files the image derivation copies from the product (native_bridge.rs in
/// droidloom-update requires the same ones).
const REQUIRED: [&str; 9] = [
    "system/lib64/libberberis_arm64.so",
    "system/lib64/libberberis_exec_region.so",
    "system/lib64/libberberis_proxy_libc.so",
    "system/lib64/libberberis_proxy_libEGL.so",
    "system/lib64/libberberis_proxy_libGLESv2.so",
    "system/lib64/libberberis_proxy_libvulkan.so",
    "system/lib64/arm64/libc.so",
    "system/lib64/arm64/libnative_bridge_vdso.so",
    "system/bin/arm64/linker64",
];

/// The Android base the translator was built for: its libraries link against
/// that base's system libraries and load only in a matching Android.
struct Base {
    android: String,
    build_number: String,
    build_id: String,
}

fn base(repo: &Path) -> Result<Base> {
    let lock: serde_json::Value = serde_json::from_slice(&fs::read(
        repo.join("android/manifest/source-lock-x86_64.json"),
    )?)?;
    let field = |name: &str| -> Result<String> {
        lock["aosp_ci_base"][name]
            .as_str()
            .filter(|value| {
                !value.is_empty()
                    && value
                        .bytes()
                        .all(|c| c.is_ascii_alphanumeric() || c == b'.')
            })
            .map(str::to_owned)
            .ok_or_else(|| format!("source-lock-x86_64.json has no aosp_ci_base.{name}").into())
    };
    Ok(Base {
        android: field("android_release")?,
        build_number: field("build_number")?,
        build_id: field("build_id")?,
    })
}

fn locked_commit(repo: &Path) -> Result<String> {
    let lock: serde_json::Value = serde_json::from_slice(&fs::read(
        repo.join("android/manifest/native-bridge-lock.json"),
    )?)?;
    lock["commit"]
        .as_str()
        .filter(|commit| commit.len() == 40 && commit.bytes().all(|c| c.is_ascii_hexdigit()))
        .map(str::to_owned)
        .ok_or_else(|| "native-bridge-lock.json has no commit".into())
}

fn name(commit: &str, base: &Base) -> String {
    format!(
        "{PREFIX}{}-android{}-{}{SUFFIX}",
        &commit[..12],
        base.android,
        base.build_number
    )
}

/// Packs Teto from the x86_64 product the build just made, into `output`.
/// A build from a development checkout (`--native-bridge-source`) packs
/// nothing: only the locked commit is ever published.
pub(crate) fn pack(repo: &Path, cache: &Path, output: &Path) -> Result<()> {
    let product = cache.join("android-out/target/product/droidloom_x86_64");
    let provenance: serde_json::Value = serde_json::from_slice(&fs::read(
        product.join("droidloom-native-bridge-source.json"),
    )?)?;
    if provenance["working_tree"] != serde_json::Value::Bool(false) {
        eprintln!("Teto came from a development checkout; no Teto archive is packed");
        return Ok(());
    }
    let commit = locked_commit(repo)?;
    if provenance["commit"].as_str() != Some(commit.as_str()) {
        return Err("the built Teto is not the commit native-bridge-lock.json pins".into());
    }
    for required in REQUIRED {
        if !product.join(required).is_file() {
            return Err(format!("missing Teto output {required}").into());
        }
    }
    let base = base(repo)?;
    let archive = name(&commit, &base);
    let top = archive.trim_end_matches(".tar.zst");
    let staging = tempfile::Builder::new()
        .prefix(".teto-")
        .tempdir_in(output)?;
    let root = staging.path().join(top);
    for directory in ["system/lib64/arm64", "system/bin/arm64", "system/etc"] {
        fs::create_dir_all(root.join(directory))?;
    }
    let mut copy = Command::new("cp");
    copy.arg("-a");
    for entry in fs::read_dir(product.join("system/lib64"))? {
        let name = entry?.file_name().to_string_lossy().into_owned();
        if name.starts_with("libberberis_") && name.ends_with(".so") {
            copy.arg(product.join("system/lib64").join(name));
        }
    }
    run(copy.arg(root.join("system/lib64")))?;
    for directory in ["system/lib64/arm64", "system/bin/arm64"] {
        run(Command::new("cp")
            .arg("-a")
            .arg(product.join(directory).join("."))
            .arg(root.join(directory)))?;
    }
    fs::copy(
        product.join("system/etc/ld.config.arm64.txt"),
        root.join("system/etc/ld.config.arm64.txt"),
    )?;
    let source = cache.join("aosp-source/frameworks/libs/binary_translation");
    for notice in ["LICENSE", "NOTICE"] {
        fs::copy(source.join(notice), root.join(notice))?;
    }
    fs::write(
        root.join("teto.json"),
        serde_json::to_vec_pretty(&serde_json::json!({
            "source": SOURCE,
            "commit": commit,
            "target": "x86_64",
            "android_release": base.android,
            "aosp_ci_build_number": base.build_number,
            "aosp_ci_build_id": base.build_id,
            "native_bridge": "libberberis_arm64.so",
        }))?,
    )?;
    fs::write(
        root.join("README"),
        format!(
            "Teto {commit}, built by Droidloom.\n\n\
             Android x86_64 libraries for Android {} (AOSP CI build {}, {}), \
             not ordinary Linux programs: the proxies link against that base's \
             system libraries.\n\nThe paths mirror the system partition. Android \
             loads it with ro.dalvik.vm.native.bridge=libberberis_arm64.so and \
             ro.dalvik.vm.isa.arm64=x86_64.\n\nSource: {SOURCE}/tree/{commit}\n",
            base.android, base.build_number, base.build_id
        ),
    )?;
    // Same inputs, same bytes: fixed order, owners, times and modes.
    let partial = output.join(format!(".{archive}.partial"));
    run(Command::new("tar")
        .args([
            "--sort=name",
            "--mtime=@0",
            "--owner=0",
            "--group=0",
            "--numeric-owner",
            "--mode=u+rwX,go+rX,go-w",
            "--format=gnu",
            "--use-compress-program=zstd -19 --no-progress",
            "-cf",
        ])
        .arg(&partial)
        .arg("-C")
        .arg(staging.path())
        .arg(top))?;
    fs::rename(&partial, output.join(&archive))?;
    eprintln!("Teto archive ready: {archive}");
    Ok(())
}

/// The Teto archive a build packed beside its packages, if any.
pub(crate) fn archive(output: &Path) -> Result<Option<PathBuf>> {
    let mut found = Vec::new();
    for entry in fs::read_dir(output)? {
        let entry = entry?;
        if is_archive(&entry.file_name().to_string_lossy()) {
            found.push(entry.path());
        }
    }
    match found.len() {
        0 => Ok(None),
        1 => Ok(found.pop()),
        _ => Err(format!("more than one Teto archive in {}", output.display()).into()),
    }
}

fn is_archive(name: &str) -> bool {
    name.starts_with(PREFIX) && name.ends_with(SUFFIX)
}

/// The Pages list of every published Teto archive, newest first, and a
/// `latest.json` for scripts. Teto's README links here.
pub(crate) fn page(release: &serde_json::Value, downloads: &str, site: &Path) -> Result<()> {
    let mut assets: Vec<(&str, &str, Option<&str>)> = release["assets"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|asset| {
            let name = asset["name"].as_str()?;
            is_archive(name).then(|| {
                (
                    name,
                    asset["created_at"].as_str().unwrap_or(""),
                    asset["digest"].as_str(),
                )
            })
        })
        .collect();
    if assets.is_empty() {
        return Ok(());
    }
    // ISO 8601 times sort as text.
    assets.sort_by(|a, b| b.1.cmp(a.1).then(b.0.cmp(a.0)));
    let directory = site.join("teto");
    fs::create_dir_all(&directory)?;
    let rows: String = assets
        .iter()
        .map(|(name, created, digest)| {
            let date = created.get(..10).unwrap_or("");
            let digest = digest
                .map(|d| format!("<br><code>{d}</code>"))
                .unwrap_or_default();
            format!("<li><a href=\"{downloads}/{name}\">{name}</a> {date}{digest}</li>\n")
        })
        .collect();
    fs::write(
        directory.join("index.html"),
        format!(
            "<!doctype html><html lang=\"en\"><meta charset=\"utf-8\"><title>Teto builds</title>\n\
             <h1>Teto builds</h1>\n\
             <p><a href=\"{SOURCE}\">Teto</a> is the ARM64 translator Droidloom's x86_64 image carries. \
             Each archive is the translator, its proxies and the ARM64 guest libraries exactly as \
             Droidloom installs them, built from the Teto commit in its name.</p>\n\
             <p>These are Android x86_64 libraries for the Android release and AOSP CI base build in \
             the name, not ordinary Linux programs: they load only in a matching Android. \
             <code>teto.json</code> and <code>README</code> inside say which.</p>\n\
             <ul>\n{rows}</ul>\n<p><a href=\"latest.json\">latest.json</a> names the newest.</p></html>\n"
        ),
    )?;
    let (name, _, digest) = assets[0];
    fs::write(
        directory.join("latest.json"),
        serde_json::to_vec_pretty(&serde_json::json!({
            "name": name,
            "url": format!("{downloads}/{name}"),
            "digest": digest,
        }))?,
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn archive_names_carry_commit_and_base_and_pages_list_newest_first() {
        let base = Base {
            android: "17".into(),
            build_number: "15885347".into(),
            build_id: "CP2A.260605.016".into(),
        };
        let name = name("917021cf3ecd077eb1581146a79d2265011755b8", &base);
        assert_eq!(name, "teto-917021cf3ecd-android17-15885347-x86_64.tar.zst");
        assert!(is_archive(&name));
        assert!(!is_archive("droidloom-image-1.2.3-4-x86_64.pkg.tar.zst"));

        let temp = tempfile::tempdir().unwrap();
        assert!(archive(temp.path()).unwrap().is_none());
        fs::write(temp.path().join(&name), "teto").unwrap();
        fs::write(
            temp.path().join("droidloom-image-1-1-x86_64.pkg.tar.zst"),
            "",
        )
        .unwrap();
        assert_eq!(archive(temp.path()).unwrap(), Some(temp.path().join(&name)));

        let site = temp.path().join("site");
        page(&serde_json::json!({"assets": []}), "https://d", &site).unwrap();
        assert!(!site.join("teto").exists());
        page(
            &serde_json::json!({"assets": [
                {"name": "teto-aaaaaaaaaaaa-android17-1-x86_64.tar.zst", "created_at": "2026-11-01T00:00:00Z"},
                {"name": "droidloom-image-1-1-x86_64.pkg.tar.zst", "created_at": "2026-11-30T00:00:00Z"},
                {"name": name, "created_at": "2026-11-29T00:00:00Z", "digest": "sha256:00"},
            ]}),
            "https://d",
            &site,
        )
        .unwrap();
        let latest: serde_json::Value =
            serde_json::from_slice(&fs::read(site.join("teto/latest.json")).unwrap()).unwrap();
        assert_eq!(latest["name"], name.as_str());
        assert_eq!(latest["url"], format!("https://d/{name}").as_str());
        let index = fs::read_to_string(site.join("teto/index.html")).unwrap();
        assert!(index.find(&name).unwrap() < index.find("teto-aaaaaaaaaaaa").unwrap());
        assert!(!index.contains("droidloom-image"));
    }
}
