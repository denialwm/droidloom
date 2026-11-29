# SurfaceFlinger as a shell

Status: design, accepted 2026-11-29. Nothing here is built yet; the
[architecture](architecture.md) describes what runs today.

Droidloom already shows most Android frames without SurfaceFlinger drawing
them: SF resolves a task's layers and hands the original app buffers to the
presenter as Wayland subsurfaces ([direct layers](architecture.md#wayland-and-denial)).
SF still runs its whole frame loop for every one of those frames. This design
takes SF off the frame path, moves the composition it still does to the host,
and leaves SF as a small shell that keeps Android's window model working, as
the minimal SystemUI does for system UI.

Rules this design keeps:

- Droidloom works on every Wayland compositor. Paths that need a Denial
  protocol are faster paths on top, never the only path.
- Apps see no change. Everything changed here lies behind Android's stable
  NDK and SDK graphics interfaces (`ANativeWindow`, `AHardwareBuffer`,
  `ASurfaceControl`, Choreographer, Vulkan WSI, `android.view.Surface`), which
  is all an app can link since Android 7. `libgui`, SurfaceFlinger, the
  Vulkan loader and minigbm are in the image Droidloom builds.
- The cell is untrusted. Whatever an app sends the host is checked by the
  presenter, and gives the app no authority it lacks through SF today.

## How a frame travels today

A Vulkan game calls `vkQueuePresentKHR`. The platform's Vulkan loader queues
the image on the window's `ANativeWindow`, whose consumer is the
`BLASTBufferQueue` (BBQ) in `libgui`, inside the app's own process. BBQ
acquires the buffer and builds a `SurfaceComposerClient::Transaction`: the
buffer, its acquire fence, frame number, dataspace, HDR metadata, damage, crop,
transform, destination frame and frame-timeline info
(`BLASTBufferQueue::acquireNextBufferLocked`). It sends the transaction to SF
with a one-way Binder call. A buffer's descriptors cross Binder the first time;
later frames name it by ID from SF's client buffer cache. GL, HWUI, MediaCodec
output and SurfaceView all use the same queue.

Per frame, SF then:

1. receives the transaction on a Binder thread and queues it;
2. wakes its main thread on the vsync Composer derives from Denial's grants;
3. updates the layer tree, latches the buffer and recomputes snapshots and
   input window information;
4. runs CompositionEngine for the task output to decide the frame can go
   direct, builds the scene and sends it to the presenter on the task's layer
   stream;
5. runs the invisible bootstrap display, including a Composer round trip;
6. returns the release fence on the app's `BufferReleaseChannel` socket and
   the transaction-completed callback over Binder, and records frame-timeline
   and statistics data.

One frame wakes the app, SF, Composer and the presenter before Denial, and
passes twice through general composition code that draws nothing.

## Stage 1: the frame lane

A *lane* is a direct channel from one BBQ to the presenter for one layer. On a
lane, a frame whose only change is its buffer goes from the app to the
presenter, and its release comes back the same way. SF is not woken.

### Grant

SF grants a lane for a layer that it currently exports directly and whose
scene shape has settled (the existing 100 ms `ShapeSettle` of patch 0027).
SF creates a `SOCK_SEQPACKET` pair. It sends one end to the presenter on the
task's layer stream, `BindLane(layer id, generation)`, and the other to the
app's transaction listener, `onLaneGranted(surface, fd, generation, shape)`.
`shape` is the layer state the lane may not change: buffer size, crop,
transform, transform-to-display-inverse, scaling mode, dataspace, HDR metadata
and picture profile. The presenter binds the lane to that task, layer and
generation; the lane can reach nothing else.

In later scenes SF marks a laned layer as *lane content*: the presenter keeps
whatever the lane last attached to that subsurface and applies SF's geometry
as before.

### Frames

BBQ sends a frame on the lane when all of these hold, and through SF otherwise:

- it holds a lane for its surface control;
- no sync transaction is set and no pending transactions wait to be merged
  (window-manager syncs, SurfaceView position syncs, relayouts);
- the buffer's state matches the granted shape;
- no producer disconnect, auto-refresh or shared-buffer mode.

A lane carries:

- `Register(buffer id, size, fourcc, modifier, planes)`: once per buffer, with
  one DMA-BUF descriptor per plane, checked like every other import (single
  allocation, valid strides, non-overlapping planes). At most eight buffers
  per lane; registering a ninth unregisters the oldest idle one.
- `Frame(buffer id, frame number, desired present time, damage)`: with the
  acquire `sync_file`. The presenter attaches it to the layer's subsurface
  with the fence as the Wayland acquire point and commits.
- `Unregister(buffer id)`.

Host to app:

- `Release(frame number, buffer id)`: with the compositor's release
  `sync_file`, sent as soon as the fence exists, as the layer stream does
  today. BBQ's release reader polls the lane beside its
  `BufferReleaseChannel` and runs the same `releaseBufferCallback`.
- `Presented(frame number, time, refresh period)`: from presentation feedback.
  BBQ fills the frame's timestamps from it, so
  `EGL_ANDROID_get_frame_timestamps`, `VK_GOOGLE_display_timing` and
  frame-pacing libraries keep working.
- `Refused(frame number)`: the lane's generation was revoked. BBQ sends that
  frame through SF instead.

A desired present time holds the frame in the presenter until the grant whose
predicted presentation reaches it, or uses the commit-timing protocol on other
compositors, matching SF's rule.

### Ordering

The presenter shows, per layer, the highest frame number it has from either
path, the lane or an SF scene; an older frame from either is released
without being shown. Frame numbers rise per producer, so a frame BBQ had to
send through SF and the lane frames around it cannot overtake each other.

### Revoke

SF revokes a lane when the layer's own state changes, when the layer stops
being direct, or when its task must be composed. It sends
`RevokeLane(layer id, generation)` to the presenter and `onLaneRevoked` to the
app. From then on the presenter refuses that generation's frames.

SF has not seen the lane's frames, so before it composes the layer it needs
the current one. On revoke, BBQ re-sends through SF the last frame the lane
showed, unless a newer one is already on its way; its release counts once.
Until it arrives, SF keeps the previous direct scene on screen, waiting at
most one refresh. A lane whose socket closes is revoked the same way.

### What stays with SF

Window-manager transactions, layer geometry, input window information,
Choreographer vsync and frame-rate votes are unchanged. Choreographer's vsync
still comes from SF's `EventThread`, one small wakeup per frame for apps that
use it. Delivering Denial's grants to the app on the lane as well would remove
it; that is decided after stage 1 is measured.

Android's frame timeline, jank statistics and `dumpsys` frame data go blind
for laned layers.

### Where the code goes

- `libgui` (`BLASTBufferQueue`, `ITransactionCompletedListener`): new patches
  in the `frameworks/native` series beside the SF patches.
- SurfaceFlinger (`DroidloomLayers.cpp`): grant, lane-content scene records,
  revoke and catch-up.
- Presenter (`graphics/droidloom-wayland`): lane sockets, imports, ordering,
  release and presentation events. The layer-stream codec
  (`graphics/droidloom-surface-bridge/src/layers.rs`) gains `BindLane`,
  `RevokeLane` and the lane-content record behind a new capability bit; peers
  without it keep today's path.
- Lane codec: a new module beside the layer stream, with the same header,
  bounds and fail-closed rules.

## Stage 2: composition leaves SF

SF still draws a task when its scene cannot be placed directly. Each case
moves to the host:

| Today SF composes because | After |
| --- | --- |
| Layer edges off the host's pixel grid (fractional scale), including moving scenes (patches 0025, 0027) | Denial: a Denial protocol places subsurfaces in physical pixels, so these scenes go direct. Other compositors: the presenter's compositor. |
| Window effects: blur, shadows, rounded corners | Blur is off (`ro.surface_flinger.supports_background_blur` 0). Shadows and corner rounding are turned off for Droidloom tasks: host windows carry their own decoration. What remains goes to the presenter's compositor. |
| Colour transforms, HDR, LUTs | Compositors with the colour-management protocol get the layer with its description. The presenter's compositor applies the rest. |
| Formats the compositor does not take | The presenter's compositor converts. |
| Front-buffer and other non-placeable layers | The presenter's compositor. |
| Protected content | Unsupported, as today. |

The presenter's compositor is a small Rust Vulkan renderer in
`droidloom-wayland`: it draws a scene's layer list, the same records SF
sends today, into the task's host targets, which the presenter already
allocates on demand. Every composition copy it makes logs a periodic warning,
as in Denial, so each one is found and removed.

After stage 2, SF has nothing to draw for a task.

## Stage 3: SF as a shell

With no frames and no composition, SF is cut down to what Android needs:

- **No RenderEngine.** SF starts no GPU context, compiles no shaders and keeps
  no texture caches. A stub answers the few calls left.
- **Captures.** Window-manager task snapshots are off
  (`config_disableTaskSnapshots`). Other `captureLayers` and
  `captureDisplay` callers get a failure. During this stage the stub logs
  every caller; an Android transition found to need a capture is handled then.
  Apps that capture their own window with `PixelCopy` receive an error.
- **The bootstrap display** completes its frames inside SF from the grant
  timing, without a Composer round trip.
- **Frame timeline, TimeStats, jank tracking, region sampling, layer caching
  and transaction tracing** are off.

What remains is the layer tree, input window information, displays,
Choreographer vsync and frame-rate selection.

## Stage 4: decide on our own SF

Once stage 3 runs, the shell's real interface is known: the Binder calls
Android still makes and the state they need, traced on real workloads.
Replacing it with our own program is decided then, on that evidence. It is
not decided before the shell exists, because SF's whole interface is
much larger than what Droidloom needs, and only the shell shows which part.

## Measurement

Each stage is measured against the stage before, on the same workload: one
Vulkan game, one HWUI scrolling app and one video, at 120 Hz on a phone.

- CPU per process: app, SurfaceFlinger, Composer, presenter, Denial.
- Wakeups per frame for SF and the presenter (context switches per thread).
- GPU memory per process: DRM `fdinfo` and Android's `dumpsys meminfo`
  graphics lines. DMA-BUFs held by several processes are counted once, by
  inode.
- Frame pacing and input-to-photon timing with the existing
  [frame-stage timing](BUILDING.md#frame-stage-timing-baselines).

Stage 1 is expected to remove SF's per-frame work for laned layers; stages 2
and 3 to remove SF's GPU context and memory. Neither is measured yet.
