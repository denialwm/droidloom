# Droidloom's window

A small app of Droidloom's own (issue 47), written with GPUI and Denial's
look, for the desktop and the phones:

![Droidloom's window: Android running, app size, games driver and the app list](../assets/screenshots/droidloom-gui.webp)

- whether Android runs, how long it took to boot and what it uses, with
  Start, Stop and Restart;
- Droidloom's settings: the size Android apps draw at, on every screen or on
  one (listed when there are several, or when one has a size of its own), as
  one of four sizes or a density typed in dpi, the OpenGL driver games start
  with, the renderer apps draw with (Automatic, OpenGL or Vulkan), **Webcams**
  where braun does not serve the cameras (off until turned on), and **Google
  Play certification** when `droidloom-gapps` is active (reads the registration
  ID automatically, copies it and opens Google's registration page, and offers
  a one-click clear-Play-and-restart action);
- Android's apps, each with Open;
- a page per app, with Open, its storage and actions, and two switches:
  **Run in the background** (Android's own "Allow background usage") and
  **Keep running when hidden**.

Keep running when hidden (issue 136) is for compositors that suspend
windows they do not show, as Hyprland does on every hidden workspace: the
presenter then keeps the app's task running instead of stopping it. On
Denial a window is suspended only when it is minimized or under the lock
screen, and the app pauses there either way.

It talks to droidloomd's control socket (`/run/droidloom/control.sock`),
the one Denial's Settings uses, and runs `droidloomctl start` and
`droidloomctl stop` to start and stop the runtime, as from a terminal. App
icons are the ones Droidloom's catalog puts among the user's icons.

## Apart from Droidloom's build

This folder is a Cargo workspace of its own, and so is `tool/`. Droidloom's
workspace never reads it. A release builds it through `tool` alone
(`droidloom-package ship gui`), after Droidloom's own packages and before
their check.

The toolkit is [denialwm/gpui](https://github.com/denialwm/gpui) and the look
is `denial-look` and `denial-look-gpui` from
[denial-apps](https://github.com/denialwm/denial-apps), at the commits
`SOURCE_LOCK.json` names (the schema of Denial's `settings/SOURCE_LOCK.json`).
The GUI reaches them as siblings of this repository, as `denial-look-gpui`
reaches gpui by `../../../gpui`.

## Building

`tool` lays the three repositories out side by side under
`~/.cache/droidloom-gui` and builds there:

```sh
cargo run --locked --manifest-path gui/tool/Cargo.toml -- build
cargo run --locked --manifest-path gui/tool/Cargo.toml -- build --local [DIR]
cargo run --locked --manifest-path gui/tool/Cargo.toml -- package [--destination DIR]
cargo run --locked --manifest-path gui/tool/Cargo.toml -- lock
```

- `build` fetches the locked commits once into `~/.cache/droidloom-gui/source`
  and prints where the program is. Builds keep two cores free.
- `--local DIR` builds against the `denial-apps` and `gpui` checkouts in
  `DIR` as they are on disk, uncommitted changes included; without `DIR`,
  the folder holding this repository. `Cargo.lock` may then change.
- `package` builds the program and packs `droidloom-gui` for pacman with
  `makepkg`, by default into `~/.cache/droidloom-gui/packages`.
- `--architecture aarch64 --sysroot ROOT` cross-builds for the phones
  against an Arch Linux ARM root with `aarch64-linux-gnu-gcc` and lld, as
  Denial builds Settings.
- `CARGO_TARGET_DIR` puts Cargo's output elsewhere than
  `~/.cache/droidloom-gui/target`.

## The package

Every Droidloom release ships `droidloom-gui` for x86_64 and aarch64 in the
same pacman repository, at Droidloom's version and release from
`packaging/arch/version.json`. `droidloom-runtime` depends on it, so every
installation and update brings the window.

`droidloom-gui` installs `/usr/bin/droidloom-gui`, its launcher entry
`org.droidloom.Droidloom.desktop` (the window's app ID), the lock as
`/usr/share/droidloom-gui/SOURCE_LOCK.json` and the license.

Pacman only for now: the Debian and RPM runtime leaves the dependency out.
APT, RPM and a Nix package are still to do.

## Moving the lock

Put the pushed denial-apps (and gpui) commits in `SOURCE_LOCK.json`, run
`build`, and commit the lock with the `Cargo.lock` the build left.
