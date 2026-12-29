# Desktop integration

## Windows

`droidloomctl start` and `droidloomctl stop` control the complete runtime. The
catalog exports Android launcher activities, labels and icons as XDG desktop
applications. `droidloomctl applications` lists the catalog. Launching an app or
installing an APK starts a stopped Droidloom first.

The catalog subscribes to framework package/user/locale events. It snapshots on
connection and changes, fetches missing icons in batches, and blocks while idle.
Launch/setup/density requests call the existing system_server through native RPC,
without a task-launcher executable or per-request command/ART startup.

Desktop mode starts with a 480×800 logical window, constrained to available space,
and remembers app sizes. `droidloomctl start --mode mobile` fills current bounds.
Compositor sizes take precedence; restart preserves the mode. `window-mode`
supports per-app preferences. Android's privileged task-resize API updates task
configuration and crop. See [insets and resizing](contracts/navigation-insets.md).

Windows ask the compositor for its titlebar through xdg-decoration; a compositor
without it leaves them undecorated. The title is the app's launcher name and the
app id its package, which window rules and `StartupWMClass` match.

## Clipboard

The presenter exchanges clipboard changes with an adapter in Android SystemUI.
Text, links, HTML, encoded images and copied files are supported when applications
accept the format. Android content URIs use a scoped provider, not Linux paths.

The host prefers ext-data-control, supports wlr-data-control and falls back to
core Wayland clipboard access. The core path needs keyboard focus and an input
serial for selection writes; background synchronization depends on compositor
capabilities. Transfers are bounded, generation tracked and kept out of logs.
Primary selection is separate. While Android is locked it hides its clips from the
adapter, which then sends nothing: a hidden clip is not an empty one.

## Notifications

A SystemUI listener forwards Android notifications to the presenter's desktop
`org.freedesktop.Notifications` D-Bus client. Application name, title, body, icon
and urgency are mapped where supported. Default clicks and supported actions
invoke Android PendingIntents. Explicit desktop dismissals cancel dismissible
Android notifications; popup expiry does not cancel them.

Reconnects reconcile active notifications with a full snapshot. Subsequent
updates send only changed posts and versioned removals, avoiding repeated icon
encoding for unchanged entries. No extra persistent host daemon or
compositor extension is needed. Inline replies and custom Android layouts are
outside the current mapping.

## Suspend

On a computer only Android alarm clocks (`AlarmManager.setAlarmClock`) wake the
host from suspend. Every other Android alarm waits until the computer is awake.
Phones and tablets keep Android's own behaviour: they wake with a dark screen and
suspend again. The host's chassis decides, as `hostnamectl chassis` shows it.
`droidloomd` arms the timers that wake the host, as Android asks.

## Time zone

Android keeps the host's time zone: `droidloomd` sets it once Android answers
and again whenever `/etc/localtime` changes, as `timedatectl set-timezone` does
it. Android's own time zone setting stays automatic.

## Links

A web link opened in an Android app goes to the Android app that owns it, as
Android decides it. Every other web link opens in the Android browser, or, when
no Android browser is installed, in the host's default browser through the
desktop portal.

A link with an app's own scheme, such as `tg:` or a sign-in's return address,
leads from the host back to the Android app. The app's desktop entry names these
schemes, except those an application of the host already opens. By hand:
`droidloomctl launch PACKAGE LINK`.

## Contacts

Android apps can use the contacts of your computer or phone instead of ones
Android keeps:

```sh
droidloomctl contacts on
droidloomctl restart
```

It is off unless you turn it on, and it needs administrator authentication.
The contacts are the vCard files (`.vcf`) in `~/.local/share/contacts` and in
the folders in it, where the Phone app keeps them. A change shows up in Android
about a second later.

- **You choose what Android sees.** A contact with "Hide from Android apps" on in
  the Phone app never leaves the host. Its file then says `CLASS:PRIVATE`, which
  any contacts program can write; `CLASS:CONFIDENTIAL` counts too. Android's own
  permission still decides which app may read the others.
- **Android cannot change them.** An app can star a contact or give it a
  ringtone, and that stays in Android. Viewing, editing or adding a contact
  from an app opens the program that handles `text/vcard` on the host. A new
  contact is only filled in there: you save it.
- **Google gets no say.** Contacts of a Google account do not come in, and a
  contact saved to one stays in Android. Droidloom turns contacts sync off for
  the account.
- An app's own contacts, such as the ones a messenger adds to show who uses it,
  stay in Android and never reach the host.

Android's previous contacts are kept, and come back with
`droidloomctl contacts off`. Turn contacts sync on again in the account's
settings if you want Google's too.

## Media players

Each active Android media session is an MPRIS player on the session bus,
`org.mpris.MediaPlayer2.droidloom_<package>` with the package's dots as
underscores; a second session of one app adds `.instance<ID>`. A SystemUI
listener sends the session's state and metadata to the presenter whenever
they change: title, artist, album, length, playback status, position and
the transport actions the app offers. Artwork goes to
`$XDG_RUNTIME_DIR/droidloom/media/` as JPEG at most 512 px, named afresh
for each change because clients cache artwork by URL. `DesktopEntry` names
the app's Droidloom desktop entry, so panels show its icon.

Play, pause, next, previous, seek, set position and raise run through the
session's own transport controls; `Stop` pauses an app that offers no stop.
`Position` moves on from the last reported one while playing, and a jump
emits `Seeked`. A session that never played and has no title is not shown,
and a player's name goes away with its session and whenever Android
disconnects. Volume stays with the host output (`Volume` reads 1.0); loop,
shuffle and track lists are not mapped. While the presenter holds a
session as a player, the app's media notification for that session is not
forwarded: the desktop's media controls stand in for it, as Android's own
media player does. It comes back when the player goes.

## Apps that check the hardware by name

Some apps check the chip or the GPU driver by name before turning on a
feature, as Wuthering Waves does for Qualcomm frame generation. Android keeps
the stock names in persistent properties and copies them at every Droidloom
start: `persist.vendor.droidloom.soc_model` becomes `ro.soc.model`, and
`persist.vendor.droidloom.angle.gl_renderer` and `.angle.gl_version` become
ANGLE's GL_RENDERER and GL_VERSION. Set them once inside Android with
`setprop`; they take effect at the next start. ANGLE's strings reach only apps
that run on ANGLE.

## Diagnostics

As the desktop user, without sudo:

```console
droidloomctl crashes
droidloomctl crashes com.whatsapp
droidloomctl logs com.whatsapp -n 500
droidloomctl logs -n 1000
droidloomctl --json crashes > crash-report.json
```

These read snapshots without starting or restarting Android, including during
incomplete boot. Package logs use Android UIDs, so shared-UID packages share logs.
Crash reports include recorded exits and the global crash buffer; ordinary exits
can appear too. Output is bounded and truncation is marked. Save reports before
restarting Android, which clears logcat buffers.

For read-only host prerequisite diagnosis:

```console
cargo run --locked -j 1 -p droidloom-doctor -- --format json --pretty
```

The doctor reads kernel/runtime metadata without opening DRM or Binder devices,
creating namespaces, mounting filesystems or changing host state. Exit status is
0 for satisfied prerequisites, 2 for missing or unproven requirements, and 1 for
a tool failure. It does not prove that an app will render correctly.

Launch diagnostics include `droidloom-launch-host-timing` from the supervisor.
This measures readiness and the framework launch/publication request, rather
than click-to-first-frame latency. Task identity comes directly from
ActivityTaskManager; launcher discovery timing is removed. Android
policy setup is cached per user and framework process lifetime; framework
restart, PID reuse or incomplete setup invalidates the cache.

## Current limitations

The pacman packages are built for x86_64 and aarch64. Open a standalone APK in your file manager to install it, or use
`droidloomctl install /path/to/application.apk`.

For apps needing explicit activity selection, use
`droidloomctl launch PACKAGE --component PACKAGE/ACTIVITY`.
Clipboard support depends on compositor and receiving-app capabilities; text
input does not export surrounding text or cursor geometry. Shared-kernel
isolation is described in the [security requirements](threat-model-v2.md).
