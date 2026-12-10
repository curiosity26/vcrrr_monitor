# vcrrr_monitor

A virtual monitor for Linux that you can record.

`vcrrr_monitor` is a kernel module that adds a real display to your desktop:
GNOME (or any KMS compositor) sees a new monitor, you can drag windows onto
it, mirror your main display to it, or give it to an app as a render target.
Everything shown on it is captured at a steady 30 fps, bit-exact, and handed
to userspace through `/dev/vcrrr_monitor`.

`vcrrr-daemon` is the recorder: an on-demand D-Bus service (and CLI) that
plugs the monitor in, records it to H.264 video live, with all system sound
or only chosen applications' sound, and unplugs it again.
Apps can drive it over D-Bus, or use the `vcrrr` Rust library, which
covers the device, in-process recording and the D-Bus client.

```sh
vcrrr-daemon record -o ~/Videos/demo.mp4 --delay 5   # plug in, 5 s to arrange windows, record until Ctrl-C
vcrrr-daemon mirror                                  # mirror the main display onto it (another terminal: record)
```

## Requirements

- **Linux 6.19 or newer** (it uses the DRM vblank-timer helpers added in
  6.19). Developed and tested on Ubuntu 26.04, kernel 7.0, on arm64.
- Kernel headers for the running kernel (`linux-headers-$(uname -r)`) and a
  compiler (`build-essential`).
- For the recorder: Rust 1.89+ (from `rustup`; distro packages are often
  older), `ffmpeg` with libx264, and `libpulse-dev` + `pkg-config` to build
  sound capture (it uses the PulseAudio client library, which PipeWire also
  serves, so it works with either sound server).
- `dkms` if you want the module rebuilt on kernel updates and, with Secure
  Boot on, signed so it can load.
- `mirror` needs GNOME (it uses Mutter's display-config D-Bus API).

On Ubuntu:

```sh
sudo apt install build-essential linux-headers-$(uname -r) dkms ffmpeg libpulse-dev pkg-config
curl https://sh.rustup.rs -sSf | sh     # or your distro's rustc/cargo, if 1.89+
```

## Build and install

There is no configure step: the module builds against your running kernel's
headers, the daemon with cargo.

```sh
make                         # module + daemon (or: make module / make daemon)
make check                   # Rust unit tests + clippy (optional)
make doc                     # API docs for the vcrrr library (target/doc/vcrrr)
```

### The kernel module

With **Secure Boot on** (typical on a real machine), use DKMS: it signs the
module with your machine's MOK key and rebuilds it for every new kernel. The
first time, Ubuntu asks you to set a MOK password and enroll the key on the
next reboot.

```sh
sudo make dkms-install       # module via DKMS + udev rule
```

Without Secure Boot (VMs, or if you prefer), install it for the running kernel:

```sh
sudo make install            # module into /lib/modules/$(uname -r)/updates + udev rule
```

Then load it, now and (optionally) at every boot:

```sh
sudo modprobe vcrrr_monitor
sudo make install-autoload   # /etc/modules-load.d/vcrrr_monitor.conf
```

Loading it does not change your desktop: the virtual monitor starts
*unplugged* and only appears while something holds it (the recorder does).

The udev rule (`udev/70-vcrrr-monitor.rules`) gives the user at the active
local seat access to `/dev/vcrrr_monitor`, the same way `/dev/dri/card*` is
granted, so the recorder never needs root.

### The recorder

As your desktop user (no sudo):

```sh
make install-user            # ~/.local/bin/vcrrr-daemon + D-Bus activation + systemd user unit
```

Make sure `~/.local/bin` is on your `PATH`. The service starts itself on the
first D-Bus call and exits after 10 s idle; its log is
`journalctl --user -u vcrrr-daemon`.

### Uninstall

```sh
make uninstall-user
sudo make uninstall
```

### Troubleshooting

- **`modprobe` says "Key was rejected by service":** Secure Boot is on and
  the module is unsigned. Use `sudo make dkms-install` (and enroll the MOK
  key when asked at the next boot).
- **The monitor never appears after reloading or reinstalling the module
  while logged in:** GNOME (Mutter 50) keeps a stale entry for the removed
  card and ignores the new one ("Failed to hotplug secondary gpu ...:
  device already present" in `journalctl --user`). Log out and back in.
  Loading the module for the first time while logged in is fine.
- **`make` fails on missing `drm/drm_vblank_helper.h`:** the kernel is older
  than 6.19.

## Usage

```sh
vcrrr-daemon monitor [--size 2560x1440]   # plug the monitor in until Ctrl-C
vcrrr-daemon record [-o FILE] [--lossless] [--crf N] [--duration S] [--delay S] [--size WxH] [--no-wait]
                    [--audio system|none] [--audio-app NAME ...]
vcrrr-daemon audio-apps                   # applications playing sound now (names for --audio-app)
vcrrr-daemon pause | resume | stop        # control the current recording from anywhere
vcrrr-daemon mirror                       # mirror the main display at its own resolution (GNOME)
vcrrr-daemon info                         # status
vcrrr-daemon watch                        # print status changes as they happen
```

- Default output: H.264 CRF 18, BT.709, fragmented MP4 in `~/Videos`
  (playable even if the recorder is killed). `--lossless`: bit-exact RGB
  H.264 in MKV.
- The video is constant 30 fps and real-time: missed frames are filled,
  pauses are left out.
- Sound: everything you hear by default (AAC 192k; FLAC with
  `--lossless`). `--audio-app firefox` (repeatable) records only those
  applications (with their child processes), matched by the name or
  binary `audio-apps` shows, so notification sounds and other apps stay
  out. The app must be playing when the recording starts; streams it opens
  later are picked up. `--audio none` for a silent video.
- `record` starts at the first non-black frame after the monitor is
  plugged in (GNOME shows black for a second or two); `--no-wait` turns
  that off.
- To arrange windows before recording, keep `vcrrr-daemon monitor` running
  in one terminal and start `record` in another, or use `--delay`.

## Using it from other programs

- **Rust: the `vcrrr` crate** (`crates/vcrrr`). Three levels:
  - `vcrrr::client`: the D-Bus client (typed proxy, option builder),
    which works without access to the device node;
  - `vcrrr::record` / `vcrrr::encode`: record in-process, the same
    recorder the service runs;
  - `vcrrr::Device` / `RingReader`: plug the monitor in and read raw
    frames zero-copy.

  Errors are a typed `vcrrr::Error` (`.errno()` for device errors). Add it
  with `vcrrr = { git = "https://github.com/curiosity26/vcrrr_monitor" }`;
  see `make doc` and `crates/vcrrr/examples/` (`grab_frame` saves one
  frame, `record_dbus` records through the service). The `client` feature
  (default) brings in zbus/tokio; without it the crate is synchronous.
  The `audio` feature (default) captures sound through
  [Sound Scraper](https://github.com/curiosity26/sound-scraper)'s capture
  crate and needs `libpulse-dev` to build.
- **D-Bus** (any language): service `org.vcrrr.Monitor1` on the session bus.
  `Open`/`Close` hold the monitor, `SetResolution`, `StartRecording(a{sv})`,
  `Stop/Pause/ResumeRecording`, change-notifying properties, and a
  `RecordingStopped` signal. See [plans/API.md](plans/API.md).
- **The device from C** (or anything with ioctl/mmap): `driver/vcrrr_ioctl.h` is
  the UAPI. CONNECT plugs the monitor in, START captures, frames come from
  `read()` or zero-copy from an mmap'ed ring. See [plans/API.md](plans/API.md)
  and the test programs in `tests/`.

## Repository layout

```
driver/                 kernel module (C), UAPI header driver/vcrrr_ioctl.h
crates/vcrrr/           Rust library
crates/vcrrr-daemon/    recorder: D-Bus service + CLI, built on the library
udev/                   udev rule for /dev/vcrrr_monitor
tests/                  C test programs for the device
plans/                  API reference, architecture, progress log
tools/                  development scripts (VM workflow, see AGENTS.md)
```

## How it works

The module is a DRM/KMS driver with one virtual connector, CRTC and plane.
The compositor renders into shared-memory framebuffers; a 30 Hz hrtimer
copies the visible one into a 3-slot ring, stamping each frame with its
tick time. The recorder maps the ring, places frames on that 30 Hz grid,
and pipes them into `ffmpeg`. Design notes and decisions:
[plans/ARCHITECTURE.md](plans/ARCHITECTURE.md),
[plans/PROGRESS.md](plans/PROGRESS.md).

## Development

`AGENTS.md` describes the development setup (a Parallels VM driven from a
macOS host through `tools/vm-*.sh`), the test programs in `tests/`, and
known gotchas. On a Linux machine you can work natively: `make`,
`make check`, and the tests in `tests/` (build with
`gcc -Wall -Wextra -Werror -o t tests/vcrrr_capture_test.c`, run with the
module loaded inside a GNOME session).

## Status

Working end to end on GNOME (Wayland) in an arm64 VM: plug-in on demand,
4K30 capture with no missed frames, live H.264 encoding, mirroring.
Not yet tried on x86 or on bare metal with a real GPU.

## License

- The kernel module, the recorder (`vcrrr-daemon`) and the tests:
  GPL-2.0-only ([LICENSE](LICENSE)).
- The `vcrrr` Rust library: MIT OR Apache-2.0, at your option
  ([LICENSES/MIT.txt](LICENSES/MIT.txt),
  [LICENSES/Apache-2.0.txt](LICENSES/Apache-2.0.txt)).
- The UAPI header `driver/vcrrr_ioctl.h`: MIT.

The library and the header are permissive so programs under any license can
use them. Source files state their license in an SPDX line.
