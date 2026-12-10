# VCMonitor Project Conventions

## Project Overview
Virtual monitor kernel driver + userspace capture pipeline for Linux.
Creates a virtual 4K@30fps DRM display and captures framebuffer data via character device.

## Code Style
- Kernel module: C (kernel 7.0.0+, aarch64, GCC 15.2)
- Daemon: Rust (future phase)
- Follow kernel coding style (tabs for indentation, 80-col preferred but not strict)
- Use `pr_info`/`pr_err` with DRIVER_NAME prefix for logging
- Single `goto err_cleanup` exit pattern in probe functions

## Build & Test
- **VM access:** `prlctl exec "Ubuntu 24.04.3 ARM64" /bin/sh` (pipe commands via stdin)
- **File transfer:** `cat file | timeout 15 prlctl exec "Ubuntu 24.04.3 ARM64" /bin/sh -c 'cat > /path'`
- **Build/install on a Linux machine:** top-level `Makefile` (see README):
  `make`, `make check`, `sudo make install` or `sudo make dkms-install`,
  `make install-user`. CI (.github/workflows/ci.yml) builds the module
  against Ubuntu 26.04 headers and runs the daemon checks on x86_64 and arm64
- **Load (dev VM):** `insmod /tmp/vcrrr_guardrails/driver/vcrrr_monitor.ko`
- **Check:** `dmesg | grep vcrrr; ls /sys/class/drm/`
- Kernel headers at `/usr/src/linux-headers-$(uname -r)/` (7.0.0-44-generic since 2026-12-08)
- **Guardrails check:** `~/.claude/skills/c-cpp-guardrails/scripts/check.sh` runs
  `tools/vm-build.sh`, which copies `driver/` and `tests/` into a fresh
  `/tmp/vcrrr_guardrails/` on the VM (same layout), builds the module with
  `KCFLAGS=-Werror` (-> `driver/vcrrr_monitor.ko`) and each `tests/*.c` with
  gcc `-Werror` (-> `tests/<name>`), then generates a clang-friendly
  `compile_commands.json` there. `tools/vm-clang-tidy.sh` runs clang-tidy 21
  (apt, on the VM) against it and maps paths back to the repo. Checks are in
  `.clang-tidy` (C/kernel-specific; analyzer core findings fail the check). The test step
  SKIPs (no automated insmod test yet).

- **Rust workspace** (root Cargo.toml: `crates/vcrrr` library,
  `crates/vcrrr-daemon` CLI/service on top): `tools/vm-cargo.sh [install]`
  builds it on the VM as `parallels` with its rustup toolchain
  (~/.cargo/bin; the Mac cannot link Linux binaries): clippy `-D warnings`
  (also the library without its `client` feature), `cargo test
  --workspace`, release build;
  `install` puts the binary in ~/.local/bin and the D-Bus activation file
  in ~/.local/share/dbus-1/services. Target dir ~/.cache/vcrrr-daemon-target
  (/tmp is a 1.7 GB tmpfs: never put large files there). Cargo.lock is
  copied back to the host
- **Daemon e2e (needs the user logged in; the monitor appears briefly):**
  as parallels with `DBUS_SESSION_BUS_ADDRESS=unix:path=/run/user/1000/bus`:
  `vcrrr-daemon record -o /tmp/x.mp4 --duration 5`, then `ffprobe`

## Architecture Decisions
- **Kernel module language:** C (standard for DRM/KMS, all existing virtual display drivers are C)
- **Daemon language:** Rust (file I/O, error handling benefit from type system)
- **Framebuffer strategy:** shmem-backed GEM (`drm_gem_shmem_create`) — CPU-accessible, no GPU readback
- **Capture trigger:** hrtimer at 30 Hz (deterministic frame rate)
- **Ring buffer:** 3 slots, single-producer/multi-consumer, lock-free reads
- **Char device UAPI:** `/dev/vcrrr_monitor` with ioctl control + blocking read
- **gpu-capture integration:** Loose coupling (daemon writes frames, gpu-capture encodes separately)

## Known Gotchas
- `prlctl exec` round-trips are expensive — batch queries into single shell invocations
- `prlctl exec` doesn't handle binary well — use `cat | sh -c 'cat > file'` for file transfer
- Don't re-run the same command hoping for different output; check prerequisites first
- `prlctl exec` re-splits `sh -c "<cmd>"` on spaces — send commands on stdin
- `prlctl exec` intermittently fails with `PrlJob_GetRetCode/GetResult: Invalid
  argument` and no output; the vm-*.sh tools detect this with a sentinel line
  and retry, so empty output is never read as success
- A kernel oops in module init/exit leaves the module stuck in `coming`/`going`
  (or a DRM lock held); later insmods block silently. Check
  `/sys/module/vcrrr_monitor/initstate` and `journalctl -k`; only a VM reboot
  (`prlctl reset`; graceful restart hangs) clears it
- modetest: `-M vcrrr_monitor` alone fails (libdrm's name lookup skips
  devices with a busid); use `-M vcrrr_monitor -D vcrrr_monitor`
- modetest needs DRM master, which logind gives gnome-shell. Switch to a free
  VT first (`chvt 6`, then `chvt` back to `fgconsole`'s old value). Keep its
  stdin open (`sleep 14 | timeout -s INT 12 modetest ... -v`): with
  /dev/null it sees EOF and exits before printing any `freq:` line
- rmmod returns EBUSY while gnome-shell/logind hold card0 open (refcnt > 0):
  that is not a driver fault. Unloading needs the session stopped or a reboot.
  With only the login screen up (no user session): `systemctl stop gdm`,
  rmmod/insmod, `systemctl start gdm`. To end a logged-in session for a swap use
  `loginctl terminate-user <user>` and wait until `user@<uid>.service` is
  inactive, never just `terminate-session`: the user manager survives with
  the old GNOME units stopping (~90 s) and every login meanwhile fails with
  "Transaction for gnome-session@ubuntu.target/start is destructive" and
  "Session never registered" (a login loop). Also note
  `systemctl --machine=<user>@.host --user ...` starts a user manager
- Mutter (50.1) never makes a monitor for a connector that is already
  connected when a card is hot-added: the device-add path reads connectors
  but does not reload the monitor manager, and later HOTPLUG events see no
  change. It needs a real disconnected -> connected transition after the
  card is open, more than 3 s apart (Mutter debounces disconnects for
  CONNECTION_CHANGE_TIMEOUT = 3 s). Manual plug: `echo off >
  /sys/class/drm/card0-Virtual-17/status`, wait > 3 s, `echo on > ...`
  (`detect` returns to normal). A Mutter started after insmod (boot,
  VT resume) reads everything and is fine
- Mutter (50) does not drop a secondary GPU when its card is removed: after
  rmmod/modprobe -r and a reload while a session runs, it logs "device
  already present" and never uses the new card. Unload/reload only with no
  session using it (log out, or swap via gdm as above). `sudo make
  uninstall` unloads the module (Mutter closes card0 while no monitor is
  plugged in, so it is not held)
- Mutter debug logs for the greeter: `systemctl --machine=gdm-greeter@.host
  --user set-environment MUTTER_DEBUG=kms,backend`, restart gdm, read
  `journalctl _PID=<gnome-shell>`; `unset-environment` afterwards
  (/etc/environment.d and unit drop-ins are not picked up)
- Never rmmod a build known to be broken: reboot instead
- Tests (built by vm-build.sh; the build dir is root-only, so copy them to
  a 0755 dir to run as the desktop user):
  `vcrrr_ioctl_test /sys/class/drm/card0-Virtual-17/status [hold_seconds]`
  (state machine; leaves nothing connected) and
  `vcrrr_capture_test [frame.bmp]` (needs a compositor that lights the
  monitor: records 90 frames, checks rate/drops/pause/EOF; the BMP is a 4x
  downscaled frame, `sips -s format png` on the host to view it)
- `dmesg -C` clears the buffer — useful for isolating new module output
- insmod may hang if DRM objects are incomplete — add debug prints between steps
- `drm_mode_config_init` must be called before setting `.funcs` (use `drmm_mode_config_init`)
- In C casts, use `struct drm_display_mode *` not bare `drm_display_mode *` (despite `-fms-extensions`)
- Platform driver needs a matching platform device to trigger probe — create one in module_init

## File Layout
```
.clang-tidy          Lint config (C, kernel)
driver/              Kernel module (C)
  Makefile           Build rules
  vcrrr_ioctl.h      UAPI header (ioctl defs, frame header struct)
  vcrrr_internal.h   Internal structs and function declarations
  vcrrr_monitor_drv.c  Main DRM driver + probe/init logic
  vcrrr_capture.c    Char device + ioctls (capture timer/ring still stubs)
tests/               Userspace tests run on the VM (ioctl + capture)
crates/vcrrr/        Rust library (device, zero-copy frames, recorder, D-Bus client, mirror)
crates/vcrrr-daemon/ Rust D-Bus service + CLI on top of the library
udev/                70-vcrrr-monitor.rules (uaccess for /dev/vcrrr_monitor)
.agents/             c-cpp-guardrails settings
daemon/              Userspace daemon (Rust) — not yet created
plans/               Architecture, API reference, progress log
research/            Research notes and debugging references
tools/               Helper scripts (vm-build.sh, vm-clang-tidy.sh)
```

## Current State (as of last commit)
- Module compiles with `-Werror` on kernel 7.0.0-44-generic; guardrails check
  (build + clang-tidy) passes ✅
- Loads on the VM with no warnings, `card0` registered, connector `Virtual-*` connected ✅
- Modes generated by `drm_cvt_mode()` (CVT reduced blanking, +H -V) at
  VCMIRROR_FPS: 3840x2160@29.99, 1920x1080@29.98 ✅
- All display objects DRM-managed (drmm_*), with atomic state hooks ✅
- The old "insmod hang" was a module stuck in `coming` after a Dec 6 oops;
  see research/drm-debug-notes.md
- Device node opens (driver .fops), dumb buffers via shmem GEM ✅
- Vblank via DRM vblank-timer helpers (hrtimer, period from the mode) ✅
  modeset + page flips from VT 6: 29.92–30.02 Hz flips for the 29.98 Hz
  mode, no warnings
- Primary plane has atomic_check (no scaling/positioning) and a no-op
  atomic_update (mandatory: the commit helper calls it unchecked)
- `/dev/vcrrr_monitor` (misc device): CONNECT/DISCONNECT plug the virtual
  monitor in and out; the connector starts disconnected, `.detect` reports
  the flag, `drm_connector_helper_hpd_irq_event` sends the uevent. The open
  file that connected owns it; its last close unplugs ✅
- Capture ✅: plane atomic_update keeps a ref on the visible fb; a 30 Hz
  hrtimer queues work on an ordered WQ_HIGHPRI workqueue that vmaps the fb
  and copies the visible rect into a 3-slot ring (vmalloc, 33 MB/slot,
  allocated on START, freed on DISCONNECT); per-slot rwsems vs readers.
  read()/poll() per API.md
- Verified in the logged-in GNOME session, as the desktop user via the
  uaccess udev rule: both tests pass; Virtual-17 extends the desktop at
  (1504,0); capture 29.97 fps at 3840x2160, the frame shows the wallpaper ✅

- Daemon ✅ (`daemon/`, plans/API.md): on-demand D-Bus service
  org.vcrrr.Monitor1 + CLI; live ffmpeg encode (H.264 CRF 18 BT.709 .mp4,
  or lossless RGB .mkv). Verified in the GNOME session: 4K30 with 0 missed
  frames (ffmpeg ~1 core), pause excluded from output, `kill -9` of the
  client finalizes the file and unplugs, idle exit after 10 s

- Frame timing ✅: timestamp_ns is the capture tick on an exact 1/30 s grid
  from START/RESUME, VCMIRROR_FRAME_DISCONT on a run's first frame; the
  daemon's Timeline turns that into CFR, filling kernel-skipped and missed
  ticks with repeats and not filling pauses
- Daemon notifications ✅: PropertiesChanged for every property,
  RecordingStopped(files, frames, repeated, error); `vcrrr-daemon watch`

- PRIME import refused for foreign dma-bufs ✅: GNOME zero-copied frames
  rendered on virtio-gpu into our device, and their CPU view is stale
  (captured black). Mutter now logs "Zero-copy disabled ... import failed"
  and copies into our shmem buffers; 0 black frames in 361
- Content wait ✅: within 10 s of plug-in a recording drops GNOME's black
  placeholder frames and starts at the first non-black frame
  (wait_for_content, default on; WaitingForContent property)

- systemd user unit ✅: D-Bus activation goes through vcrrr-daemon.service
  (Type=dbus); `journalctl --user -u vcrrr-daemon`

- mmap'ed ring ✅: one vmalloc_user area (kref'd: ring + mappings), slots
  pinned by ACQUIRE_FRAME, capture writes the oldest unpinned slot; daemon
  reads in place and pipes to ffmpeg through a 1 MiB pipe: 13% -> ~10% of
  a core at 4K30, no 2 x 33 MB frame buffers

- Mirror test ✅: main display mirrored to the virtual monitor at 1080p,
  30 s recorded with a user clicking around: 901 frames, 0 repeated,
  matches the screen (see PROGRESS 2026-12-10)

- SET_MODE ✅ + `vcrrr-daemon mirror` (GNOME DisplayConfig, temporary
  layout): mirrors the main display at its own resolution (1728x972 in the
  test); main mode identical before/during/after
- Module swaps: the user manager can take > 2 min to stop after a big
  session (browser); the swap script waits up to 300 s

- Audio ✅ through Sound Scraper's capture crate (git dependency on
  curiosity26/sound-scraper, `sound_scraper_capture`, pinned rev in the
  root Cargo.toml; libpulse): system sound by default, `--audio-app` for
  chosen apps (must be playing at start), mixed f32 at the output's rate,
  paced to the clock with silence fill. ffmpeg's raw audio input must have
  `-probesize 32 -analyzeduration 0`, or it reads ~5 s of audio before any
  video and the kernel drops frames meanwhile. Build needs libpulse-dev

## Next Steps
1. Ideas: microphone/voice-over; a GUI/tray client using the D-Bus API;
   measure A/V offset and drift on long recordings
