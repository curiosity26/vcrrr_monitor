// SPDX-License-Identifier: MIT OR Apache-2.0
//! Plugs the virtual monitor in, captures one frame and saves it as a PPM
//! image, using the device directly (no daemon).
//!
//!     cargo run -p vcrrr --example grab_frame -- /tmp/frame.ppm
//!
//! Needs the module loaded and access to /dev/vcrrr_monitor (the udev rule
//! gives it to the desktop user), inside a running desktop session.

use std::io::Write;
use std::time::{Duration, Instant};

use vcrrr::{Device, RingReader};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let out = std::env::args().nth(1).unwrap_or_else(|| "frame.ppm".into());

    let control = Device::open(true)?;
    control.connect()?;

    // The compositor needs a moment to put something on the new monitor.
    let deadline = Instant::now() + Duration::from_secs(10);
    while control.info()?.width == 0 {
        if Instant::now() > deadline {
            return Err("the compositor never showed anything on the monitor".into());
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    // Let it draw its first real frame (it shows black for a moment).
    std::thread::sleep(Duration::from_secs(2));

    let reader = Device::open(false)?; // opened before START
    control.start()?;
    let mut frames = RingReader::new(reader)?;
    let frame = frames.next_frame()?.ok_or("capture ended before a frame arrived")?;
    let (w, h, stride) = (frame.header.width as usize, frame.header.height as usize, frame.header.stride as usize);

    // XRGB8888 is B, G, R, X in memory; PPM wants R, G, B.
    let mut ppm = Vec::with_capacity(w * h * 3 + 32);
    write!(ppm, "P6\n{w} {h}\n255\n")?;
    for row in frame.pixels.chunks_exact(stride).take(h) {
        for px in row[..w * 4].as_chunks::<4>().0 {
            ppm.extend_from_slice(&[px[2], px[1], px[0]]);
        }
    }
    std::fs::write(&out, ppm)?;
    println!("saved {w}x{h} frame #{} to {out}", frame.header.seq);

    control.stop()?;
    // Dropping `control` unplugs the monitor.
    Ok(())
}
