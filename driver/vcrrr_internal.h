/* SPDX-License-Identifier: GPL-2.0-only */
/*
 * vcrrr_monitor — internal header for the virtual monitor DRM driver.
 */

#ifndef _VCMIRROR_INTERNAL_H_
#define _VCMIRROR_INTERNAL_H_

#include <drm/drm_drv.h>
#include <drm/drm_gem_shmem_helper.h>
#include <drm/drm_modeset_helper_vtables.h>
#include <linux/cdev.h>
#include <linux/hrtimer.h>
#include <linux/wait.h>
#include <linux/poll.h>
#include <linux/mutex.h>
#include <linux/spinlock.h>

#include "vcrrr_ioctl.h"

/* Default resolution */
#define VCMIRROR_DEFAULT_WIDTH   3840
#define VCMIRROR_DEFAULT_HEIGHT  2160

/* Ring buffer slot count */
#define VCMIRROR_RING_SLOTS  VCMIRROR_RING_SLOTS_DEFAULT

/**
 * struct vcrrr_ring_slot — one slot in the capture ring buffer.
 */
struct vcrrr_ring_slot {
	struct drm_gem_shmem_object *gem;  /* GEM object holding pixel data */
	void *kmap;                         /* kernel virtual address */
	bool occupied;                      /* true if slot has a frame */
	u64 seq;                            /* sequence number of this frame */
};

/**
 * struct vcrrr_ring — single-producer, multi-consumer ring buffer.
 */
struct vcrrr_ring {
	struct vcrrr_ring_slot slots[VCMIRROR_RING_SLOTS];
	spinlock_t lock;
	wait_queue_head_t wq;        /* woken when a frame is available */
	atomic_t write_idx;          /* producer writes here (mod VCMIRROR_RING_SLOTS) */
	atomic_t read_idx[VCMIRROR_RING_SLOTS_MAX]; /* per-fd consumer read positions */
	u64 total_frames;            /* total frames ever produced */
	u32 dropped_frames;          /* frames overwritten before being read */
};

/**
 * struct vcrrr_device — per-device state for the virtual monitor.
 */
struct vcrrr_device {
	struct drm_device *drm_ptr;  /* pointer to allocated DRM device */
	struct mutex lock;           /* protects capture state */

	/* Capture state */
	bool capturing;              /* true when timer is running */
	bool paused;                /* true when paused (timer stopped, buffer retained) */

	/* Ring buffer for captured frames */
	struct vcrrr_ring ring;

	/* Char device */
	struct cdev cdev;
	dev_t dev_num;
	struct class *class;

	/* Capture timer */
	struct hrtimer capture_timer;
	ktime_t capture_period;     /* 1/30th of a second */

	/* Current display mode */
	u32 current_width;
	u32 current_height;

	/* Frame format */
	u32 pixel_format;           /* DRM_FORMAT_XRGB8888 */

	/* Statistics */
	u64 frames_captured;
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

/* Driver entry points (vcrrr_monitor_drv.c) */
int vcrrr_driver_init(struct vcrrr_device *dev);
void vcrrr_driver_cleanup(struct vcrrr_device *dev);

/* Capture subsystem (vcrrr_capture.c) */
int vcrrr_capture_init(struct vcrrr_device *dev);
void vcrrr_capture_cleanup(struct vcrrr_device *dev);
int vcrrr_capture_start(struct vcrrr_device *dev);
int vcrrr_capture_stop(struct vcrrr_device *dev);
int vcrrr_capture_pause(struct vcrrr_device *dev);
int vcrrr_capture_resume(struct vcrrr_device *dev);

/* Char device file ops */
long vcrrr_capture_ioctl(struct file *filp, unsigned int cmd, unsigned long arg);
ssize_t vcrrr_capture_read(struct file *filp, char __user *buf, size_t count, loff_t *ppos);
__poll_t vcrrr_capture_poll(struct file *filp, poll_table *wait);
int vcrrr_capture_open(struct inode *inode, struct file *filp);
int vcrrr_capture_release(struct inode *inode, struct file *filp);

/* Global device pointer (defined in vcrrr_monitor_drv.c) */
extern struct vcrrr_device *vcrrr_dev;

#endif /* _VCMIRROR_INTERNAL_H_ */