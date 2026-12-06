# VCMonitor

Virtual monitor driver + capture pipeline for Linux.

A kernel module that creates a virtual 4K@30fps display, captures framebuffer data
at 30fps into a ring buffer, and exposes it via a character device. A userspace
daemon reads frames and writes them to disk for later H.264 encoding.

## Quick Start

```bash
# Build the kernel module
cd driver && make

# Load it
sudo insmod vcrrr_monitor.ko

# Check it appeared
ls /sys/class/drm/   # should show card2 (or similar) with our connector

# Build the daemon
cd daemon && cargo build --release

# Record
sudo ./target/release/vcrrr-daemon record -o ~/capture_test/

# Encode
sudo ./target/release/vcrrr-daemon encode -i ~/capture_test/ -o output.mp4
```

## Project Structure

```
driver/          Kernel module (C) — DRM virtual display + capture char device
daemon/          Userspace daemon (Rust) — reads frames, writes to disk, encodes
plans/           Architecture and API documentation
tools/           Helper scripts and test programs
```

## Requirements

- Linux kernel 6.x+ with DRM/KMS support
- Kernel headers matching running kernel
- Rust toolchain (for daemon)
- ffmpeg + libx264 (for encoding)

## Status

🚧 In progress — see `plans/ARCHITECTURE.md` for the full plan.