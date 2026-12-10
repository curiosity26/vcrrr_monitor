// SPDX-License-Identifier: MIT OR Apache-2.0
//! Safe access to `/dev/vcrrr_monitor`.

use std::ffi::c_void;
use std::fs::{File, OpenOptions};
use std::num::NonZeroUsize;
use std::os::fd::AsRawFd;
use std::path::Path;
use std::ptr::NonNull;

use nix::errno::Errno;
use nix::sys::mman::{self, MapFlags, ProtFlags};

use crate::error::{Error, Result};
use crate::uapi::{self, FrameHeader, FrameRef, Info, RingInfo, DEVICE_PATH};

/// Checks a resolution against the monitor's limits (`0 x 0` means "the
/// standard modes" and is accepted). The kernel enforces the same limits.
pub fn validate_resolution(width: u32, height: u32) -> Result<()> {
    if width == 0 && height == 0 {
        return Ok(());
    }
    let ok = (320..=7680).contains(&width)
        && (240..=4320).contains(&height)
        && u64::from(width) * u64::from(height) <= 3840 * 2160;
    if ok {
        Ok(())
    } else {
        Err(Error::InvalidResolution { width, height })
    }
}

fn check(op: &'static str, r: nix::Result<i32>) -> Result<()> {
    r.map(|_| ()).map_err(|errno| Error::Device { op, errno })
}

/// An open `/dev/vcrrr_monitor`.
///
/// The monitor is plugged in by [`connect`](Self::connect) and stays
/// plugged in while this `Device` (the open file that connected) lives:
/// dropping it unplugs the monitor, even if the process crashes.
pub struct Device {
    file: File,
}

impl Device {
    /// Opens `/dev/vcrrr_monitor`. `control` opens it for writing, which
    /// every operation but [`info`](Self::info) and frame reading needs.
    pub fn open(control: bool) -> Result<Self> {
        Self::open_path(DEVICE_PATH, control)
    }

    /// Like [`open`](Self::open), for another node path.
    pub fn open_path(path: impl AsRef<Path>, control: bool) -> Result<Self> {
        let path = path.as_ref();
        let file = OpenOptions::new()
            .read(true)
            .write(control)
            .open(path)
            .map_err(|source| Error::Open { path: path.to_path_buf(), source })?;
        Ok(Self { file })
    }

    /// Current state: what the monitor shows, whether it is plugged in and
    /// capturing, frame counters.
    pub fn info(&self) -> Result<Info> {
        let mut info = Info::default();
        // SAFETY: GET_INFO writes exactly one struct vcrrr_info, which Info
        // mirrors (size asserted in uapi.rs).
        check("VCMIRROR_IOC_GET_INFO", unsafe { uapi::get_info(self.file.as_raw_fd(), &mut info) })?;
        Ok(info)
    }

    /// Plugs the monitor in; this open file owns the connection.
    pub fn connect(&self) -> Result<()> {
        // SAFETY: argument-less ioctl on our own fd.
        check("VCMIRROR_IOC_CONNECT", unsafe { uapi::connect(self.file.as_raw_fd()) })
    }

    /// Unplugs the monitor (owner only); stops any capture.
    pub fn disconnect(&self) -> Result<()> {
        // SAFETY: as above.
        check("VCMIRROR_IOC_DISCONNECT", unsafe { uapi::disconnect(self.file.as_raw_fd()) })
    }

    /// Starts capturing at 30 fps (the monitor must be plugged in).
    pub fn start(&self) -> Result<()> {
        // SAFETY: as above.
        check("VCMIRROR_IOC_START", unsafe { uapi::start(self.file.as_raw_fd()) })
    }

    /// Stops capturing; frames already captured stay readable.
    pub fn stop(&self) -> Result<()> {
        // SAFETY: as above.
        check("VCMIRROR_IOC_STOP", unsafe { uapi::stop(self.file.as_raw_fd()) })
    }

    pub fn pause(&self) -> Result<()> {
        // SAFETY: as above.
        check("VCMIRROR_IOC_PAUSE", unsafe { uapi::pause(self.file.as_raw_fd()) })
    }

    pub fn resume(&self) -> Result<()> {
        // SAFETY: as above.
        check("VCMIRROR_IOC_RESUME", unsafe { uapi::resume(self.file.as_raw_fd()) })
    }

    /// Makes width x height the monitor's preferred mode (`0, 0`: the
    /// standard modes only). Before [`connect`](Self::connect) it applies at
    /// plug-in.
    pub fn set_mode(&self, width: u32, height: u32) -> Result<()> {
        validate_resolution(width, height)?;
        let m = uapi::Mode { width, height };
        // SAFETY: SET_MODE reads one struct vcrrr_mode (size asserted).
        check("VCMIRROR_IOC_SET_MODE", unsafe { uapi::set_mode(self.file.as_raw_fd(), &m) })
    }

    /// How to map the ring; `None` before the first START allocated it.
    pub fn ring_info(&self) -> Result<Option<RingInfo>> {
        let mut ri = RingInfo::default();
        // SAFETY: RING_INFO writes one struct vcrrr_ring_info (size asserted).
        match unsafe { uapi::ring_info(self.file.as_raw_fd(), &mut ri) } {
            Ok(_) => Ok(Some(ri)),
            Err(Errno::ENODATA) => Ok(None),
            Err(errno) => Err(Error::Device { op: "VCMIRROR_IOC_RING_INFO", errno }),
        }
    }

    /// Blocks for this file's next frame and pins its ring slot, releasing
    /// the previous one. `None` at end of stream.
    fn acquire_frame(&self) -> Result<Option<FrameRef>> {
        let mut r = FrameRef::default();
        loop {
            // SAFETY: ACQUIRE_FRAME writes one struct vcrrr_frame_ref.
            match unsafe { uapi::acquire_frame(self.file.as_raw_fd(), &mut r) } {
                Ok(_) => break,
                Err(Errno::EINTR) => continue,
                Err(Errno::ENODATA) => return Ok(None),
                Err(errno) => return Err(Error::Device { op: "VCMIRROR_IOC_ACQUIRE_FRAME", errno }),
            }
        }
        if !r.hdr.is_valid() {
            return Err(Error::Protocol(format!("frame header {:?}", r.hdr)));
        }
        Ok(Some(r))
    }

    fn release_frame(&self) -> Result<()> {
        // SAFETY: argument-less ioctl on our own fd.
        check("VCMIRROR_IOC_RELEASE_FRAME", unsafe { uapi::release_frame(self.file.as_raw_fd()) })
    }
}

/// A read-only mapping of the kernel's frame ring.
struct RingMap {
    ptr: NonNull<c_void>,
    len: usize,
}

// The mapping is plain read-only memory owned by this value.
unsafe impl Send for RingMap {}

impl RingMap {
    fn new(dev: &Device) -> Result<Self> {
        let ri = dev
            .ring_info()?
            .ok_or_else(|| Error::Other("no ring to map: capture was never started".into()))?;
        let len = usize::try_from(ri.map_size).map_err(|_| Error::Protocol("ring size".into()))?;
        let nz = NonZeroUsize::new(len).ok_or_else(|| Error::Protocol("empty ring".into()))?;
        // SAFETY: a fresh shared read-only mapping of our own fd; nothing
        // else in this process aliases it, and it is unmapped in Drop.
        let ptr = unsafe { mman::mmap(None, nz, ProtFlags::PROT_READ, MapFlags::MAP_SHARED, &dev.file, 0) }
            .map_err(|errno| Error::Device { op: "mmap of the ring", errno })?;
        Ok(Self { ptr, len })
    }

    /// The pixels of an acquired frame.
    fn pixels(&self, r: &FrameRef) -> Result<&[u8]> {
        let off = usize::try_from(r.offset).map_err(|_| Error::Protocol("frame offset".into()))?;
        let len = r.hdr.pixel_bytes();
        if !off.checked_add(len).is_some_and(|end| end <= self.len) {
            return Err(Error::Protocol(format!(
                "frame at {off}+{len} outside the {}-byte ring mapping",
                self.len
            )));
        }
        // SAFETY: in bounds (checked above) of a live mapping. The caller
        // holds the frame acquired (its slot pinned), so the kernel does
        // not write these bytes while they are borrowed.
        Ok(unsafe { std::slice::from_raw_parts(self.ptr.as_ptr().cast::<u8>().add(off), len) })
    }
}

impl Drop for RingMap {
    fn drop(&mut self) {
        // SAFETY: ptr/len are exactly what mmap returned.
        let _ = unsafe { mman::munmap(self.ptr, self.len) };
    }
}

/// One captured frame, read in place from the kernel's ring.
pub struct Frame<'a> {
    pub header: FrameHeader,
    /// `header.stride * header.height` bytes of XRGB8888 (B, G, R, X).
    pub pixels: &'a [u8],
}

/// Zero-copy frame reader: maps the ring and hands out frames without
/// copying them. Each frame borrows the reader, so it cannot outlive the
/// next call (which is when the kernel may reuse its slot).
///
/// Create it after START (which allocates the ring) from a `Device` opened
/// before START, so it starts at that recording's first frame.
pub struct RingReader {
    dev: Device,
    map: RingMap,
}

impl RingReader {
    pub fn new(dev: Device) -> Result<Self> {
        let map = RingMap::new(&dev)?;
        Ok(Self { dev, map })
    }

    /// Blocks for the next frame. `None` once capture has stopped and
    /// every captured frame was read (or the monitor was unplugged).
    pub fn next_frame(&mut self) -> Result<Option<Frame<'_>>> {
        let Some(r) = self.dev.acquire_frame()? else { return Ok(None) };
        let pixels = self.map.pixels(&r)?;
        Ok(Some(Frame { header: r.hdr, pixels }))
    }

    /// Releases the current frame early, so the capture can reuse its slot
    /// (the next [`next_frame`](Self::next_frame) does this anyway).
    pub fn release(&mut self) -> Result<()> {
        self.dev.release_frame()
    }

    pub fn device(&self) -> &Device {
        &self.dev
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolution_limits() {
        assert!(validate_resolution(0, 0).is_ok());
        assert!(validate_resolution(1366, 768).is_ok());
        assert!(validate_resolution(3840, 2160).is_ok());
        assert!(matches!(validate_resolution(3840, 2161), Err(Error::InvalidResolution { .. })));
        assert!(validate_resolution(100, 100).is_err());
        assert!(validate_resolution(1920, 0).is_err());
    }
}
