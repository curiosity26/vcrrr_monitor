/* SPDX-License-Identifier: MIT */
/*
 * vcrrr_monitor — UAPI header for the virtual monitor character device.
 *
 * Shared between the kernel module and userspace consumers. MIT licensed
 * (see LICENSES/MIT.txt), unlike the rest of the module, so that programs
 * under any license can include it.
 *
 * Copyright (c) 2026 Alex Boyce
 */

#ifndef _VCMIRROR_IOCTL_H_
#define _VCMIRROR_IOCTL_H_

#include <linux/types.h>

/* Magic number for our ioctls */
#define VCMIRROR_IOC_MAGIC  'V'

/* Frame header magic: "VCMM" */
#define VCMIRROR_FRAME_MAGIC  0x56434D52

/* Maximum ring buffer slots */
#define VCMIRROR_RING_SLOTS_MAX  4

/* Default ring buffer slots */
#define VCMIRROR_RING_SLOTS_DEFAULT  3

/* Capture rate */
#define VCMIRROR_FPS  30

/* Frame header size in bytes: sizeof(struct vcrrr_frame_header) */
#define VCMIRROR_FRAME_HEADER_SIZE  40

/**
 * struct vcrrr_frame_header — prepended to each frame read from the device.
 *
 * Followed immediately by `stride * height` bytes of pixel data in the
 * format indicated by `pixel_format` (stride == width * 4: rows are packed).
 */
struct vcrrr_frame_header {
	__u32 magic;          /* VCMIRROR_FRAME_MAGIC */
	__u32 width;          /* frame width in pixels */
	__u32 height;         /* frame height in pixels */
	__u32 stride;         /* bytes per row (may include padding) */
	__u64 seq;            /* monotonically increasing sequence number */
	__u64 timestamp_ns;   /* capture tick, CLOCK_MONOTONIC (see below) */
	__u32 pixel_format;   /* DRM fourcc code (e.g. DRM_FORMAT_XRGB8888) */
	__u32 flags;          /* VCMIRROR_FRAME_* */
};

/*
 * Frame timing. Capture ticks fall on an exact grid, 1/VCMIRROR_FPS apart,
 * starting at START or RESUME; timestamp_ns is the CLOCK_MONOTONIC time of
 * the tick a frame was captured for (not when the copy finished), so
 * (timestamp_ns - first) / period is a whole number within a run. A tick
 * that found the previous copy still running produces no frame: it shows as
 * a gap of whole periods, which seq does not reveal. VCMIRROR_FRAME_DISCONT
 * marks the first frame of a run (after START or RESUME): the grid restarts
 * there, and the time before it (a pause) is not part of the recording.
 */
#define VCMIRROR_FRAME_DISCONT  (1u << 0)

/**
 * struct vcrrr_info — device information returned by VCMIRROR_IOC_GET_INFO.
 *
 * Laid out without implicit padding so it is identical for 32- and 64-bit
 * userspace and no uninitialized kernel bytes can reach userspace.
 */
struct vcrrr_info {
	__u32 width;            /* visible scanout width, 0 if nothing shown */
	__u32 height;           /* visible scanout height, 0 if nothing shown */
	__u32 fps;              /* capture rate (always 30) */
	__u32 pixel_format;     /* DRM fourcc code */
	__u32 ring_slots;       /* number of ring buffer slots */
	__u32 frame_size;       /* pixel bytes per frame now (width * height * 4) */
	__u32 capturing;        /* 1 if currently capturing, 0 otherwise */
	__u32 connected;        /* 1 if the virtual monitor is plugged in */
	__u64 frames_captured;  /* total frames captured since START */
	__u32 dropped_frames;   /* frames lost due to slow reader */
	__u32 max_frame_size;   /* largest pixel payload a frame can have; a
				 * read() buffer of VCMIRROR_FRAME_HEADER_SIZE +
				 * max_frame_size always fits one frame */
};

/**
 * struct vcrrr_ring_info — returned by VCMIRROR_IOC_RING_INFO: how to mmap
 * the ring. Valid once a START allocated it (-ENODATA before).
 */
struct vcrrr_ring_info {
	__u64 map_size;    /* mmap() exactly this many bytes at offset 0 */
	__u64 slot_bytes;  /* distance between slots (page aligned) */
	__u32 slots;       /* number of slots */
	__u32 reserved;    /* 0 */
};

/**
 * struct vcrrr_frame_ref — returned by VCMIRROR_IOC_ACQUIRE_FRAME: the next
 * frame, left in the ring instead of copied out. Its pixels are at
 * `offset` in the ring mapping, `hdr.stride * hdr.height` bytes, and stay
 * unchanged until RELEASE_FRAME, the next ACQUIRE_FRAME, or close.
 */
struct vcrrr_frame_ref {
	struct vcrrr_frame_header hdr;
	__u32 slot;        /* ring slot holding the pixels */
	__u32 reserved;    /* 0 */
	__u64 offset;      /* of the pixels in the mapping: slot * slot_bytes */
};

/**
 * struct vcrrr_mode — VCMIRROR_IOC_SET_MODE argument.
 *
 * Makes width x height (at VCMIRROR_FPS, CVT timings, exact width) the
 * monitor's preferred mode, ahead of the standard 3840x2160 and 1920x1080;
 * 0 x 0 goes back to just those. The compositor is told to re-read the
 * modes (it picks the preferred one for a newly configured monitor; an
 * existing layout may keep its mode). Width 320..7680, height 240..4320,
 * width * height at most 3840 * 2160 (the frame size the ring holds),
 * else -EINVAL. While connected only the connection's owner may set it
 * (-EPERM); before CONNECT any writable open may, and it applies when the
 * monitor is plugged in. Unplugging resets it to 0 x 0.
 */
struct vcrrr_mode {
	__u32 width;
	__u32 height;
};

/*
 * Zero-copy reading. After START, mmap() the ring read-only (PROT_READ,
 * MAP_SHARED, offset 0, length vcrrr_ring_info.map_size). ACQUIRE_FRAME
 * then behaves like read() (blocks, -EAGAIN with O_NONBLOCK, picks the same
 * next frame, counts the same drops) but pins the frame's slot for this
 * open file instead of copying: the capture skips pinned slots. Each open
 * file pins at most one slot; -ENODATA where read() would return EOF. A
 * mapping stays valid (the memory stays allocated) until munmap, even
 * after DISCONNECT frees the ring, but then shows no new frames: map again
 * after the next START.
 */

/*
 * Ioctl definitions. GET_INFO, RING_INFO, ACQUIRE_FRAME and RELEASE_FRAME
 * work on any open; the others need it open for writing (-EBADF otherwise).
 *
 * CONNECT plugs the virtual monitor in: the DRM connector reports connected
 * and a hotplug uevent tells the compositor. The calling open file owns the
 * connection; it lasts until DISCONNECT on that file or its last close.
 * CONNECT again on the owning file is a no-op; on another file, -EBUSY.
 * DISCONNECT (owner only, else -EPERM; -ENOTCONN if not connected) unplugs
 * it and stops any capture.
 *
 * Compositors may ignore a disconnect that is undone quickly (Mutter
 * debounces for 3 s), so do not cycle CONNECT/DISCONNECT per recording.
 *
 * START/PAUSE/RESUME need the monitor connected (-ENOTCONN). START discards
 * frames left from an earlier recording. Frames from STOP remain readable
 * until DISCONNECT, which frees the ring.
 *
 * read() returns one whole frame: header + pixels. -EINVAL if the buffer is
 * smaller than the frame (nothing consumed), -EAGAIN with O_NONBLOCK when
 * no frame is ready, 0 (EOF) once capture is stopped and this reader has
 * read every remaining frame. Each open file reads independently, from the
 * oldest frame still in the ring; frames it fell too far behind on are
 * skipped and counted in dropped_frames.
 */
#define VCMIRROR_IOC_GET_INFO    _IOR(VCMIRROR_IOC_MAGIC, 1, struct vcrrr_info)
#define VCMIRROR_IOC_START       _IO(VCMIRROR_IOC_MAGIC, 2)
#define VCMIRROR_IOC_STOP        _IO(VCMIRROR_IOC_MAGIC, 3)
#define VCMIRROR_IOC_PAUSE       _IO(VCMIRROR_IOC_MAGIC, 4)
#define VCMIRROR_IOC_RESUME      _IO(VCMIRROR_IOC_MAGIC, 5)
#define VCMIRROR_IOC_CONNECT     _IO(VCMIRROR_IOC_MAGIC, 6)
#define VCMIRROR_IOC_DISCONNECT  _IO(VCMIRROR_IOC_MAGIC, 7)
#define VCMIRROR_IOC_ACQUIRE_FRAME _IOR(VCMIRROR_IOC_MAGIC, 8, struct vcrrr_frame_ref)
#define VCMIRROR_IOC_RELEASE_FRAME _IO(VCMIRROR_IOC_MAGIC, 9)
#define VCMIRROR_IOC_RING_INFO   _IOR(VCMIRROR_IOC_MAGIC, 10, struct vcrrr_ring_info)
#define VCMIRROR_IOC_SET_MODE    _IOW(VCMIRROR_IOC_MAGIC, 11, struct vcrrr_mode)

#endif /* _VCMIRROR_IOCTL_H_ */
