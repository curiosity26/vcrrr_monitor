// SPDX-License-Identifier: GPL-2.0-only
/*
 * vcrrr_monitor — char device (/dev/vcrrr_monitor): connection control,
 * frame capture (hrtimer + work item + ring buffer) and the read interface.
 */

#include <linux/module.h>
#include <linux/kernel.h>
#include <linux/atomic.h>
#include <linux/build_bug.h>
#include <linux/dma-direction.h>
#include <linux/fs.h>
#include <linux/hrtimer.h>
#include <linux/iosys-map.h>
#include <linux/ktime.h>
#include <linux/miscdevice.h>
#include <linux/minmax.h>
#include <linux/mutex.h>
#include <linux/poll.h>
#include <linux/sched.h>
#include <linux/slab.h>
#include <linux/string.h>
#include <linux/timekeeping.h>
#include <linux/uaccess.h>
#include <linux/vmalloc.h>
#include <linux/workqueue.h>

#include <drm/drm_fourcc.h>
#include <drm/drm_framebuffer.h>
#include <drm/drm_gem_framebuffer_helper.h>

#include "vcrrr_internal.h"
#include "vcrrr_ioctl.h"

#define DRIVER_NAME "vcrrr_monitor"

static_assert(sizeof(struct vcrrr_frame_header) == VCMIRROR_FRAME_HEADER_SIZE);
static_assert(sizeof(struct vcrrr_info) == 48);
static_assert(VCMIRROR_MAX_FRAME_BYTES <= U32_MAX);

/* Per open file. */
struct vcrrr_file {
	struct vcrrr_device *dev;
	struct mutex read_lock;  /* serializes read() on this file */
	u64 next_seq;            /* next frame this reader wants; 0 = oldest */
};

/* ---------------------------------------------------------------------------
 * Ring buffer
 * --------------------------------------------------------------------------- */

/* Caller holds dev->lock, capture stopped. */
static int vcrrr_ring_alloc(struct vcrrr_ring *ring)
{
	size_t i;

	for (i = 0; i < ARRAY_SIZE(ring->slots); i++) {
		void *data = vmalloc(VCMIRROR_MAX_FRAME_BYTES);

		if (!data)
			goto err;
		down_write(&ring->slots[i].sem);
		ring->slots[i].data = data;
		ring->slots[i].seq = 0;
		up_write(&ring->slots[i].sem);
	}
	ring->allocated = true;
	return 0;

err:
	while (i--) {
		down_write(&ring->slots[i].sem);
		vfree(ring->slots[i].data);
		ring->slots[i].data = NULL;
		up_write(&ring->slots[i].sem);
	}
	return -ENOMEM;
}

/*
 * Caller holds dev->lock, capture stopped. Makes every frame unreadable
 * first, so a reader never picks a slot that is about to go away; the
 * write lock waits out readers already copying.
 */
static void vcrrr_ring_free(struct vcrrr_ring *ring)
{
	size_t i;

	if (!ring->allocated)
		return;

	spin_lock(&ring->lock);
	ring->first_seq = ring->seq + 1;
	ring->active = false;
	spin_unlock(&ring->lock);
	wake_up_interruptible_all(&ring->wq);

	for (i = 0; i < ARRAY_SIZE(ring->slots); i++) {
		down_write(&ring->slots[i].sem);
		vfree(ring->slots[i].data);
		ring->slots[i].data = NULL;
		ring->slots[i].seq = 0;
		up_write(&ring->slots[i].sem);
	}
	ring->allocated = false;
}

/* Caller holds ring->lock. True if this reader has a frame to read. */
static bool vcrrr_ring_has_frame_locked(const struct vcrrr_ring *ring,
					const struct vcrrr_file *vf)
{
	return ring->seq != 0 && ring->seq >= ring->first_seq &&
	       ring->seq >= vf->next_seq;
}

/*
 * Caller holds ring->lock. Picks the frame this reader gets next: the one it
 * asked for, or the oldest still in the ring if that one was overwritten
 * (the skipped frames count as dropped). Advances next_seq past the skip.
 */
static bool vcrrr_ring_next_locked(struct vcrrr_ring *ring,
				   struct vcrrr_file *vf, u64 *want)
{
	u64 oldest, w;

	if (!vcrrr_ring_has_frame_locked(ring, vf))
		return false;

	oldest = ring->seq >= VCMIRROR_RING_SLOTS ?
		 ring->seq - VCMIRROR_RING_SLOTS + 1 : 1;
	oldest = max(oldest, ring->first_seq);
	w = max(vf->next_seq, oldest);

	/* Only frames of this recording that this reader missed are drops. */
	if (vf->next_seq >= ring->first_seq && w > vf->next_seq) {
		u64 skipped = w - vf->next_seq;

		ring->dropped_frames = (u32)min_t(u64, U32_MAX,
						  ring->dropped_frames + skipped);
	}
	vf->next_seq = w;
	*want = w;
	return true;
}

/* ---------------------------------------------------------------------------
 * Producer: hrtimer tick -> capture work
 * --------------------------------------------------------------------------- */

static enum hrtimer_restart vcrrr_capture_tick(struct hrtimer *timer)
{
	struct vcrrr_device *dev =
		container_of(timer, struct vcrrr_device, capture_timer);

	/* The scheduled expiry, not "now": frames keep an exact grid. */
	atomic64_set(&dev->tick_ns, ktime_to_ns(hrtimer_get_expires(timer)));
	/* Already queued or running: this tick is skipped (a timestamp gap). */
	queue_work(dev->capture_wq, &dev->capture_work);
	hrtimer_forward_now(timer, dev->capture_period);
	return HRTIMER_RESTART;
}

/*
 * Caller holds dev->lock, timer and work stopped. Starts a run of ticks:
 * a frame right away, then one per period on a grid anchored now.
 */
static void vcrrr_capture_begin(struct vcrrr_device *dev)
{
	ktime_t now = ktime_get();

	atomic64_set(&dev->tick_ns, ktime_to_ns(now));
	atomic_set(&dev->discont, 1);
	queue_work(dev->capture_wq, &dev->capture_work);
	hrtimer_start(&dev->capture_timer, ktime_add(now, dev->capture_period),
		      HRTIMER_MODE_ABS);
}

/* Copies the visible source rectangle of fb into slot (rows packed). */
static void vcrrr_copy_frame(struct vcrrr_ring_slot *slot,
			     const struct iosys_map *src, unsigned int pitch,
			     u32 x, u32 y, u32 width, u32 height)
{
	size_t row_bytes = (size_t)width * 4;
	size_t first = (size_t)y * pitch + (size_t)x * 4;
	u32 row;

	if (x == 0 && pitch == row_bytes) {
		iosys_map_memcpy_from(slot->data, src, first,
				      row_bytes * height);
		return;
	}
	for (row = 0; row < height; row++)
		iosys_map_memcpy_from((u8 *)slot->data + row * row_bytes, src,
				      first + (size_t)row * pitch, row_bytes);
}

/*
 * Never takes dev->lock: STOP/PAUSE/DISCONNECT hold it while waiting for
 * this work in cancel_work_sync(). The ring stays allocated until then.
 */
static void vcrrr_capture_work(struct work_struct *work)
{
	struct vcrrr_device *dev =
		container_of(work, struct vcrrr_device, capture_work);
	struct iosys_map map[DRM_FORMAT_MAX_PLANES];
	struct iosys_map data[DRM_FORMAT_MAX_PLANES];
	struct vcrrr_ring *ring = &dev->ring;
	struct vcrrr_ring_slot *slot;
	struct drm_framebuffer *fb;
	u32 x, y, width, height;
	size_t frame_bytes;
	u64 seq, tick_ns;

	/* The tick this run was queued for (or a later one, if it waited). */
	tick_ns = (u64)atomic64_read(&dev->tick_ns);

	spin_lock(&dev->scanout.lock);
	fb = dev->scanout.fb;
	if (fb)
		drm_framebuffer_get(fb);
	x = dev->scanout.x;
	y = dev->scanout.y;
	width = dev->scanout.width;
	height = dev->scanout.height;
	spin_unlock(&dev->scanout.lock);

	/* Nothing on screen (compositor has not lit the monitor yet). */
	if (!fb)
		return;

	frame_bytes = (size_t)width * height * 4;
	if (fb->format->format != DRM_FORMAT_XRGB8888 || frame_bytes == 0 ||
	    frame_bytes > VCMIRROR_MAX_FRAME_BYTES)
		goto put;

	if (drm_gem_fb_vmap(fb, map, data))
		goto put;
	if (drm_gem_fb_begin_cpu_access(fb, DMA_FROM_DEVICE))
		goto unmap;

	/* Single producer: nobody else advances ring->seq. */
	spin_lock(&ring->lock);
	seq = ring->seq + 1;
	spin_unlock(&ring->lock);
	slot = &ring->slots[seq % VCMIRROR_RING_SLOTS];

	down_write(&slot->sem);
	if (slot->data) {
		vcrrr_copy_frame(slot, &data[0], fb->pitches[0], x, y, width,
				 height);
		slot->hdr = (struct vcrrr_frame_header){
			.magic = VCMIRROR_FRAME_MAGIC,
			.width = width,
			.height = height,
			.stride = width * 4,
			.seq = seq,
			.timestamp_ns = tick_ns,
			.pixel_format = DRM_FORMAT_XRGB8888,
			/* Consumed only by a frame that is actually produced. */
			.flags = atomic_xchg(&dev->discont, 0) ?
				 VCMIRROR_FRAME_DISCONT : 0,
		};
		slot->seq = seq;
	}
	up_write(&slot->sem);

	spin_lock(&ring->lock);
	ring->seq = seq;
	ring->frames_captured++;
	spin_unlock(&ring->lock);
	wake_up_interruptible_all(&ring->wq);

	drm_gem_fb_end_cpu_access(fb, DMA_FROM_DEVICE);
unmap:
	drm_gem_fb_vunmap(fb, map);
put:
	drm_framebuffer_put(fb);
}

/* Caller holds dev->lock. Stops the timer and waits out a running copy. */
static void vcrrr_capture_halt(struct vcrrr_device *dev)
{
	hrtimer_cancel(&dev->capture_timer);
	cancel_work_sync(&dev->capture_work);
}

/* Caller holds dev->lock. Ends a recording; its frames stay readable. */
static void vcrrr_capture_stop_locked(struct vcrrr_device *dev)
{
	if (!dev->capturing)
		return;

	vcrrr_capture_halt(dev);
	dev->capturing = false;
	dev->paused = false;

	spin_lock(&dev->ring.lock);
	dev->ring.active = false;
	spin_unlock(&dev->ring.lock);
	/* Readers waiting for a frame get EOF once drained. */
	wake_up_interruptible_all(&dev->ring.wq);
}

/* ---------------------------------------------------------------------------
 * Connection (virtual monitor plug state)
 * --------------------------------------------------------------------------- */

/*
 * Caller holds dev->lock. Unplugs, stops capture and frees the ring.
 * Returns true if the monitor was connected, i.e. the caller must send a
 * hotplug event (after dropping dev->lock: see struct vcrrr_device).
 */
static bool vcrrr_disconnect_locked(struct vcrrr_device *dev)
{
	lockdep_assert_held(&dev->lock);

	if (!dev->conn_owner)
		return false;

	vcrrr_capture_stop_locked(dev);
	vcrrr_ring_free(&dev->ring);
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
 * Capture control
 * --------------------------------------------------------------------------- */

static int vcrrr_capture_start(struct vcrrr_device *dev)
{
	int ret = 0;

	mutex_lock(&dev->lock);
	if (!dev->connected) {
		ret = -ENOTCONN;
		goto out;
	}
	if (dev->capturing) {
		ret = -EBUSY;
		goto out;
	}
	if (!dev->ring.allocated) {
		ret = vcrrr_ring_alloc(&dev->ring);
		if (ret)
			goto out;
	}

	/* New recording: frames of an earlier one are no longer readable. */
	spin_lock(&dev->ring.lock);
	dev->ring.first_seq = dev->ring.seq + 1;
	dev->ring.frames_captured = 0;
	dev->ring.dropped_frames = 0;
	dev->ring.active = true;
	spin_unlock(&dev->ring.lock);

	dev->capturing = true;
	dev->paused = false;
	vcrrr_capture_begin(dev);
out:
	mutex_unlock(&dev->lock);
	return ret;
}

static int vcrrr_capture_stop(struct vcrrr_device *dev)
{
	int ret = 0;

	mutex_lock(&dev->lock);
	if (!dev->capturing)
		ret = -EINVAL;
	else
		vcrrr_capture_stop_locked(dev);
	mutex_unlock(&dev->lock);
	return ret;
}

static int vcrrr_capture_pause(struct vcrrr_device *dev)
{
	int ret = 0;

	mutex_lock(&dev->lock);
	if (!dev->connected) {
		ret = -ENOTCONN;
	} else if (!dev->capturing || dev->paused) {
		ret = -EINVAL;
	} else {
		vcrrr_capture_halt(dev);
		dev->paused = true;
	}
	mutex_unlock(&dev->lock);
	return ret;
}

static int vcrrr_capture_resume(struct vcrrr_device *dev)
{
	int ret = 0;

	mutex_lock(&dev->lock);
	if (!dev->connected) {
		ret = -ENOTCONN;
	} else if (!dev->paused) {
		ret = -EINVAL;
	} else {
		dev->paused = false;
		vcrrr_capture_begin(dev);
	}
	mutex_unlock(&dev->lock);
	return ret;
}

static int vcrrr_get_info(struct vcrrr_device *dev, void __user *uarg)
{
	struct vcrrr_info info;
	u32 width, height;

	/* Zero everything, padding-free but be safe, before copying out. */
	memset(&info, 0, sizeof(info));

	spin_lock(&dev->scanout.lock);
	width = dev->scanout.fb ? dev->scanout.width : 0;
	height = dev->scanout.fb ? dev->scanout.height : 0;
	spin_unlock(&dev->scanout.lock);

	info.width = width;
	info.height = height;
	info.fps = VCMIRROR_FPS;
	info.pixel_format = dev->pixel_format;
	info.ring_slots = VCMIRROR_RING_SLOTS;
	/* Modes are at most VCMIRROR_MAX_FRAME_BYTES, which fits u32. */
	info.frame_size = (u32)min_t(size_t, (size_t)width * height * 4,
				     VCMIRROR_MAX_FRAME_BYTES);
	info.max_frame_size = (u32)VCMIRROR_MAX_FRAME_BYTES;

	mutex_lock(&dev->lock);
	info.capturing = dev->capturing ? 1 : 0;
	info.connected = dev->connected ? 1 : 0;
	mutex_unlock(&dev->lock);

	spin_lock(&dev->ring.lock);
	info.frames_captured = dev->ring.frames_captured;
	info.dropped_frames = dev->ring.dropped_frames;
	spin_unlock(&dev->ring.lock);

	if (copy_to_user(uarg, &info, sizeof(info)))
		return -EFAULT;
	return 0;
}

/* ---------------------------------------------------------------------------
 * File operations
 * --------------------------------------------------------------------------- */

static long vcrrr_ioctl(struct file *filp, unsigned int cmd, unsigned long arg)
{
	struct vcrrr_file *vf = filp->private_data;
	struct vcrrr_device *dev = vf->dev;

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

static bool vcrrr_readable(struct vcrrr_ring *ring, struct vcrrr_file *vf)
{
	bool ret;

	spin_lock(&ring->lock);
	ret = vcrrr_ring_has_frame_locked(ring, vf) || !ring->active;
	spin_unlock(&ring->lock);
	return ret;
}

/* Copies one frame out. Caller holds vf->read_lock. */
static ssize_t vcrrr_read_frame(struct file *filp, struct vcrrr_file *vf,
				char __user *buf, size_t count)
{
	struct vcrrr_ring *ring = &vf->dev->ring;

	for (;;) {
		struct vcrrr_ring_slot *slot;
		size_t pixels, total;
		bool have, active;
		u64 want = 0;
		int ret;

		spin_lock(&ring->lock);
		have = vcrrr_ring_next_locked(ring, vf, &want);
		active = ring->active;
		spin_unlock(&ring->lock);

		if (!have) {
			if (!active)
				return 0;
			if (filp->f_flags & O_NONBLOCK)
				return -EAGAIN;
			ret = wait_event_interruptible(ring->wq,
						       vcrrr_readable(ring, vf));
			if (ret)
				return ret;
			continue;
		}

		slot = &ring->slots[want % VCMIRROR_RING_SLOTS];
		ret = down_read_killable(&slot->sem);
		if (ret)
			return ret;
		/* Overwritten (or freed) since we picked it: pick again. */
		if (slot->seq != want || !slot->data) {
			up_read(&slot->sem);
			continue;
		}

		pixels = (size_t)slot->hdr.stride * slot->hdr.height;
		total = sizeof(slot->hdr) + pixels;
		if (count < total) {
			up_read(&slot->sem);
			return -EINVAL;
		}
		if (copy_to_user(buf, &slot->hdr, sizeof(slot->hdr)) ||
		    copy_to_user(buf + sizeof(slot->hdr), slot->data, pixels)) {
			up_read(&slot->sem);
			return -EFAULT;
		}
		up_read(&slot->sem);

		vf->next_seq = want + 1;
		return (ssize_t)total;
	}
}

static ssize_t vcrrr_read(struct file *filp, char __user *buf, size_t count,
			  loff_t *ppos)
{
	struct vcrrr_file *vf = filp->private_data;
	ssize_t ret;

	if (mutex_lock_interruptible(&vf->read_lock))
		return -ERESTARTSYS;
	ret = vcrrr_read_frame(filp, vf, buf, count);
	mutex_unlock(&vf->read_lock);
	return ret;
}

/* Readable when a frame is waiting, or at EOF (read() then returns 0). */
static __poll_t vcrrr_poll(struct file *filp, poll_table *wait)
{
	struct vcrrr_file *vf = filp->private_data;
	struct vcrrr_ring *ring = &vf->dev->ring;

	poll_wait(filp, &ring->wq, wait);
	return vcrrr_readable(ring, vf) ? EPOLLIN | EPOLLRDNORM : 0;
}

static int vcrrr_open(struct inode *inode, struct file *filp)
{
	/* misc_open() put our struct miscdevice in private_data. */
	struct miscdevice *misc = filp->private_data;
	struct vcrrr_file *vf;

	vf = kzalloc(sizeof(*vf), GFP_KERNEL);
	if (!vf)
		return -ENOMEM;
	vf->dev = container_of(misc, struct vcrrr_device, misc);
	mutex_init(&vf->read_lock);
	filp->private_data = vf;
	return stream_open(inode, filp);
}

static int vcrrr_release(struct inode *inode, struct file *filp)
{
	struct vcrrr_file *vf = filp->private_data;
	struct vcrrr_device *dev = vf->dev;
	bool unplugged = false;

	/* Last close of the owning file unplugs the monitor (crash-safe). */
	mutex_lock(&dev->lock);
	if (dev->conn_owner == filp)
		unplugged = vcrrr_disconnect_locked(dev);
	mutex_unlock(&dev->lock);

	if (unplugged)
		vcrrr_connector_hotplug(dev);

	mutex_destroy(&vf->read_lock);
	kfree(vf);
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
 * Sets up capture and registers /dev/vcrrr_monitor. Call after the DRM
 * device is registered: the first open can CONNECT and send a hotplug event
 * right away. .owner pins the module while the node is open, so module
 * unload never races an open file (the platform driver also disables sysfs
 * unbind).
 */
int vcrrr_capture_init(struct vcrrr_device *dev)
{
	size_t i;
	int ret;

	spin_lock_init(&dev->ring.lock);
	init_waitqueue_head(&dev->ring.wq);
	for (i = 0; i < ARRAY_SIZE(dev->ring.slots); i++)
		init_rwsem(&dev->ring.slots[i].sem);

	hrtimer_setup(&dev->capture_timer, vcrrr_capture_tick, CLOCK_MONOTONIC,
		      HRTIMER_MODE_ABS);
	INIT_WORK(&dev->capture_work, vcrrr_capture_work);
	dev->capture_wq = alloc_ordered_workqueue("vcrrr_capture", WQ_HIGHPRI);
	if (!dev->capture_wq)
		return -ENOMEM;

	dev->misc.minor = MISC_DYNAMIC_MINOR;
	dev->misc.name = DRIVER_NAME;
	dev->misc.fops = &vcrrr_fops;

	ret = misc_register(&dev->misc);
	if (ret) {
		destroy_workqueue(dev->capture_wq);
		dev->capture_wq = NULL;
		return ret;
	}
	dev->misc_registered = true;
	return 0;
}

/*
 * No file is open here (see vcrrr_capture_init), so capture is already
 * stopped and the ring freed; stop/free again only as a safety net.
 */
void vcrrr_capture_cleanup(struct vcrrr_device *dev)
{
	if (dev->misc_registered) {
		misc_deregister(&dev->misc);
		dev->misc_registered = false;
	}
	if (!dev->capture_wq)
		return;

	mutex_lock(&dev->lock);
	vcrrr_capture_stop_locked(dev);
	vcrrr_ring_free(&dev->ring);
	mutex_unlock(&dev->lock);

	destroy_workqueue(dev->capture_wq);
	dev->capture_wq = NULL;
}
