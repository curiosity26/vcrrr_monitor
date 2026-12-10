// SPDX-License-Identifier: MIT OR Apache-2.0
//! Rust library for `vcrrr_monitor`, a virtual monitor for Linux that can
//! be recorded.
//!
//! The kernel module adds a real display to the desktop and captures what
//! the compositor shows on it at 30 fps. This crate is how programs use it,
//! at three levels:
//!
//! - **[`client`]** — talk to the `vcrrr-daemon` D-Bus service: plug the
//!   monitor in, set its resolution, record to a video file. The simplest
//!   way, and it does not need access to the device node.
//! - **[`record`] / [`encode`]** — record in-process: the same recorder the
//!   service runs (live H.264 through `ffmpeg`).
//! - **[`Device`] / [`RingReader`]** — the device itself: plug in, start
//!   capturing, and read raw XRGB8888 frames zero-copy from the kernel's
//!   ring. [`uapi`] has the raw kernel ABI.
//!
//! [`audio`] captures system or per-application sound from PipeWire, which
//! the recorder muxes into the video. [`mirror`] (GNOME only) mirrors the
//! main display onto the monitor.
//!
//! Reading frames directly:
//!
//! ```no_run
//! use vcrrr::{Device, RingReader};
//!
//! let control = Device::open(true)?;   // read/write: needed to control it
//! control.connect()?;                  // the monitor appears on the desktop
//! while control.info()?.width == 0 {   // until the compositor shows it
//!     std::thread::sleep(std::time::Duration::from_millis(50));
//! }
//! let reader = Device::open(false)?;   // opened before START
//! control.start()?;
//! let mut frames = RingReader::new(reader)?;
//! if let Some(frame) = frames.next_frame()? {
//!     println!("{}x{}, {} bytes", frame.header.width, frame.header.height, frame.pixels.len());
//! }
//! control.stop()?;
//! // dropping `control` unplugs the monitor
//! # Ok::<(), vcrrr::Error>(())
//! ```
//!
//! Features: `client` (default) enables [`client`] and [`mirror`] (zbus on
//! tokio). Without it the crate has no async dependencies.

pub mod audio;
pub mod device;
pub mod encode;
pub mod error;
pub mod record;
pub mod uapi;

#[cfg(feature = "client")]
pub mod client;
#[cfg(feature = "client")]
pub mod mirror;

pub use device::{validate_resolution, Device, Frame, RingReader};
pub use error::{Error, Result};
pub use nix::errno::Errno;
