/* SPDX-License-Identifier: GPL-2.0-only */
/*
 * vcrrr_monitor — UAPI header for the virtual monitor character device.
 *
 * Shared between the kernel module and userspace consumers.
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

/* Frame header size in bytes */
#define VCMIRROR_FRAME_HEADER_SIZE  32

/**
 * struct vcrrr_frame_header — prepended to each frame read from the device.
 *
 * Followed immediately by `width * height * 4` bytes of pixel data
 * in the format indicated by `pixel_format`.
 */
struct vcrrr_frame_header {
	__u32 magic;          /* VCMIRROR_FRAME_MAGIC */
	__u32 width;          /* frame width in pixels */
	__u32 height;         /* frame height in pixels */
	__u32 stride;         /* bytes per row (may include padding) */
	__u64 seq;            /* monotonically increasing sequence number */
	__u64 timestamp_ns;   /* ktime_get_ns() at capture time */
	__u32 pixel_format;   /* DRM fourcc code (e.g. DRM_FORMAT_XRGB8888) */
	__u32 flags;          /* reserved, currently 0 */
};

/**
 * struct vcrrr_info — device information returned by VCMIRROR_IOC_GET_INFO.
 *
 * Laid out without implicit padding so it is identical for 32- and 64-bit
 * userspace and no uninitialized kernel bytes can reach userspace.
 */
struct vcrrr_info {
	__u32 width;            /* current framebuffer width */
	__u32 height;           /* current framebuffer height */
	__u32 fps;              /* capture rate (always 30) */
	__u32 pixel_format;     /* DRM fourcc code */
	__u32 ring_slots;       /* number of ring buffer slots */
	__u32 frame_size;       /* bytes per frame (width * height * 4) */
	__u32 capturing;        /* 1 if currently capturing, 0 otherwise */
	__u32 connected;        /* 1 if the virtual monitor is plugged in */
	__u64 frames_captured;  /* total frames captured since START */
	__u32 dropped_frames;   /* frames lost due to slow reader */
	__u32 reserved;         /* 0 */
};

/*
 * Ioctl definitions. Everything but GET_INFO needs the device open for
 * writing (-EBADF otherwise).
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
 * START/PAUSE/RESUME need the monitor connected (-ENOTCONN).
 */
#define VCMIRROR_IOC_GET_INFO    _IOR(VCMIRROR_IOC_MAGIC, 1, struct vcrrr_info)
#define VCMIRROR_IOC_START       _IO(VCMIRROR_IOC_MAGIC, 2)
#define VCMIRROR_IOC_STOP        _IO(VCMIRROR_IOC_MAGIC, 3)
#define VCMIRROR_IOC_PAUSE       _IO(VCMIRROR_IOC_MAGIC, 4)
#define VCMIRROR_IOC_RESUME      _IO(VCMIRROR_IOC_MAGIC, 5)
#define VCMIRROR_IOC_CONNECT     _IO(VCMIRROR_IOC_MAGIC, 6)
#define VCMIRROR_IOC_DISCONNECT  _IO(VCMIRROR_IOC_MAGIC, 7)

#endif /* _VCMIRROR_IOCTL_H_ */