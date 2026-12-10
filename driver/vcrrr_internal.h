/* SPDX-License-Identifier: GPL-2.0-only */
/*
 * vcrrr_monitor — internal header for the virtual monitor DRM driver.
 */

#ifndef _VCMIRROR_INTERNAL_H_
#define _VCMIRROR_INTERNAL_H_

#include <drm/drm_drv.h>
#include <drm/drm_gem_shmem_helper.h>
#include <drm/drm_modeset_helper_vtables.h>
#include <linux/miscdevice.h>
#include <linux/hrtimer.h>
#include <linux/wait.h>
#include <linux/poll.h>
#include <linux/mutex.h>
#include <linux/spinlock.h>
#include <linux/kref.h>
#include <linux/workqueue.h>
#include <drm/drm_rect.h>

#include "vcrrr_ioctl.h"

/* Default resolution */
#define VCMIRROR_DEFAULT_WIDTH   3840
#define VCMIRROR_DEFAULT_HEIGHT  2160

/* Ring buffer slot count */
#define VCMIRROR_RING_SLOTS  VCMIRROR_RING_SLOTS_DEFAULT

/* Largest pixel payload of a frame: the largest advertised mode. */
#define VCMIRROR_MAX_FRAME_BYTES \
	((size_t)VCMIRROR_DEFAULT_WIDTH * VCMIRROR_DEFAULT_HEIGHT * 4)

/* Bytes per ring slot: the largest frame, page aligned for mmap. */
#define VCMIRROR_SLOT_BYTES  PAGE_ALIGN(VCMIRROR_MAX_FRAME_BYTES)

/**
 * struct vcrrr_ring_buf — the ring's pixel memory, one vmalloc_user area
 * of VCMIRROR_RING_SLOTS slots that readers can mmap. Reference counted:
 * the ring holds one while allocated, every mapping one, and read() one
 * while copying, so DISCONNECT freeing the ring never pulls memory out from
 * under a mapping.
 */
struct vcrrr_ring_buf {
	struct kref ref;
	void *mem;
};

/**
 * struct vcrrr_ring_slot — metadata of one slot (ring->lock).
 *
 * A slot is either empty (seq 0), being written by the capture (writing),
 * or holds frame seq. pins counts readers using it (read() while copying,
 * an open file between ACQUIRE_FRAME and release); the capture writes only
 * unpinned slots, so a pinned frame never changes.
 */
struct vcrrr_ring_slot {
	struct vcrrr_frame_header hdr;
	u64 seq;
	u32 pins;
	bool writing;
};

/**
 * struct vcrrr_ring — single producer (capture work), many readers.
 *
 * Frame seq numbers start at 1 and never repeat. The capture writes each
 * frame into the unpinned slot holding the oldest frame (or an empty one).
 * A reader gets the oldest frame with seq >= what it wants. gen changes
 * whenever the memory is replaced, so a pin taken on an older ring is
 * never released against a newer one.
 */
struct vcrrr_ring {
	struct vcrrr_ring_slot slots[VCMIRROR_RING_SLOTS];
	spinlock_t lock;             /* protects everything below */
	struct vcrrr_ring_buf *buf;  /* NULL when not allocated */
	u64 gen;
	u64 seq;                     /* newest frame produced, 0 = none */
	u64 first_seq;               /* oldest frame of this recording */
	bool active;                 /* START..STOP: readers wait, not EOF */
	u64 frames_captured;         /* since START */
	u32 dropped_frames;          /* skipped by slow readers, since START */
	u32 busy_ticks;              /* ticks lost: every slot pinned */
	wait_queue_head_t wq;        /* new frame, or capture stopped */
};

/**
 * struct vcrrr_scanout — what the primary plane currently shows.
 * Set by the plane's atomic_update; holds a reference on fb.
 */
struct vcrrr_scanout {
	spinlock_t lock;
	struct drm_framebuffer *fb;  /* NULL when the plane is not visible */
	u32 x, y, width, height;     /* visible source rectangle, pixels */
};

/**
 * struct vcrrr_device — per-device state for the virtual monitor.
 */
struct vcrrr_device {
	struct drm_device *drm_ptr;  /* pointer to allocated DRM device */
	struct mutex lock;           /* protects connection + capture state */

	/*
	 * Connection state. conn_owner is the open file that issued CONNECT
	 * (NULL when unplugged). connected mirrors it for the connector's
	 * .detect hook, which runs under mode_config.mutex and so reads it
	 * locklessly (READ_ONCE) rather than taking lock: the ioctl path takes
	 * lock first and then mode_config.mutex.
	 */
	struct drm_connector *connector;
	struct file *conn_owner;
	bool connected;
	/*
	 * Requested mode, width << 32 | height (0 = none), set under lock;
	 * get_modes runs under mode_config.mutex and reads it atomically,
	 * like connected.
	 */
	atomic64_t requested_mode;

	/* Capture state (lock) */
	bool capturing;              /* START..STOP */
	bool paused;                 /* timer stopped, frames retained */

	struct vcrrr_scanout scanout;
	struct vcrrr_ring ring;

	/* Char device: /dev/vcrrr_monitor */
	struct miscdevice misc;
	bool misc_registered;

	/*
	 * Capture: the hrtimer ticks at VCMIRROR_FPS and queues capture_work,
	 * which copies the scanout into the ring (vmap may sleep, so it cannot
	 * run in the timer). Ordered queue: one frame at a time; a tick that
	 * finds the previous copy still running is skipped.
	 */
	struct hrtimer capture_timer;
	ktime_t capture_period;
	/* Tick the next captured frame belongs to (ns, CLOCK_MONOTONIC). */
	atomic64_t tick_ns;
	/* Set at START/RESUME: the next frame gets VCMIRROR_FRAME_DISCONT. */
	atomic_t discont;
	struct workqueue_struct *capture_wq;
	struct work_struct capture_work;

	u32 pixel_format;            /* DRM_FORMAT_XRGB8888 */
};

/**
 * struct vcrrr_connector — per-connector private data.
 */
struct vcrrr_connector {
	struct drm_connector connector;
	/* Could add EDID blob here later */
};

/**
 * struct vcrrr_crtc — per-CRTC private data.
 */
struct vcrrr_crtc {
	struct drm_crtc crtc;
};

/**
 * struct vcrrr_plane — per-plane private data.
 */
struct vcrrr_plane {
	struct drm_plane plane;
};

/* Display side (vcrrr_monitor_drv.c) */
void vcrrr_connector_hotplug(struct vcrrr_device *dev);
void vcrrr_connector_modes_changed(struct vcrrr_device *dev);
void vcrrr_scanout_set(struct vcrrr_device *dev, struct drm_framebuffer *fb,
		       const struct drm_rect *src);

/* Capture subsystem + char device (vcrrr_capture.c) */
int vcrrr_capture_init(struct vcrrr_device *dev);
void vcrrr_capture_cleanup(struct vcrrr_device *dev);

#endif /* _VCMIRROR_INTERNAL_H_ */
