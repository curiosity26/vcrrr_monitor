/* SPDX-License-Identifier: GPL-2.0-only */
/*
 * vcrrr_monitor — Capture subsystem (ring buffer + char device).
 *
 * Stub implementation — will be filled in during Phase 2.
 */

#include <linux/module.h>
#include <linux/kernel.h>
#include <linux/fs.h>
#include <linux/cdev.h>
#include <linux/hrtimer.h>
#include <linux/wait.h>
#include <linux/poll.h>
#include <linux/uaccess.h>
#include <linux/slab.h>

#include "vcrrr_internal.h"
#include "vcrrr_ioctl.h"

#define DRIVER_NAME "vcrrr_monitor"

/* Placeholder — capture logic goes here in Phase 2 */

int vcrrr_capture_init(struct vcrrr_device *dev)
{
	pr_info(DRIVER_NAME ": capture init (stub)\n");
	return 0;
}

void vcrrr_capture_cleanup(struct vcrrr_device *dev)
{
	pr_info(DRIVER_NAME ": capture cleanup (stub)\n");
}

int vcrrr_capture_start(struct vcrrr_device *dev)
{
	pr_info(DRIVER_NAME ": capture start (stub)\n");
	dev->capturing = true;
	return 0;
}

int vcrrr_capture_stop(struct vcrrr_device *dev)
{
	pr_info(DRIVER_NAME ": capture stop (stub)\n");
	dev->capturing = false;
	return 0;
}

int vcrrr_capture_pause(struct vcrrr_device *dev)
{
	pr_info(DRIVER_NAME ": capture pause (stub)\n");
	dev->paused = true;
	return 0;
}

int vcrrr_capture_resume(struct vcrrr_device *dev)
{
	pr_info(DRIVER_NAME ": capture resume (stub)\n");
	dev->paused = false;
	return 0;
}

long vcrrr_capture_ioctl(struct file *filp, unsigned int cmd, unsigned long arg)
{
	struct vcrrr_device *dev = filp->private_data;

	switch (cmd) {
	case VCMIRROR_IOC_GET_INFO: {
		struct vcrrr_info info;
		info.width = dev->current_width;
		info.height = dev->current_height;
		info.fps = VCMIRROR_FPS;
		info.pixel_format = dev->pixel_format;
		info.ring_slots = VCMIRROR_RING_SLOTS;
		info.frame_size = dev->current_width * dev->current_height * 4;
		info.capturing = dev->capturing ? 1 : 0;
		info.frames_captured = dev->frames_captured;
		info.dropped_frames = dev->ring.dropped_frames;

		if (copy_to_user((void __user *)arg, &info, sizeof(info)))
			return -EFAULT;
		return 0;
	}
	case VCMIRROR_IOC_START:
		return vcrrr_capture_start(dev);
	case VCMIRROR_IOC_STOP:
		return vcrrr_capture_stop(dev);
	case VCMIRROR_IOC_PAUSE:
		return vcrrr_capture_pause(dev);
	case VCMIRROR_IOC_RESUME:
		return vcrrr_capture_resume(dev);
	default:
		return -ENOTTY;
	}
}

ssize_t vcrrr_capture_read(struct file *filp, char __user *buf, size_t count, loff_t *ppos)
{
	/* Stub — returns 0 for now */
	return 0;
}

__poll_t vcrrr_capture_poll(struct file *filp, poll_table *wait)
{
	/* Stub — always readable for now */
	return EPOLLOUT | EPOLLWRNORM;
}

int vcrrr_capture_open(struct inode *inode, struct file *filp)
{
	filp->private_data = vcrrr_dev;
	return 0;
}

int vcrrr_capture_release(struct inode *inode, struct file *filp)
{
	return 0;
}

/* vcrrr_dev is declared extern in vcrrr_internal.h and defined in the main driver */