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
#include <linux/rwsem.h>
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

/**
 * struct vcrrr_ring_slot — one captured frame.
 *
 * sem: the producer holds it for writing while filling the slot; readers
 * hold it for reading while copying out, then check seq still matches the
 * frame they wanted (the slot may have been reused before they got it).
 */
struct vcrrr_ring_slot {
	struct rw_semaphore sem;
	void *data;                      /* VCMIRROR_MAX_FRAME_BYTES, vmalloc */
	struct vcrrr_frame_header hdr;   /* valid when seq != 0 */
	u64 seq;                         /* frame in this slot, 0 = none */
};

/**
 * struct vcrrr_ring — single producer (capture work), many readers.
 *
 * Frame seq numbers start at 1 and never repeat; frame n lives in
 * slots[n % VCMIRROR_RING_SLOTS]. Readable frames are
 * [max(first_seq, seq - SLOTS + 1), seq].
 */
struct vcrrr_ring {
	struct vcrrr_ring_slot slots[VCMIRROR_RING_SLOTS];
	bool allocated;              /* slot data exists (dev->lock) */
	spinlock_t lock;             /* protects the fields below */
	u64 seq;                     /* newest frame produced, 0 = none */
	u64 first_seq;               /* oldest frame of this recording */
	bool active;                 /* START..STOP: readers wait, not EOF */
	u64 frames_captured;         /* since START */
	u32 dropped_frames;          /* skipped by slow readers, since START */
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
void vcrrr_scanout_set(struct vcrrr_device *dev, struct drm_framebuffer *fb,
		       const struct drm_rect *src);

/* Capture subsystem + char device (vcrrr_capture.c) */
int vcrrr_capture_init(struct vcrrr_device *dev);
void vcrrr_capture_cleanup(struct vcrrr_device *dev);

#endif /* _VCMIRROR_INTERNAL_H_ */
