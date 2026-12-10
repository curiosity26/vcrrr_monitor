// SPDX-License-Identifier: GPL-2.0-only
/*
 * End-to-end capture test for /dev/vcrrr_monitor: connects the virtual
 * monitor, waits for the compositor to show something on it, records, and
 * checks frames, rate, pause/resume, drops, EOF and disconnect.
 *
 *   vcrrr_capture_test [FRAME.bmp]
 *
 * Needs a compositor that lights up the monitor on CONNECT (GNOME does),
 * and access to the node (root, or the seat user via the uaccess rule).
 * FRAME.bmp: one captured frame, downscaled 4x, for a visual check.
 * Exit status 0 if every check passed.
 */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/mman.h>
#include <time.h>
#include <unistd.h>

#include "../driver/vcrrr_ioctl.h"

#define DEV_PATH "/dev/vcrrr_monitor"
#define DRM_FORMAT_XRGB8888 0x34325258u /* 'XR24' */
#define RECORD_FRAMES 90                /* 3 s at 30 fps */
/* Kernel tick period: NSEC_PER_SEC / VCMIRROR_FPS, integer ns. */
#define TICK_NS (1000000000ull / VCMIRROR_FPS)

static int failures;

#define EXPECT(cond, ...)                         \
	do {                                      \
		if (cond) {                       \
			printf("ok   ");          \
		} else {                          \
			printf("FAIL ");          \
			failures++;               \
		}                                 \
		printf(__VA_ARGS__);              \
		putchar('\n');                    \
	} while (0)

static void sleep_ms(unsigned int ms)
{
	struct timespec ts = { ms / 1000, (long)(ms % 1000) * 1000000L };

	while (nanosleep(&ts, &ts) != 0 && errno == EINTR)
		;
}

static int get_info(int fd, struct vcrrr_info *info)
{
	if (ioctl(fd, VCMIRROR_IOC_GET_INFO, info) != 0) {
		printf("FAIL GET_INFO: %s\n", strerror(errno));
		failures++;
		return -1;
	}
	return 0;
}

/* poll() for a readable frame; returns 1 readable, 0 timeout. */
static int wait_readable(int fd, int timeout_ms)
{
	struct pollfd p = { .fd = fd, .events = POLLIN };

	return poll(&p, 1, timeout_ms) > 0 && (p.revents & POLLIN);
}

/* 24-bit bottom-up BMP of an XRGB8888 frame, every 4th pixel. */
static void save_bmp(const char *path, const struct vcrrr_frame_header *h,
		     const uint8_t *px)
{
	uint32_t w = h->width / 4, ht = h->height / 4;
	uint32_t row = (w * 3 + 3) & ~3u, size = 54 + row * ht;
	uint8_t hdr[54] = { 'B', 'M' };
	uint8_t *line = calloc(1, row);
	FILE *f = fopen(path, "wb");
	uint32_t x, y;

	if (!f || !line) {
		printf("FAIL save %s: %s\n", path, strerror(errno));
		failures++;
		free(line);
		if (f)
			fclose(f);
		return;
	}
#define PUT32(off, v) do { uint32_t v_ = (v); memcpy(hdr + (off), &v_, 4); } while (0)
	PUT32(2, size);
	PUT32(10, 54);
	PUT32(14, 40);
	PUT32(18, w);
	PUT32(22, ht);
	hdr[26] = 1;
	hdr[28] = 24;
	PUT32(34, row * ht);
#undef PUT32
	fwrite(hdr, 1, sizeof(hdr), f);
	for (y = ht; y-- > 0;) {
		const uint8_t *src = px + (size_t)y * 4 * h->stride;

		for (x = 0; x < w; x++) /* XRGB8888 little-endian: B G R X */
			memcpy(line + (size_t)x * 3, src + (size_t)x * 16, 3);
		fwrite(line, 1, row, f);
	}
	fclose(f);
	free(line);
	printf("ok   saved %ux%u preview to %s\n", w, ht, path);
}

/* FNV-1a over a frame's pixels: detects any change to them. */
static uint64_t checksum(const uint8_t *p, size_t n)
{
	uint64_t h = 1469598103934665603ull;
	size_t i;

	for (i = 0; i < n; i += 8) {
		uint64_t w;

		memcpy(&w, p + i, n - i >= 8 ? 8 : n - i);
		h = (h ^ w) * 1099511628211ull;
	}
	return h;
}

/* Fraction of sampled pixels that differ from the first one. */
static double variety(const struct vcrrr_frame_header *h, const uint8_t *px)
{
	uint32_t first, p, x, y, n = 0, diff = 0;

	memcpy(&first, px, 4);
	for (y = 0; y < h->height; y += 37)
		for (x = 0; x < h->width; x += 41, n++) {
			memcpy(&p, px + (size_t)y * h->stride + (size_t)x * 4, 4);
			diff += (p & 0xffffff) != (first & 0xffffff);
		}
	return n ? (double)diff / n : 0;
}

int main(int argc, char **argv)
{
	struct vcrrr_frame_header *h, prev = { 0 };
	struct vcrrr_info info;
	size_t bufsize;
	uint8_t *buf;
	int fd, fd2, fd3, i, bad = 0, skipped_ticks = 0;
	struct vcrrr_ring_info ri;
	struct vcrrr_frame_ref ref;
	const uint8_t *ring = MAP_FAILED;
	ssize_t n;
	unsigned int waited;
	uint64_t first_ts = 0, before_dropped;

	fd = open(DEV_PATH, O_RDWR | O_CLOEXEC);
	fd2 = open(DEV_PATH, O_RDONLY | O_NONBLOCK | O_CLOEXEC);
	fd3 = open(DEV_PATH, O_RDONLY | O_CLOEXEC);
	if (fd < 0 || fd2 < 0 || fd3 < 0) {
		perror("open " DEV_PATH);
		return 2;
	}
	if (get_info(fd, &info))
		return 1;
	bufsize = VCMIRROR_FRAME_HEADER_SIZE + info.max_frame_size;
	buf = malloc(bufsize);
	if (!buf)
		return 2;
	h = (struct vcrrr_frame_header *)buf;

	puts("== before START: no frames, EOF");
	n = read(fd, buf, bufsize);
	EXPECT(n == 0, "read before START -> %zd (EOF)", n);
	EXPECT(ioctl(fd, VCMIRROR_IOC_RING_INFO, &ri) != 0 && errno == ENODATA,
	       "RING_INFO before START -> ENODATA (no ring yet)");

	puts("== CONNECT, wait for the compositor to light the monitor");
	EXPECT(ioctl(fd, VCMIRROR_IOC_CONNECT) == 0, "CONNECT");
	for (waited = 0; waited < 15000; waited += 100) {
		if (get_info(fd, &info) || info.width)
			break;
		sleep_ms(100);
	}
	EXPECT(info.width && info.height,
	       "scanout %ux%u after %u ms (frame_size %u)", info.width,
	       info.height, waited, info.frame_size);
	if (!info.width)
		goto out;

	puts("== record");
	EXPECT(ioctl(fd, VCMIRROR_IOC_START) == 0, "START");
	for (i = 0; i < RECORD_FRAMES; i++) {
		n = read(fd, buf, bufsize);
		if (n != (ssize_t)(VCMIRROR_FRAME_HEADER_SIZE +
				   (size_t)h->stride * h->height) ||
		    h->magic != VCMIRROR_FRAME_MAGIC ||
		    h->width != info.width || h->height != info.height ||
		    h->stride != h->width * 4 ||
		    h->pixel_format != DRM_FORMAT_XRGB8888 ||
		    /* DISCONT exactly on the first frame of the recording */
		    h->flags != (i == 0 ? VCMIRROR_FRAME_DISCONT : 0u) ||
		    (i > 0 && (h->seq != prev.seq + 1 ||
			       h->timestamp_ns <= prev.timestamp_ns ||
			       /* ticks on an exact grid from START */
			       (h->timestamp_ns - first_ts) % TICK_NS != 0))) {
			if (bad++ < 3)
				printf("     bad frame %d: n=%zd magic=%#x %ux%u stride=%u seq=%llu prev=%llu\n",
				       i, n, h->magic, h->width, h->height,
				       h->stride, (unsigned long long)h->seq,
				       (unsigned long long)prev.seq);
		}
		if (i == 0)
			first_ts = h->timestamp_ns;
		else if (h->timestamp_ns - prev.timestamp_ns > TICK_NS)
			skipped_ticks += (int)((h->timestamp_ns - prev.timestamp_ns) / TICK_NS - 1);
		prev = *h;
	}
	EXPECT(bad == 0,
	       "%d frames: headers valid, seq consecutive, DISCONT first, ticks on grid (%d bad)",
	       RECORD_FRAMES, bad);
	EXPECT(skipped_ticks <= 3, "%d tick(s) skipped by the kernel", skipped_ticks);
	{
		double fps = (RECORD_FRAMES - 1) * 1e9 /
			     (double)(prev.timestamp_ns - first_ts);

		EXPECT(fps > 28.5 && fps < 31.5, "capture rate %.2f fps", fps);
	}
	{
		double v = variety(h, buf + VCMIRROR_FRAME_HEADER_SIZE);

		EXPECT(v > 0.01, "frame has content (%.0f%% of samples differ)",
		       v * 100);
	}
	if (argc > 1)
		save_bmp(argv[1], h, buf + VCMIRROR_FRAME_HEADER_SIZE);

	puts("== small buffer");
	n = read(fd, buf, VCMIRROR_FRAME_HEADER_SIZE + 16);
	EXPECT(n < 0 && errno == EINVAL, "short read -> %s",
	       n < 0 ? strerror(errno) : "data");

	puts("== mmap ring + ACQUIRE_FRAME / RELEASE_FRAME");
	EXPECT(ioctl(fd3, VCMIRROR_IOC_RING_INFO, &ri) == 0 &&
	       ri.slots == VCMIRROR_RING_SLOTS_DEFAULT &&
	       ri.slot_bytes >= info.max_frame_size &&
	       ri.map_size == ri.slots * ri.slot_bytes,
	       "RING_INFO: %u slots x %llu bytes", ri.slots,
	       (unsigned long long)ri.slot_bytes);
	{
		void *w = mmap(NULL, ri.map_size, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);

		EXPECT(w == MAP_FAILED && errno == EPERM, "writable mapping refused");
		w = mmap(NULL, ri.map_size - 4096, PROT_READ, MAP_SHARED, fd3, 0);
		EXPECT(w == MAP_FAILED && errno == EINVAL, "wrong-size mapping refused");
	}
	ring = mmap(NULL, ri.map_size, PROT_READ, MAP_SHARED, fd3, 0);
	EXPECT(ring != MAP_FAILED, "read-only mapping of the ring");
	if (ring != MAP_FAILED &&
	    ioctl(fd3, VCMIRROR_IOC_ACQUIRE_FRAME, &ref) == 0) {
		const uint8_t *px = ring + ref.offset;
		size_t bytes = (size_t)ref.hdr.stride * ref.hdr.height;
		uint64_t sum = checksum(px, bytes), seq = ref.hdr.seq;
		uint64_t before;

		EXPECT(ref.hdr.magic == VCMIRROR_FRAME_MAGIC &&
		       ref.offset == ref.slot * ri.slot_bytes && ref.reserved == 0,
		       "ACQUIRE_FRAME: seq %llu in slot %u", (unsigned long long)seq,
		       ref.slot);
		EXPECT(variety(&ref.hdr, px) > 0.01, "mapped frame has content");
		get_info(fd, &info);
		before = info.frames_captured;
		sleep_ms(400);
		get_info(fd, &info);
		EXPECT(checksum(px, bytes) == sum,
		       "pinned slot unchanged for 400 ms while %llu frames were captured",
		       (unsigned long long)(info.frames_captured - before));
		EXPECT(info.frames_captured - before >= 8, "capture kept going around the pin");
		EXPECT(ioctl(fd3, VCMIRROR_IOC_RELEASE_FRAME) == 0, "RELEASE_FRAME");
		EXPECT(ioctl(fd3, VCMIRROR_IOC_ACQUIRE_FRAME, &ref) == 0 && ref.hdr.seq > seq,
		       "next ACQUIRE_FRAME: seq %llu", (unsigned long long)ref.hdr.seq);
	} else {
		printf("FAIL ACQUIRE_FRAME: %s\n", strerror(errno));
		failures++;
	}

	puts("== slow reader skips frames (ring holds 3)");
	get_info(fd, &info);
	before_dropped = info.dropped_frames;
	n = read(fd2, buf, bufsize); /* fd2 starts at the oldest frame */
	EXPECT(n > 0, "reader 2 first frame seq %llu",
	       (unsigned long long)h->seq);
	prev = *h;
	sleep_ms(400); /* ~12 frames go by */
	n = read(fd2, buf, bufsize);
	get_info(fd, &info);
	EXPECT(n > 0 && h->seq > prev.seq + 1 &&
	       info.dropped_frames > before_dropped,
	       "reader 2 jumped seq %llu -> %llu, dropped_frames %llu -> %u",
	       (unsigned long long)prev.seq, (unsigned long long)h->seq,
	       (unsigned long long)before_dropped, info.dropped_frames);

	puts("== pause / resume");
	EXPECT(ioctl(fd, VCMIRROR_IOC_PAUSE) == 0, "PAUSE");
	while (read(fd2, buf, bufsize) > 0) /* drain reader 2 */
		;
	EXPECT(errno == EAGAIN, "non-blocking reader drained -> EAGAIN");
	EXPECT(!wait_readable(fd2, 300), "no frame for 300 ms while paused");
	EXPECT(ioctl(fd, VCMIRROR_IOC_RESUME) == 0, "RESUME");
	EXPECT(wait_readable(fd2, 200), "frame within 200 ms of RESUME");
	n = read(fd2, buf, bufsize);
	EXPECT(n > 0 && (h->flags & VCMIRROR_FRAME_DISCONT),
	       "first frame after RESUME has DISCONT (flags %#x)", h->flags);
	{
		uint64_t resume_ts = h->timestamp_ns;

		n = read(fd2, buf, bufsize); /* non-blocking: may need to wait */
		if (n < 0 && errno == EAGAIN && wait_readable(fd2, 200))
			n = read(fd2, buf, bufsize);
		EXPECT(n > 0 && !(h->flags & VCMIRROR_FRAME_DISCONT) &&
		       (h->timestamp_ns - resume_ts) % TICK_NS == 0,
		       "next frame: no DISCONT, on the new grid");
	}

	puts("== stop: remaining frames, then EOF");
	EXPECT(ioctl(fd, VCMIRROR_IOC_STOP) == 0, "STOP");
	for (i = 0; i < 10 && (n = read(fd2, buf, bufsize)) > 0; i++)
		;
	EXPECT(n == 0 && i <= VCMIRROR_RING_SLOTS_DEFAULT,
	       "reader 2: %d frame(s) after STOP, then EOF", i);
	get_info(fd, &info);
	EXPECT(info.capturing == 0 && info.frames_captured >= RECORD_FRAMES,
	       "frames_captured %llu",
	       (unsigned long long)info.frames_captured);

	puts("== second recording starts fresh");
	EXPECT(ioctl(fd, VCMIRROR_IOC_START) == 0, "START again");
	n = read(fd2, buf, bufsize); /* may be EAGAIN: wait for one */
	if (n < 0 && errno == EAGAIN && wait_readable(fd2, 500))
		n = read(fd2, buf, bufsize);
	get_info(fd, &info);
	EXPECT(n > 0 && h->seq > prev.seq && info.dropped_frames == 0,
	       "new frame seq %llu, dropped_frames reset to %u",
	       (unsigned long long)h->seq, info.dropped_frames);

	puts("== disconnect frees the ring");
	EXPECT(ioctl(fd, VCMIRROR_IOC_DISCONNECT) == 0, "DISCONNECT");
	n = read(fd2, buf, bufsize);
	EXPECT(n == 0, "reader 2 after DISCONNECT -> %zd (EOF)", n);
	get_info(fd, &info);
	EXPECT(!info.connected && !info.capturing, "connected=%u capturing=%u",
	       info.connected, info.capturing);
	EXPECT(ioctl(fd3, VCMIRROR_IOC_ACQUIRE_FRAME, &ref) != 0 && errno == ENODATA,
	       "ACQUIRE_FRAME after DISCONNECT -> ENODATA");
	if (ring != MAP_FAILED) {
		/* The mapping keeps the old ring's memory alive: reading it
		 * after DISCONNECT freed the ring must not fault. */
		volatile const uint8_t *v = ring;

		EXPECT(v[0] == v[0] && v[ri.map_size - 1] == v[ri.map_size - 1],
		       "old mapping still readable after DISCONNECT");
		EXPECT(munmap((void *)ring, ri.map_size) == 0, "munmap");
	}

out:
	close(fd3);
	close(fd2);
	close(fd);
	free(buf);
	printf("%s: %d failure(s)\n", failures ? "FAIL" : "PASS", failures);
	return failures ? 1 : 0;
}
