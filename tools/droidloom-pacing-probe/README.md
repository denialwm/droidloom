# Pacing probe

A small Android Vulkan app that renders without pause with a known CPU and GPU
load, so frame pacing through Droidloom can be tested in one-minute steps
without a game. Its frames take a game's path: Vulkan WSI, BLASTBufferQueue,
the frame lane, the presenter, the compositor.

    tools/droidloom-pacing-probe/build        # prints the APK path

Install it in Android and start it with integer intent extras (all optional):

    pm install -r pacing-probe.apk
    am start -n org.droidloom.pacingprobe/android.app.NativeActivity \
        --ei pace 1 --ei cpu 2500 --ei threads 8 --ei work 2500 --ei gpu 120

| Extra | Meaning | Default |
|---|---|---|
| `fps` | target frame rate, also passed to `ANativeWindow_setFrameRate` | 60 |
| `pace` | 0: present as fast as FIFO allows; 1: one frame every whole number of vsyncs nearest the target, as Swappy; 2: one frame every 1/fps seconds on the app's own clock, as a game timing itself | 0 |
| `images` | swapchain images | 3 |
| `gpu` | dependent sin/cos steps per pixel | 0 |
| `cpu` | render-thread work per frame, in units of 1000 ALU steps | 0 |
| `threads`, `work` | worker threads, each doing `work` units per frame alongside | 0 |
| `spin` | render-thread busy wait per frame in µs, fixed whatever the clock | 0 |
| `heavy` | a heavy frame does this many percent more CPU work (render thread and workers) | 0 |
| `every` | one frame in this many, at random, is heavy | 4 |
| `flip` | every this many seconds, ask for half the rate and back | 0 |

It logs one line a second under the tag `pacingprobe`: frames, frames more
than 1.5 target periods after the previous one, CPU and GPU time per frame,
fence and acquire waits, and the vsync period. Repeated refreshes on the panel
come from the kernel: `phonewave/tools/phone-game-load HOST 60
org.droidloom.pacingprobe`.

The app keeps the screen on while shown. Android ignores a lane-only surface's
`setFrameRate` vote after a few seconds, so to hold the display at 60 Hz set
`settings put system peak_refresh_rate 60` and `min_refresh_rate 60` (a
Droidloom restart resets them).
