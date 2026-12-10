# SPDX-License-Identifier: GPL-2.0-only
#
# vcrrr_monitor: build and install the kernel module, the udev rule and the
# vcrrr-daemon recorder. No configure step: the module builds against the
# running kernel's headers (kbuild), the daemon with cargo.
#
#   make                      build the module and the daemon
#   make check                Rust unit tests + clippy
#   make doc                  the vcrrr library's API docs (target/doc)
#   sudo make install         module (for the running kernel), udev rule
#   sudo make dkms-install    module via DKMS instead (rebuilds on kernel
#                             updates; signed for Secure Boot on Ubuntu)
#   sudo make install-autoload  load the module at boot
#   make install-user         daemon, D-Bus activation file and systemd user
#                             unit into ~/.local (run as the desktop user)
#   sudo make uninstall / make uninstall-user

VERSION    := 0.1.0
KVER       ?= $(shell uname -r)
KDIR       ?= /lib/modules/$(KVER)/build
DESTDIR    ?=
UDEVDIR    ?= /etc/udev/rules.d
USER_BIN   ?= $(HOME)/.local/bin
USER_DATA  ?= $(HOME)/.local/share
CARGO      ?= cargo
CARGO_TARGET_DIR ?= $(CURDIR)/target
export CARGO_TARGET_DIR

DAEMON_BIN := $(CARGO_TARGET_DIR)/release/vcrrr-daemon

.PHONY: all module daemon check doc clean install install-module install-udev \
	install-autoload dkms-install dkms-uninstall uninstall install-user \
	uninstall-user

all: module daemon

module:
	@test -d "$(KDIR)" || { echo "no kernel headers at $(KDIR): install linux-headers-$(KVER)"; exit 1; }
	$(MAKE) -C driver KDIR=$(KDIR)

daemon:
	$(CARGO) build --release -p vcrrr-daemon

# Lints the library with and without its default `client` feature too.
check:
	$(CARGO) clippy --workspace --all-targets -- -D warnings
	$(CARGO) clippy -p vcrrr --no-default-features --all-targets -- -D warnings
	$(CARGO) test --workspace

doc:
	$(CARGO) doc --no-deps -p vcrrr

clean:
	$(MAKE) -C driver KDIR=$(KDIR) clean
	$(CARGO) clean

# --- system (root) ---------------------------------------------------------

install: install-module install-udev

# Built by `make` as the user first: building here, as root, would leave
# root-owned files in the tree.
install-module:
	@test -f driver/vcrrr_monitor.ko || { echo "run 'make module' (as yourself) first"; exit 1; }
	$(MAKE) -C $(KDIR) M=$(CURDIR)/driver INSTALL_MOD_DIR=updates modules_install
	depmod -a $(KVER)

install-udev:
	install -D -m 644 udev/70-vcrrr-monitor.rules $(DESTDIR)$(UDEVDIR)/70-vcrrr-monitor.rules
	-udevadm control --reload
	-udevadm trigger --subsystem-match=misc --sysname-match=vcrrr_monitor

install-autoload:
	echo vcrrr_monitor > $(DESTDIR)/etc/modules-load.d/vcrrr_monitor.conf

DKMS_SRC := /usr/src/vcrrr_monitor-$(VERSION)

dkms-install: install-udev
	rm -rf $(DKMS_SRC)
	install -d $(DKMS_SRC)
	install -m 644 driver/Makefile driver/*.c driver/*.h $(DKMS_SRC)/
	sed 's/@VERSION@/$(VERSION)/' driver/dkms.conf > $(DKMS_SRC)/dkms.conf
	dkms add vcrrr_monitor/$(VERSION)
	dkms install vcrrr_monitor/$(VERSION)

dkms-uninstall:
	-dkms remove vcrrr_monitor/$(VERSION) --all
	rm -rf $(DKMS_SRC)

uninstall: dkms-uninstall
	-modprobe -r vcrrr_monitor
	rm -f /lib/modules/$(KVER)/updates/vcrrr_monitor.ko*
	-depmod -a $(KVER)
	rm -f $(DESTDIR)$(UDEVDIR)/70-vcrrr-monitor.rules $(DESTDIR)/etc/modules-load.d/vcrrr_monitor.conf
	-udevadm control --reload

# --- desktop user (no root) ------------------------------------------------

install-user: daemon
	install -D -m 755 $(DAEMON_BIN) $(USER_BIN)/vcrrr-daemon
	install -d $(USER_DATA)/dbus-1/services $(USER_DATA)/systemd/user
	sed 's|@BINDIR@|$(USER_BIN)|' crates/vcrrr-daemon/data/org.vcrrr.Monitor1.service.in \
		> $(USER_DATA)/dbus-1/services/org.vcrrr.Monitor1.service
	sed 's|@BINDIR@|$(USER_BIN)|' crates/vcrrr-daemon/data/vcrrr-daemon.service.in \
		> $(USER_DATA)/systemd/user/vcrrr-daemon.service
	-systemctl --user daemon-reload

uninstall-user:
	-systemctl --user stop vcrrr-daemon.service
	rm -f $(USER_BIN)/vcrrr-daemon \
		$(USER_DATA)/dbus-1/services/org.vcrrr.Monitor1.service \
		$(USER_DATA)/systemd/user/vcrrr-daemon.service
	-systemctl --user daemon-reload
