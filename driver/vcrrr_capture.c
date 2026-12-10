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
#include <linux/kref.h>
#include <linux/mm.h>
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

static_assert(sizeof(struct vcrrr_frame_ref) == 56);
static_assert(sizeof(struct vcrrr_ring_info) == 24);
static_assert(sizeof(struct vcrrr_mode) == 8);

/* Per open file. */
struct vcrrr_file {
	struct vcrrr_device *dev;
	struct mutex read_lock;  /* serializes read()/ACQUIRE/RELEASE */
	u64 next_seq;            /* next frame this reader wants; 0 = oldest */
	int pinned_slot;         /* slot pinned by ACQUIRE_FRAME, -1 = none */
	u64 pinned_gen;          /* ring->gen when it was pinned */
};

/* ---------------------------------------------------------------------------
 * Ring buffer
 * --------------------------------------------------------------------------- */

static void vcrrr_ring_buf_release(struct kref *ref)
{
	struct vcrrr_ring_buf *buf = container_of(ref, struct vcrrr_ring_buf, ref);

	vfree(buf->mem);
	kfree(buf);
}

static void vcrrr_ring_buf_put(struct vcrrr_ring_buf *buf)
{
	kref_put(&buf->ref, vcrrr_ring_buf_release);
}

/* Caller holds ring->lock. Forgets every frame and pin. */
static void vcrrr_ring_reset_slots_locked(struct vcrrr_ring *ring)
{
	memset(ring->slots, 0, sizeof(ring->slots));
}

/* Caller holds dev->lock, capture stopped. */
static int vcrrr_ring_alloc(struct vcrrr_ring *ring)
{
	struct vcrrr_ring_buf *buf;

	buf = kzalloc(sizeof(*buf), GFP_KERNEL);
	if (!buf)
		return -ENOMEM;
	/* Zeroed, and VM_USERMAP for remap_vmalloc_range(). */
	buf->mem = vmalloc_user(VCMIRROR_RING_SLOTS * VCMIRROR_SLOT_BYTES);
	if (!buf->mem) {
		kfree(buf);
		return -ENOMEM;
	}
	kref_init(&buf->ref);

	spin_lock(&ring->lock);
	ring->buf = buf;
	ring->gen++;
	vcrrr_ring_reset_slots_locked(ring);
	spin_unlock(&ring->lock);
	return 0;
}

/*
 * Caller holds dev->lock, capture stopped. Ends every frame and pin; the
 * memory goes when the last mapping or copying reader lets go of it.
 */
static void vcrrr_ring_free(struct vcrrr_ring *ring)
{
	struct vcrrr_ring_buf *buf;

	spin_lock(&ring->lock);
	buf = ring->buf;
	ring->buf = NULL;
	ring->gen++;
	ring->first_seq = ring->seq + 1;
	ring->active = false;
	vcrrr_ring_reset_slots_locked(ring);
	spin_unlock(&ring->lock);
	wake_up_interruptible_all(&ring->wq);

	if (buf)
		vcrrr_ring_buf_put(buf);
}

/*
 * Caller holds ring->lock. The slot with the oldest frame this reader may
 * read next (seq >= what it wants, not being written), or -1.
 */
static int vcrrr_ring_find_locked(const struct vcrrr_ring *ring,
				  const struct vcrrr_file *vf)
{
	u64 want = max(vf->next_seq, ring->first_seq);
	int i, best = -1;

	if (!ring->buf)
		return -1;
	for (i = 0; i < VCMIRROR_RING_SLOTS; i++) {
		const struct vcrrr_ring_slot *s = &ring->slots[i];

		if (s->writing || s->seq == 0 || s->seq < want)
			continue;
		if (best < 0 || s->seq < ring->slots[best].seq)
			best = i;
	}
	return best;
}

/*
 * Caller holds ring->lock. Picks this reader's next frame, pins its slot
 * and advances next_seq past it. Frames of this recording that it missed
 * (overwritten before it got to them) count as dropped. -1 if none.
 */
static int vcrrr_ring_take_locked(struct vcrrr_ring *ring,
				  struct vcrrr_file *vf)
{
	int i = vcrrr_ring_find_locked(ring, vf);
	u64 seq;

	if (i < 0)
		return -1;
	seq = ring->slots[i].seq;
	if (vf->next_seq >= ring->first_seq && seq > vf->next_seq) {
		u64 skipped = seq - vf->next_seq;

		ring->dropped_frames = (u32)min_t(u64, U32_MAX,
						  ring->dropped_frames + skipped);
	}
	ring->slots[i].pins++;
	vf->next_seq = seq + 1;
	return i;
}

/* Caller holds ring->lock. Unpins slot i if the ring is still generation gen. */
static void vcrrr_ring_unpin_locked(struct vcrrr_ring *ring, int i, u64 gen)
{
	if (gen == ring->gen && ring->slots[i].pins)
		ring->slots[i].pins--;
}

/* Drops the slot this file pinned with ACQUIRE_FRAME, if any. */
static void vcrrr_file_unpin(struct vcrrr_file *vf)
{
	struct vcrrr_ring *ring = &vf->dev->ring;

	if (vf->pinned_slot < 0)
		return;
	spin_lock(&ring->lock);
	vcrrr_ring_unpin_locked(ring, vf->pinned_slot, vf->pinned_gen);
	spin_unlock(&ring->lock);
	vf->pinned_slot = -1;
	/* A slot freed up: the capture may use it, nothing for readers. */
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

/* Copies the visible source rectangle of fb to dst (rows packed). */
static void vcrrr_copy_frame(u8 *dst, const struct iosys_map *src,
			     unsigned int pitch, u32 x, u32 y, u32 width,
			     u32 height)
{
	size_t row_bytes = (size_t)width * 4;
	size_t first = (size_t)y * pitch + (size_t)x * 4;
	u32 row;

	if (x == 0 && pitch == row_bytes) {
		iosys_map_memcpy_from(dst, src, first, row_bytes * height);
		return;
	}
	for (row = 0; row < height; row++)
		iosys_map_memcpy_from(dst + (size_t)row * row_bytes, src,
				      first + (size_t)row * pitch, row_bytes);
}

/*
 * Caller holds ring->lock. The slot the next frame goes to: unpinned, and
 * empty or holding the oldest frame. -1 if every slot is pinned.
 */
static int vcrrr_ring_slot_for_write_locked(const struct vcrrr_ring *ring)
{
	int i, best = -1;

	for (i = 0; i < VCMIRROR_RING_SLOTS; i++) {
		const struct vcrrr_ring_slot *s = &ring->slots[i];

		if (s->pins || s->writing)
			continue;
		if (best < 0 || s->seq < ring->slots[best].seq)
			best = i;
	}
	return best;
}

/*
 * Never takes dev->lock: STOP/PAUSE/DISCONNECT hold it while waiting for
 * this work in cancel_work_sync(). The ring stays allocated until then, so
 * ring->buf needs no reference here.
 */
static void vcrrr_capture_work(struct work_struct *work)
{
	struct vcrrr_device *dev =
		container_of(work, struct vcrrr_device, capture_work);
	struct iosys_map map[DRM_FORMAT_MAX_PLANES];
	struct iosys_map data[DRM_FORMAT_MAX_PLANES];
	struct vcrrr_ring *ring = &dev->ring;
	struct drm_framebuffer *fb;
	u32 x, y, width, height;
	size_t frame_bytes;
	u64 seq, tick_ns;
	u8 *dst;
	int i;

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
	i = ring->buf ? vcrrr_ring_slot_for_write_locked(ring) : -1;
	if (i < 0) {
		/* Every slot pinned: this tick is lost (a timestamp gap). */
		ring->busy_ticks++;
		spin_unlock(&ring->lock);
		goto end;
	}
	/* Readers stop seeing the old frame in it from here on. */
	ring->slots[i].seq = 0;
	ring->slots[i].writing = true;
	seq = ring->seq + 1;
	dst = (u8 *)ring->buf->mem + (size_t)i * VCMIRROR_SLOT_BYTES;
	spin_unlock(&ring->lock);

	vcrrr_copy_frame(dst, &data[0], fb->pitches[0], x, y, width, height);

	spin_lock(&ring->lock);
	ring->slots[i].hdr = (struct vcrrr_frame_header){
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
	ring->slots[i].seq = seq;
	ring->slots[i].writing = false;
	ring->seq = seq;
	ring->frames_captured++;
	spin_unlock(&ring->lock);
	wake_up_interruptible_all(&ring->wq);

end:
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
	/* The next monitor starts with the standard modes. */
	atomic64_set(&dev->requested_mode, 0);
	return true;
}

/* SET_MODE: see struct vcrrr_mode in vcrrr_ioctl.h. */
static int vcrrr_set_mode(struct vcrrr_device *dev, struct file *filp,
			  const void __user *uarg)
{
	struct vcrrr_mode m;
	bool notify;
	u64 val;

	if (copy_from_user(&m, uarg, sizeof(m)))
		return -EFAULT;
	if (m.width || m.height) {
		if (m.width < 320 || m.width > 7680 ||
		    m.height < 240 || m.height > 4320 ||
		    (u64)m.width * m.height * 4 > VCMIRROR_MAX_FRAME_BYTES)
			return -EINVAL;
	}
	val = (u64)m.width << 32 | m.height;

	mutex_lock(&dev->lock);
	if (dev->conn_owner && dev->conn_owner != filp) {
		mutex_unlock(&dev->lock);
		return -EPERM;
	}
	notify = dev->connected && (u64)atomic64_read(&dev->requested_mode) != val;
	atomic64_set(&dev->requested_mode, (s64)val);
	mutex_unlock(&dev->lock);

	/* Before CONNECT nothing is shown yet: the modes apply at plug-in. */
	if (notify)
		vcrrr_connector_modes_changed(dev);
	return 0;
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
	if (!dev->ring.buf) {
		ret = vcrrr_ring_alloc(&dev->ring);
		if (ret)
			goto out;
	}

	/* New recording: frames of an earlier one are no longer readable. */
	spin_lock(&dev->ring.lock);
	dev->ring.first_seq = dev->ring.seq + 1;
	dev->ring.frames_captured = 0;
	dev->ring.dropped_frames = 0;
	dev->ring.busy_ticks = 0;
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

static int vcrrr_ring_info(struct vcrrr_device *dev, void __user *uarg);
static int vcrrr_acquire_frame(struct file *filp, struct vcrrr_file *vf,
			       void __user *uarg);

static long vcrrr_ioctl(struct file *filp, unsigned int cmd, unsigned long arg)
{
	struct vcrrr_file *vf = filp->private_data;
	struct vcrrr_device *dev = vf->dev;

	switch (cmd) {
	case VCMIRROR_IOC_GET_INFO:
		return vcrrr_get_info(dev, (void __user *)arg);
	case VCMIRROR_IOC_RING_INFO:
		return vcrrr_ring_info(dev, (void __user *)arg);
	case VCMIRROR_IOC_ACQUIRE_FRAME:
		return vcrrr_acquire_frame(filp, vf, (void __user *)arg);
	case VCMIRROR_IOC_RELEASE_FRAME:
		if (mutex_lock_interruptible(&vf->read_lock))
			return -ERESTARTSYS;
		vcrrr_file_unpin(vf);
		mutex_unlock(&vf->read_lock);
		return 0;
	default:
		break;
	}

	/* Every other command changes state: require a writable open. */
	switch (cmd) {
	case VCMIRROR_IOC_START:
	case VCMIRROR_IOC_STOP:
	case VCMIRROR_IOC_PAUSE:
	case VCMIRROR_IOC_RESUME:
	case VCMIRROR_IOC_CONNECT:
	case VCMIRROR_IOC_DISCONNECT:
	case VCMIRROR_IOC_SET_MODE:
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
	case VCMIRROR_IOC_SET_MODE:
		return vcrrr_set_mode(dev, filp, (const void __user *)arg);
	default:
		return -ENOTTY;
	}
}

static bool vcrrr_readable(struct vcrrr_ring *ring, struct vcrrr_file *vf)
{
	bool ret;

	spin_lock(&ring->lock);
	ret = vcrrr_ring_find_locked(ring, vf) >= 0 || !ring->active;
	spin_unlock(&ring->lock);
	return ret;
}

/*
 * Waits for this reader's next frame and pins its slot. Returns the slot,
 * 0.. ; -ENODATA at end of stream (not capturing and drained); -EAGAIN
 * (O_NONBLOCK) or -ERESTARTSYS. With buf, also takes a reference on the
 * ring memory (for read(), which copies from it after unlocking); *gen and
 * *hdr describe the pinned frame.
 */
static int vcrrr_take_frame(struct file *filp, struct vcrrr_file *vf,
			    struct vcrrr_ring_buf **buf, u64 *gen,
			    struct vcrrr_frame_header *hdr)
{
	struct vcrrr_ring *ring = &vf->dev->ring;

	for (;;) {
		bool active;
		int i, ret;

		spin_lock(&ring->lock);
		i = vcrrr_ring_take_locked(ring, vf);
		active = ring->active;
		if (i >= 0) {
			*hdr = ring->slots[i].hdr;
			*gen = ring->gen;
			if (buf) {
				*buf = ring->buf;
				kref_get(&(*buf)->ref);
			}
		}
		spin_unlock(&ring->lock);
		if (i >= 0)
			return i;

		if (!active)
			return -ENODATA;
		if (filp->f_flags & O_NONBLOCK)
			return -EAGAIN;
		ret = wait_event_interruptible(ring->wq, vcrrr_readable(ring, vf));
		/* Only ever 0 or -ERESTARTSYS; never let a value >= 0 through
		 * without a pinned frame (callers treat >= 0 as a slot). */
		if (ret)
			return -ERESTARTSYS;
	}
}

/* Copies one frame out. Caller holds vf->read_lock. */
static ssize_t vcrrr_read_frame(struct file *filp, struct vcrrr_file *vf,
				char __user *ubuf, size_t count)
{
	struct vcrrr_ring *ring = &vf->dev->ring;
	struct vcrrr_frame_header hdr;
	struct vcrrr_ring_buf *buf;
	size_t pixels, total;
	ssize_t ret;
	u64 gen;
	int i;

	i = vcrrr_take_frame(filp, vf, &buf, &gen, &hdr);
	if (i == -ENODATA)
		return 0;
	if (i < 0)
		return i;

	pixels = (size_t)hdr.stride * hdr.height;
	total = sizeof(hdr) + pixels;
	if (count < total) {
		/* Not consumed: the reader may retry with a larger buffer. */
		vf->next_seq = hdr.seq;
		ret = -EINVAL;
	} else if (copy_to_user(ubuf, &hdr, sizeof(hdr)) ||
		   copy_to_user(ubuf + sizeof(hdr),
				(u8 *)buf->mem + (size_t)i * VCMIRROR_SLOT_BYTES,
				pixels)) {
		ret = -EFAULT;
	} else {
		ret = (ssize_t)total;
	}

	spin_lock(&ring->lock);
	vcrrr_ring_unpin_locked(ring, i, gen);
	spin_unlock(&ring->lock);
	vcrrr_ring_buf_put(buf);
	return ret;
}

/* ACQUIRE_FRAME: like read(), but pins the frame in the ring instead. */
static int vcrrr_acquire_frame(struct file *filp, struct vcrrr_file *vf,
			       void __user *uarg)
{
	struct vcrrr_frame_ref ref;
	u64 gen;
	int i;

	if (mutex_lock_interruptible(&vf->read_lock))
		return -ERESTARTSYS;
	/* One pin per file: the previous frame is done with. */
	vcrrr_file_unpin(vf);
	i = vcrrr_take_frame(filp, vf, NULL, &gen, &ref.hdr);
	if (i >= 0) {
		vf->pinned_slot = i;
		vf->pinned_gen = gen;
	}
	mutex_unlock(&vf->read_lock);
	if (i < 0)
		return i;

	ref.slot = (u32)i;
	ref.reserved = 0;
	ref.offset = (u64)i * VCMIRROR_SLOT_BYTES;
	if (copy_to_user(uarg, &ref, sizeof(ref)))
		return -EFAULT;
	return 0;
}

static int vcrrr_ring_info(struct vcrrr_device *dev, void __user *uarg)
{
	struct vcrrr_ring_info ri = {
		.map_size = (u64)VCMIRROR_RING_SLOTS * VCMIRROR_SLOT_BYTES,
		.slot_bytes = VCMIRROR_SLOT_BYTES,
		.slots = VCMIRROR_RING_SLOTS,
		.reserved = 0,
	};
	bool allocated;

	spin_lock(&dev->ring.lock);
	allocated = dev->ring.buf != NULL;
	spin_unlock(&dev->ring.lock);
	if (!allocated)
		return -ENODATA;
	if (copy_to_user(uarg, &ri, sizeof(ri)))
		return -EFAULT;
	return 0;
}

/* Each mapping holds a reference on the ring memory it maps. */
static void vcrrr_vm_open(struct vm_area_struct *vma)
{
	struct vcrrr_ring_buf *buf = vma->vm_private_data;

	kref_get(&buf->ref);
}

static void vcrrr_vm_close(struct vm_area_struct *vma)
{
	vcrrr_ring_buf_put(vma->vm_private_data);
}

static const struct vm_operations_struct vcrrr_vm_ops = {
	.open = vcrrr_vm_open,
	.close = vcrrr_vm_close,
};

/* Read-only mapping of the whole ring (see vcrrr_ioctl.h). */
static int vcrrr_mmap(struct file *filp, struct vm_area_struct *vma)
{
	struct vcrrr_file *vf = filp->private_data;
	struct vcrrr_ring *ring = &vf->dev->ring;
	size_t size = vma->vm_end - vma->vm_start;
	struct vcrrr_ring_buf *buf;
	int ret;

	if (vma->vm_flags & VM_WRITE)
		return -EPERM;
	if (vma->vm_pgoff != 0 ||
	    size != (size_t)VCMIRROR_RING_SLOTS * VCMIRROR_SLOT_BYTES)
		return -EINVAL;

	spin_lock(&ring->lock);
	buf = ring->buf;
	if (buf)
		kref_get(&buf->ref);
	spin_unlock(&ring->lock);
	if (!buf)
		return -ENODATA;

	/* Never writable, not even after mprotect(). */
	vm_flags_clear(vma, VM_MAYWRITE);
	ret = remap_vmalloc_range(vma, buf->mem, 0);
	if (ret) {
		vcrrr_ring_buf_put(buf);
		return ret;
	}
	/* The reference taken above belongs to this vma: vm_ops->close drops it. */
	vma->vm_private_data = buf;
	vma->vm_ops = &vcrrr_vm_ops;
	return 0;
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
	vf->pinned_slot = -1;
	mutex_init(&vf->read_lock);
	filp->private_data = vf;
	return stream_open(inode, filp);
}

static int vcrrr_release(struct inode *inode, struct file *filp)
{
	struct vcrrr_file *vf = filp->private_data;
	struct vcrrr_device *dev = vf->dev;
	bool unplugged = false;

	vcrrr_file_unpin(vf);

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
	.mmap = vcrrr_mmap,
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
	int ret;

	spin_lock_init(&dev->ring.lock);
	init_waitqueue_head(&dev->ring.wq);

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
