# VCMonitor — Virtual Monitor Driver & Capture Pipeline

> **Status (2026-12-10):** kernel module and daemon work end to end; see
> plans/API.md for the current interfaces and plans/PROGRESS.md for
> decisions. Two changes from the design below: the connector starts
> disconnected and is plugged in by the CONNECT ioctl (Mutter ignores a
> hot-added card whose connector is already connected), and the daemon
> encodes live through ffmpeg instead of writing raw frames (4K raw is
> ~1 GB/s, the VM has 8 GB free). The daemon is an on-demand D-Bus service.

## Overview

A Linux kernel module that registers a virtual 4K@30fps display with the OS, plus a userspace daemon that captures framebuffer data and writes raw frames to disk for later H.264 encoding.

The "monitor" is a first-class DRM display: the compositor sees a real connector with real modes, windows can be placed on it, and apps can target it as a rendering destination. The driver tees raw framebuffer data into a ring buffer exposed via a character device; a userspace process reads from that device and writes raw frames to a folder. Encoding happens offline via ffmpeg.

## Motivation

Screen recording on Linux typically works by having a compositor-level tool (e.g. `wf-recorder`, `gnome-shell` screencast) tap into the composited output. This works but has limitations:

- The recording is tied to the compositor's frame cadence and output pipeline.
- You can't easily render *to* a separate "recording surface" independent of what's on screen.
- Frame timing depends on the compositor's vsync, which may not be 30fps.

By making the virtual monitor a **kernel-level DRM device**, we get:

1. A real display output with deterministic 30fps timing.
2. The ability for apps to render specifically to this surface.
3. Kernel-level capture with minimal overhead — the framebuffer is already in system memory (shmem-backed GEM), so "readback" is just a pointer dereference or memcpy.
4. Clean separation: driver captures, daemon writes, encoder runs later.

## Target Environment

- **Machine:** Parallels VM on Apple M5 Max (aarch64)
- **OS:** Ubuntu 26.04.1 LTS, kernel 7.0.0-43-generic
- **GPU:** Virtio-GPU (Parallels virtual GPU)
- **Compositor:** GNOME Shell on Wayland
- **RAM:** 3.3 GB (tight — frame buffers must be efficient)
- **Disk:** ~9 GB free

## Architecture

```
┌─────────────────────────────────────────────────────────┐
│                    Userspace                             │
│                                                         │
│  ┌──────────────┐    ┌──────────────────────────────┐  │
│  │  GNOME Shell │    │  vcrrr-daemon (Rust)         │  │
│  │  (Wayland)   │    │                              │  │
│  │              │    │  - Opens /dev/vcrrr_monitor  │  │
│  │  Composites  │    │  - Reads raw frame ring buf  │  │
│  │  to outputs  │    │  - Writes frames to folder   │  │
│  │              │    │  - Handles start/stop/pause  │  │
│  └──────┬───────┘    └──────────┬───────────────────┘  │
│         │                       │                      │
│    Wayland protocol        char device I/O             │
│         │                       │                      │
├─────────┼───────────────────────┼──────────────────────┤
│         │    Kernel             │                      │
│         │                       │                      │
│  ┌──────▼───────┐    ┌──────────▼───────────────────┐  │
│  │  virtio-gpu  │    │  vcrrr_monitor.ko            │  │
│  │  (existing)  │    │                              │  │
│  │              │    │  - DRM driver                │  │
│  │  Real display│    │  - 4K@30 connector           │  │
│  │  output      │    │  - shmem GEM framebuffers    │  │
│  │              │    │  - vblank-driven capture     │  │
│  │              │    │  - char device (/dev/vcrrr)  │  │
│  └──────────────┘    └──────────────────────────────┘  │
│                                                         │
│              DRM/KMS subsystem                          │
│         (shared framebuffer management)                 │
└─────────────────────────────────────────────────────────┘
```

### Data Flow

1. **Compositor** creates a framebuffer on the virtual monitor via DRM atomic commit.
2. **Kernel module** receives the commit, knows which GEM object is the new front buffer.
3. **Capture timer** (30 Hz) reads the current front buffer contents.
4. **Ring buffer** in kernel space holds N frames (configurable, default 3).
5. **Daemon** reads from the char device when frames are available (poll/select/epoll).
6. **Daemon** writes raw frames (or PNG) to a timestamped folder.
7. **Post-process:** `ffmpeg -framerate 30 -i frame_%05d.png -c:v libx264 output.mp4`

## Kernel Module Design

### DRM Device Registration

```c
// vcrrr_monitor_drv.c — main driver file

struct vcrrr_device {
    struct drm_device drm;
    struct mutex lock;

    // Capture state
    bool capturing;
    u32 frame_count;          // monotonically increasing
    u64 last_capture_ns;      // timestamp of last capture

    // Ring buffer
    struct vcrrr_ring *ring;

    // Char device
    struct cdev cdev;
    dev_t dev_num;

    // Vblank timer
    struct hrtimer capture_timer;
};
```

### Connector & Modes

The connector advertises:
- **3840×2160 @ 30Hz** (primary mode)
- **1920×1080 @ 30Hz** (fallback for low-memory scenarios)
- Connector type: `DRM_MODE_CONNECTOR_VIRTUAL`
- Status: always `connected`

```c
static const struct drm_display_mode vcrrr_modes[] = {
    DRM_MODE("3840x2160", DRM_MODE_TYPE_DRIVER, 297000,
             3840, 3888, 3920, 4000, 0,
             2160, 2163, 2168, 2222, 0,
             DRM_MODE_FLAG_PIC_HSYNC | DRM_MODE_FLAG_NHSYNC),
    DRM_MODE("1920x1080", DRM_MODE_TYPE_DRIVER, 74250,
             1920, 1968, 2000, 2080, 0,
             1080, 1083, 1088, 1123, 0,
             DRM_MODE_FLAG_PIC_HSYNC | DRM_MODE_FLAG_NHSYNC),
};
```

### Framebuffer Creation

Uses `drm_gem_shmem` helpers — framebuffers live in system memory, CPU-accessible, no GPU readback needed:

```c
static const struct drm_mode_config_funcs vcrrr_mode_config_funcs = {
    .fb_create = vcrrr_fb_create,   // uses drm_gem_shmem_object
    .atomic_check = drm_atomic_helper_check,
    .atomic_commit = vcrrr_atomic_commit_tail,  // hooks capture
};
```

The `fb_create` callback uses `drm_gem_shmem_create_with_handle()` to allocate shmem-backed GEM objects. Since the compositor writes directly into these buffers, our capture path just reads from them.

### Capture Mechanism

Two options, in order of preference:

**Option A: Vblank-driven timer (preferred)**
- Register an `hrtimer` that fires at 30 Hz.
- On each tick, read the current front buffer's kernel virtual address.
- Copy pixels into a ring buffer slot.
- Wake up any readers on the char device.

**Option B: Atomic commit hook**
- In `atomic_commit_tail`, after the commit completes, trigger a capture.
- Problem: commits may not happen at exactly 30 Hz if the compositor is idle.
- Mitigation: combine with a fallback timer that captures at 30 Hz regardless.

**Recommended:** Option A (timer-driven) with the commit hook as a secondary trigger for low-latency cases. The timer guarantees 30fps output even when nothing changes on screen.

### Ring Buffer

```c
#define VCMIRROR_RING_SLOTS 3
#define FRAME_SIZE_MAX (3840 * 2160 * 4)  // RGBA8 = 33MB per frame

struct vcrrr_frame {
    u32 width;
    u32 height;
    u32 stride;
    u64 seq;           // sequence number
    u64 timestamp_ns;  // capture timestamp
    u8  pixels[];      // flexible array member (or DMA-mapped)
};

struct vcrrr_ring {
    spinlock_t lock;
    wait_queue_head_t wq;
    struct vcrrr_frame *slots[VCMIRROR_RING_SLOTS];
    atomic_t write_idx;
    atomic_t read_idx;
    u32 slots_ready;   // count of filled slots
};
```

Ring buffer is single-producer (kernel capture timer), single-consumer (char device reader). Lock-free reads via sequence numbers.

### Character Device Interface

```
/dev/vcrrr_monitor — char device (major/minor assigned at module load)

ioctl(VCMIRROR_IOC_GET_INFO)     → returns resolution, fps, ring slot count
ioctl(VCMIRROR_IOC_START)        → begin capturing frames into ring
ioctl(VCMIRROR_IOC_STOP)         → stop capturing, drain remaining frames
ioctl(VCMIRROR_IOC_PAUSE)        → pause capture (timer stops, buffer retained)
ioctl(VCMIRROR_IOC_RESUME)       → resume after pause
read()                           → blocks until frame available,
                                   returns VCMIRROR_FRAME_HEADER + pixel data
poll/select/epoll                → POLLPRI when new frame ready

Frame header (before pixel data):
  struct vcrrr_frame_header {
      u32 magic;        // 0x56434D52 ("VCMM")
      u32 width;
      u32 height;
      u32 stride;
      u64 seq;
      u64 timestamp_ns;
      u32 pixel_format; // DRM_FORMAT_XRGB8888
      u32 reserved;
  };
```

The daemon reads the header, then reads `width * height * 4` bytes of pixel data. Simple sequential read — no mmap needed for v1, though mmap of the ring buffer is a natural v2 optimization.

## Userspace Daemon Design

### vcrrr-daemon (Rust)

```
vcrrr-daemon/
├── Cargo.toml
├── src/
│   ├── main.rs          # CLI entry point, arg parsing
│   ├── device.rs        # /dev/vcrrr_monitor open/read/ioctl wrapper
│   ├── recorder.rs      # Frame write loop, folder management
│   └── config.rs        # Configuration (output dir, format, etc.)
└── README.md
```

### CLI Interface

```bash
# Start recording to a timestamped folder
vcrrr-daemon record --output ~/recordings/

# Start recording to a specific folder
vcrrr-daemon record --output ~/recordings/my_session/

# Pause/resume (via signal or IPC)
vcrrr-daemon pause
vcrrr-daemon resume
vcrrr-daemon stop

# Encode after recording
vcrrr-daemon encode --input ~/recordings/my_session/ --output my_video.mp4
```

### Frame Output Format

Default: raw RGBA binary files named `frame_00001.raw`, `frame_00002.raw`, etc.

Alternative: PNG via a lightweight encoder (or just pipe to ffmpeg for encoding).

For v1, raw binary is simplest. The encode step converts:
```bash
ffmpeg -framerate 30 -i frame_%05d.raw \
       -pix_fmt rgba -video_size 3840x2160 \
       -c:v libx264 -pix_fmt yuv420p \
       output.mp4
```

### Memory Budget

At 4K RGBA: 3840 × 2160 × 4 = **33.2 MB per frame**.

- Ring buffer (3 slots): ~100 MB
- Daemon read buffer: ~33 MB
- Total: ~133 MB for the capture pipeline

This is significant on a 3.3 GB VM but manageable. The 1080p fallback mode uses only ~8.3 MB per frame.

## Relationship to gpu-capture

The existing `~/Projects/gpu-capture` crate is a cross-platform capture library that works at the userspace level (Wayland screencopy, X11, CGDisplayStream). It's a good fit for the **encode step** and potentially as the daemon's frame consumer.

### Integration Options

**Option 1: gpu-capture consumes vcrrr-monitor frames (recommended)**
- vcrrr-daemon writes raw frames to disk.
- gpu-capture (or a new binary using it) reads those frames and encodes to H.264.
- Clean separation, no tight coupling.

**Option 2: Merge gpu-capture's encoder into vcrrr-daemon**
- vcrrr-daemon gains an `encode` subcommand that uses ffmpeg-next directly.
- gpu-capture remains independent for other use cases.

**Option 3: gpu-capture adds a vcrrr backend**
- New `capture_vcrrr.rs` module in gpu-capture that reads from `/dev/vcrrr_monitor`.
- gpu-capture becomes the universal capture+encode tool.

**Recommendation:** Start with Option 1 (loosest coupling), evaluate Option 3 later.

### What gpu-capture Already Provides

- FFmpeg encoder setup (H.264, YUV420P, MP4 muxing)
- Color conversion (RGB → YUV420P via swscale)
- Error handling patterns
- Cross-platform abstraction (useful if we ever want this on macOS)

## Rust vs C for the Kernel Module

### The Case for C
- Standard for DRM/KMS drivers. All existing virtual display drivers (virtio-gpu, cirrus, etc.) are C.
- Kernel headers, macros, and helper functions are designed for C consumers.
- Easier to find examples and documentation.
- No FFI overhead or safety wrappers needed.

### The Case for Rust
- `rust-on-kvm` / kernel module crate ecosystem is maturing but still young on 7.x kernels.
- Memory safety benefits are real but the driver is small (~800-1200 lines).
- Would need to verify that kernel 7.0.0 has adequate Rust support in the build system.

### Recommendation: **C for the kernel module, Rust for the daemon**

The kernel module is small, well-bounded, and follows standard DRM patterns. C gives us the shortest path to a working driver with the least friction. The daemon is where Rust's safety and ergonomics shine — file I/O, error handling, CLI parsing, and the ring buffer consumer loop all benefit from Rust's type system.

If kernel Rust support proves solid on this kernel version, we can revisit later. But don't block on it.

## Implementation Phases

### Phase 1: Skeleton DRM Driver
- [ ] Create kernel module with `drm_dev_alloc` / `drm_dev_register`
- [ ] Register connector with 4K@30 and 1080p@30 modes
- [ ] Register CRTC, encoder, plane
- [ ] Implement `fb_create` via shmem GEM helpers
- [ ] Implement `atomic_check` / `atomic_commit` (minimal)
- [ ] Verify: module loads, connector appears in `ls /sys/class/drm/`, GNOME sees it

### Phase 2: Capture Ring Buffer
- [ ] Implement hrtimer at 30 Hz
- [ ] Allocate ring buffer slots (shmem or vmalloc)
- [ ] Copy front buffer → ring slot on each tick
- [ ] Character device with ioctl interface (START/STOP/PAUSE/RESUME)
- [ ] Implement `read()` with blocking + poll support
- [ ] Verify: can read frames from `/dev/vcrrr_monitor` in a test program

### Phase 3: Userspace Daemon
- [ ] Create Rust crate `vcrrr-daemon`
- [ ] Implement device wrapper (open, ioctl, read)
- [ ] Implement frame writer (raw RGBA to numbered files)
- [ ] CLI with record/pause/resume/stop subcommands
- [ ] Signal handling (SIGUSR1 for pause, SIGUSR2 for resume)
- [ ] Verify: record a session, inspect output frames

### Phase 4: Encoding Pipeline
- [ ] Add `encode` subcommand to daemon (or integrate gpu-capture)
- [ ] Raw RGBA → YUV420P conversion
- [ ] H.264 encode via libx264/ffmpeg-next
- [ ] MP4 muxing
- [ ] Verify: end-to-end record → encode → playable video

### Phase 5: Polish
- [ ] Mirror mode: capture an existing display's output to the virtual monitor
- [ ] Configuration file support
- [ ] Frame drop statistics
- [ ] systemd service unit
- [ ] Documentation

## Open Questions

1. **Can GNOME Shell on Wayland use a second DRM device as an output?**
   - virtio-gpu already provides card1. Our module would be card2 (or similar).
   - GNOME/Mutter should pick it up via `drm_mode_config` enumeration.
   - Risk: Mutter may require specific connector types or EDID data.
   - Mitigation: test early in Phase 1.

2. **Memory pressure at 4K on a 3.3 GB VM.**
   - 100 MB ring buffer + compositor buffers for the extra display.
   - May need to start at 1080p and scale up.
   - Consider using `drm_gem_shmem` with lazy allocation.

3. **Should the capture timer run unconditionally, or only when capturing?**
   - Unconditional: simpler, but wastes CPU copying identical frames.
   - Conditional: start/stop timer with START/STOP ioctl.
   - Recommendation: conditional (start on START, stop on STOP).

4. **Frame format: XRGB8888 vs ABGR8888?**
   - DRM_FORMAT_XRGB8888 is the most common for scanout.
   - Check what virtio-gpu / GNOME actually uses.
   - May need to support both and convert.

5. **How does the daemon know when to stop?**
   - Option A: explicit `stop` command via CLI/signal.
   - Option B: write N frames then exit (fixed-duration recording).
   - Option C: both — default to explicit, support `--duration` flag.

## File Layout (Planned)

```
vcrrr_monitor/
├── plans/
│   ├── ARCHITECTURE.md       # This document
│   └── API.md                # Detailed API reference
├── driver/
│   ├── Makefile
│   ├── vcrrr_monitor_drv.c   # Main DRM driver
│   ├── vcrrr_capture.c       # Ring buffer + char device
│   ├── vcrrr_capture.h       # Shared header
│   └── vcrrr_ioctl.h         # UAPI header (ioctl defs, frame header)
├── daemon/
│   ├── Cargo.toml
│   ├── src/
│   │   ├── main.rs
│   │   ├── device.rs
│   │   ├── recorder.rs
│   │   └── config.rs
│   └── README.md
├── tools/
│   ├── encode.sh             # Quick ffmpeg encode script
│   └── test_read.c           # C test program for char device
├── .gitignore
└── README.md
```