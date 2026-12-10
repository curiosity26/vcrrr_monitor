// SPDX-License-Identifier: MIT OR Apache-2.0
//! The kernel ABI: a mirror of `driver/vcrrr_ioctl.h` (structs, constants,
//! raw ioctls). Keep in step with the kernel header: the size assertions
//! below catch layout drift at compile time. Most programs want
//! [`Device`](crate::Device) instead of the raw ioctls.

use std::mem::size_of;

pub const DEVICE_PATH: &str = "/dev/vcrrr_monitor";

/// Capture rate (VCMIRROR_FPS).
pub const FPS: u32 = 30;

pub const FRAME_MAGIC: u32 = 0x5643_4D52;
pub const FRAME_HEADER_SIZE: usize = 40;
/// First frame after START or RESUME: the tick grid restarts here.
pub const FRAME_DISCONT: u32 = 1 << 0;
/// DRM_FORMAT_XRGB8888 ('XR24'): bytes B, G, R, X in memory (ffmpeg "bgr0").
pub const DRM_FORMAT_XRGB8888: u32 = 0x3432_5258;

/// struct vcrrr_info, returned by VCMIRROR_IOC_GET_INFO.
#[repr(C)]
#[derive(Debug, Default, Clone, Copy)]
pub struct Info {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub pixel_format: u32,
    pub ring_slots: u32,
    pub frame_size: u32,
    pub capturing: u32,
    pub connected: u32,
    pub frames_captured: u64,
    pub dropped_frames: u32,
    pub max_frame_size: u32,
}

const _: () = assert!(size_of::<Info>() == 48);

/// struct vcrrr_frame_header, the start of every frame read().
#[repr(C)]
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct FrameHeader {
    pub magic: u32,
    pub width: u32,
    pub height: u32,
    pub stride: u32,
    pub seq: u64,
    pub timestamp_ns: u64,
    pub pixel_format: u32,
    pub flags: u32,
}

impl FrameHeader {
    /// Parses the native-endian header at the start of `b` by the kernel's
    /// byte offsets. Test-only: it checks the #[repr(C)] layout above.
    #[cfg(test)]
    pub fn parse(b: &[u8]) -> Option<Self> {
        let b = b.get(..FRAME_HEADER_SIZE)?;
        let u32_at = |o: usize| u32::from_ne_bytes(b[o..o + 4].try_into().unwrap());
        let u64_at = |o: usize| u64::from_ne_bytes(b[o..o + 8].try_into().unwrap());
        Some(Self {
            magic: u32_at(0),
            width: u32_at(4),
            height: u32_at(8),
            stride: u32_at(12),
            seq: u64_at(16),
            timestamp_ns: u64_at(24),
            pixel_format: u32_at(32),
            flags: u32_at(36),
        })
    }

    /// Pixel bytes that follow the header.
    pub fn pixel_bytes(&self) -> usize {
        self.stride as usize * self.height as usize
    }

    /// The only layout the driver produces: packed XRGB8888 rows.
    pub fn is_valid(&self) -> bool {
        self.magic == FRAME_MAGIC
            && self.pixel_format == DRM_FORMAT_XRGB8888
            && self.width > 0
            && self.height > 0
            && self.stride as u64 == self.width as u64 * 4
    }
}

const _: () = assert!(size_of::<FrameHeader>() == FRAME_HEADER_SIZE);

/// struct vcrrr_ring_info, from VCMIRROR_IOC_RING_INFO.
#[repr(C)]
#[derive(Debug, Default, Clone, Copy)]
pub struct RingInfo {
    pub map_size: u64,
    pub slot_bytes: u64,
    pub slots: u32,
    pub reserved: u32,
}

const _: () = assert!(size_of::<RingInfo>() == 24);

/// struct vcrrr_frame_ref, from VCMIRROR_IOC_ACQUIRE_FRAME.
#[repr(C)]
#[derive(Debug, Default, Clone, Copy)]
pub struct FrameRef {
    pub hdr: FrameHeader,
    pub slot: u32,
    pub reserved: u32,
    pub offset: u64,
}

const _: () = assert!(size_of::<FrameRef>() == 56);

/// struct vcrrr_mode, the VCMIRROR_IOC_SET_MODE argument.
#[repr(C)]
#[derive(Debug, Default, Clone, Copy)]
pub struct Mode {
    pub width: u32,
    pub height: u32,
}

const _: () = assert!(size_of::<Mode>() == 8);

const IOC_MAGIC: u8 = b'V';
nix::ioctl_read!(get_info, IOC_MAGIC, 1, Info);
nix::ioctl_none!(start, IOC_MAGIC, 2);
nix::ioctl_none!(stop, IOC_MAGIC, 3);
nix::ioctl_none!(pause, IOC_MAGIC, 4);
nix::ioctl_none!(resume, IOC_MAGIC, 5);
nix::ioctl_none!(connect, IOC_MAGIC, 6);
nix::ioctl_none!(disconnect, IOC_MAGIC, 7);
nix::ioctl_read!(acquire_frame, IOC_MAGIC, 8, FrameRef);
nix::ioctl_none!(release_frame, IOC_MAGIC, 9);
nix::ioctl_read!(ring_info, IOC_MAGIC, 10, RingInfo);
nix::ioctl_write_ptr!(set_mode, IOC_MAGIC, 11, Mode);

#[cfg(test)]
mod tests {
    use super::*;

    fn header_bytes(h: &FrameHeader) -> Vec<u8> {
        let mut v = Vec::new();
        for x in [h.magic, h.width, h.height, h.stride] {
            v.extend_from_slice(&x.to_ne_bytes());
        }
        v.extend_from_slice(&h.seq.to_ne_bytes());
        v.extend_from_slice(&h.timestamp_ns.to_ne_bytes());
        v.extend_from_slice(&h.pixel_format.to_ne_bytes());
        v.extend_from_slice(&h.flags.to_ne_bytes());
        v
    }

    #[test]
    fn parses_header_round_trip() {
        let h = FrameHeader {
            magic: FRAME_MAGIC,
            width: 3840,
            height: 2160,
            stride: 3840 * 4,
            seq: 42,
            timestamp_ns: 123_456_789,
            pixel_format: DRM_FORMAT_XRGB8888,
            flags: 0,
        };
        let bytes = header_bytes(&h);
        assert_eq!(bytes.len(), FRAME_HEADER_SIZE);
        let p = FrameHeader::parse(&bytes).unwrap();
        assert_eq!(p, h);
        assert!(p.is_valid());
        assert_eq!(p.pixel_bytes(), 3840 * 2160 * 4);
    }

    #[test]
    fn rejects_short_and_odd_headers() {
        assert!(FrameHeader::parse(&[0u8; 39]).is_none());
        let bad = FrameHeader { magic: 1, ..Default::default() };
        assert!(!bad.is_valid());
        let padded = FrameHeader {
            magic: FRAME_MAGIC,
            width: 10,
            height: 10,
            stride: 48,
            pixel_format: DRM_FORMAT_XRGB8888,
            ..Default::default()
        };
        assert!(!padded.is_valid());
    }

    #[test]
    fn ioctl_numbers_match_kernel() {
        // _IOR('V', 1, 48 bytes) and _IO('V', n) on Linux asm-generic.
        let ior = (2u32 << 30) | (48 << 16) | ((IOC_MAGIC as u32) << 8) | 1;
        assert_eq!(nix::request_code_read!(IOC_MAGIC, 1, size_of::<Info>()) as u32, ior);
        assert_eq!(nix::request_code_none!(IOC_MAGIC, 6) as u32, ((IOC_MAGIC as u32) << 8) | 6);
        // ACQUIRE_FRAME _IOR('V', 8, 56 bytes), RING_INFO _IOR('V', 10, 24 bytes).
        let ior = |nr: u32, size: u32| (2u32 << 30) | (size << 16) | ((IOC_MAGIC as u32) << 8) | nr;
        assert_eq!(nix::request_code_read!(IOC_MAGIC, 8, size_of::<FrameRef>()) as u32, ior(8, 56));
        assert_eq!(nix::request_code_read!(IOC_MAGIC, 10, size_of::<RingInfo>()) as u32, ior(10, 24));
        // SET_MODE _IOW('V', 11, 8 bytes).
        let iow = (1u32 << 30) | (8 << 16) | ((IOC_MAGIC as u32) << 8) | 11;
        assert_eq!(nix::request_code_write!(IOC_MAGIC, 11, size_of::<Mode>()) as u32, iow);
    }
}
