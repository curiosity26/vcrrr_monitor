# VCMonitor — API Reference

## Kernel Module UAPI

### Character Device: `/dev/vcrrr_monitor`

#### Open Flags

| Flag | Effect |
|------|--------|
| `O_RDONLY` | Read frames from ring buffer |
| `O_RDWR`   | Read frames + issue control ioctls |

Control ioctls (everything but `GET_INFO`) fail with `-EBADF` on a read-only
open. The node is a misc device; `udev/70-vcrrr-monitor.rules` (install with
`make -C driver install-udev`) makes it 0660 and tags it `uaccess`, so logind
gives the user at the active local seat read/write access (an ACL), the same
way `/dev/dri/card*` is granted. Without the rule it is 0600 root.

Multiple readers are supported (each gets an independent read index into the ring).

---

#### Ioctls

##### `VCMIRROR_IOC_GET_INFO` — Query device capabilities

```c
struct vcrrr_info {
    __u32 width;            // visible scanout width, 0 if nothing shown
    __u32 height;           // visible scanout height, 0 if nothing shown
    __u32 fps;              // capture rate (always 30)
    __u32 pixel_format;     // DRM fourcc (e.g. DRM_FORMAT_XRGB8888)
    __u32 ring_slots;       // number of ring buffer slots
    __u32 frame_size;       // pixel bytes per frame now (width * height * 4)
    __u32 capturing;        // 1 if currently capturing, 0 otherwise
    __u32 connected;        // 1 if the virtual monitor is plugged in
    __u64 frames_captured;  // total frames captured since START
    __u32 dropped_frames;   // frames skipped by slow readers, since START
    __u32 max_frame_size;   // largest pixel payload (3840x2160x4)
};
```

No implicit padding: the layout (48 bytes) is the same for 32- and 64-bit
userspace. width/height stay 0 after CONNECT until the compositor puts
something on the monitor (GNOME: ~200 ms); wait for that before START, or
the first frames are simply not produced.

##### `VCMIRROR_IOC_CONNECT` — Plug the virtual monitor in

The DRM connector starts disconnected. CONNECT makes it report connected and
sends a `HOTPLUG=1` uevent, so the compositor adds the monitor. The open file
that called it owns the connection, until `DISCONNECT` on that file or the
file's last close (so a crashed daemon unplugs the monitor).
Returns `0` (also when this file already owns it), `-EBUSY` if another file
owns it.

##### `VCMIRROR_IOC_DISCONNECT` — Unplug the virtual monitor

Owner only. Stops any capture, reports the connector disconnected, sends a
hotplug uevent. Returns `0`, `-ENOTCONN` if not connected, `-EPERM` if another
file owns the connection.

Keep the monitor connected across recordings: compositors may ignore a
disconnect that is quickly undone (Mutter debounces for 3 s), and every
connect/disconnect rearranges the user's desktop.

##### `VCMIRROR_IOC_START` — Begin capture

Starts the 30 Hz timer. Frames begin flowing into the ring buffer.
Returns `0` on success, `-EBUSY` if already capturing, `-ENOTCONN` if the
monitor is not connected. Any writable open may drive capture.

##### `VCMIRROR_IOC_STOP` — Stop capture

Stops the timer. Remaining frames in the ring are still readable.
Returns `0` on success, `-EINVAL` if not capturing.

##### `VCMIRROR_IOC_PAUSE` — Pause capture

Stops the timer but retains ring buffer contents. Useful for temporary holds.
Returns `0` on success, `-EINVAL` if not capturing or already paused,
`-ENOTCONN` if not connected.

##### `VCMIRROR_IOC_RESUME` — Resume after pause

Restarts the timer. Ring buffer continues from where it left off.
Returns `0` on success, `-EINVAL` if not paused, `-ENOTCONN` if not
connected.

##### `VCMIRROR_IOC_SET_MODE` — Change resolution (optional, v2)

```c
struct vcrrr_set_mode {
    __u32 width;
    __u32 height;
};
```

Switches the active mode. Requires a compositor re-commit.

---

#### Read Interface

`read()` returns one whole frame per call:

```
[ vcrrr_frame_header (40 bytes) ][ pixel data (stride * height bytes) ]
```

- A buffer of `VCMIRROR_FRAME_HEADER_SIZE + max_frame_size` bytes always
  fits. A smaller buffer than the frame gets `-EINVAL` and the frame is not
  consumed.
- Blocks while capturing (or paused) and no new frame is ready; `-EAGAIN`
  with `O_NONBLOCK`.
- Returns `0` (EOF) when not capturing and this reader has read every frame
  left in the ring: before the first START, after STOP once drained, and
  after DISCONNECT (which frees the ring).
- Each open file reads independently, starting from the oldest frame in the
  ring. A reader that falls more than `ring_slots` frames behind skips to the
  oldest frame still there; the skipped frames count in `dropped_frames`.
- START discards frames from an earlier recording.
- Frames are captured every 1/30 s from whatever the compositor last put on
  the monitor, so an unchanged screen still yields 30 identical frames per
  second.

##### Frame Header

```c
struct vcrrr_frame_header {
    __u32 magic;          // 0x56434D52 ("VCMM")
    __u32 width;          // frame width in pixels
    __u32 height;         // frame height in pixels
    __u32 stride;         // bytes per row (currently always width * 4)
    __u64 seq;            // monotonically increasing sequence number
    __u64 timestamp_ns;   // capture tick, CLOCK_MONOTONIC (see Frame timing)
    __u32 pixel_format;   // DRM fourcc code
    __u32 flags;          // VCMIRROR_FRAME_DISCONT (bit 0)
};
```

##### Frame timing

Capture ticks fall on an exact grid, `NSEC_PER_SEC / VCMIRROR_FPS` ns
apart, starting at START or RESUME. `timestamp_ns` is the CLOCK_MONOTONIC
time of the tick a frame was captured for, not when its copy finished, so
within a run `(timestamp_ns - first) / period` is a whole number.

- A tick that finds the previous copy still running produces no frame. That
  shows as a timestamp gap of whole periods; `seq` stays consecutive, so
  only timestamps reveal it.
- Frames a slow reader missed show as gaps in both `seq` and timestamps.
- `VCMIRROR_FRAME_DISCONT` marks the first frame of a run (after START or
  RESUME): the grid restarts, and the time before it (a pause) is not part
  of the recording.

A consumer wanting constant frame rate places each frame at tick index
`base + round((timestamp_ns - base_ts) / period)`, rebasing at DISCONT, and
repeats the previous frame for missing indices (what the daemon does).

#### `VCMIRROR_IOC_SET_MODE` — Choose the monitor's resolution

`_IOW('V', 11, struct vcrrr_mode {u32 width; u32 height;})`. Makes
width x height (CVT timings at 30 Hz, exact width) the connector's preferred
mode, listed ahead of the standard 3840x2160 and 1920x1080; `0 x 0` goes back
to just those. While connected the compositor is sent a hotplug event and
re-reads the modes; before CONNECT the request applies at plug-in (so the
monitor appears at that size). Width 320-7680, height 240-4320, at most
3840x2160 pixels (what a ring slot holds), else `-EINVAL`. Needs a writable
open; while connected only the connection's owner (`-EPERM`). Unplugging
resets it.

#### Zero-copy reading (mmap)

Instead of `read()`, a reader can map the ring and take frames in place:

1. After START, `VCMIRROR_IOC_RING_INFO` (`_IOR('V', 10, struct
   vcrrr_ring_info {u64 map_size; u64 slot_bytes; u32 slots; u32 reserved;})`)
   says how; `-ENODATA` before the first START allocated the ring.
2. `mmap(NULL, map_size, PROT_READ, MAP_SHARED, fd, 0)`. Writable mappings
   are refused (`-EPERM`), any other length or offset is `-EINVAL`.
3. `VCMIRROR_IOC_ACQUIRE_FRAME` (`_IOR('V', 8, struct vcrrr_frame_ref
   {struct vcrrr_frame_header hdr; u32 slot; u32 reserved; u64 offset;})`)
   behaves like `read()` (same frame choice, blocking, `-EAGAIN` with
   `O_NONBLOCK`, drops counted) but returns where the pixels are in the
   mapping and *pins* that slot: the capture writes only unpinned slots, so
   the frame stays unchanged until `VCMIRROR_IOC_RELEASE_FRAME`
   (`_IO('V', 9)`), the next `ACQUIRE_FRAME`, or close. One pin per open
   file. `-ENODATA` where `read()` would return EOF.

The ring memory is reference-counted: a mapping keeps it alive after
DISCONNECT frees the ring (it then shows no new frames; map again after the
next START). If every slot is pinned, a capture tick is lost (a timestamp
gap). Neither interface needs write access.

##### Poll Interface

| Event | Meaning |
|-------|---------|
| `POLLIN`  | A frame is ready, or read() would return EOF |

No other events are reported.

---

### DRM/KMS Interface (standard)

The module registers as a standard DRM device. Userspace interacts with it via:

| Ioctl | Purpose |
|-------|---------|
| `DRM_IOCTL_MODE_GETCONNECTOR` | Query connector info, modes |
| `DRM_IOCTL_MODE_GETRESOURCES` | Enumerate CRTCs, planes, connectors |
| `DRM_IOCTL_MODE_SETCRTC` | Set display mode (legacy) |
| `DRM_IOCTL_MODE_ATOMIC` | Atomic modeset + page flip |
| `DRM_IOCTL_MODE_ADDFB2` | Create framebuffer from GEM objects |
| `DRM_IOCTL_GEM_CLOSE` | Close GEM handle |

These are all provided by the DRM core — our module just implements the callbacks.

---

## Rust library: `vcrrr` (`crates/vcrrr`)

The daemon is built on this library; apps can use it at any level:

| Module | What |
|--------|------|
| `vcrrr::client` | `Monitor1Proxy` (the D-Bus interface below, typed) and `StartOptions` (builds `StartRecording`'s `a{sv}`); `BUS_NAME`, `OBJECT_PATH` |
| `vcrrr::record` | `Recording::spawn(device, RecordOptions)`: the in-process recorder (Timeline, content wait, segments, sound via `RecordOptions::audio`, `set_paused`); `Stats`, `Summary` |
| `vcrrr::encode` | `Encoder` (ffmpeg child), `EncodeOptions`, `ffmpeg_args` |
| `vcrrr::Device` | the char device: `connect`, `set_mode`, `start`/`stop`/`pause`/`resume`, `info`, `ring_info` |
| `vcrrr::RingReader` | zero-copy frames: `next_frame()` returns a `Frame { header, pixels }` borrowing the reader, so it cannot outlive the pin |
| `vcrrr::audio` | sound capture: `AudioSource` (`None`, `System`, `Apps(names)`), `AudioCapture` (mixed f32 in the output's `AudioFormat`), `list_streams()`; feature `audio` (default, needs libpulse-dev) |
| `vcrrr::mirror` | GNOME mirroring (Mutter DisplayConfig): `plan`, `apply`, and the pure layout functions |
| `vcrrr::uapi` | raw kernel ABI (structs, constants, ioctls) |

Errors: `vcrrr::Error` (`Device { op, errno }`, `Open`, `Encoder`,
`InvalidResolution`, `DBus`, ...); `Error::errno()` gives the kernel's
errno for device errors (see Error Codes). Feature `client` (default)
enables `client` and `mirror` (zbus on tokio). Examples:
`crates/vcrrr/examples/`.

## Daemon: `vcrrr-daemon`

Rust crate in `crates/vcrrr-daemon`, built on `vcrrr`. One binary: `vcrrr-daemon serve` is a D-Bus service
on the user's session bus; every other subcommand is a client of it. The
service is started on demand by D-Bus activation and exits after 10 s with
no clients and no recording, which closes the device and so unplugs the
monitor.

Recordings are encoded live by an `ffmpeg` child process fed raw frames on
stdin (raw 4K frames are ~1 GB/s: too much for disk). Frames come from the
mmap'ed ring (ACQUIRE_FRAME), so each one is copied once in userspace, into
a 1 MiB pipe; at 4K30 the daemon uses ~10% of one core (it was 13% with
`read()` and the default 64 KiB pipe). The output is
constant 30 fps: each frame is placed on the kernel's tick grid (see Frame
timing) and ticks without a frame (overwritten because the encoder was
behind, or skipped by the kernel) are filled by repeating the frame after
the gap (the one before is no longer pinned), so a recording's duration matches wall-clock time minus pauses.

| Mode | Codec / container | Colour |
|------|-------------------|--------|
| default | H.264 (x264 ultrafast) CRF 18, yuv420p, fragmented `.mp4` | converted to BT.709 limited range, all tags set |
| `lossless` | H.264 RGB (libx264rgb) qp 0, `.mkv` | none: bit-exact RGB (`gbrp`) |

A killed recording stays playable: MP4 is written in 1 s fragments with
each packet flushed (ffmpeg SIGKILLed at 3.5 s left a playable 3.0 s file),
MKV in clusters. A resolution change mid-recording starts a new file:
`name.mp4`, `name-2.mp4`, ...

### D-Bus interface `org.vcrrr.Monitor1`

Bus name `org.vcrrr.Monitor1`, object `/org/vcrrr/Monitor1`. Activation
file: `crates/vcrrr-daemon/data/org.vcrrr.Monitor1.service.in`, which hands
activation to the systemd user unit `vcrrr-daemon.service`
(`crates/vcrrr-daemon/data/vcrrr-daemon.service.in`, `Type=dbus`): logs in
`journalctl --user -u vcrrr-daemon`, status in `systemctl --user status
vcrrr-daemon`. Without systemd activation the bus runs `Exec=` directly.

| Method | Signature | Meaning |
|--------|-----------|---------|
| `Open` | `() -> ()` | Plug the monitor in (if not already) and hold it for the caller. Counted per caller; a caller that leaves the bus is released automatically. |
| `Close` | `() -> as` | Release one `Open`. When the last hold goes, a running recording is stopped (its files returned) and the monitor unplugged. |
| `StartRecording` | `a{sv} -> s` | Start recording; returns the output file (created when the recording actually starts). Needs the monitor open. Waits up to 10 s for the compositor to show something on the monitor. Options: `output` (s, absolute path; default `~/Videos/vcrrr-<unix time>.mp4`/`.mkv`, extension added if missing), `lossless` (b), `crf` (u, 0-51), `wait_for_content` (b, default true, see below), `audio` (s: `system` default, `none`, `apps`), `audio_apps` (as: application names or binaries to record; implies `apps`). |
| `ListAudioStreams` | `() -> a(ssub)` | Applications with sound: (application name, binary, pid, playing now), playing ones first. Names for `audio_apps`. |
| `StopRecording` | `() -> (as, t, t)` | Stop and finalize. Returns the files, frames written, and how many of those are repeats of missed frames. |
| `PauseRecording` / `ResumeRecording` | `() -> ()` | Paused time is not in the output. |
| `SetResolution` | `(u width, u height) -> ()` | Monitor resolution (SET_MODE); `0, 0` for the standard modes. Call before `Open` to have the monitor appear at that size; while plugged in, the compositor re-reads the modes. Cleared at unplug. |

One recording at a time; any client may control it. Errors are
`org.freedesktop.DBus.Error.Failed` with a message. `StopRecording` returns
an error if the recorder failed (the files are in the message and in
`RecordingStopped`).

**Sound.** Captured through Sound Scraper's capture crate
(`sound_scraper_capture`, PulseAudio client API, served by PipeWire too)
and muxed live: AAC 192 kbit/s in MP4, FLAC in lossless MKV, at the
output's own rate and channel count. `system` records the default output's
monitor (everything audible). `apps` records only the named applications:
each name matches (case-insensitively) an app name the sound server
reports or a running process's binary; each matching app is captured with
its child processes running the same program, by monitoring its own
playback streams (`pa_stream_set_monitor_stream`), so nothing else
(notification sounds, other apps) is recorded and the apps keep playing to
the speakers. Several apps are mixed. An app must have a playback stream
when the recording starts (else it is skipped; if no match can be captured,
StartRecording fails); streams it opens later are picked up through
sound-server events. Audio is paced by the clock like the video: silence
fills gaps, paused time is dropped. Without a sound server, `system`
records video only (logged); `apps` fails.

**Waiting for content.** A compositor fills a freshly plugged-in monitor
with black for a second or two (longer right after login) before its first
real frame. With `wait_for_content` (the default), a recording started
within 10 s of plug-in drops leading all-black frames and starts at the
first frame with content (or at the 10 s mark if it stays black). Past
10 s after plug-in, black is taken as real content and recorded at once.
`WaitingForContent` is true while frames are being dropped. CLI:
`record --no-wait` turns it off.

Properties (read-only), all emitting `PropertiesChanged`: `Connected` (b),
`Recording` (b), `Paused` (b), `Clients` (u), `Resolution` (s, `"3840x2160"`
or `""`), `OutputFile` (s), `FramesWritten` (t), `FramesRepeated` (t),
`WaitingForContent` (b), `RequestedResolution` (s, `""` for none).
Changes are published right after each method and once a second otherwise,
so the frame counters update at most once a second.

Signal `RecordingStopped(as files, t frames, t repeated, s error)`: a
recording ended, whether by `StopRecording`, by its last client leaving, or
on its own (e.g. ffmpeg died); `error` is `""` when it ended cleanly. Sent
after the properties already show `Recording=false`.

### CLI

```
vcrrr-daemon monitor [--size WxH]    # plug the monitor in until Ctrl-C
vcrrr-daemon mirror                  # mirror the main display onto it at the main
                                     # display's resolution until Ctrl-C (GNOME)
vcrrr-daemon record [-o FILE] [--lossless] [--crf N] [--duration SECS] [--delay SECS]
                    [--no-wait] [--size WxH] [--audio system|none] [--audio-app NAME ...]
                                     # record until Ctrl-C, `stop`, or --duration;
                                     # --delay: plug in, wait, then record
vcrrr-daemon pause | resume | stop   # control the current recording
vcrrr-daemon audio-apps              # applications playing sound (for --audio-app)
vcrrr-daemon info                    # status
vcrrr-daemon watch                   # print PropertiesChanged / RecordingStopped
vcrrr-daemon serve                   # the service (D-Bus activation runs this)
```

`record` holds the monitor (`Open`) for its lifetime; to arrange windows on
the monitor first, either use `--delay` or keep `vcrrr-daemon monitor`
running in another terminal.

`mirror` reads the main display's current mode from
`org.gnome.Mutter.DisplayConfig`, calls `SetResolution` with its size and
`Open`, waits for the monitor to offer that mode, then applies a
*temporary* layout putting it into the primary logical monitor (Mutter
mirrors monitors of the same size; refresh rates may differ). The main
display never changes mode; on Ctrl-C the monitor unplugs and GNOME drops
the temporary layout. Record with `vcrrr-daemon record` from another
terminal.

### Build and install

On the VM, as the desktop user: `tools/vm-cargo.sh install` (from the host)
runs clippy (`-D warnings`), the unit tests and a release build, installs
`~/.local/bin/vcrrr-daemon`,
`~/.local/share/dbus-1/services/org.vcrrr.Monitor1.service` and
`~/.local/share/systemd/user/vcrrr-daemon.service`, and reloads the user
manager. Needs `ffmpeg`
with libx264, the kernel module, and the udev rule (node access).

---

## Error Codes

| Code | Meaning |
|------|---------|
| `0` | Success |
| `-EINVAL` | Invalid argument (bad ioctl, wrong state) |
| `-EBUSY` | Already capturing / another file owns the connection |
| `-ENOTCONN` | Virtual monitor not connected (CONNECT first) |
| `-EPERM` | DISCONNECT from a file that does not own the connection |
| `-EBADF` | Control ioctl on a read-only open |
| `-ENOTTY` | Unknown ioctl |
| `-ENODEV` | Device removed |
| `-ENOMEM` | Out of memory (ring buffer allocation) |
| `-EAGAIN` | No frame available (non-blocking read) |
| `-EIO` | I/O error reading device |
