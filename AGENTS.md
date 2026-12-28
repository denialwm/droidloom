# Working on Droidloom

## Updating Droidloom

An Android image-only update needs a Droidloom restart, not a reboot. ARM64
hosts need the ARM64 packages; the x86_64 desktop packages do not apply.

When Droidloom still runs on Android storage created by an earlier release,
start it on fresh storage rather than carrying that storage forward, even for
the direct `data`/`metadata` directories without images. Point `data_dir` in
`/etc/droidloom/cell.json` at a new `host-storage-YYYYMMDD` directory;
`droidloom-update apply` creates and prepares it. Leave the old directory on
disk untouched. The user signs in to their Google account again inside Android.
On 2026-10-19 storage from the 2026-10-16 release could not unlock user 0:
Keystore rejected the synthetic-password key as an invalid key blob, and
system_server restarted every 36 s.

## Play Store catalog reset

After changing Android capabilities, restarting Droidloom alone may leave stale
Play Store compatibility results. Inside Android, run
`/system/bin/cmd package clear --user 0 --cache-only com.android.vending`, then
`/system/bin/cmd activity force-stop com.android.vending` and reopen Play Store.
Clear only the cache; preserve Google account and app data.
The cache-only command needs Android root/system permissions. On the pinned
Android 17 build, plain ADB shell lacks `INTERNAL_DELETE_CACHE_FILES`; the
request is silently ignored and the command hangs. In that case, use Android
Settings → Apps → Google Play Store → Storage & cache → **Clear cache**, verify
the cache reaches zero, then force-stop Play Store and reopen the app listing.
Do not select **Clear storage**. See the exact recovery sequence in
`docs/BUILDING.md` under “Play Store catalog refresh”.

## Commands

- Build pacman packages: `cargo run --locked -j 1 -p droidloom-package -- build`
- Check packages: `cargo run --locked -j 1 -p droidloom-package -- check --packages dist/arch/<version-release>/<architecture>`
- Try an Android change on an x86_64 desktop (~6 min): the same build with
  `DROIDLOOM_PACKAGE_WORK=/mnt/puck/logix/droidloom/cache/arch`, the shipping
  worker's cache, while `runner status` says stopped. It builds the working
  tree, also in a worktree; link `dist` to
  `/mnt/puck/logix/droidloom/dist-gpu-forwarding` first, `/mnt/development`
  has no room for the pair. The pair carries the published release's version.
- Cross-build the aarch64 pair: `cargo run --locked -j 1 -p droidloom-package -- build --architecture aarch64 --sysroot PATH`
- Check Rust code: `cargo check --locked --workspace -j 1`
- Test packaging: `cargo test --locked -j 1 -p droidloom-update -p droidloom-package -p droidloom-package-support`
- Test runtime contracts: `cargo test --locked -j 1 -p droidloom-contracts`

Use focused tests for changed components. Keep two logical CPUs free across all
compiler processes; the Rust builder enforces this for nested Android builds.
Use Rust for new tooling; shell is reserved for required upstream interfaces and
PKGBUILD functions. Explain why administrator access is needed before requesting
it. Package builds use rootless Podman and need no host sudo.

## Phone release loop

Every ARM64 phone runs the aarch64 package pair, set up on the phone by
`droidloom-package-helper setup`: its user, UID, data folder and GPU come from
the phone, never from this checkout. A phone tries main's last commit as a
candidate package pair built on this workstation, only through the workspace's
build tool: merge into main first (workspace AGENTS.md, "Building for a
phone"), then `/mnt/development/denial-os/tools/build start droidloom DEVICE`
and `tools/build wait DEVICE`. It runs android-build, host-build,
`droidloom-update candidate-stage` and `droidloom-package candidate` with this
checkout's `.work` caches, so repeats are incremental. Never run those steps by
hand. The packages are the same for every phone; DEVICE only picks the lock
and the output folder, `/mnt/development/denial-os/builds/DEVICE/droidloom/latest`.

A candidate is pkgrel `R.N`: N commits after release R of
`packaging/arch/version.json`, after the published R and before R + 1.
Install them with `pacman -U`, with `droidloom-base` when the candidate packed
one (its Android partitions changed); the package hooks stop Droidloom and keep
its data and setup. Copy them with `cat FILE | ssh HOST 'cat > /tmp/NAME'`.
`pacman -Syu` goes back to the published release.

Google apps and microG are bound to the pinned Android base images, not to a
Droidloom release: one `droidloom-gapps` or `droidloom-microg` package serves
every release until the base (or `android/manifest/microg-lock.json`) moves,
and the supervisor checks the base's hashes at each start. With local add-ons
in `.work/gapps-arm64` or `.work/microg-arm64` (built once with
`droidloom-gapps build` or `build-microg`, see docs/BUILDING.md), the build
checks them against the candidate's Android images and packs them; a phone that
has the package needs it installed once. Releases publish both (`pacman -S
droidloom-gapps` or `pacman -S droidloom-microg`), pkgrel = the base's release.

The user's manager is reached as root with
`sudo -u USER XDG_RUNTIME_DIR=/run/user/UID DBUS_SESSION_BUS_ADDRESS=unix:path=/run/user/UID/bus systemctl --user`.
Android tools run with
`nsenter -t $(pgrep -o -f '^/init second_stage') -a /system/bin/TOOL`.

## AOSP patches

The folders under `android/` hold patches applied in the order of `PATCHES` in
`tools/droidloom-update/src/android.rs`, each to one project pinned in
`android/manifest/m2-sparse-source-lock.json`. `.work/arch/build/aosp-source/PROJECT`
is the unpatched checkout. To change a patch, add a detached worktree of that
checkout, apply the patch there and commit it, make the change and amend, then
write `git diff HEAD~1 HEAD` back over the patch. Check it with `git apply --check`
on a clean worktree, and remove both worktrees.

## Translation benchmarks

“Translation benchmarks” means `droidloom-translation-bench` for Digitalis/Berberis
ARM64-to-x86_64: correctness stress followed by seven workloads across three modes.
See [run/build/compare instructions](docs/BUILDING.md#translation-stress-and-performance-benchmarks).
Rebuild host tests after translator edits; compare saved runs, accounting for noise.
Keep at least two cores available; pin benchmarks to one logical CPU (currently 6).
Local reference: `.work/translation/bench-reference/result.json`; keep results out of Git.

## Useful files

- `README.md`: overview and starting points.
- `packaging/arch/README.md`: installation and source builds.
- `docs/README.md`: architecture, integration and contracts.
- `tools/README.md`: maintained entry points and specialist helpers.
- `tools/droidloom-package/src/main.rs`: container build and pacman packaging.
- `tools/droidloom-update/src/`: Android build, assembly and source updater.
- `runtime/`: lifecycle, CLI, catalog and package setup.
- `graphics/`: Wayland presentation and private Android transport.
- `android/manifest/`: pinned upstream inputs.
- `LICENSE` and `THIRD_PARTY.md`: licensing and upstream exceptions.

Keep packages, APKs, build outputs, caches and local test journals out of Git.
Update existing guides instead of adding dated plans. Documentation and ordinary
development tasks do not authorize installing anything or restarting the user's
graphical session.

## Shipping

The basic pipeline is `.github/workflows/ship.yml`. Before an authorized push to
`main`, run `cargo run --locked -j 1 -p droidloom-package -- runner start` to arm
the one-job worker under `/mnt/puck/logix/droidloom`; its `gapps/` folder holds
the Google apps inputs every release packs (docs/BUILDING.md, "Google apps in
releases"). After the job, verify it is stopped with `runner status`; use
`runner stop` to remove leftover registration.
Preserve its caches. Increment `packaging/arch/version.json` before shipping
changed package bytes. See `docs/BUILDING.md` for setup and recovery.
