// SPDX-License-Identifier: GPL-2.0-only
/*
 * Exercises the /dev/vcrrr_monitor connection and capture-state ioctls.
 * Needs the module loaded and root (the node is 0600).
 *
 *   vcrrr_ioctl_test [STATUS_FILE [HOLD_SECONDS]]
 *
 * STATUS_FILE is the connector's sysfs status
 * (/sys/class/drm/cardN-Virtual-M/status); when given, the test also checks
 * that it follows CONNECT/DISCONNECT. HOLD_SECONDS keeps the monitor
 * connected that long, so a compositor can be inspected meanwhile.
 * Exit status 0 if every check passed.
 */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

#include "../driver/vcrrr_ioctl.h"

#define DEV_PATH "/dev/vcrrr_monitor"
/* 3840x2160 XRGB8888: the largest advertised mode. */
#define VCMIRROR_DEFAULT_MAX_FRAME (3840u * 2160u * 4u)

static int failures;
static const char *status_file;

static int set_mode(int fd, unsigned int w, unsigned int h)
{
	struct vcrrr_mode m = { .width = w, .height = h };

	return ioctl(fd, VCMIRROR_IOC_SET_MODE, &m);
}

/*
 * Waits (up to 3 s) for the connector's first mode in sysfs to be `want`:
 * the compositor re-probes after the hotplug event. Skipped without
 * STATUS_FILE (its directory also holds "modes").
 */
static void check_first_mode(const char *want)
{
	char path[512], line[64] = "";
	const char *slash;
	int waited;

	if (!status_file)
		return;
	slash = strrchr(status_file, '/');
	if (!slash)
		return;
	snprintf(path, sizeof(path), "%.*s/modes", (int)(slash - status_file), status_file);
	for (waited = 0; waited <= 3000; waited += 100) {
		FILE *f = fopen(path, "r");
		char *nl;

		line[0] = '\0';
		if (f) {
			if (!fgets(line, sizeof(line), f))
				line[0] = '\0';
			fclose(f);
		}
		nl = strchr(line, '\n');
		if (nl)
			*nl = '\0';
		if (strcmp(line, want) == 0)
			break;
		usleep(100 * 1000);
	}
	if (strcmp(line, want) == 0) {
		printf("ok   first mode %s (after %d ms)\n", line, waited);
	} else {
		printf("FAIL first mode \"%s\", want \"%s\"\n", line, want);
		failures++;
	}
}

#define CHECK_MODE(fd, w, h, want) \
	check_rc(#fd " SET_MODE " #w "x" #h, set_mode((fd), (w), (h)), (want))

static void check_rc(const char *what, int rc, int want_errno)
{
	int got = rc == 0 ? 0 : errno;

	if (got == want_errno) {
		printf("ok   %-34s -> %s\n", what, want_errno ? strerror(got) : "0");
	} else {
		/* strerror() reuses one buffer: one call per printf. */
		printf("FAIL %-34s -> %s", what, got ? strerror(got) : "0");
		printf(", want %s\n", want_errno ? strerror(want_errno) : "0");
		failures++;
	}
}

#define CHECK(fd, req, want) \
	check_rc(#fd " " #req, ioctl((fd), (req)), (want))

static void check_connected(int fd, unsigned int want)
{
	struct vcrrr_info info;

	memset(&info, 0xff, sizeof(info));
	if (ioctl(fd, VCMIRROR_IOC_GET_INFO, &info) != 0) {
		printf("FAIL GET_INFO -> %s\n", strerror(errno));
		failures++;
		return;
	}
	if (info.connected != want ||
	    info.max_frame_size != VCMIRROR_DEFAULT_MAX_FRAME) {
		printf("FAIL GET_INFO connected=%u max_frame_size=%u, want %u/%u\n",
		       info.connected, info.max_frame_size, want,
		       VCMIRROR_DEFAULT_MAX_FRAME);
		failures++;
	} else {
		printf("ok   GET_INFO connected=%u (%ux%u@%u, capturing=%u)\n",
		       info.connected, info.width, info.height, info.fps,
		       info.capturing);
	}
}

/* The sysfs status is updated synchronously by the ioctl/close path. */
static void check_status(const char *want)
{
	char buf[32] = "";
	char *nl;
	FILE *f;

	if (!status_file)
		return;
	f = fopen(status_file, "r");
	if (!f || !fgets(buf, sizeof(buf), f)) {
		printf("FAIL read %s: %s\n", status_file, strerror(errno));
		failures++;
		if (f)
			fclose(f);
		return;
	}
	fclose(f);
	nl = strchr(buf, '\n');
	if (nl)
		*nl = '\0';
	if (strcmp(buf, want) != 0) {
		printf("FAIL connector status \"%s\", want \"%s\"\n", buf, want);
		failures++;
	} else {
		printf("ok   connector status %s\n", buf);
	}
}

static int open_dev(int flags)
{
	int fd = open(DEV_PATH, flags | O_CLOEXEC);

	if (fd < 0) {
		perror("open " DEV_PATH);
		exit(2);
	}
	return fd;
}

int main(int argc, char **argv)
{
	unsigned int hold = 0;
	int ro, a, b, status;
	pid_t pid;

	if (argc > 1)
		status_file = argv[1];
	if (argc > 2)
		hold = (unsigned int)strtoul(argv[2], NULL, 10);

	ro = open_dev(O_RDONLY);
	a = open_dev(O_RDWR);
	b = open_dev(O_RDWR);

	puts("== initial state, read-only fd");
	check_connected(ro, 0);
	check_status("disconnected");
	CHECK(ro, VCMIRROR_IOC_CONNECT, EBADF);
	CHECK(a, VCMIRROR_IOC_DISCONNECT, ENOTCONN);
	CHECK(a, VCMIRROR_IOC_START, ENOTCONN);
	CHECK(a, _IO(VCMIRROR_IOC_MAGIC, 99), ENOTTY);

	puts("== SET_MODE validation; a request before CONNECT applies at plug-in");
	CHECK_MODE(ro, 1366, 768, EBADF);
	CHECK_MODE(a, 100, 100, EINVAL);
	CHECK_MODE(a, 3840, 2161, EINVAL);
	CHECK_MODE(a, 8000, 1000, EINVAL);
	CHECK_MODE(a, 1366, 768, 0);

	puts("== connect: a owns it");
	CHECK(a, VCMIRROR_IOC_CONNECT, 0);
	CHECK(a, VCMIRROR_IOC_CONNECT, 0);
	CHECK(b, VCMIRROR_IOC_CONNECT, EBUSY);
	CHECK(b, VCMIRROR_IOC_DISCONNECT, EPERM);
	check_connected(ro, 1);
	check_status("connected");
	check_first_mode("1366x768");
	CHECK_MODE(b, 1600, 900, EPERM);
	CHECK_MODE(a, 1600, 900, 0);
	check_first_mode("1600x900");
	CHECK_MODE(a, 0, 0, 0);
	check_first_mode("3840x2160");
	CHECK_MODE(a, 1504, 1046, 0); /* left set: DISCONNECT must reset it */

	puts("== capture state machine");
	CHECK(a, VCMIRROR_IOC_STOP, EINVAL);
	CHECK(a, VCMIRROR_IOC_RESUME, EINVAL);
	CHECK(a, VCMIRROR_IOC_START, 0);
	CHECK(a, VCMIRROR_IOC_START, EBUSY);
	CHECK(a, VCMIRROR_IOC_PAUSE, 0);
	CHECK(a, VCMIRROR_IOC_PAUSE, EINVAL);
	CHECK(a, VCMIRROR_IOC_RESUME, 0);
	CHECK(a, VCMIRROR_IOC_STOP, 0);
	CHECK(b, VCMIRROR_IOC_START, 0); /* any writer may drive capture */

	if (hold) {
		printf("== holding connection for %us\n", hold);
		fflush(stdout);
		sleep(hold);
	}

	puts("== disconnect stops capture");
	CHECK(a, VCMIRROR_IOC_DISCONNECT, 0);
	CHECK(a, VCMIRROR_IOC_DISCONNECT, ENOTCONN);
	CHECK(b, VCMIRROR_IOC_STOP, EINVAL);
	check_connected(ro, 0);
	check_status("disconnected");

	puts("== owner killed while connected -> unplugged on close");
	pid = fork();
	if (pid == 0) {
		int c = open_dev(O_RDWR);

		if (ioctl(c, VCMIRROR_IOC_CONNECT) != 0)
			_exit(3);
		raise(SIGKILL);
		_exit(4);
	}
	if (pid < 0 || waitpid(pid, &status, 0) != pid ||
	    !WIFSIGNALED(status) || WTERMSIG(status) != SIGKILL) {
		printf("FAIL child did not connect and die by SIGKILL\n");
		failures++;
	}
	check_connected(ro, 0);
	check_status("disconnected");
	CHECK(b, VCMIRROR_IOC_CONNECT, 0); /* the slot is free again */
	check_first_mode("3840x2160");    /* request reset by the unplug */
	close(b);
	check_connected(ro, 0);

	close(a);
	close(ro);
	printf("%s: %d failure(s)\n", failures ? "FAIL" : "PASS", failures);
	return failures ? 1 : 0;
}
