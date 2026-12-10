# SPDX-License-Identifier: GPL-2.0-only

vcrrr_monitor-y := vcrrr_monitor_drv.o vcrrr_capture.o

obj-m += vcrrr_monitor.o

KDIR ?= /lib/modules/$(shell uname -r)/build
PWD := $(shell pwd)

all:
	make -C $(KDIR) M=$(PWD) modules

clean:
	make -C $(KDIR) M=$(PWD) clean

install:
	make -C $(KDIR) M=$(PWD) modules_install
	depmod -a

# Desktop user access to /dev/vcrrr_monitor (see udev/70-vcrrr-monitor.rules)
install-udev:
	install -m 644 ../udev/70-vcrrr-monitor.rules /etc/udev/rules.d/
	udevadm control --reload
	udevadm trigger --subsystem-match=misc --sysname-match=vcrrr_monitor

# Convenience: build and load
load: all
	sudo insmod vcrrr_monitor.ko

unload:
	sudo rmmod vcrrr_monitor 2>/dev/null || true

reload: unload load

.PHONY: all clean install install-udev load unload reload
