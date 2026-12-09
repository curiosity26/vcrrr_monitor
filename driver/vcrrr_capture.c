// SPDX-License-Identifier: GPL-2.0-only
/*
 * vcrrr_monitor — char device (/dev/vcrrr_monitor): connection control and
 * capture ioctls. The capture timer and ring buffer are still stubs.
 */

#include <linux/module.h>
#include <linux/kernel.h>
#include <linux/fs.h>
#include <linux/miscdevice.h>
#include <linux/mutex.h>
#include <linux/poll.h>
#include <linux/string.h>
#include <linux/uaccess.h>

#include "vcrrr_internal.h"
#include "vcrrr_ioctl.h"

#define DRIVER_NAME "vcrrr_monitor"

/* ---------------------------------------------------------------------------
 * Connection (virtual monitor plug state)
 * --------------------------------------------------------------------------- */

/*
 * Caller holds dev->lock. Unplugs and stops capture. Returns true if the
 * monitor was connected, i.e. the caller must send a hotplug event (after
 * dropping dev->lock: see the lock-order note in struct vcrrr_device).
 */
static bool vcrrr_disconnect_locked(struct vcrrr_device *dev)
{
	lockdep_assert_held(&dev->lock);

	if (!dev->conn_owner)
		return false;

	/* The capture timer, once it exists, is stopped here too. */
	dev->capturing = false;
	dev->paused = false;
	dev->conn_owner = NULL;
	WRITE_ONCE(dev->connected, false);
	return true;
}

static int vcrrr_connect(struct vcrrr_device *dev, struct file *filp)
{
	mutex_lock(&dev->lock);
	if (dev->conn_owner) {
		int ret = dev->conn_owner == filp ? 0 : -EBUSY;

		mutex_unlock(&dev->lock);
		return ret;
	}
	dev->conn_owner = filp;
	WRITE_ONCE(dev->connected, true);
	mutex_unlock(&dev->lock);

	vcrrr_connector_hotplug(dev);
	return 0;
}

static int vcrrr_disconnect(struct vcrrr_device *dev, struct file *filp)
{
	mutex_lock(&dev->lock);
	if (!dev->conn_owner) {
		mutex_unlock(&dev->lock);
		return -ENOTCONN;
	}
	if (dev->conn_owner != filp) {
		mutex_unlock(&dev->lock);
		return -EPERM;
	}
	vcrrr_disconnect_locked(dev);
	mutex_unlock(&dev->lock);

	vcrrr_connector_hotplug(dev);
	return 0;
}

/* ---------------------------------------------------------------------------
 * Capture control (state only; the timer and ring buffer come next)
 * --------------------------------------------------------------------------- */

static int vcrrr_capture_start(struct vcrrr_device *dev)
{
	int ret = 0;

	mutex_lock(&dev->lock);
	if (!dev->connected)
		ret = -ENOTCONN;
	else if (dev->capturing)
		ret = -EBUSY;
	else {
		dev->capturing = true;
		dev->paused = false;
	}
	mutex_unlock(&dev->lock);
	return ret;
}

static int vcrrr_capture_stop(struct vcrrr_device *dev)
{
	int ret = 0;

	mutex_lock(&dev->lock);
	if (!dev->capturing)
		ret = -EINVAL;
	else {
		dev->capturing = false;
		dev->paused = false;
	}
	mutex_unlock(&dev->lock);
	return ret;
}

static int vcrrr_capture_pause(struct vcrrr_device *dev)
{
	int ret = 0;

	mutex_lock(&dev->lock);
	if (!dev->connected)
		ret = -ENOTCONN;
	else if (!dev->capturing || dev->paused)
		ret = -EINVAL;
	else
		dev->paused = true;
	mutex_unlock(&dev->lock);
	return ret;
}

static int vcrrr_capture_resume(struct vcrrr_device *dev)
{
	int ret = 0;

	mutex_lock(&dev->lock);
	if (!dev->connected)
		ret = -ENOTCONN;
	else if (!dev->paused)
		ret = -EINVAL;
	else
		dev->paused = false;
	mutex_unlock(&dev->lock);
	return ret;
}

static int vcrrr_get_info(struct vcrrr_device *dev, void __user *uarg)
{
	struct vcrrr_info info;
	u64 frame_size;

	/* Zero everything, reserved fields included, before copying out. */
	memset(&info, 0, sizeof(info));

	mutex_lock(&dev->lock);
	frame_size = (u64)dev->current_width * dev->current_height * 4;
	info.width = dev->current_width;
	info.height = dev->current_height;
	info.fps = VCMIRROR_FPS;
	info.pixel_format = dev->pixel_format;
	info.ring_slots = VCMIRROR_RING_SLOTS;
	info.frame_size = frame_size > U32_MAX ? U32_MAX : (u32)frame_size;
	info.capturing = dev->capturing ? 1 : 0;
	info.connected = dev->connected ? 1 : 0;
	info.frames_captured = dev->frames_captured;
	info.dropped_frames = dev->ring.dropped_frames;
	mutex_unlock(&dev->lock);

	if (copy_to_user(uarg, &info, sizeof(info)))
		return -EFAULT;
	return 0;
}

/* ---------------------------------------------------------------------------
 * File operations
 * --------------------------------------------------------------------------- */

static long vcrrr_ioctl(struct file *filp, unsigned int cmd, unsigned long arg)
{
	struct vcrrr_device *dev = filp->private_data;

	if (cmd == VCMIRROR_IOC_GET_INFO)
		return vcrrr_get_info(dev, (void __user *)arg);

	/* Every other command changes state: require a writable open. */
	switch (cmd) {
	case VCMIRROR_IOC_START:
	case VCMIRROR_IOC_STOP:
	case VCMIRROR_IOC_PAUSE:
	case VCMIRROR_IOC_RESUME:
	case VCMIRROR_IOC_CONNECT:
	case VCMIRROR_IOC_DISCONNECT:
		if (!(filp->f_mode & FMODE_WRITE))
			return -EBADF;
		break;
	default:
		return -ENOTTY;
	}

	switch (cmd) {
	case VCMIRROR_IOC_START:
		return vcrrr_capture_start(dev);
	case VCMIRROR_IOC_STOP:
		return vcrrr_capture_stop(dev);
	case VCMIRROR_IOC_PAUSE:
		return vcrrr_capture_pause(dev);
	case VCMIRROR_IOC_RESUME:
		return vcrrr_capture_resume(dev);
	case VCMIRROR_IOC_CONNECT:
		return vcrrr_connect(dev, filp);
	case VCMIRROR_IOC_DISCONNECT:
		return vcrrr_disconnect(dev, filp);
	default:
		return -ENOTTY;
	}
}

static ssize_t vcrrr_read(struct file *filp, char __user *buf, size_t count,
			  loff_t *ppos)
{
	/* No frames yet: the ring buffer is not implemented. */
	return 0;
}

static __poll_t vcrrr_poll(struct file *filp, poll_table *wait)
{
	/* Never readable until the ring buffer exists. */
	return 0;
}

static int vcrrr_open(struct inode *inode, struct file *filp)
{
	/* misc_open() put our struct miscdevice in private_data. */
	struct miscdevice *misc = filp->private_data;

	filp->private_data = container_of(misc, struct vcrrr_device, misc);
	return stream_open(inode, filp);
}

static int vcrrr_release(struct inode *inode, struct file *filp)
{
	struct vcrrr_device *dev = filp->private_data;
	bool unplugged = false;

	/* Last close of the owning file unplugs the monitor (crash-safe). */
	mutex_lock(&dev->lock);
	if (dev->conn_owner == filp)
		unplugged = vcrrr_disconnect_locked(dev);
	mutex_unlock(&dev->lock);

	if (unplugged)
		vcrrr_connector_hotplug(dev);
	return 0;
}

static const struct file_operations vcrrr_fops = {
	.owner = THIS_MODULE,
	.open = vcrrr_open,
	.release = vcrrr_release,
	.read = vcrrr_read,
	.poll = vcrrr_poll,
	.unlocked_ioctl = vcrrr_ioctl,
	.compat_ioctl = compat_ptr_ioctl,
};

/* ---------------------------------------------------------------------------
 * Init / cleanup
 * --------------------------------------------------------------------------- */

/*
 * Registers /dev/vcrrr_monitor. Call after the DRM device is registered:
 * the first open can CONNECT and send a hotplug event right away.
 * .owner pins the module while the node is open, so module unload never
 * races an open file (the platform driver also disables sysfs unbind).
 */
int vcrrr_capture_init(struct vcrrr_device *dev)
{
	int ret;

	dev->misc.minor = MISC_DYNAMIC_MINOR;
	dev->misc.name = DRIVER_NAME;
	dev->misc.fops = &vcrrr_fops;

	ret = misc_register(&dev->misc);
	if (ret)
		return ret;
	dev->misc_registered = true;
	return 0;
}

void vcrrr_capture_cleanup(struct vcrrr_device *dev)
{
	if (dev->misc_registered) {
		misc_deregister(&dev->misc);
		dev->misc_registered = false;
	}
}
