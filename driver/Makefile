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

# Convenience: build and load
load: all
	sudo insmod vcrrr_monitor.ko

unload:
	sudo rmmod vcrrr_monitor 2>/dev/null || true

reload: unload load