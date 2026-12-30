# Task-scoped Android input

`0001-application-token-targeted-injection.patch` extends InputDispatcher's
existing targeted-injection state with an optional input-application token.
For pointer DOWN it runs the normal touch hit test while excluding windows from
other application tokens; the resulting touch state remains latched for the
gesture. Keys select the frontmost eligible window belonging to that token
instead of consulting Android's global focused task. Targeted streams exclude
spies, outside-touch listeners, and wallpaper duplication so input cannot leak
to a different Android task.

This is downstream of Denial's ordinary window hit testing. The patch contains
no Denial policy and never changes Android task focus or stacking.

`0002-droidloom-targeted-injection-binder.patch` supplies the original root/system-only
native injection endpoint. It preserves the existing
`InputDispatcherInterface` ABI, parses the standard Android event parcel, and
passes the resolved application token into the concrete dispatcher path.

`0003-droidloom-window-policy.patch` links the Rust policy/task backend into
`libinputflinger`. `0004-droidloom-native-input.patch` adds an in-process Rust
input receiver and a small C++ event-construction adapter. The existing window
policy starts InputManager's Rust-owned listener through private transaction
`0x00444c03`, native input ABI 2. No init FD or support process is required. WMS
publishes bounds, application tokens and task incarnations through local native
Binder transactions `0x00444c04`/`0x00444c05`, outside its global lock.
Only system_server can configure the listener or publish routes; socket clients are
restricted to Android root/system. No public AIDL or stock transaction changes.

InputManager's class layout remains unchanged: the prebuilt `libandroid_servers`
allocates it with the upstream `sizeof`. Native ownership is kept in a private
registry used only for setup and route-publication calls, outside the input-event
path. The builder permits only its existing Binder virtual override in
`InputManager.h` while retaining that prebuilt JNI consumer. Rust owns listener
creation, permissions, shutdown and stale-socket cleanup in a system-private
directory. A restarted system_server starts its own listener again.

Keys are injected as the `Droidloom Host Keyboard` device that
`0002-droidloom-targeted-injection-binder.patch` registers, so apps read their
characters from the layout Android selected for it. The device has no
`VIRTUAL` class, which would keep InputReader from laying that layout over
its key map. InputDispatcher keeps that device on a key injected for an
application token; other injected keys still become the virtual keyboard,
whose US characters would replace the layout's symbols. Its character map also
remaps the scan code where that layout moves keys; otherwise the receiver's
US-position key code stands, from the same table as AOSP's `Generic.kl`. A key
without a name there arrives as `KEYCODE_UNKNOWN` with its scan code, as from
Android's own reader. Each key record carries the host's Caps Lock and Num Lock,
so letters and the number pad follow the keyboard's lights even when a lock was
set before the window had the keyboard; Android's own fallback turns a number
pad key into navigation while Num Lock is off.

The receiver validates input ABI 11 and rejects stale incarnations. It sleeps in
socket polling at idle, cancels keys/gestures on disconnect or route retirement,
and retains Binder tokens through cancellation dispatch. Native input ABI 2
metadata prevents mixed framework/Composer builds. The Wayland presenter writes
directly to the native receiver. Composer delegates the connected writer FD at
startup/recovery and publishes framework task incarnations; it keeps no writer
duplicate and forwards no touch/key records. The existing framework policy
handler applies the low-frequency PowerManager callback. System_server delegates
authenticated connected descriptors to the existing IME/SystemUI adapters; their
payloads travel directly to the host. No standalone input bridge remains.

## Activities side by side

An app may split its task between activities (activity embedding): a chat list
beside the open chat. Each is a window with its own application token.
`0008-droidloom-side-by-side-activities.patch` makes the target of an injected
event the task: the token of its topmost activity and those of the panes beside
it, which WMS publishes together. The normal touch hit test then runs among all
of them, so Android's own order decides, including for a dialog of one pane that
covers the whole task. A touch moves Android's focus to its pane as it does on
any Android device, and keys go to the pane that has it. Game controllers stay
with the topmost activity. The published target is shared with each queued
event, so a cancel still reaches the pane its touch began in after the task's
activities change. WindowState gives embedded activities no freeform resize
margin, which would take touches from the edge of the pane beside them.

## Game controllers

`0006-droidloom-host-controllers.patch` lets Android read the host's game
controllers without a `/dev/input` node. The presenter watches the host's
`/dev/input`, opens every node with gamepad or joystick buttons and no letter
keys or pointer buttons (Steam's virtual gamepad aside, which mirrors a
physical one), and sends its descriptor in an input ABI 11 controller record.
The receiver hands it to `EventHub::addHostController`, which opens it as an
ordinary evdev device: Android's key layouts by vendor and product, axes,
rumble and player lights all apply. The device keeps a duplicate, so a reopen
finds it again; its path names no sysfs node, so no battery or lights are
looked up there.

Controller input follows the host's keyboard focus, not Android's. The
presenter names the focused task's route in a controller-focus record; the
receiver passes that task's application token and display to
`InputDispatcher::setHostControllerTarget`. Every key or motion the reader
produces with a gamepad, joystick or D-pad source then goes to that
application's window, and is dropped while no Droidloom window has focus.
Switching applications cancels buttons still held in the one that lost them,
and the receiver does the same with keys, whose releases go to another window.
A disconnect detaches every controller; the presenter hands them over again
on the next connection.

## Touchscreen

`0009-droidloom-host-touchscreen.patch` registers a `Droidloom Host
Touchscreen` beside the host keyboard: a direct multi-touch device without a
node. Finger events carry its device ID, and InputDispatcher keeps that ID for
touchscreen events injected for an application token. Before it Android listed
no touchscreen, and a finger carried the virtual keyboard's ID as taps made by
software do, which some screens ignore (WhatsApp's phone number entry). Taps
injected inside Android, as by `adb shell input`, still carry that one.

## Stylus

Android sees the host's pen as a stylus, not a finger. The presenter binds
`zwp_tablet_manager_v2`, so the compositor hands it tablet tools instead of
the virtual touch it gives clients without tablet support. Each tool frame on
an Android window becomes one input ABI 11 stylus record: whether the tool is
in range and touching, pen or eraser, the two side buttons, pressure and hover
distance (normalized), and tilt in hundredths of a degree. On a widget or a
title bar the presenter draws itself, the tip acts as a finger.

The receiver keeps what Android has seen of the stylus and turns each record
into the events Android's own reader sends for a stylus on a touchscreen, in
its order: button releases, `HOVER_EXIT`, `DOWN`/`MOVE`/`UP`, `HOVER_ENTER`/
`HOVER_MOVE`, button presses. Events carry `TOOL_TYPE_STYLUS` or
`TOOL_TYPE_ERASER`, source touchscreen and stylus, `BUTTON_STYLUS_PRIMARY` and
`BUTTON_STYLUS_SECONDARY`, and the axes `AXIS_PRESSURE`, `AXIS_DISTANCE`,
`AXIS_TILT` and `AXIS_ORIENTATION`, which come from the tilt as
`TouchInputMapper` computes them. Each event is recorded as Android accepts it,
so a rejected one leaves an exact state to cancel. A pen that moves to another
window, swaps to the eraser end, or whose window closes, first ends where it
was: held buttons are released and a stroke is lifted or cancelled.

`0007-droidloom-host-stylus.patch` registers a `Droidloom Host Stylus` beside
the host keyboard: an external stylus with a 0..65535 pressure axis and no
device node, so apps looking for a stylus find one. Pen events carry its
device ID, and InputDispatcher keeps that ID for stylus events injected for an
application token, as it does for host keys: the pen is its own stream, beside
the fingers' rather than inside it.

