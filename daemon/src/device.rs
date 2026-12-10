//! Safe wrapper around /dev/vcrrr_monitor.

use std::fs::{File, OpenOptions};
use std::ffi::c_void;
use std::num::NonZeroUsize;
use std::os::fd::AsRawFd;
use std::path::Path;
use std::ptr::NonNull;

use anyhow::{Context, Result};
use nix::errno::Errno;
use nix::sys::mman::{self, MapFlags, ProtFlags};

use crate::uapi::{self, FrameRef, Info, RingInfo};

pub struct Device {
    file: File,
}

impl Device {
    /// Opens the node; `control` opens it read/write (needed for every ioctl
    /// but GET_INFO). The connection belongs to the open file that issued
    /// CONNECT and ends when it is closed.
    pub fn open(path: &Path, control: bool) -> Result<Self> {
        let file = OpenOptions::new()
            .read(true)
            .write(control)
            .open(path)
            .with_context(|| format!("opening {}", path.display()))?;
        Ok(Self { file })
    }

    pub fn info(&self) -> Result<Info> {
        let mut info = Info::default();
        // SAFETY: GET_INFO writes exactly one struct vcrrr_info, which Info
        // mirrors (size asserted in uapi.rs).
        unsafe { uapi::get_info(self.file.as_raw_fd(), &mut info) }
            .context("VCMIRROR_IOC_GET_INFO")?;
        Ok(info)
    }

    fn simple(&self, f: unsafe fn(i32) -> nix::Result<i32>, what: &str) -> Result<()> {
        // SAFETY: argument-less ioctls on our own fd.
        unsafe { f(self.file.as_raw_fd()) }.with_context(|| what.to_string())?;
        Ok(())
    }

    pub fn connect(&self) -> Result<()> {
        self.simple(uapi::connect, "VCMIRROR_IOC_CONNECT")
    }
    pub fn disconnect(&self) -> Result<()> {
        self.simple(uapi::disconnect, "VCMIRROR_IOC_DISCONNECT")
    }
    pub fn start(&self) -> Result<()> {
        self.simple(uapi::start, "VCMIRROR_IOC_START")
    }
    pub fn stop(&self) -> Result<()> {
        self.simple(uapi::stop, "VCMIRROR_IOC_STOP")
    }
    pub fn pause(&self) -> Result<()> {
        self.simple(uapi::pause, "VCMIRROR_IOC_PAUSE")
    }
    pub fn resume(&self) -> Result<()> {
        self.simple(uapi::resume, "VCMIRROR_IOC_RESUME")
    }

    /// Makes width x height the monitor's preferred mode (0 x 0: the
    /// standard modes only). Before CONNECT it applies at plug-in.
    pub fn set_mode(&self, width: u32, height: u32) -> Result<()> {
        let m = uapi::Mode { width, height };
        // SAFETY: SET_MODE reads one struct vcrrr_mode (size asserted).
        unsafe { uapi::set_mode(self.file.as_raw_fd(), &m) }
            .with_context(|| format!("VCMIRROR_IOC_SET_MODE {width}x{height}"))?;
        Ok(())
    }

    /// How to map the ring; None before the first START allocated it.
    pub fn ring_info(&self) -> Result<Option<RingInfo>> {
        let mut ri = RingInfo::default();
        // SAFETY: RING_INFO writes one struct vcrrr_ring_info (size asserted).
        match unsafe { uapi::ring_info(self.file.as_raw_fd(), &mut ri) } {
            Ok(_) => Ok(Some(ri)),
            Err(Errno::ENODATA) => Ok(None),
            Err(e) => Err(e).context("VCMIRROR_IOC_RING_INFO"),
        }
    }

    /// Blocks for this reader's next frame and pins its ring slot (releasing
    /// the previous one). None at end of stream (capture stopped and
    /// drained, or the monitor unplugged).
    pub fn acquire_frame(&self) -> Result<Option<FrameRef>> {
        let mut r = FrameRef::default();
        loop {
            // SAFETY: ACQUIRE_FRAME writes one struct vcrrr_frame_ref.
            match unsafe { uapi::acquire_frame(self.file.as_raw_fd(), &mut r) } {
                Ok(_) => break,
                Err(Errno::EINTR) => continue,
                Err(Errno::ENODATA) => return Ok(None),
                Err(e) => return Err(e).context("VCMIRROR_IOC_ACQUIRE_FRAME"),
            }
        }
        anyhow::ensure!(r.hdr.is_valid(), "unexpected frame header {:?}", r.hdr);
        Ok(Some(r))
    }

    /// Maps the ring read-only. Call after START (which allocates it).
    pub fn map_ring(&self) -> Result<RingMap> {
        let ri = self.ring_info()?.context("no ring to map: capture never started")?;
        let len = usize::try_from(ri.map_size).context("ring size")?;
        let nz = NonZeroUsize::new(len).context("empty ring")?;
        // SAFETY: a fresh shared read-only mapping of our own fd; nothing
        // else in this process aliases it, and it is unmapped in Drop.
        let ptr = unsafe { mman::mmap(None, nz, ProtFlags::PROT_READ, MapFlags::MAP_SHARED, &self.file, 0) }
            .context("mmap of the ring")?;
        Ok(RingMap { ptr, len })
    }
}

/// A read-only mapping of the kernel's frame ring.
pub struct RingMap {
    ptr: NonNull<c_void>,
    len: usize,
}

// The mapping is plain read-only memory owned by this value.
unsafe impl Send for RingMap {}

impl RingMap {
    /// The pixels of an acquired frame. Valid while the frame stays
    /// acquired: the kernel does not write a pinned slot.
    pub fn pixels(&self, r: &FrameRef) -> Result<&[u8]> {
        let off = usize::try_from(r.offset).context("frame offset")?;
        let len = r.hdr.pixel_bytes();
        anyhow::ensure!(
            off.checked_add(len).is_some_and(|end| end <= self.len),
            "frame at {off}+{len} outside the {}-byte ring mapping",
            self.len
        );
        // SAFETY: in bounds (checked above) of a live mapping; the slot is
        // pinned by our ACQUIRE_FRAME, so nothing writes it while borrowed.
        Ok(unsafe { std::slice::from_raw_parts(self.ptr.as_ptr().cast::<u8>().add(off), len) })
    }
}

impl Drop for RingMap {
    fn drop(&mut self) {
        // SAFETY: ptr/len are exactly what mmap returned.
        let _ = unsafe { mman::munmap(self.ptr, self.len) };
    }
}
