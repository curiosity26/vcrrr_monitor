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
    __u64 timestamp_ns;   // kernel timestamp (ktime_get_ns)
    __u32 pixel_format;   // DRM fourcc code
    __u32 flags;          // reserved, currently 0
};
```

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

## Daemon CLI API

### `vcrrr-daemon record`

Start capturing frames to a directory.

```
vcrrr-daemon record [OPTIONS]

OPTIONS:
    -o, --output <DIR>       Output directory (default: ./capture_<timestamp>/)
    -f, --format <FMT>       Frame format: raw|png (default: raw)
        --fps <N>            Target FPS (default: 30, currently fixed)
    -q, --quiet              Suppress progress output
    -v, --verbose            Verbose logging

OUTPUT:
    Creates directory with frame files:
        raw:  frame_000001.raw, frame_000002.raw, ...
        png:  frame_000001.png, frame_000002.png, ...
    Plus a manifest.json with metadata:
        { "width": 3840, "height": 2160, "fps": 30,
          "format": "raw", "frames": 150, "duration_s": 5.0 }
```

### `vcrrr-daemon pause` / `vcrrr-daemon resume` / `vcrrr-daemon stop`

Control a running recording session via IPC (Unix socket or signal).

```
vcrrr-daemon pause           # Pause capture, retain buffer
vcrrr-daemon resume          # Resume capture
vcrrr-daemon stop            # Stop and finalize (write manifest)
```

### `vcrrr-daemon encode`

Encode captured frames to video.

```
vcrrr-daemon encode [OPTIONS]

OPTIONS:
    -i, --input <DIR>        Input directory with frame files
    -o, --output <FILE>      Output video file (default: output.mp4)
        --fps <N>            Frame rate (default: 30)
        --codec <C>          Codec: h264|h265|av1 (default: h264)
        --crf <N>            Quality: 0-51, lower=better (default: 23)
        --preset <P>         x264 preset: ultrafast..placebo (default: medium)

EXAMPLE:
    vcrrr-daemon encode -i ~/recordings/session1/ -o session1.mp4
```

### `vcrrr-daemon info`

Query device and session status.

```
vcrrr-daemon info

OUTPUT:
    Device: /dev/vcrrr_monitor
    Resolution: 3840x2160 @ 30fps
    Format: XRGB8888
    Ring slots: 3
    Status: capturing (142 frames, 0 dropped)
```

---

## Daemon Library API (Rust)

For integration with other Rust code (e.g. gpu-capture):

```rust
use vcrrr_daemon::{Device, Recorder, RecorderConfig};

// Open the device
let device = Device::open("/dev/vcrrr_monitor")?;

// Query info
let info = device.info()?;
println!("{}x{} @ {}fps", info.width, info.height, info.fps);

// Start recording
let config = RecorderConfig {
    output_dir: "/tmp/capture".into(),
    format: FrameFormat::Raw,
};
let mut recorder = Recorder::new(device, config)?;
recorder.start()?;

// Read frames manually (if not using the built-in recorder)
let frame = recorder.read_frame()?;
println!("Frame {}: {}x{} @ {:?}", frame.seq, frame.width, frame.height, frame.timestamp);

// Stop
recorder.stop()?;
```

---

## Frame Data Layout

### Raw Format (default)

Each frame file contains exactly `width * height * 4` bytes:

```
Row 0: [R0 G0 B0 X0] [R1 G1 B1 X1] ... [R(w-1) G(w-1) B(w-1) X(w-1)]
Row 1: ...
...
Row (h-1): ...
```

- Byte order: RGBA (little-endian u32, so R is lowest byte)
- No padding between rows (stride == width * 4)
- Alpha channel is typically 0xFF but not guaranteed

### PNG Format

Standard PNG with RGBA color type. Larger files but human-inspectable.
Useful for debugging and frame-by-frame review.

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

---

## Signals (Daemon)

| Signal | Action |
|--------|--------|
| `SIGUSR1` | Pause recording |
| `SIGUSR2` | Resume recording |
| `SIGTERM` | Stop and finalize |
| `SIGINT`  | Stop and finalize (same as SIGTERM) |
| `SIGHUP`  | Reload configuration (future) |

---

## Manifest File Format

Written to `manifest.json` when recording stops:

```json
{
    "version": 1,
    "device": "/dev/vcrrr_monitor",
    "width": 3840,
    "height": 2160,
    "fps": 30,
    "pixel_format": "XRGB8888",
    "frame_format": "raw",
    "total_frames": 150,
    "duration_seconds": 5.0,
    "dropped_frames": 0,
    "started_at": "2025-12-05T22:30:00Z",
    "stopped_at": "2025-12-05T22:30:05Z"
}
```