//! Debian and RPM packages, made from the finished pacman packages: the same
//! files, with each system's own dependencies and package scripts. droidloom-base
//! and droidloom-gapps are converted once and reused while their version stays.
use super::{
    Architecture, Result, Version,
    base::{Decision, sha256},
    build_workspace,
    gapps::download,
    limit_memory, podman, run,
    shipping::DOWNLOADS,
};
use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
};

/// Ubuntu 24.04's, the oldest supported system's. A program linked against a
/// newer one does not start there.
const GLIBC: u32 = 39;
const HELPER: &str = "/usr/lib/droidloom/droidloom-package-helper";

/// What only pacman reads.
const PACMAN_ONLY: [&str; 4] = [".BUILDINFO", ".MTREE", ".PKGINFO", "usr/share/libalpm"];

const DEBIAN_DEPENDS: &str = "libc6 (>= 2.39), libgcc-s1, libgbm1, libdrm2, libwayland-client0, \
libxkbcommon0, libpipewire-0.3-0t64, libvulkan1, pipewire, systemd, polkitd, pkexec, util-linux, \
e2fsprogs, iproute2, nftables, iptables, adb, kmod, tar, zstd";
const DEBIAN_RECOMMENDS: &str = "wireplumber, mesa-vulkan-drivers";
/// Libraries by their sonames: Fedora and openSUSE name the packages
/// differently, and rpm provides the sonames on both. pkexec by its path: it is
/// in Fedora's polkit and a package of its own on openSUSE. Leap 16 has no
/// iptables-nft; suggested, Fedora still takes it over iptables-legacy.
const RPM_REQUIRES: &str = "glibc >= 2.39, libgcc_s.so.1()(64bit), libgbm.so.1()(64bit), \
libdrm.so.2()(64bit), libwayland-client.so.0()(64bit), libxkbcommon.so.0()(64bit), \
libpipewire-0.3.so.0()(64bit), libvulkan.so.1()(64bit), pipewire, systemd, polkit, \
/usr/bin/pkexec, util-linux, e2fsprogs, iproute, nftables, (iptables-nft or iptables), \
android-tools, kmod, tar, zstd";
const RPM_RECOMMENDS: &str = "wireplumber, mesa-vulkan-drivers";
const RPM_SUGGESTS: &str = "iptables-nft";

/// What a pacman package says about itself.
struct Package {
    name: String,
    version: String,
    release: String,
    description: String,
    license: String,
    built: String,
    /// Other Droidloom packages: name, and comparison with version when given.
    depends: Vec<(String, Option<(String, String)>)>,
    /// Conflicting Droidloom packages (such as droidloom-gapps vs droidloom-microg).
    conflicts: Vec<String>,
}

impl Package {
    fn parse(info: &str) -> Result<Self> {
        let values = |key: &str| {
            info.lines()
                .filter_map(|line| line.split_once(" = "))
                .filter(|(name, _)| *name == key)
                .map(|(_, value)| value.to_owned())
                .collect::<Vec<_>>()
        };
        let one = |key: &str| {
            values(key)
                .into_iter()
                .next()
                .ok_or_else(|| format!("the pacman package names no {key}"))
        };
        let version = one("pkgver")?;
        let (version, release) = version
            .rsplit_once('-')
            .ok_or("the pacman package has no release")?;
        // The GUI is pacman only for now: Debian's and Fedora's runtime goes
        // without it.
        let depends = values("depend")
            .into_iter()
            .filter(|name| name.starts_with("droidloom-") && name != "droidloom-gui")
            .map(|name| match name.find(['<', '>', '=']) {
                None => (name, None),
                Some(at) => {
                    let (name, constraint) = name.split_at(at);
                    let digits = constraint
                        .find(|c: char| !"<>=".contains(c))
                        .unwrap_or(constraint.len());
                    let (comparison, version) = constraint.split_at(digits);
                    (
                        name.to_owned(),
                        Some((comparison.to_owned(), version.to_owned())),
                    )
                }
            })
            .collect();
        let conflicts = values("conflict")
            .into_iter()
            .filter(|name| name.starts_with("droidloom-"))
            .collect();
        Ok(Self {
            name: one("pkgname")?,
            description: one("pkgdesc")?,
            license: values("license").join(" AND "),
            built: one("builddate")?,
            version: version.to_owned(),
            release: release.to_owned(),
            depends,
            conflicts,
        })
    }
    fn runtime(&self) -> bool {
        self.name == "droidloom-runtime"
    }
    fn debian_file(&self) -> String {
        format!("{}_{}-{}_amd64.deb", self.name, self.version, self.release)
    }
    /// `.fedora` tells these from the first ones published, in RPM format 6.
    fn rpm_file(&self) -> String {
        format!(
            "{}-{}-{}.fedora.x86_64.rpm",
            self.name, self.version, self.release
        )
    }
    fn control(&self, kilobytes: u64) -> String {
        let mut depends: Vec<String> = self
            .depends
            .iter()
            .map(|(name, constraint)| match constraint {
                None => name.clone(),
                Some((comparison, version)) => {
                    // Debian writes strictly smaller and larger twice.
                    let comparison = match comparison.as_str() {
                        "<" => "<<",
                        ">" => ">>",
                        other => other,
                    };
                    format!("{name} ({comparison} {version})")
                }
            })
            .collect();
        let mut recommends = String::new();
        if self.runtime() {
            depends.push(DEBIAN_DEPENDS.into());
            recommends = format!("Recommends: {DEBIAN_RECOMMENDS}\n");
        }
        let depends = if depends.is_empty() {
            String::new()
        } else {
            format!("Depends: {}\n", depends.join(", "))
        };
        let conflicts = if self.conflicts.is_empty() {
            String::new()
        } else {
            format!("Conflicts: {}\n", self.conflicts.join(", "))
        };
        format!(
            "Package: {}\nVersion: {}-{}\nArchitecture: amd64\nMaintainer: Doctor Logix <doctor.logix@gmail.com>\nInstalled-Size: {kilobytes}\n{depends}{conflicts}{recommends}Section: otherosfs\nPriority: optional\nHomepage: https://github.com/denialwm/droidloom\nDescription: {}\n",
            self.name, self.version, self.release, self.description
        )
    }
    /// Debian's package scripts: Droidloom stops before its files change and
    /// is configured again after. `helper` is missing on a first installation.
    fn debian_scripts(&self) -> Vec<(&'static str, String)> {
        let stop = format!("[ ! -x {HELPER} ] || {HELPER} before-upgrade\n");
        let configure = format!(
            "if [ \"$1\" = configure ] && [ -x {HELPER} ]; then\n  if [ -d /run/systemd/system ]; then\n    systemctl daemon-reload\n    deb-systemd-invoke --user daemon-reload || :\n  fi\n  {HELPER} after-install\nfi\n"
        );
        let script = |body: &str| format!("#!/bin/sh\nset -e\n{body}");
        match self.name.as_str() {
            "droidloom-runtime" => vec![
                ("preinst", script(&stop)),
                (
                    "prerm",
                    script(&format!("[ \"$1\" != remove ] || {HELPER} before-remove\n")),
                ),
                ("postinst", script(&configure)),
            ],
            "droidloom-gapps" | "droidloom-microg" => vec![
                ("preinst", script(&stop)),
                ("prerm", script(&stop)),
                ("postinst", script(&configure)),
            ],
            _ => vec![("preinst", script(&stop))],
        }
    }
    fn spec(&self, archive: &Path) -> String {
        let mut requires: String = self
            .depends
            .iter()
            .map(|(name, constraint)| match constraint {
                None => format!("Requires: {name}\n"),
                Some((comparison, version)) => {
                    format!("Requires: {name} {comparison} {version}\n")
                }
            })
            .collect();
        for conflict in &self.conflicts {
            requires.push_str(&format!("Conflicts: {conflict}\n"));
        }
        let stop = format!("[ ! -x {HELPER} ] || {HELPER} before-upgrade\n");
        let configure = format!("[ ! -x {HELPER} ] || {HELPER} after-install\n");
        let mut scripts = format!("%pre\n{stop}\n");
        if self.runtime() {
            requires.push_str(&format!(
                "Requires: {RPM_REQUIRES}\nRecommends: {RPM_RECOMMENDS}\nSuggests: {RPM_SUGGESTS}\n"
            ));
            // Files under /usr/share/selinux load only through semodule.
            scripts.push_str(&format!(
                "%preun\n[ \"$1\" -ne 0 ] || {HELPER} before-remove\n\n%postun\nif [ \"$1\" -eq 0 ] && command -v semodule >/dev/null; then\n  semodule -X 200 -r droidloom >/dev/null 2>&1 || :\nfi\n\n%posttrans\nif command -v semodule >/dev/null; then\n  semodule -X 200 -i /usr/share/selinux/packages/droidloom.cil || :\nfi\n{configure}\n"
            ));
        } else if matches!(self.name.as_str(), "droidloom-gapps" | "droidloom-microg") {
            scripts.push_str(&format!("%preun\n{stop}\n%posttrans\n{configure}\n"));
        }
        format!(
            "Name: {}\nVersion: {}\nRelease: {}\nSummary: {}\nLicense: {}\nURL: https://github.com/denialwm/droidloom\nAutoReqProv: no\n{requires}\n%description\n{}.\n\n%install\nmkdir -p %{{buildroot}}\nbsdtar -xf '{}' -C %{{buildroot}} {}\n{}\ncd %{{buildroot}}\n# Directories other packages own stay theirs.\nfind . -mindepth 1 \\( ! -type d -o -path '*/droidloom*' \\) -printf '%%y %%P\\n' | sed -e 's|^d |%%dir /|' -e 's|^[^%%] /*|/|' -e 's|^/etc/|%%config(noreplace) /etc/|' >%{{_topdir}}/files\n\n%files -f %{{_topdir}}/files\n%defattr(-,root,root,-)\n\n{scripts}",
            self.name,
            self.version,
            self.release,
            self.description,
            self.license,
            self.description,
            archive.display(),
            PACMAN_ONLY
                .map(|path| format!("--exclude={path}"))
                .join(" "),
            if self.runtime() {
                "install -Dm644 /source/packaging/fedora/droidloom.cil %{buildroot}/usr/share/selinux/packages/droidloom.cil"
            } else {
                ""
            },
        )
    }
}

fn info(archive: &Path) -> Result<Package> {
    let output = Command::new("bsdtar")
        .arg("-xOf")
        .arg(archive)
        .arg(".PKGINFO")
        .output()?;
    if !output.status.success() {
        return Err(format!("{} is not a pacman package", archive.display()).into());
    }
    Package::parse(&String::from_utf8(output.stdout)?)
}

/// The newest glibc 2.x a listing of dynamic symbols asks for.
fn newest_glibc(symbols: &str) -> u32 {
    symbols
        .split("GLIBC_2.")
        .skip(1)
        .filter_map(|rest| {
            let digits = rest
                .find(|c: char| !c.is_ascii_digit())
                .unwrap_or(rest.len());
            rest[..digits].parse().ok()
        })
        .max()
        .unwrap_or(0)
}

fn check_programs(tree: &Path) -> Result<()> {
    let mut programs = vec![tree.join(HELPER.trim_start_matches('/'))];
    for entry in fs::read_dir(tree.join("usr/bin"))? {
        programs.push(entry?.path());
    }
    for program in programs {
        let output = Command::new("objdump").arg("-T").arg(&program).output()?;
        if !output.status.success() {
            return Err(format!("cannot read {}", program.display()).into());
        }
        let needed = newest_glibc(&String::from_utf8_lossy(&output.stdout));
        if needed > GLIBC {
            return Err(format!(
                "{} needs glibc 2.{needed}; Ubuntu 24.04 has 2.{GLIBC}",
                program.display()
            )
            .into());
        }
    }
    Ok(())
}

fn debian(package: &Package, archive: &Path, work: &Path, output: &Path) -> Result<()> {
    let tree = tempfile::Builder::new().prefix("deb-").tempdir_in(work)?;
    let root = tree.path().join("root");
    fs::create_dir(&root)?;
    run(Command::new("bsdtar")
        .arg("-xf")
        .arg(archive)
        .arg("-C")
        .arg(&root)
        .args(PACMAN_ONLY.map(|path| format!("--exclude={path}"))))?;
    if package.runtime() {
        check_programs(&root)?;
    }
    let documents = root.join("usr/share/doc").join(&package.name);
    fs::create_dir_all(&documents)?;
    fs::write(
        documents.join("copyright"),
        format!(
            "License: {}\nThe notices are in /usr/share/licenses.\n",
            package.license
        ),
    )?;
    let size = Command::new("du")
        .args(["-s", "--apparent-size", "--block-size=1024"])
        .arg(&root)
        .output()?;
    let size = String::from_utf8(size.stdout)?
        .split_whitespace()
        .next()
        .ok_or("du printed no size")?
        .parse()?;
    let control = root.join("DEBIAN");
    fs::create_dir(&control)?;
    fs::write(control.join("control"), package.control(size))?;
    let menu = "etc/xdg/menus/applications-merged/droidloom.menu";
    if root.join(menu).is_file() {
        fs::write(control.join("conffiles"), format!("/{menu}\n"))?;
    }
    for (name, body) in package.debian_scripts() {
        let path = control.join(name);
        fs::write(&path, body)?;
        run(Command::new("chmod").arg("755").arg(path))?;
    }
    run(Command::new("dpkg-deb")
        .env("SOURCE_DATE_EPOCH", &package.built)
        .args(["--root-owner-group", "-Zzstd", "-z9", "--build"])
        .arg(&root)
        .arg(output.join(package.debian_file())))
}

fn rpm(package: &Package, archive: &Path, work: &Path, output: &Path) -> Result<()> {
    let top = tempfile::Builder::new().prefix("rpm-").tempdir_in(work)?;
    let spec = top.path().join("package.spec");
    fs::write(&spec, package.spec(archive))?;
    let define = |name: &str, value: &str| ["--define".to_owned(), format!("{name} {value}")];
    run(Command::new("rpmbuild")
        .env("SOURCE_DATE_EPOCH", &package.built)
        .args(["-bb", "--target", "x86_64"])
        .args(define("_topdir", &top.path().display().to_string()))
        .args(define("_tmppath", &top.path().display().to_string()))
        // The files are finished: nothing strips, links or compresses them.
        .args(define("__os_install_post", "%{nil}"))
        .args(define("debug_package", "%{nil}"))
        .args(define("_build_id_links", "none"))
        .args(define("_binary_payload", "w9T0.zstdio"))
        // rpm-ostree (Bazzite, Silverblue) cannot read format 6.
        .args(define("_rpmformat", "4"))
        .args(define("use_source_date_epoch_as_buildtime", "1"))
        .args(define("clamp_mtime_to_source_date_epoch", "1"))
        .args(define("_buildhost", "droidloom"))
        .arg(&spec))?;
    let built = format!(
        "{}-{}-{}.x86_64.rpm",
        package.name, package.version, package.release
    );
    fs::copy(
        top.path().join("RPMS/x86_64").join(built),
        output.join(package.rpm_file()),
    )?;
    Ok(())
}

/// The APT and DNF indexes of the packages in `output`, unsigned. APT's goes to
/// the GitHub release beside the packages; DNF's, on Pages, names them there.
fn index(output: &Path) -> Result<()> {
    let index = output.join("index");
    let apt = index.join("apt");
    fs::create_dir_all(&apt)?;
    let mut list = String::new();
    let mut packages = fs::read_dir(output)?
        .map(|entry| entry.map(|entry| entry.path()))
        .collect::<std::io::Result<Vec<_>>>()?;
    packages.retain(|path| path.extension().is_some_and(|extension| extension == "deb"));
    packages.sort();
    for path in packages {
        let file = path.file_name().unwrap_or_default().to_string_lossy();
        let control = Command::new("dpkg-deb")
            .arg("--field")
            .arg(&path)
            .output()?;
        if !control.status.success() {
            return Err(format!("cannot read {file}").into());
        }
        list.push_str(&format!(
            "{}Filename: {file}\nSize: {}\nSHA256: {}\n\n",
            String::from_utf8(control.stdout)?,
            fs::metadata(&path)?.len(),
            sha256(&path)?
        ));
    }
    fs::write(apt.join("Packages"), &list)?;
    let date = Command::new("date")
        .env("LC_ALL", "C")
        .args(["-u", "+%a, %d %b %Y %H:%M:%S UTC"])
        .output()?;
    fs::write(
        apt.join("Release"),
        format!(
            "Origin: Droidloom\nLabel: Droidloom\nSuite: stable\nDate: {}\nArchitectures: amd64\nDescription: Android applications in native Wayland windows\nSHA256:\n {} {} Packages\n",
            String::from_utf8(date.stdout)?.trim(),
            sha256(&apt.join("Packages"))?,
            list.len()
        ),
    )?;
    let fedora = index.join("rpm/x86_64");
    fs::create_dir_all(&fedora)?;
    run(Command::new("createrepo_c")
        .args([
            "--checksum",
            "sha256",
            "--baseurl",
            DOWNLOADS,
            "--outputdir",
        ])
        .arg(&fedora)
        .arg(output))?;
    // zypper ignores the packages' own address in the index and looks for them
    // beside it. With this list it goes on to where they are.
    fs::write(
        fedora.join("mirrorlist"),
        format!("https://denialwm.github.io/droidloom/rpm/x86_64/\n{DOWNLOADS}/\n"),
    )?;
    Ok(())
}

/// In the builder: converts every pacman package in `packages`, then writes the
/// indexes of everything in `output`.
pub fn in_container(packages: &Path, work: &Path, output: &Path) -> Result<()> {
    for entry in fs::read_dir(packages)? {
        let archive = entry?.path();
        let package = info(&archive)?;
        debian(&package, &archive, work, output)?;
        rpm(&package, &archive, work, output)?;
    }
    index(output)
}

/// The Debian and RPM files of a pacman package file.
fn converted(file: &str) -> Result<[String; 2]> {
    let parts = file
        .strip_suffix("-x86_64.pkg.tar.zst")
        .and_then(|name| name.rsplit_once('-'))
        .and_then(|(name, release)| Some((name.rsplit_once('-')?, release)));
    let Some(((name, version), release)) = parts else {
        return Err(format!("{file} is not an x86_64 package").into());
    };
    Ok([
        format!("{name}_{version}-{release}_amd64.deb"),
        format!("{name}-{version}-{release}.fedora.x86_64.rpm"),
    ])
}

fn link(from: &Path, to: &Path) -> Result<()> {
    if fs::hard_link(from, to).is_err() {
        fs::copy(from, to)?;
    }
    Ok(())
}

/// Where a release's Debian and RPM packages and their indexes are.
pub fn output(repo: &Path, version: &Version) -> PathBuf {
    repo.join("dist/distros").join(version.directory())
}

/// This release's Debian and RPM packages.
pub fn packages(repo: &Path, version: &Version) -> Result<Vec<PathBuf>> {
    let mut packages = fs::read_dir(output(repo, version))?
        .map(|entry| entry.map(|entry| entry.path()))
        .collect::<std::io::Result<Vec<_>>>()?;
    packages.retain(|path| path.is_file());
    packages.sort();
    Ok(packages)
}

/// Makes this release's x86_64 Debian and RPM packages. The Android base and
/// the Google apps keep the files they were first published with.
pub fn release(repo: &Path) -> Result<()> {
    let version = Version::read(repo, Architecture::X86_64)?;
    let packages = version.output(repo);
    let decision = Decision::read(&packages.join("base.json"))?;
    let work = build_workspace(repo)?;
    let cache = work.join("distros");
    fs::create_dir_all(&cache)?;
    let output = output(repo, &version);
    if output.exists() {
        fs::remove_dir_all(&output)?;
    }
    fs::create_dir_all(&output)?;
    let staging = tempfile::Builder::new()
        .prefix("convert-")
        .tempdir_in(&work)?;

    let mut lasting = vec![decision.file()];
    for entry in fs::read_dir(&packages)? {
        let name = entry?.file_name().to_string_lossy().into_owned();
        // The GUI is pacman only for now.
        if !name.starts_with("droidloom-")
            || !name.ends_with(".pkg.tar.zst")
            || name.starts_with("droidloom-gui-")
        {
            continue;
        }
        if name.starts_with("droidloom-gapps-") || name.starts_with("droidloom-microg-") {
            lasting.push(name);
        } else if name != decision.file() {
            link(&packages.join(&name), &staging.path().join(&name))?;
        }
    }
    let mut kept = Vec::new();
    for file in &lasting {
        let names = converted(file)?;
        let mut ready = true;
        for name in &names {
            let path = cache.join(name);
            ready &= path.is_file() || download(&format!("{DOWNLOADS}/{name}"), &path)?;
        }
        if !ready {
            println!("{file} has no Debian and RPM packages yet; making them.");
            let archive = staging.path().join(file);
            if packages.join(file).is_file() {
                link(&packages.join(file), &archive)?;
            } else if !download(&format!("{DOWNLOADS}/{file}"), &archive)? {
                return Err(format!("cannot download the published {file}").into());
            }
        }
        for name in names {
            if ready {
                link(&cache.join(&name), &output.join(&name))?;
            }
            kept.push((name, ready));
        }
    }
    let uid = unsafe { libc::getuid() };
    let gid = unsafe { libc::getgid() };
    limit_memory()?;
    run(podman(&work)
        .args(["run", "--rm", "--cgroup-parent=builds.slice"])
        .args(["--userns=keep-id", "--user"])
        .arg(format!("{uid}:{gid}"))
        .args(["--env", "CARGO_TARGET_DIR=/build/driver"])
        .arg("--volume")
        .arg(format!("{}:/source:ro", repo.display()))
        .arg("--volume")
        .arg(format!("{}:/build:rw", work.join("build").display()))
        .arg("--volume")
        .arg(format!("{}:/packages:ro", staging.path().display()))
        .arg("--volume")
        .arg(format!("{}:/output:rw", output.display()))
        .arg("localhost/droidloom-arch-builder")
        .args(["cargo", "run", "--locked", "--release", "-j", "1"])
        .args(["-p", "droidloom-package", "--", "convert"]))?;
    for entry in fs::read_dir(&cache)? {
        let entry = entry?;
        if !kept
            .iter()
            .any(|(name, _)| entry.file_name() == name.as_str())
        {
            fs::remove_file(entry.path())?;
        }
    }
    for (name, ready) in kept {
        if !ready {
            let _ = fs::remove_file(cache.join(&name));
            link(&output.join(&name), &cache.join(&name))?;
        }
    }
    println!("Debian and RPM packages ready in {}", output.display());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const INFO: &str = "pkgname = droidloom-image\npkgver = 0.1.0-58\npkgdesc = Droidloom Android components\nbuilddate = 1\nlicense = GPL-3.0-or-later\nlicense = LicenseRef-Mesa\ndepend = droidloom-base=0.1.0-49\ndepend = glibc\n";

    #[test]
    fn droidloom_dependencies_keep_their_versions_and_pacmans_others_go() {
        let package = Package::parse(INFO).unwrap();
        let control = package.control(1);
        assert!(control.contains("Depends: droidloom-base (= 0.1.0-49)\n"));
        assert!(control.contains("Version: 0.1.0-58\n"));
        let spec = package.spec(Path::new("/packages/image"));
        assert!(spec.contains("Requires: droidloom-base = 0.1.0-49\n"));
        assert!(spec.contains("License: GPL-3.0-or-later AND LicenseRef-Mesa\n"));
        assert!(!spec.contains("Requires: glibc"));
    }

    #[test]
    fn the_runtime_goes_without_the_gui_outside_pacman() {
        let package = Package::parse(
            "pkgname = droidloom-runtime\npkgver = 0.1.0-69\npkgdesc = Droidloom\nbuilddate = 1\nlicense = GPL-3.0-or-later\ndepend = droidloom-image=0.1.0-69\ndepend = droidloom-gui\ndepend = glibc\n",
        )
        .unwrap();
        assert_eq!(package.depends.len(), 1);
        assert!(!package.control(1).contains("droidloom-gui"));
        assert!(
            !package
                .spec(Path::new("/packages/runtime"))
                .contains("droidloom-gui")
        );
    }

    #[test]
    fn rpm_libraries_are_named_as_fedora_and_opensuse_both_provide_them() {
        for requirement in RPM_REQUIRES.split(", ") {
            assert!(
                !requirement.starts_with("lib") || requirement.ends_with("()(64bit)"),
                "{requirement} is a package name"
            );
        }
        let runtime =
            Package::parse(&INFO.replace("droidloom-image", "droidloom-runtime")).unwrap();
        let spec = runtime.spec(Path::new("/packages/runtime"));
        assert!(spec.contains("libwayland-client.so.0()(64bit), "));
    }

    #[test]
    fn published_files_are_found_by_the_names_they_are_made_with() {
        let package = Package::parse(INFO).unwrap();
        assert_eq!(
            converted("droidloom-image-0.1.0-58-x86_64.pkg.tar.zst").unwrap(),
            [package.debian_file(), package.rpm_file()]
        );
        assert!(converted("droidloom-image-0.1.0-58-aarch64.pkg.tar.zst").is_err());
    }

    #[test]
    fn the_newest_glibc_counts() {
        assert_eq!(
            newest_glibc("(GLIBC_2.4) x\n(GLIBC_2.43) acosf\n(GLIBC_2.2.5) y"),
            43
        );
        assert_eq!(newest_glibc(""), 0);
    }

    #[test]
    fn microg_and_gapps_carry_conflicts_and_lifecycle_scripts() {
        let microg = Package::parse(
            "pkgname = droidloom-microg\npkgver = 0.3.19.252432-49\npkgdesc = Optional microG services\nbuilddate = 1\nlicense = Apache-2.0\ndepend = droidloom-runtime\ndepend = droidloom-image\nconflict = droidloom-gapps\n",
        )
        .unwrap();
        let control = microg.control(10);
        assert!(control.contains("Conflicts: droidloom-gapps\n"));
        assert_eq!(microg.debian_scripts().len(), 3);
        let spec = microg.spec(Path::new("/packages/microg"));
        assert!(spec.contains("Conflicts: droidloom-gapps\n"));
        assert!(spec.contains("%preun\n"));
        assert!(spec.contains("%posttrans\n"));
    }
}
