# Install Droidloom

This guide covers the preview packages for Arch Linux, Ubuntu, Debian, Fedora,
openSUSE and NixOS on x86_64, and for Arch Linux ARM on aarch64. They are all in the
[packages release](https://github.com/denialwm/droidloom/releases/tag/packages). To
produce the packages yourself, follow [BUILDING.md](BUILDING.md), then return
here.

## 1. Check prerequisites

- An x86_64 machine running Arch Linux, Ubuntu 24.04, Debian 13, Fedora 44 or
  NixOS 26.05 (or newer) or openSUSE Tumbleweed, or an aarch64 machine running Arch Linux ARM.
- A Wayland desktop. Ubuntu picks an X11 session on some NVIDIA machines: choose
  the Wayland one from the gear on the login screen.
- An AMD, Intel or NVIDIA GPU, or on aarch64 a Qualcomm Adreno through the
  kernel's `msm` driver (its GPU bound to `adreno` on newer mainline
  kernels) or an Arm Mali through `panthor` or `panfrost`. AMD,
  Intel, Adreno and Mali render natively. NVIDIA, on
  x86_64, renders through [GPU forwarding](gpu-forwarding.md) and needs the
  proprietary driver, version 555 or newer, with its Vulkan driver
  (`nvidia-utils` on Arch) and the `nvidia-drm` module. With several GPUs, setup picks NVIDIA when there is one;
  `droidloomctl gpu` lists them and chooses another.
- A working systemd user session and administrator access through sudo or polkit.
- At least 20 GiB free for packages, installed files and Android app data.
  The packages are about 975 MiB to download and 2.5 GiB installed, before apps.
  Most of that is `droidloom-base`, which an update downloads again only when
  Android's base partitions change.

Run the desktop commands below in a terminal **inside your Wayland session**, as
your ordinary user. Do not run `droidloomctl start` or app launches with sudo.

## 2. Install the packages

On every system but NixOS, install or update with the same script. `--gapps`
adds Google apps, or `--microg` adds microG instead:

```console
curl -fLO https://denialwm.github.io/droidloom/install.sh
less install.sh
sh install.sh --gapps   # or: sh install.sh --microg
```

Plain `sh install.sh` installs Droidloom without Google apps or microG. The script adds
Droidloom's repository to the system's package manager, so Droidloom updates
with the rest of the system from then on.

### Arch Linux and Arch Linux ARM

The script adds
`/etc/pacman.d/droidloom.conf` to pacman's configuration and runs `pacman -Syu
--needed droidloom-runtime droidloom-image` (with `droidloom-gapps` for
`--gapps`), with pacman's normal confirmation. This performs a full system upgrade to avoid partial Arch upgrades.
Run the same script again to update, or use your normal `sudo pacman -Syu`.
The repository is signed with the same key as the Ubuntu, Debian and Fedora
ones (`AE4108FA5E91E26BE0EE331E0F5B3AD16E023091`): the script adds it to pacman's
keyring with `pacman-key --add` and `--lsign-key`, and `SigLevel = Required`
checks the database and every package. Running the script again moves a
configuration from before signing over. Pages serves the package database; GitHub Releases serves the package archives.
On Arch Linux ARM (aarch64) the same script points pacman at the aarch64
repository.

To add the repository by hand instead, add the key that `install.sh` carries
(`sudo pacman-key --add KEYFILE`, then `sudo pacman-key --lsign-key
AE4108FA5E91E26BE0EE331E0F5B3AD16E023091`), put this at the end of
`/etc/pacman.conf`, then run `sudo pacman -Syu droidloom-runtime droidloom-image`:

```ini
[droidloom]
SigLevel = Required
Server = https://denialwm.github.io/droidloom/$arch
CacheServer = https://github.com/denialwm/droidloom/releases/download/packages
```

### Ubuntu, Debian, Fedora and openSUSE

The script adds a signed repository and installs `droidloom-runtime` and
`droidloom-image` from it with APT, DNF or zypper. Updates come with
`sudo apt upgrade`, `sudo dnf upgrade` or `sudo zypper dup`. Everything below works
as on Arch; where a command names pacman, use `install` or `remove` of `apt`, `dnf`
or `zypper` with the same package names.

To add the repository by hand instead, first check that the key's fingerprint is
`AE41 08FA 5E91 E26B E0EE 331E 0F5B 3AD1 6E02 3091`:

```console
curl -fLO https://denialwm.github.io/denial/denial-repo-key.asc
gpg --show-keys --with-fingerprint denial-repo-key.asc
```

On Ubuntu and Debian:

```console
sudo install -D -m 644 denial-repo-key.asc /etc/apt/keyrings/droidloom.asc
sudo tee /etc/apt/sources.list.d/droidloom.sources <<'END'
Types: deb
URIs: https://github.com/denialwm/droidloom/releases/download/packages
Suites: ./
Architectures: amd64
Signed-By: /etc/apt/keyrings/droidloom.asc
END
sudo apt update
sudo apt install droidloom-runtime droidloom-image
```

On Fedora:

```console
sudo install -D -m 644 denial-repo-key.asc /etc/pki/rpm-gpg/RPM-GPG-KEY-droidloom
sudo tee /etc/yum.repos.d/droidloom.repo <<'END'
[droidloom]
name=Droidloom
baseurl=https://denialwm.github.io/droidloom/rpm/$basearch
enabled=1
gpgcheck=0
repo_gpgcheck=1
gpgkey=file:///etc/pki/rpm-gpg/RPM-GPG-KEY-droidloom
END
sudo dnf install droidloom-runtime droidloom-image
```

On openSUSE, where zypper finds the packages through the mirror list:

```console
sudo install -D -m 644 denial-repo-key.asc /etc/pki/rpm-gpg/RPM-GPG-KEY-droidloom
sudo rpm --import /etc/pki/rpm-gpg/RPM-GPG-KEY-droidloom
sudo tee /etc/zypp/repos.d/droidloom.repo <<'END'
[droidloom]
name=Droidloom
mirrorlist=https://denialwm.github.io/droidloom/rpm/x86_64/mirrorlist
enabled=1
autorefresh=1
gpgcheck=0
repo_gpgcheck=1
gpgkey=file:///etc/pki/rpm-gpg/RPM-GPG-KEY-droidloom
END
sudo zypper install droidloom-runtime droidloom-image
```

Add `droidloom-gapps` (for Google apps) or `droidloom-microg` (for microG) to the last command.

### Bazzite, Silverblue and other image-based Fedoras

The same script works here. It layers the Fedora packages on the system with
`rpm-ostree`, so restart the computer before `droidloomctl start`. From then on
Droidloom updates with the system. To remove it, with its app launchers:

```console
droidloomctl stop
droidloom-applications --remove-managed
rpm-ostree uninstall droidloom-runtime droidloom-image
```

Add `droidloom-gapps` or `droidloom-microg` to the last command if installed.

### NixOS

Droidloom is a flake. Add it to your system's inputs and import its module:

```nix
{
  inputs.droidloom.url = "github:denialwm/droidloom/nixos";

  outputs = { nixpkgs, droidloom, ... }: {
    nixosConfigurations.HOSTNAME = nixpkgs.lib.nixosSystem {
      modules = [
        ./configuration.nix
        droidloom.nixosModules.default
        {
          programs.droidloom.enable = true;
          programs.droidloom.gapps = true; # or microg = true; leave both out for none
        }
      ];
    };
  };
}
```

`nix flake update droidloom` followed by `nixos-rebuild switch` updates it. The new
version runs from Droidloom's next start.

### Google apps and microG

`droidloom-gapps` holds Google Services Framework, Play services and Play
Store, for both architectures, about 500 MiB to download. `droidloom-microg`
holds open-source microG Services and microG Companion instead, for both
architectures, and conflicts with `droidloom-gapps`. `sh install.sh --gapps` or
`sh install.sh --microg` installs either; on an existing installation,
`sudo pacman -S droidloom-gapps` or `sudo pacman -S droidloom-microg` does the
same (installing one removes the other). Pacman upgrades it with the rest of
Droidloom.

Google apps and microG start with Android's storage and stay with it: they can
neither join storage where Android already started, nor switch in place, nor
leave it. On a new installation, or one where Android has never started,
installing the package is all it takes. Where Android already started, the
package says so and leaves that storage alone. To start over on new storage,
with Google apps or microG (or switching between them):

```console
sudo pacman -S droidloom-microg   # or droidloom-gapps
droidloomctl reset-data
```

or without either:

```console
sudo pacman -R droidloom-gapps    # or droidloom-microg
droidloomctl reset-data
```

`reset-data` asks for administrator rights, stops Droidloom, renames the
storage to `DATA_DIR.before-reset-DATE` and sets up new, empty storage, with
Google apps or microG when `droidloom-gapps` or `droidloom-microg` is
installed. Droidloom starts again on it if it was running. Android's apps,
their data and accounts stay in the renamed folder, never deleted:
`droidloomctl backup` before the reset keeps a copy as an archive too, which
`restore` can bring back later (only onto storage matching the same add-on).
The renamed folder keeps taking its space until you delete it.

With `droidloom-microg`, open **microG Settings** from the app launcher to
configure Cloud Messaging, location backends or a Google account, and install
your preferred Android app store (such as Aurora Store or F-Droid) directly.
Google uncertified-device registration (`droidloomctl google-id`) is only
needed with `droidloom-gapps`.

`droidloom-base` comes with them as a dependency.

When the Play Store says the device is not certified, open Droidloom's window
(`droidloom-gui`) and use **Google Play certification** (which reads the ID
automatically, copies it to the clipboard, opens Google's registration page,
and offers **Clear Play & restart**), or run from a terminal:

```console
droidloomctl google-id
```

It prints the ID Google asks for, the page to register it on and what to do
after. Google assigns the ID once Play services has reached it: if there is none
yet, the command says so. Droidloom has to be running. The ID belongs to your
Android, so leave it out of screenshots and bug reports.

For locally built packages, put one matching set in a directory and run:

```console
sudo pacman -U ./droidloom-runtime-*.pkg.tar.zst ./droidloom-image-*.pkg.tar.zst ./droidloom-base-*.pkg.tar.zst
```

Sudo allows pacman to install system files and dependencies and update its package
database. Runtime and image must have the same version and release; the image
names the base version it needs. A build that reused the published base packs
none: install that base from the repository.
Installation leaves Droidloom stopped. No compilation runs on the recipient's
machine when installing prebuilt packages.

## 3. Complete first-time setup and start Android

```console
droidloomctl start
```

On first start, Droidloom requests administrator authentication to create
configuration under `/etc/droidloom`, Android data under
`/var/lib/droidloom/users/<uid>/data`, and the permission rule for managing
`droidloomd.service`. Approve the prompt in your desktop authentication agent.
Subsequent starts do not need sudo.

If the authentication prompt is unavailable, run the setup helper explicitly
from your ordinary user's terminal, then retry start:

```console
sudo /usr/lib/droidloom/droidloom-package-helper setup --uid "$(id -u)" \
  --data-home "${XDG_DATA_HOME:-$HOME/.local/share}" \
  --state-home "${XDG_STATE_HOME:-$HOME/.local/state}"
droidloomctl start
```

This sudo command performs the same privileged setup described above. First boot
can take longer while Android initializes its data. `start` and `restart` wait
for Android readiness before printing `Droidloom is running; Android is ready`.
They show the observed boot stage: Android init, boot completion (including
runtime and boot-animation service states when available), and Droidloom's input
and task services. These are readiness observations, not a percentage estimate.

Boot readiness has a 120-second deadline. While a command waits, progress is
repeated every 10 seconds with elapsed time and the remaining request budget.
Application listing, launch and installation identify their operation after
boot, with a separate bounded execution time. A lifecycle request, including
time queued behind another request, stops waiting after 250 seconds. Service
startup is a separate step bounded at 160 seconds; authentication prompts wait
for your response.

Stopping `droidloom.service` stops the lifecycle daemon directly. A pending
Android readiness wait or framework reply is cancelled before cell teardown,
so logout does not wait for its 120-second request deadline. Disconnecting a
control client also cancels those waits; Android itself keeps running unless
a stop was requested. Graceful cell teardown can still take about ten seconds.

If Android does not become ready, the command exits with `Android looks stuck`,
the last observed boot stage, and journal commands. A readiness timeout does not
stop Android. After inspecting the logs you can follow its progress again:

```console
droidloomctl wait
```

Use `droidloomctl start --no-wait` when you only want to start the services;
its success message explicitly says Android readiness has not been checked.
`--json` keeps a single JSON result on stdout and suppresses progress messages.
If a request times out while an app operation is in progress, it may still finish
in the background; check its result before retrying.

After that first start, Android starts with your graphical session. To turn that
off, and to turn it on again:

```console
systemctl --user disable droidloom.service
systemctl --user enable droidloom.service
```

Settings on Denial has the same switch. A compositor started without
a systemd session (`graphical-session.target`), such as plain Hyprland or Sway,
needs `droidloomctl start` among its startup commands.

While Droidloom is running, an event-driven recovery service watches the Android
cell owner. If the cell or lifecycle daemon crashes, it starts Android again
after five seconds; presenter crashes use the main service’s restart policy.
Five rapid recovery failures within five minutes stop further attempts to avoid
a crash loop. Inspect `journalctl --user -u droidloom-recovery.service`, then use
`systemctl --user reset-failed droidloom-recovery.service` and
`droidloomctl restart` after correcting the cause. An intentional
`droidloomctl stop` stops recovery too. Recovery restores Android, not unsaved
application state. This watches process exits; a live but hung Android process
still needs diagnosis.

Each start shows a “Droidloom is starting” notification. Recovery follows
Android's boot and closes it once Android is ready; if Android does not start,
the notification says why and stays until dismissed.

## 4. Try a built-in app

```console
droidloomctl applications
droidloomctl launch com.android.settings
```

A separate Settings window should appear. Optionally set Android's density;
160 DPI was used for the desktop preview tests:

```console
droidloomctl dpi 160
```

DPI is the density at output scale 1: a window on an output of scale 1.25
gets 1.25 × DPI. Without it, windows get 230 per unit of scale.

For one screen, name its connector. Droidloom's window lists the screens
with their names, under App size, when there are several:

```console
droidloomctl dpi 140 --output DSI-1
```

It wins over the density of every screen, until **Reset** in the window.

The density persists. Desktop tiling determines the window's available size.

## 5. Install an APK

The installation command accepts a **single, standalone APK**. Native x86_64
APKs and apps without native libraries remain preferred. Revision 15 adds
experimental ARM64 support through the source-built Digitalis/Berberis translator.
ARM32 apps are unsupported; ARM64 compatibility and performance vary by app.

Download the APK from its publisher or another source you trust. Keep it on the
Linux host; you do not need to copy it into Android first.

Start Droidloom, then install the APK as your ordinary desktop user:

```console
droidloomctl start
droidloomctl install "$HOME/Downloads/application.apk"
```

No sudo is needed for installation. The client opens the APK with your permissions
and passes its file descriptor to the authenticated runtime daemon, which feeds
it to Android's package manager. The command waits for boot readiness, updates
an existing app while retaining its data, and reports success only when Android
confirms installation. The desktop catalog refreshes automatically.

Use `--user <id>` to select an Android user (default: `0`), or `--json` for a
machine-readable response. Files must be regular APK archives no larger than
2 GiB. Both `droidloomctl` and `droidloomd` must include the install command;
older preview packages need an update.

If installation reports `device is still booting`, wait and retry. An ABI error
usually means the APK needs an unsupported CPU architecture. A `.apkm`, `.apks`
or `.xapk` bundle is not a standalone APK: renaming it will not work. Split-package
and additional game-data installation are not covered by this preview guide.

Android writable storage uses ordinary host directories: `data_dir/data` is
mounted at `/data`, and `data_dir/metadata` at `/metadata`. App installations,
accounts, game downloads and emulated storage share the host filesystem's free
space. There is no writable disk image, fixed capacity or automatic resizing.
The parent is private to root; Android retains its normal inner ownership and
permissions. Read-only Android system/APEX artifacts remain image based.

An inherited syscall filter blocks filesystem-wide shutdown, freeze, trim,
quota changes and superblock remount/reconfiguration before Android starts.
It applies to Android descendants, including native and compat processes;
ordinary per-file I/O, FUSE and graphics operations remain available. This is a
specific shared-filesystem guard, not a claim of a complete container sandbox.

Existing image-backed installations must be migrated explicitly, with Droidloom
stopped. The runtime refuses legacy images rather than creating empty app data:

```console
systemctl --user stop droidloom.service
sudo systemctl stop droidloomd.service
sudo droidloom-supervisor migrate-storage --source /var/lib/droidloom/users/1000/data --destination /var/lib/droidloom/users/1000/host-storage
```

Use the actual selected `data_dir` and an unused destination. The migration needs
`rsync`, `e2fsprogs` and `util-linux`; it refuses attached images, checks them
read-only, copies through read-only mounts in a private namespace, and verifies
file checksums, ownership, permissions, hard links and xattrs. It publishes the
new directory only after verification and retains the source images. Back up
`/etc/droidloom/cell.json`, change only `data_dir` to the new destination, then
start `droidloom.service`. Verify apps and accounts before retiring the old
backup. A rollback needs the previous runtime and configuration together.

## 6. Launch the installed app

The desktop catalog updates automatically. Find the app in your desktop launcher
or list its package and launcher activity:

```console
droidloomctl applications
droidloomctl launch com.whatsapp
```

Replace `com.whatsapp` with your app's package name. If explicit activity selection
is needed, use the component shown in the catalog:

```console
droidloomctl launch com.whatsapp --component com.whatsapp/com.whatsapp.Main
droidloomctl launch com.halfbrick.fruitninjafree \
  --component com.halfbrick.fruitninjafree/com.halfbrick.mortar.MortarGameLauncherActivity
```

These examples assume you installed WhatsApp or the tested Fruit Ninja 2.8.9
x86_64 APK. APKs are not bundled with Droidloom. Complete app registration and
first-run prompts yourself.

For games that choose their rendering size only at startup, set the initial
Android task resolution in pixels:

```console
droidloomctl launch com.hottagames.nte \
  --component com.hottagames.nte/com.epicgames.unreal.SplashActivity \
  --resolution 2560x1440
```

`--resolution WIDTHxHEIGHT` restarts that application and supplies its task
bounds before Android starts the activity. Each dimension must be between 1 and
16384. Ordinary launches keep their existing behavior. This sets the Android
launch size; game-specific rendering-scale settings remain under the app's control.

To keep a resolution in a generated `.desktop` launcher, append the option to
its `Exec=` line and add `X-Droidloom-Resolution=2560x1440` in the `[Desktop Entry]`
section. The catalog validates and preserves that key during refreshes, including
app updates, and regenerates the matching command-line option.

NTE 1.3.1 also needs its Unreal mobile render scale overridden: a 2560x1440
Android window alone still produced approximately 1440x792 game buffers. On the
tested installation, its existing Unreal launch-file reader accepts
`-mcsf=0 -mobileresx=2560 -mobileresy=1440` in
`/data/user/0/com.hottagames.nte/files/UnrealGame/HT/UECommandLine.txt`, appended
to the original project/map command line. Preserve an existing launch file before
changing it and restart only NTE afterward. Do not replace its encrypted
`GameUserSettings.ini` or `Engine.ini` with plain-text Unreal settings.
The native-resolution launch produced 2536x1392 game buffers inside the desktop's
2542x1397 decorated work area; fullscreen removes that work-area constraint.
This is an NTE-specific setup, separate from the general `--resolution` option.

## ADB access

While Droidloom runs, it automatically connects Android to your ordinary user's
local ADB server. The runtime package includes `android-tools`. Run these
commands as the same user who started Droidloom:

```console
adb devices -l
adb -s device:droidloom shell
adb -s device:droidloom install application.apk
```

The device appears as `10.177.0.2:5555`, with `model:Droidloom` and
`device:droidloom` in the detailed list. Android reports `ro.serialno=droidloom`;
standard ADB uses the connection address for a TCP transport's serial column.
Use `-s device:droidloom` for a stable selector, including when other Android
devices are attached. If Droidloom is your only device, plain `adb shell` works.

The connection is authenticated with your host's normal `~/.android/adbkey`.
Only its public key is projected into Android. The endpoint uses Android's
private network; Droidloom adds no LAN listener or inbound port forwarding.
It reconnects automatically after an ADB server restart and disconnects when
Droidloom stops, leaving your ADB server and other devices running.

Developer installations also need `/usr/bin/adb`, a writable home directory,
and a running systemd user manager for the configured cell owner. A new ADB
server runs in a separate `droidloom-adb-server.service` user unit, so stopping
Droidloom preserves that server. An existing ADB server is reused.
If these prerequisites are unavailable, Android still starts
and `journalctl -b -u droidloomd.service` reports `automatic ADB unavailable`.
Install `android-tools`, fix the owner's home permissions, then restart
Droidloom to prepare the key and connection. Custom ADB server addresses and
custom key directories are not selected by the system daemon.

## Isolate Android

Droidloom can make Android's root an ordinary user of your computer or phone:

```sh
droidloomctl isolation on
droidloomctl restart
```

It asks for administrator authentication. `droidloomctl isolation` shows the
choice, `droidloomctl isolation off` takes it back, and Android's apps and data
stay as they are either way. Denial's Settings has the same switch on its Android
page.

It is off by default because it is newer and less tested. It needs Linux 6.9 or
newer and Android's data on a file system with idmapped mounts, such as ext4,
f2fs, btrfs or xfs; turning it on checks both. With it, Android has no GPU memory
statistics and gives its services no disk priority of their own. An app that needs
root still gets Android's root.

## Stop, restart, upgrade and remove

```console
droidloomctl stop
droidloomctl start
```

Launching an app does not start a stopped runtime.
Stopping releases the runtime's resources and closes its Android windows.

To upgrade, install the new matching packages with the same `pacman -U`
command, then run `droidloomctl start`. The transaction stops Droidloom and retains
Android data. Installing an older pair restores software, not changes to app data.

To uninstall:

```console
sudo pacman -R droidloom-runtime droidloom-image droidloom-base
```

Sudo lets pacman stop the system service, remove package-owned files and update
its database. Removal cleans exported desktop launchers and the generated service
permission. **Android app data and personal configuration are retained**, so a
reinstall is not a factory reset. Back them up before any deliberate data reset
(see the next section).

## Back up and restore Android

```console
droidloomctl backup ~/android-backup.tar.zst
sudo droidloomctl restore ~/android-backup.tar.zst
```

A backup holds all of Android's storage: apps, their data, accounts and the
emulated storage. It leaves out the host folders shared into Android, which are
ordinary files in your home, and what apps keep in their `cache` folders,
which Android itself clears when storage runs low. Android stops while the backup is written and
starts again after. The file is a zstd-compressed tar whose first member lists
every entry with its owner, permissions, ACLs, extended attributes and SHA-256.
`backup` never overwrites an existing file; `-` writes to standard output, so
a phone can be backed up from another computer:

```console
ssh phone droidloomctl backup - > android-backup.tar.zst
ssh phone sudo droidloomctl restore - < android-backup.tar.zst
```

To start over on new, empty storage instead, `droidloomctl reset-data`
renames the current storage to `DATA_DIR.before-reset-DATE`; see
[Google apps](#google-apps).

`restore` needs root. It unpacks next to the current storage, checks every
entry against the list, and only then puts it in place. The storage it replaces
is renamed to `DATA_DIR.before-restore-DATE`, never deleted: remove it once the
restored apps and accounts work. A damaged or incomplete archive is refused and
the current storage stays as it was. Restore on the Droidloom release that
wrote the backup: Android's keys can fail to unlock on a different release,
and `restore` warns when the releases differ.

Android deletes every app, and its data, that its list of installed apps does
not name. Droidloom never lets it do that over a damaged list. It keeps older
copies of the list and reads the newest good one. When no copy can be read,
Droidloom stops before any app or its data is changed and says so: put a backup
back with `restore`, or restart `droidloomd` and start Droidloom again to have
Android read the list once more. Apps and data that a readable list does not
name are moved to `DATA_DIR/data/droidloom-set-aside`, never deleted. That
folder keeps taking its space until you delete it.

For launch failures, collect diagnostics before restarting:

```console
droidloomctl status
droidloomctl logs -n 500
droidloomctl crashes com.whatsapp
journalctl --user -u droidloom.service -n 100 --no-pager
journalctl -b -u droidloomd.service -n 200 --no-pager
```

These commands do not require sudo. Replace the example package in crash reports
with the failing app.
