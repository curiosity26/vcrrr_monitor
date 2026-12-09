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
- **Build:** `cd /tmp/vcrrr_src && make KDIR=/lib/modules/$(uname -r)/build`
- **Load:** `rmmod vcrrr_monitor 2>/dev/null; insmod /tmp/vcrrr_src/vcrrr_monitor.ko`
- **Check:** `dmesg | grep vcrrr; ls /sys/class/drm/`
- Kernel headers at `/usr/src/linux-headers-$(uname -r)/` (7.0.0-44-generic since 2026-12-08)
- Module source synced to VM at `/tmp/vcrrr_src/`
- **Guardrails check:** `~/.claude/skills/c-cpp-guardrails/scripts/check.sh` runs
  `tools/vm-build.sh`, which copies `driver/` into a fresh `/tmp/vcrrr_guardrails/`
  on the VM and builds with `KCFLAGS=-Werror`, then generates a clang-friendly
  `compile_commands.json` there. `tools/vm-clang-tidy.sh` runs clang-tidy 21
  (apt, on the VM) against it and maps paths back to `driver/`. Checks are in
  `.clang-tidy` (C/kernel-specific; analyzer core findings fail the check). The test step
  SKIPs (no automated insmod test yet).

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
- Never rmmod a build known to be broken: reboot instead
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
  vcrrr_capture.c    Capture subsystem stubs (ring buffer + char device)
.agents/             c-cpp-guardrails settings
daemon/              Userspace daemon (Rust) — not yet created
plans/               Architecture, API reference, progress log
research/            Research notes and debugging references
tools/               Helper scripts (vm-build.sh, vm-clang-tidy.sh)
```

## Current State (as of last commit)
- Module compiles with `-Werror` on kernel 7.0.0-44-generic; guardrails check
  (build + clang-tidy) passes ✅
- Loads on the VM: probe completes with no warnings, `card0` registered,
  connector `Virtual-*` connected, modes 3840x2160 + 1920x1080 ✅
- All display objects DRM-managed (drmm_*), with atomic state hooks ✅
- The old "insmod hang" was a module stuck in `coming` after a Dec 6 oops;
  see research/drm-debug-notes.md
- **Not yet tested:** `rmmod` of a working build (remove path now calls
  `drm_atomic_helper_shutdown`), and any atomic commit (nothing has enabled
  the output; Mutter hasn't opened card0)

## Next Steps
1. Test rmmod/reload cycle
2. Vblank: `drm_vblank_init` is called but the CRTC has no enable/disable_vblank
   or vblank events, so atomic commits will stall waiting on flip_done. Either
   implement an hrtimer-driven vblank (fits the 30 Hz capture timer) or drop
   drm_vblank_init until then
3. Verify GNOME/Mutter sees the virtual display (may need a udev seat tag)
4. Wire up char device registration
5. Implement capture timer + ring buffer
