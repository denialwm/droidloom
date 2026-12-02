# SurfaceFlinger as a shell

Status: accepted 2026-11-29. Stage 1 and stage 3 are built, except stage 3's
bootstrap display; the rest of the later stages is design. The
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
presenter, and its release comes back through the app's own
`BufferReleaseChannel`. SF is not woken.

### Grant

The presenter offers `FRAME_LANES`, layer-stream capability bit 9. SF grants a
lane for a layer from the first scene that exports it directly, moving or
not ([patch 0046](../android/surfaceflinger/0046-droidloom-lanes-start-at-once.patch)),
and only for a layer with a buffer release channel; SF keeps those channels by layer sequence
([patch 0032](../android/surfaceflinger/0032-droidloom-frame-lanes.patch)).

SF creates a `SOCK_SEQPACKET` pair and, after the scene's commit, sends
`BindLane` (opcode 14: layer, generation) to the presenter with two
descriptors: its end of the pair and a copy of the layer's release channel.
It then sends the app's end to the app through that release channel, in a
24-byte grant whose first word, `DLN1`, can never start a release (a release
starts with its fence count, 0 or 1). The grant names the generation, the
frame SF shows and whether the host shows the buffer without its alpha
channel. The presenter binds the lane to that task and layer; the lane can
reach nothing else.

A layer with a lane is sent as a *keep* record (flag bit 2) while the frame
SF last sent for it is still SF's latest: no buffer, ticket, fence or damage.
The presenter puts what that layer's view shows in its place, SF's last frame
or a newer lane frame, and applies SF's geometry as before. A newer frame SF
latches for the layer goes as an ordinary record.

### Frames

BBQ reads grants from its release channel after each frame it sends through
SF, and takes a grant only when SF's frame is at most four frames behind its
own ([patch 0033](../android/surfaceflinger/0033-droidloom-blast-frame-lanes.patch)).
A frame whose only change is its buffer goes on the lane. Some frames must
reach SF, because they change the scene SF sends
([patch 0045](../android/surfaceflinger/0045-droidloom-lanes-carry-composed-frames.patch)):

- a frame with a sync transaction, or with transactions merged into it
  (window-manager syncs, relayouts, SurfaceView position syncs: a feed that
  scrolls its video moves the video's SurfaceView with every window frame);
- a new crop, transform, transform-to-display-inverse, scaling mode or
  destination size.

Such a frame goes through SF with its transaction, as Android sends it, and
the lane stays open: BBQ first sends `Composed` on the lane, naming the frame
and its buffer. The presenter shows no later lane frame before an SF scene
shows that buffer for the layer; that scene settles it and every earlier
`Composed`, and lane frames older than it go back as shown. Window and child
surfaces therefore change in the same scene, as on Android, and plain frames
before and after stay on the lane. A frame ends the lane when the lane cannot
carry what follows: a new buffer size or dataspace, a producer disconnect,
auto-refresh, HDR metadata or a picture profile. BBQ declines a grant when
the last frame it sent through SF was one of those.

On taking a grant BBQ sends `Composed` for the last frame it sent through SF,
which may still be on its way, and then sends frames on the lane at once.
The presenter settles that `Composed` at once when its last scene already
shows that buffer for the layer, and otherwise when the scene that shows it
lands, so it never shows an older SF frame after a lane frame.

App to host, each record `DLN1`, opcode, payload size, descriptor count
([lane codec](../graphics/droidloom-surface-bridge/src/lane.rs)):

- `Register` (1): an allocation, laid out as the layer stream's, one DMA-BUF
  descriptor per plane. It must match the layout SF registered for the layer
  (size, format, modifier, planes), and each descriptor must hold its plane,
  or the lane ends. Sixteen per lane, a video decoder's pool included,
  imported under the presenter's own IDs.
- `Frame` (2): allocation, frame number, desired present time, damage, and the
  acquire `sync_file` when there is one.
- `Unregister` (3).
- `Composed` (4): buffer and frame number of a frame the app sent through SF
  instead. Frames must rise across `Frame` and `Composed`; at most sixteen
  `Composed` wait for their scenes, or the lane ends.

Host to app:

- Releases go through the app's release channel in Android's own format, with
  the compositor's release fence as soon as it exists. In place of an
  acquired-buffer count they say shown (`u32::MAX`) or refused
  (`u32::MAX - 1`): a frame the presenter will not show comes back behind its
  acquire fence, and BBQ sends it through SF when it is its newest.
- `Revoked` (0x8002): the lane of this generation ended. The presenter shuts
  the socket for reading first and hands back every frame still in it, so a
  frame the app sends later fails and goes through SF.
- `Vsync` (0x8003): a frame grant the lane's task was offered: latch,
  presentation target and refresh period, `CLOCK_MONOTONIC` nanoseconds. Sent
  for 250 ms after the lane's last frame. It is the app's vsync
  ([architecture](architecture.md#vsync), patch 0047).
- `Presented` (0x8004): the display showed a lane frame: frame number, the
  latch of its grant (zero without one), the presentation time from Denial's
  feedback, and the refresh period. BBQ puts them in the frame's timestamps
  ([patch 0048](../android/surfaceflinger/0048-droidloom-lane-present-times.patch)).
  A scene that carries lane frames always asks presentation feedback, within
  the eight a task may have outstanding.

No SF callback wakes BBQ for lane releases, so while a lane is open or the
host holds its frames, the per-process lane thread reads the release channel
too.

The presenter shows lane frames as the last scene with only those layers'
buffers changed, the front frame of every lane in one scene, paced by
Denial's frame grants as SF's scenes are. It tells SF when a lane shows its
first frame (event 0x8008). A lane
frame waits while an SF scene is staged or parked; it is never parked itself
and never acknowledged to SF. An SF scene that keeps a layer shows that
lane's newest due frame that no `Composed` holds back in its place: while a layer moves, SF sends a scene
for every refresh and each takes that refresh's grant, so a lane frame
waiting for a grant of its own would wait until the layer stops. Lane allocations and reads live under the top bit
of the presenter's IDs, apart from SF's, and lanes take at most half of the
import queue.

A frame with a desired present time waits for the grant that presents it:
it is due when wanted by the middle of that grant's refresh, or more than a
second after it, which SF treats as no time at all. Of several due frames the
newest shows and the older ones go back unshown, as SF drops them.

### End

SF revokes a lane (`RevokeLane`, opcode 15) when the layer leaves the scene,
changes format, or the presenter ended it, and before it composes. BBQ ends
its lane for the frames above that the lane cannot carry, and when its surface
control changes or resizes. The presenter ends a lane on `RevokeLane`, on a
malformed or out-of-order record or a closed socket, when its queue is full,
and when an SF scene brings a new buffer for a layer whose lane has shown
frames and whose app did not announce that buffer with `Composed`; frames it
had not shown are refused. When it ends a lane itself it tells SF (event
0x8009: layer, generation), and SF revokes it as for any other end.

SF has not seen the lane's frames, so before it composes the layer it needs
the current one. When a lane ends, BBQ sends the frame the lane last showed
through SF as well, unless a newer one went there already; that buffer
returns once both have released it, behind both fences. For layers whose
lanes showed frames, SF keeps the direct scene on screen until those frames
arrive, at most 50 ms, and a direct scene in the meantime keeps the host's
frame for them. When the presenter goes away without ending a lane, BBQ takes
the lane's frames back.

Each end is logged once, in logcat: BBQ with the frames the lane carried and
how many went through SF meanwhile, and the first reason a frame did
(`Droidloom frame lane N ended after F frames, C through the compositor:
REASON`), SF with why it revoked (`... revoked: REASON`, for
composition the fallback that caused it). The presenter logs, at most once a
second, why it turned a scene down (`scene turned down: REASON`), and each
lane it ends itself (`Droidloom frame lane N for layer L ended here: REASON`).

A buffer the app never gets back shows as a stalled dequeue. BBQ logs a
dequeue that waits a second, once per wait, with who holds each buffer
(`dequeue waited 1 s: ... held: FRAME:WHO`, `C` SF, `L` the lane, `LC`
both), and a lane release for a frame the lane does not hold. The presenter
logs, once a second, lane frames off screen that the compositor has not
released for a second, and every release it could not send to the app. The
presenter looks once per pass whether a lane frame's read has ended, and
sends its release in the same pass it drops the read.
A scene that waits for a release is filled again from what its kept layers
show when it is retried.

### What stays with SF

Window-manager transactions, layer geometry, input window information and
frame-rate votes are unchanged. Choreographer's vsync comes from SF's
`EventThread` only for apps without a lane: an app with one wakes for Denial's
grants, which the lane brings it ([architecture](architecture.md#vsync)). SF
still tells such an app its frame interval, one vsync a second.

Lane frames take no transaction callback. Their frame timestamps, which apps
read through EGL and Vulkan and frame pacing libraries measure, come from the
host instead: the `Presented` record carries the display's time. SF's own
frame timeline and jank statistics record no frames at all (patch 0043), and
HWUI's frame statistics (`dumpsys gfxinfo`), which wait for SF's surface
statistics, stay blind for laned layers. While a layer has a lane, SF keeps
its last latched buffer.

Both patches change `libgui`, so the runtime overlays `/system/lib64/libgui.so`
with SurfaceFlinger. Code in the base image allocates `BLASTBufferQueue` from
the platform's header, so the queue's own layout stays as it is; its lane
state lives in a table beside it.

## Stage 2: composition leaves SF

SF composes a task whenever one layer cannot be shown directly, and keeps a
GPU context and host targets for it. On the Pad 4 with Settings open, SF held
12 MiB of private GPU memory, two 32 MiB composition targets the presenter
allocated for it, and its GL driver; the other 160 MiB it imported were the
apps' own buffers. SF has to stop composing, so stage 2 starts from what apps
can ask for, not from what SF can draw.

**Dropped.** Effects apps cannot ask for are not drawn anywhere: the host
draws its own windows and colour, and nothing in Denial or the presenter
re-creates them. Window shadows, borders and box shadows, rounded corners,
stretch and edge-extension effects, post-process shaders, colour transforms
and SDR dimming. Blur stays off (`ro.surface_flinger.supports_background_blur`
0), so apps see it unsupported, as the API allows. Patch 0034 shows these
layers directly.

**Shown directly.** Buffers in the 32-bit RGB formats, solid colours, alpha,
crop, scale, the eight transforms, damage, and `FLAG_SECURE` layers.

**Colour (patch 0035).** When the compositor takes parametric image
descriptions with the perceptual intent, the presenter offers
`COLOR_DESCRIPTIONS`: SF names each distinct dataspace and static HDR metadata
once (`Describe`, up to 64 IDs per stream, least recently used reused when no
shown layer names it), and a buffer layer's `color` field carries its ID. The
presenter turns each into a `wp_image_description_v1` and sets it on the
layer's subsurface; requests wait while the compositor builds it, and one it
refuses makes the scene unplaceable, so SF composes it. 10-bit, half-float and
RGB565 buffers go direct with it. `YCBCR` is offered when the compositor also
takes the BT.601, BT.709 and BT.2020 limited-range matrices
(`wp_color_representation_v1`); NV12, P010 and YV12 buffers then go direct with the
matrix and range of their dataspace. HDR10+ dynamic metadata is dropped.
Frame lanes take 8-bit RGB layers and NV12, P010 and YV12 video (patch 0038):
the layer keeps the description SF gave it, and a dataspace change ends the
lane. Other formats stay with SF.

**What apps need that the host does not take yet.** Each goes to Denial, which
owns colour and HDR, through its own protocols; another compositor gets what
it supports and the rest stays composed until a renderer is needed there.

| Apps ask for | Through | Goes to |
| --- | --- | --- |
| HDR10, HLG and wide colour: dataspaces other than sRGB, static HDR metadata | Vulkan and EGL colour spaces, `MediaCodec`, `setDataSpace` | done: an image description per subsurface; Denial tone-maps |
| `RGBA_1010102`, `RGBA_FP16`, `RGB_565` | Vulkan swapchains, EGL configs | done, with a description; the compositor's DMA-BUF formats decide |
| Video and camera frames, NV12 and P010 | `MediaCodec` to a `SurfaceView`, camera previews | presenter done; Denial advertises the BT.601, BT.709 and BT.2020 matrices and honours them when sampling YCbCr |
| HDR output from apps | Android's display HDR capabilities | the composer HAL reports the host display's HDR types, so apps choose HDR |
| Layer edges off the host's pixel grid | fractional scale | done: Denial places subsurfaces on the task's pixels (`denial-exact-placement-v1`); the presenter then sends SF no grid |
| A desired present time | `MediaCodec` rendering, Swappy, `eglPresentationTimeANDROID` | lanes: done, the presenter holds a frame for its grant; SF's own scenes are latched by SF on time |
| LUTs | `SurfaceControl.Transaction.setLuts` (API 36) | Denial, when an app is found using them |
| Front-buffered rendering | androidx low-latency stylus drawing | shown as an ordinary buffer, when an app is found using it |
| Unpremultiplied alpha | `PixelFormat` with coverage blending | when an app is found using it |
| Protected content | DRM video | unsupported, as today |

SF logs each remaining cause once per layer ("Droidloom composes NAME:
CAUSE"). Apps are tried one by one; a cause that shows up in a real app moves
up the list, one that does not stays composed until stage 3 removes
composition.

`FLAG_SECURE` layers reach the host like any other. Keeping them out of host
screenshots and screen sharing is the host's policy, not composition's.

## Stage 3: SF as a shell

With no frames and no composition, SF is cut down to what Android needs:

- **RenderEngine on demand.** SF starts no GPU context at boot. The first
  draw, a scene that cannot be shown directly or a capture, starts the real
  engine, and it stops after 10 s without a draw, freeing its context, shader
  caches and textures. The buffers SF maps in between are kept, held weakly,
  and mapped into the engine when it starts. SF logs each start and stop
  ("Droidloom RenderEngine starts for REASON").
- **No composition to cover an import.** A scene whose buffers the host is
  still importing waits for them; the host keeps showing the last scene, and
  the finished import shows the new one. Only a failed import or a lost
  stream composes. A scene moving after it was composed stays composed until
  its shape settles; one that was shown directly stays direct while it moves.
  SF logs each stretch of composition once, with the cause that began it
  ("Droidloom DISPLAY composes: CAUSE").
- **Captures** start the engine for their draw, so screenshots and the other
  capture callers keep working.
- **The bootstrap display** completes its frames inside SF from the grant
  timing, without a Composer round trip. Not built: the round trip only
  hands SF's own completion fence back, and Composer as a whole, vsync
  included, used 1.1 % of a core (150 wakeups a second) during video on
  lanes on the Pad 4. Doing without it takes SF's layer state, validation,
  present fence and release fences for that display off HWC, which waits
  until stage 3 has been tested.
- **Frame timeline, TimeStats, jank tracking, region sampling, layer caching
  and transaction tracing** are off. The frame timeline keeps the vsync
  predictions Choreographer and SF's scheduling read and records no frames;
  TimeStats no longer starts on statsd's first pull
  (`dumpsys SurfaceFlinger --timestats -enable` still starts it);
  `debug.sf.luma_sampling=0` and `debug.sf.enable_transaction_tracing=0`.
  Layer caching was already off.

What remains is the layer tree, input window information, displays,
Choreographer vsync for apps without a lane and frame-rate selection.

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
and 3 to remove SF's GPU context and memory.

The on-demand RenderEngine, measured on the Pad 4 with YouTube Music playing a
video on lanes: SF's only GPU client is its import client (160 MiB of app
buffers, all shared); the RenderEngine client, 200 MiB with a screenshot's
targets, is gone. SF's resident memory is 27 MB while the engine never ran,
47 MB while it runs and 45 MB after it stopped. A screenshot starts the
engine and it is gone 10 s later.
