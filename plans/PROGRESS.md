# Progress Log

Breadcrumb trail of decisions, outcomes, and next steps. Updated as work progresses.

---

## 2025-12-05 — Project Init & Planning

### Decisions Made

| Decision | Choice | Rationale |
|----------|--------|-----------|
| Target OS | Linux (Ubuntu VM in Parallels) | Kernel module needed; Mac doesn't have DRM/KMS. VM has virtio-gpu, kernel headers, all dev libs. |
| Kernel module language | C | Standard for DRM/KMS drivers. All existing virtual display drivers are C. Module is small (~800-1200 lines). Rust kernel support exists but adds friction for no gain here. |
| Daemon language | Rust | File I/O, error handling, CLI parsing benefit from Rust's type system. gpu-capture already uses Rust. |
| Frame buffer strategy | shmem-backed GEM (`drm_gem_shmem_create`) | Compositor writes directly into system memory. Capture = memcpy, no GPU readback. Critical for 3.3 GB VM. |
| Capture trigger | hrtimer at 30 Hz | Guarantees deterministic frame rate regardless of compositor activity. Atomic commit hook as secondary trigger for low-latency cases. |
| Ring buffer design | 3 slots, single-producer/multi-consumer | Enough depth to absorb reader latency without blocking the capture timer. Lock-free reads via sequence numbers. |
| Frame output format | Raw RGBA binary (v1) | Simplest to implement and debug. PNG/encode as post-process step. |
| gpu-capture integration | Loose coupling (Option 1) | vcrrr-daemon writes frames; gpu-capture or a separate encode step reads them. No tight dependency. Evaluate Option 3 (gpu-capture vcrrr backend) later. |
| Project name | `vcrrr_monitor` | User's choice. |

### Architecture Decisions

- **Separate kernel module and userspace daemon.** Driver captures, daemon writes, encoder runs later. Clean boundaries.
- **Char device UAPI** (`/dev/vcrrr_monitor`) with ioctl control + blocking read. Standard Linux pattern, easy to consume from any language.
- **Frame header prepended to pixel data** on read(). 32-byte header with magic, dimensions, sequence number, timestamp. Consumer validates magic and reads accordingly.
- **Two display modes:** 3840×2160@30 (primary) and 1920×1080@30 (fallback for memory-constrained scenarios).

### Environment Verified

- Ubuntu 26.04.1 LTS, kernel 7.0.0-43-generic, aarch64
- Kernel headers installed, test module builds and loads ✅
- virtio-gpu active, card1 with Virtual-1 connector showing 4096x2160 mode ✅
- GNOME Shell on Wayland ✅
- ffmpeg 8.0.1, libx264-dev, libdrm-dev, libwayland-dev all installed ✅
- 3.3 GB RAM, ~9 GB free disk ⚠️ (tight for 4K frame buffers)

### Files Created

- `plans/ARCHITECTURE.md` — Full architectural plan
- `plans/API.md` — UAPI reference, daemon CLI, Rust library API
- `README.md` — Project overview
- `.gitignore` — Build artifacts, recordings, IDE files
- `driver/Makefile` — Kernel module build
- `driver/vcrrr_ioctl.h` — UAPI header (ioctl defs, frame header struct)
- `driver/vcrrr_internal.h` — Internal driver header (device structs, ring buffer, function decls)
- `driver/vcrrr_monitor_drv.c` — Main DRM driver (modes, plane/connector/encoder/CRTC helpers, platform driver)
- `driver/vcrrr_capture.c` — Capture subsystem stub (ring buffer + char device placeholders)

### Current State

**Phase 1 (Skeleton DRM Driver): IN PROGRESS**

The driver code is written but **not yet compiled or tested**. Key gaps:

1. ❌ Not built on the VM yet — need to copy files over and run `make`
2. ❌ No connector/CRTC/encoder/plane instantiation in `vcrrr_probe()` — only mode config funcs and drm_dev_register are wired up
3. ❌ `vcrrr_fb_create` uses `drm_gem_shmem_create_with_handle` but the signature may not match kernel 7.0 — need to verify
4. ❌ `drm_gem_fb_create_with_funcs` may not exist or may have different signature
5. ❌ Char device not registered (no cdev_init, no class_create, no /dev node)
6. ❌ Capture timer not implemented (stubs only)
7. ❌ No test that GNOME/Mutter actually sees the new display

**Phase 2-5: NOT STARTED**

### Next Steps (Priority Order)

1. **Copy driver files to VM and compile.** Fix any build errors. This is the fastest way to find API mismatches.
2. **Wire up connector/CRTC/encoder/plane in probe().** The driver needs actual display objects, not just mode config.
3. **Verify GNOME sees the display.** `ls /sys/class/drm/`, check `wlr-randr` or GNOME display settings.
4. **Implement char device registration.** cdev + class + /dev node.
5. **Implement capture timer + ring buffer.** The core value proposition.
6. **Write a simple C test program** that opens /dev/vcrrr_monitor, calls GET_INFO, START, and reads a frame.

### Known Risks

- **Mutter may not pick up a second DRM device.** GNOME/Mutter is known to be picky about connector types and may require EDID data. Mitigation: test early, add EDID blob if needed.
- **Memory pressure.** 3 × 33 MB ring buffer + compositor buffers for extra display on a 3.3 GB VM. May need to start at 1080p.
- **`drm_gem_shmem_create_with_handle` API drift.** Kernel 7.0 is very new; helper signatures may differ from what's documented. Build will reveal this.
- **Virtio-GPU interaction.** Our module creates a separate DRM device (card2). Virtio-gpu is card1. Mutter needs to composite across both. Should work but untested.

### Lessons Learned

- The `prlctl exec` interface is finicky — need to pipe commands via stdin to `/bin/sh`. Direct command args don't work reliably.
- Got into a tool-call loop reading the same file segment repeatedly. Need to batch reads and avoid re-reading unchanged content.
- Writing large files in one tool call can hit token limits. Split into smaller writes or use `write_file` carefully.
---

## 2025-12-06 — First Successful Build

### What Happened

After many iterations fixing kernel API mismatches, `vcrrr_monitor.ko` now compiles cleanly on kernel 7.0.0-43-generic. The fix was straightforward once identified: C requires `struct drm_display_mode *` in casts even with `-fms-extensions`. The compiler error message ("undeclared") was misleading — it wasn't about the include, it was about the bare type name without `struct`.

### Key Lesson

The c-cpp-guardrails skill's diagnostics reference says: *"Fix the first error, rebuild, and repeat."* I should have applied this sooner instead of investigating include orders and preprocessor output. The first error was the only real one; everything else followed from it or was a red herring.

Also: `prlctl exec` round-trips are expensive. Batch queries into single shell invocations. Don't re-run the same command hoping for different output.

### Current State

**Phase 1 (Skeleton DRM Driver): BUILDING ✅, NOT YET LOADED**

- [x] Kernel module compiles cleanly
- [x] `vcrrr_monitor.ko` exists on VM at `/tmp/vcrrr_src/`
- [ ] Module not yet loaded (`insmod`) — need to verify it registers a DRM device
- [ ] No connector/CRTC/encoder/plane instantiated yet — just mode config funcs + drm_dev_register
- [ ] Char device not registered (no cdev, no /dev node)
- [ ] Capture timer not implemented (stubs only)

### Next Steps

1. **Load the module** (`insmod /tmp/vcrrr_src/vcrrr_monitor.ko`) and check `dmesg` for our probe message.
2. **Verify DRM device appears** in `/sys/class/drm/` (should be card2 or similar).
3. **Check if GNOME/Mutter sees it** — `ls /sys/class/drm/card2*` or check display settings.
4. **Wire up connector/CRTC/encoder/plane** in probe() so the driver has actual display objects.
5. **Register char device** and test ioctl/read from userspace.

### Decisions Log Addendum

| Decision | Choice | Rationale |
|----------|--------|-----------|
| `struct` keyword in C casts | Required despite `-fms-extensions` | Kernel 7.0 GCC 15 enforces this even with MS extensions enabled. Bare `drm_display_mode` without `struct` is not recognized as a type in cast context. |
| Include order | `drm_modes.h` before `drm_connector.h` | Avoids potential circular dependency issues. `drm_connector.h` forward-declares `struct drm_display_mode` but doesn't include the full definition. |
| DRM device ownership | Pointer (`struct drm_device *drm_ptr`) not embedded | `drm_dev_alloc()` returns a heap-allocated pointer. Embedding would require a different allocation strategy (e.g., `devm_drm_dev_alloc`). Pointer is simpler for now. |

---

## 2026-12-09 — Display path working; char device and connect/disconnect

### What Happened

- Driver loads cleanly on 7.0.0-44 with managed DRM objects, CVT 30 Hz
  modes, hrtimer vblank (page flips measured 29.92–30.02 Hz) and a primary
  plane with atomic_check/atomic_update (a missing atomic_update oopsed the
  first modeset).
- Mutter 50.1 never makes a monitor for a connector that is already
  connected when a card is hot-added; it needs a disconnected -> connected
  transition after it opened the card (and debounces disconnects for 3 s).
- So the connector now starts disconnected and `/dev/vcrrr_monitor`
  CONNECT/DISCONNECT plug it in and out. Verified: Mutter adds Virtual-17 at
  3840x2160@29.99 on CONNECT and scans out to it, removes it on DISCONNECT.

### Decisions Log Addendum

| Decision | Choice | Rationale |
|----------|--------|-----------|
| Who plugs the monitor in | CONNECT ioctl, owned by the open file; last close unplugs | Hot-added cards need a real connect transition for Mutter; tying it to a file makes a crashed daemon unplug the monitor. |
| Connect vs record | Separate ioctls | Monitor must exist before recording (user arranges windows); per-recording connect would hit Mutter's 3 s debounce and reshuffle the desktop. |
| Daemon lifetime | On demand (D-Bus/socket activation) | Available to apps without running, or showing a monitor, when idle. |
| Char device | misc device, `/dev/vcrrr_monitor` | No major/class bookkeeping; `.owner` pins the module while open; sysfs unbind disabled. |


---

## 2026-12-10 — Frame capture working

### What Happened

- Capture implemented: the plane's atomic_update hands the visible fb to the
  capture path; a 30 Hz hrtimer queues a work item that vmaps it and copies
  the visible rectangle into a 3-slot ring; read() returns header + pixels,
  poll() reports readiness, per-reader positions with drop counting.
- udev rule (`uaccess`) gives the desktop user access to the node.
- Verified in a logged-in GNOME session as that user: Virtual-17 extends the
  desktop, 90 consecutive 3840x2160 frames at 29.97 fps, slow reader skips
  and counts drops, pause/resume, STOP drains to EOF, DISCONNECT frees the
  ring. A captured frame shows the desktop wallpaper.
- Fixed in the UAPI: the frame header is 40 bytes, not 32
  (VCMIRROR_FRAME_HEADER_SIZE was wrong; now static_assert'ed).
- The guardrails build now also builds and lints tests/*.c on the VM.

### Decisions Log Addendum

| Decision | Choice | Rationale |
|----------|--------|-----------|
| Where capture copies | Work item, not the hrtimer callback | vmap/dma-buf CPU access can sleep. Ordered queue: a tick that finds the last copy still running is skipped rather than piling up. |
| Which fb is captured | Reference taken in plane atomic_update | No reaching into plane->state without modeset locks; the ref keeps the fb alive while copying. |
| Ring memory | 3 × 33 MB vmalloc, allocated on START, freed on DISCONNECT | Sized for the largest mode so mode changes need no realloc; nothing held while unplugged. |
| Reader/producer exclusion | Per-slot rw_semaphore + seq re-check | Readers can copy different slots concurrently; a reader never sees a half-written frame. |
| Node access | udev `uaccess` tag | Same model as /dev/dri/card*: the active seat user, which is who runs the on-demand daemon. |

---

## 2026-12-10 — Daemon

### What Happened

- `daemon/` (Rust, zbus/tokio): on-demand D-Bus service org.vcrrr.Monitor1
  with Open/Close (per-client holds, released when a client leaves the bus),
  Start/Stop/Pause/ResumeRecording, polled status properties, idle exit; the
  same binary is the CLI.
- Live encoding through an ffmpeg child: H.264 CRF 18 yuv420p BT.709 (fully
  tagged via setparams) in fragmented MP4, or lossless libx264rgb qp 0 MKV.
  Missed frames are filled by repeating the previous one.
- Measured on the VM before choosing: 4K x264 ultrafast ~85 fps encode-only,
  lossless x264rgb ~72 fps, FFV1 ~27 fps (too slow); raw frames ~1 GB/s.
- Verified in the GNOME session at 3840x2160: 151 frames / 5 s, 0 missed;
  pause excluded; kill -9 of the client finalizes the file and unplugs;
  idle exit; decoded frame looks right.
- Bug found by the e2e test: the recorder thread started before START, and
  read() before START is EOF, so most recordings had 0 frames. The reader
  fd is opened before START, its thread started after.

### Decisions Log Addendum

| Decision | Choice | Rationale |
|----------|--------|-----------|
| Raw frames to disk | Dropped for live encoding | 4K30 raw is ~1 GB/s; the VM's 8 GB free lasts ~9 s. |
| Default output | H.264 CRF 18 yuv420p BT.709, fragmented MP4 | Visually lossless, plays anywhere, survives a crash. `--lossless` for bit-exact RGB. |
| Encoder integration | ffmpeg child process, frames on stdin | No libav bindings to build/version; ffmpeg 8 is on the system. |
| Missed frames | Repeat the previous frame | Keeps constant 30 fps with real-time duration. |
| Rust toolchain | rustup on the VM, as the desktop user | No Linux linker on the Mac; mirrors how the module is built. ~0.9 GB of disk with deps. |
| Service lifetime | D-Bus activation, idle exit after 10 s | Apps just call the bus name; nothing runs (or stays plugged in) when unused. |

---

## 2026-12-10 — Tick timestamps and change notifications

### What Happened

- Kernel: frames are stamped with their capture tick (the hrtimer's
  scheduled expiry, on an exact grid anchored at START/RESUME) instead of
  copy-finish time, and the first frame of each run carries
  VCMIRROR_FRAME_DISCONT.
- Daemon: a Timeline places frames on that grid (replacing seq-gap
  detection, which could not see ticks the kernel skipped and would have
  counted a pause as missed frames); PropertiesChanged for every property;
  RecordingStopped signal however a recording ends, including a recorder
  that fails on its own (ffmpeg died), which was previously unnoticed until
  Stop; `watch` subcommand; `record` waits on the signal instead of polling.
- Found by testing: fragmented MP4 only flushed at keyframes (every 250
  frames), so a recording killed in its first ~8 s was unreadable. Now 1 s
  fragments with per-packet flush.

- Verified after a module swap, in a fresh GNOME session: frames on the
  exact grid, 30.00 fps, DISCONT on the first frame and after RESUME; a 4 s
  recording with a 1 s pause gives 91 frames / 3.03 s with 0 repeats (the
  old kernel filled the pause: 42 repeats); a 5 s recording right after
  login had 2 repeats, ticks missed while GNOME was busy, which seq-based
  detection could not have seen.
- Ending the session with `loginctl terminate-session` for the swap left
  the user manager stopping the old GNOME units for ~90 s; logins in that
  window looped back to the greeter. Use `terminate-user` and wait.

### Decisions Log Addendum

| Decision | Choice | Rationale |
|----------|--------|-----------|
| Frame timing | Tick timestamps + DISCONT, output stays CFR | The source is a fixed 30 Hz grid, so VFR gains nothing; timestamps reveal kernel-skipped ticks that seq cannot, and DISCONT keeps pauses out. |
| Counter notifications | Published at most once a second | FramesWritten changes 30×/s; per-frame PropertiesChanged would flood the bus. |

---

## 2026-12-10 — Black frames: refuse foreign PRIME imports

### What Happened

- Recordings went black a few seconds in. Tracing the plane's fb each second
  against the recording's luma: GNOME double-buffers between two
  framebuffers that were PRIME-imported from virtio-gpu (debugfs
  `imported=yes`); one read as content, the other as black. virtio-gpu
  renders on the host, so a CPU read of its dma-buf is stale.
- The driver's gem_prime_import now accepts only our own buffers coming back
  and refuses foreign dma-bufs (-EOPNOTSUPP). Mutter's zero-copy import
  fails once and it falls back for good to copying each frame into our shmem
  dumb buffers (COPY_MODE_PRIMARY).
- Verified in the GNOME session: 12 s recording, 0 black frames of 361,
  0 repeats; ioctl and capture tests pass; no kernel warnings.
- The content-wait (recordings start at the first non-black frame after
  plug-in) went in just before; it is still needed for GNOME's black
  placeholder right after plug-in.

### Decisions Log Addendum

| Decision | Choice | Rationale |
|----------|--------|-----------|
| PRIME import | Own buffers only | Capture is a CPU read; another GPU's buffer has no reliable CPU view. Costs the compositor a copy per frame, which it was going to need for correct capture anyway. |

---

## 2026-12-10 — systemd unit, mmap ring

### What Happened

- systemd user unit vcrrr-daemon.service (Type=dbus) behind D-Bus
  activation; logs in the user journal.
- Ring rewritten for zero-copy reading: one vmalloc_user area, reference
  counted (ring, mappings, copying readers), slots pinned by readers, the
  capture writes the oldest unpinned slot; RING_INFO / ACQUIRE_FRAME /
  RELEASE_FRAME ioctls; read() kept (pins a slot just while copying).
- Daemon reads frames in place through the mapping. Measured daemon CPU for
  10 s of 4K: 13% of a core with read(); 12% with mmap alone; ~10% after
  also raising ffmpeg's pipe from 64 KiB to 1 MiB (the pipe write, ~500
  round trips per 33 MB frame at 64 KiB, was the bigger cost).
- clang-tidy caught a contract hole: the frame-taking helper forwarded
  wait_event_interruptible()'s int, so a (never actually returned) positive
  value would have been read as a slot index with an uninitialized header.
- Capture test covers the mmap path: refused writable/wrong-size maps, a
  pinned slot byte-identical for 400 ms while 12 frames were captured
  around it, old mapping readable after DISCONNECT.

---

## 2026-12-10 — Mirror test with a person at the keyboard

- Mirrored the main display onto the virtual monitor (one logical monitor,
  `gdctl set --logical-monitor --primary --monitor Virtual-1 --mode
  1920x1080@60.000 --monitor Virtual-17 --mode 1920x1080@29.976`; Mutter
  mirrors monitors of the same size at different refresh rates), held the
  monitor with `systemd-run --user ... vcrrr-daemon monitor`, and recorded
  30 s while the user clicked around a browser.
- Result: 901 frames / 30.03 s, 0 repeated, 1920x1080 H.264 BT.709, 7.0 MB;
  every interaction is in it. The user confirmed it matches the screen.
  (A streaming video's picture was black on the real screen too: Parallels
  does not play that service's protected video; not a capture issue.)
- After unplugging, Parallels no longer offered the old main display mode
  (1504x1046): its resolution follows the VM window, so restoring an exact
  mode can fail; it came back as 1728x972.

---

## 2026-12-10 — SET_MODE and `mirror`

- Kernel SET_MODE ioctl: a requested size becomes the preferred mode, ahead
  of the standard ones; settable before CONNECT (applies at plug-in), owner
  only while connected, reset at unplug; a connector hotplug event makes
  the compositor re-read the modes (the status-change HPD helper sends
  nothing when only the modes change). CVT rounds widths down to a multiple
  of 8, so the timings are made for the width rounded up and the active
  width set back (refresh unchanged).
- Daemon: SetResolution (before or after Open), RequestedResolution;
  `--size` on monitor/record; `mirror` plans the layout from Mutter's
  DisplayConfig (pure, unit-tested) and applies it as temporary.
- Verified in the GNOME session: ioctl test (limits, EBADF/EPERM, the new
  first mode within 100 ms, reset at unplug); `mirror` matched the main
  display's 1728x972 and mirrored it; the main display's mode was
  1728x972@59.960 before, during and after; the recording is 1728x972 and
  shows the main desktop.

---

## 2026-12-10 — Library + CLI split

- The Rust code is a workspace: `crates/vcrrr` (library) and
  `crates/vcrrr-daemon` (service + CLI using it). Files moved with git mv.
- Library API: `Device` (typed ops), `RingReader`/`Frame` (frames borrow the
  reader, so the compiler now enforces "do not use a frame after the next
  acquire", which was a comment before), `record::Recording` with
  `RecordOptions`, `encode`, `client` (Monitor1Proxy + StartOptions
  builder), `mirror`, `uapi`. Typed `vcrrr::Error` (thiserror) with
  `errno()` instead of anyhow; the daemon keeps anyhow. `client` feature
  (default) gates zbus/tokio.
- Examples: `grab_frame` (device, saves a PPM), `record_dbus` (service).
- Checks: clippy -D warnings with and without `client`, 17 + 4 unit tests,
  3 compiled doc examples, `cargo doc` with -D warnings (also in CI).

---

## 2026-12-10 — Sound

- `vcrrr::audio`: PipeWire capture through `pw-record` (raw 48 kHz s16le).
  System mode records the default sink's monitor; app mode runs an
  unconnected capture stream and links it, by port id, to the playback
  streams whose application name or binary matches, re-checking the graph
  (`pw-dump`) every 250 ms. Proven first with two tones: the unchosen one
  measured -54 dB (filter leakage) against -24 dB for the chosen one.
- The recorder muxes it live (ffmpeg fd 3; AAC 192k, or FLAC when
  lossless). An audio thread paces it by the clock: silence fills gaps
  (PipeWire sends nothing while nothing plays), paused time is dropped,
  each segment restarts the clock. Writes are non-blocking in 4 KiB
  (PIPE_BUF) chunks, keeping samples whole and never blocking the lock the
  recorder needs; partial reads are carried to keep 4-byte alignment.
- Bug found by the e2e test: ffmpeg probed the raw audio input for ~5 s
  before reading video, so the video pipe stalled and 146 of 151 frames
  were repeats. `-probesize 32 -analyzeduration 0` fixed it (0 repeats).
- Verified in the GNOME session (tones as apps): system has both tones;
  --audio-app ToneA has 440 Hz only; none has no track; an app not playing
  gives a silent track of the right length; a 2 s pause leaves 4 s of both;
  lossless has FLAC. Audio and video lengths agree within ~0.1 s.

---

## 2026-12-10 — Sound through Sound Scraper's capture crate

- Replaced the PipeWire command-line backend with Sound Scraper's capture
  crate (`sound_scraper_capture`, same author), relicensed MIT OR
  Apache-2.0 for this (sound-scraper PR #92) and used as a git dependency
  pinned to that commit. It uses the PulseAudio client API (PipeWire serves
  it too): per-app capture monitors the app's own sink inputs, follows new
  ones through events, groups child processes running the same program,
  and delivers silence while nothing plays.
- vcrrr::audio is now an adapter: names -> apps (sound-server app names,
  then running binaries via /proc), one session per app, mixed; the output's
  rate/channel count is learned from the first chunk and handed to ffmpeg
  as f32le. Behaviour change: an app must be playing when recording starts.
- Verified in the GNOME session with paplay "apps": system has both tones;
  one app only its tone (other at -54 dB); two apps mixed; a missing app is
  a clear error; pause, lossless and none as before; no pw-* processes.

