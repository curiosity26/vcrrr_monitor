//! Safe wrapper around /dev/vcrrr_monitor.

use std::fs::{File, OpenOptions};
use std::io::{self, Read};
use std::os::fd::AsRawFd;
use std::path::Path;

use anyhow::{Context, Result};

use crate::uapi::{self, FrameHeader, Info, FRAME_HEADER_SIZE};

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

    /// Blocks for the next frame and reads it into `buf`, which must hold
    /// FRAME_HEADER_SIZE + max_frame_size bytes. None at EOF (capture
    /// stopped and drained, or the monitor was unplugged).
    pub fn read_frame(&self, buf: &mut [u8]) -> Result<Option<FrameHeader>> {
        let n = loop {
            match (&self.file).read(buf) {
                Ok(n) => break n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e).context("reading a frame"),
            }
        };
        if n == 0 {
            return Ok(None);
        }
        let hdr = FrameHeader::parse(&buf[..n])
            .with_context(|| format!("short frame read: {n} bytes"))?;
        anyhow::ensure!(hdr.is_valid(), "unexpected frame header {hdr:?}");
        anyhow::ensure!(
            n == FRAME_HEADER_SIZE + hdr.pixel_bytes(),
            "frame read returned {n} bytes, header says {}",
            FRAME_HEADER_SIZE + hdr.pixel_bytes()
        );
        Ok(Some(hdr))
    }
}
