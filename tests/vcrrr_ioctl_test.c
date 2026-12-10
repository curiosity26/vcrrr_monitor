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

	puts("== connect: a owns it");
	CHECK(a, VCMIRROR_IOC_CONNECT, 0);
	CHECK(a, VCMIRROR_IOC_CONNECT, 0);
	CHECK(b, VCMIRROR_IOC_CONNECT, EBUSY);
	CHECK(b, VCMIRROR_IOC_DISCONNECT, EPERM);
	check_connected(ro, 1);
	check_status("connected");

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
	close(b);
	check_connected(ro, 0);

	close(a);
	close(ro);
	printf("%s: %d failure(s)\n", failures ? "FAIL" : "PASS", failures);
	return failures ? 1 : 0;
}
