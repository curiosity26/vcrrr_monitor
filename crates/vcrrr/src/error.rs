// SPDX-License-Identifier: MIT OR Apache-2.0
//! The library's error type.

use std::path::PathBuf;

use nix::errno::Errno;

/// Everything this library can fail with.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
    /// The device node could not be opened (missing module, or no access:
    /// see the udev rule).
    #[error("opening {path}: {source}")]
    Open {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    /// A device operation (ioctl, mmap) failed. `errno` carries the
    /// meaning documented in plans/API.md, e.g. `ENOTCONN` (monitor not
    /// plugged in), `EBUSY` (already capturing / another owner).
    #[error("{op}: {errno}")]
    Device { op: &'static str, errno: Errno },

    /// The device returned something this library does not understand.
    #[error("unexpected data from the device: {0}")]
    Protocol(String),

    /// A resolution outside what the monitor supports.
    #[error(
        "unsupported resolution {width}x{height}: width 320-7680, height 240-4320, \
         at most 3840x2160 pixels"
    )]
    InvalidResolution { width: u32, height: u32 },

    /// ffmpeg could not be started, or failed while encoding.
    #[error("ffmpeg: {0}")]
    Encoder(String),

    /// Audio capture (PipeWire) could not be started or read.
    #[error("audio: {0}")]
    Audio(String),

    #[error(transparent)]
    Io(#[from] std::io::Error),

    #[cfg(feature = "client")]
    #[error(transparent)]
    DBus(#[from] zbus::Error),

    #[cfg(feature = "client")]
    #[error(transparent)]
    Fdo(#[from] zbus::fdo::Error),

    /// Anything else, e.g. no display to mirror.
    #[error("{0}")]
    Other(String),
}

impl Error {
    /// The OS error behind this error, if there is one.
    pub fn errno(&self) -> Option<Errno> {
        match self {
            Error::Device { errno, .. } => Some(*errno),
            Error::Open { source, .. } | Error::Io(source) => source.raw_os_error().map(Errno::from_raw),
            _ => None,
        }
    }
}

pub type Result<T, E = Error> = std::result::Result<T, E>;
