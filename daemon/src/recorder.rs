//! One recording: a thread that reads frames from the device and feeds the
//! encoder, keeping the output's timing real-time when frames are dropped.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::Instant;

use anyhow::{Context, Result};

use crate::device::Device;
use crate::encoder::{segment_path, EncodeOptions, Encoder, SharedPaths};
use crate::uapi::{FrameHeader, FRAME_DISCONT, FRAME_HEADER_SIZE};

/// A gap longer than this (10 s at 30 fps) is not padded with repeats: the
/// timeline restarts instead.
pub const MAX_REPEAT: u64 = 300;

/// Places frames on the capture tick grid (see VCMIRROR_FRAME_DISCONT in
/// the kernel header) and says how many times to repeat the previous frame
/// before each one, so the output has one frame per tick. Gaps come from
/// frames the ring overwrote before we read them (we, or ffmpeg, were slow)
/// and from ticks the kernel skipped (its copy was still running): both
/// show as timestamps more than one period apart. A DISCONT frame (after
/// START or RESUME) restarts the grid: paused time is not filled.
pub struct Timeline {
    period_ns: u64,
    base_ts: u64,
    base_index: u64,
    last_index: Option<u64>,
}

impl Timeline {
    pub fn new(fps: u32) -> Self {
        Self { period_ns: 1_000_000_000 / u64::from(fps.max(1)), base_ts: 0, base_index: 0, last_index: None }
    }

    /// Repeats of the previous frame needed before this one.
    pub fn place(&mut self, timestamp_ns: u64, flags: u32) -> u64 {
        let next = self.last_index.map_or(0, |l| l + 1);
        let restart = |t: &mut Self| {
            t.base_ts = timestamp_ns;
            t.base_index = next;
            t.last_index = Some(next);
            0
        };
        if self.last_index.is_none() || flags & FRAME_DISCONT != 0 || timestamp_ns < self.base_ts {
            return restart(self);
        }
        let ticks = (timestamp_ns - self.base_ts + self.period_ns / 2) / self.period_ns;
        let index = (self.base_index + ticks).max(next);
        let repeats = index - next;
        if repeats > MAX_REPEAT {
            log::warn!("{repeats}-frame gap: restarting the timeline instead of filling it");
            return restart(self);
        }
        self.last_index = Some(index);
        repeats
    }
}

/// A sampled pixel whose B, G and R are all at most this counts as black.
const BLACK_MAX: u8 = 8;

/// True if every pixel of a 64x36 sample grid is black. Compositors fill a
/// freshly plugged-in monitor with exact black until their first real frame.
pub fn is_black(pixels: &[u8], width: u32, height: u32, stride: u32) -> bool {
    let (w, h, stride) = (width as usize, height as usize, stride as usize);
    if w == 0 || h == 0 {
        return true;
    }
    (0..36).all(|sy| {
        let y = sy * h / 36;
        (0..64).all(|sx| {
            let o = y * stride + (sx * w / 64) * 4;
            // XRGB8888 little-endian: B, G, R, X.
            pixels.get(o..o + 3).is_none_or(|p| p.iter().all(|&c| c <= BLACK_MAX))
        })
    })
}

#[derive(Default)]
pub struct Stats {
    /// Frames written to the output, repeats included.
    pub frames_written: AtomicU64,
    /// Of those, repeats standing in for frames we missed.
    pub frames_repeated: AtomicU64,
    /// Leading black frames dropped while waiting for content.
    pub frames_skipped: AtomicU64,
    /// Still dropping leading black frames (nothing written yet).
    pub waiting_for_content: AtomicBool,
}

pub struct Summary {
    pub files: Vec<PathBuf>,
    pub frames_written: u64,
    pub frames_repeated: u64,
}

pub struct Recording {
    thread: Option<JoinHandle<Result<()>>>,
    pub stats: Arc<Stats>,
    pub files: SharedPaths,
    pub base_path: PathBuf,
}

impl Recording {
    /// Starts the reader thread on `reader`. Open `reader` before the START
    /// ioctl (so it starts at the recording's first frame) but call this
    /// only after START succeeded: before START, read() reports EOF and the
    /// thread would end at once.
    ///
    /// With `wait_for_content_until`, leading all-black frames are dropped
    /// until the first frame with content or that deadline, whichever comes
    /// first: the recording then starts there.
    pub fn spawn(
        reader: Device,
        opts: EncodeOptions,
        fps: u32,
        max_frame: u32,
        base_path: PathBuf,
        wait_for_content_until: Option<Instant>,
    ) -> Result<Self> {
        let stats = Arc::new(Stats::default());
        stats.waiting_for_content.store(wait_for_content_until.is_some(), Ordering::Relaxed);
        let files: SharedPaths = Default::default();
        let (st, fl, bp) = (stats.clone(), files.clone(), base_path.clone());
        let thread = std::thread::Builder::new()
            .name("vcrrr-recorder".into())
            .spawn(move || run(reader, opts, fps, max_frame as usize, &bp, &st, &fl, wait_for_content_until))
            .context("starting recorder thread")?;
        Ok(Self { thread: Some(thread), stats, files, base_path })
    }

    /// True if the thread has ended on its own (an error, e.g. ffmpeg died,
    /// or EOF) rather than being stopped.
    pub fn is_finished(&self) -> bool {
        self.thread.as_ref().is_none_or(|t| t.is_finished())
    }

    /// Waits for the thread, which ends once the device reports EOF (after
    /// STOP, or when the monitor is unplugged). What was written is in the
    /// summary even when the thread failed.
    pub fn join(mut self) -> (Summary, Option<anyhow::Error>) {
        let result = self
            .thread
            .take()
            .map(|t| t.join().unwrap_or_else(|_| Err(anyhow::anyhow!("recorder thread panicked"))))
            .unwrap_or(Ok(()));
        let summary = Summary {
            files: self.files.lock().unwrap().clone(),
            frames_written: self.stats.frames_written.load(Ordering::Relaxed),
            frames_repeated: self.stats.frames_repeated.load(Ordering::Relaxed),
        };
        (summary, result.err())
    }
}

#[allow(clippy::too_many_arguments)]
fn run(
    dev: Device,
    opts: EncodeOptions,
    fps: u32,
    max_frame: usize,
    base: &Path,
    stats: &Stats,
    files: &SharedPaths,
    mut wait_until: Option<Instant>,
) -> Result<()> {
    let mut cur = vec![0u8; FRAME_HEADER_SIZE + max_frame];
    let mut prev = vec![0u8; FRAME_HEADER_SIZE + max_frame];
    let mut prev_hdr: Option<FrameHeader> = None;
    let mut enc: Option<Encoder> = None;
    let mut timeline = Timeline::new(fps);

    let result = (|| -> Result<()> {
        while let Some(hdr) = dev.read_frame(&mut cur)? {
            let px = FRAME_HEADER_SIZE..FRAME_HEADER_SIZE + hdr.pixel_bytes();

            if let Some(deadline) = wait_until {
                if Instant::now() < deadline && is_black(&cur[px.clone()], hdr.width, hdr.height, hdr.stride) {
                    stats.frames_skipped.fetch_add(1, Ordering::Relaxed);
                    continue;
                }
                let skipped = stats.frames_skipped.load(Ordering::Relaxed);
                if Instant::now() >= deadline {
                    log::warn!("monitor still black at the content deadline: recording anyway");
                }
                log::info!("recording starts after {skipped} black frame(s)");
                wait_until = None;
                stats.waiting_for_content.store(false, Ordering::Relaxed);
            }

            // Resolution changed (or first frame): new output file.
            if enc.as_ref().is_none_or(|e| e.width != hdr.width || e.height != hdr.height) {
                if let Some(e) = enc.take() {
                    e.finish()?;
                }
                let index = files.lock().unwrap().len();
                let path = segment_path(base, index);
                enc = Some(Encoder::spawn(&opts, hdr.width, hdr.height, fps, path.clone())?);
                files.lock().unwrap().push(path);
                prev_hdr = None;
                timeline = Timeline::new(fps);
            }
            let e = enc.as_mut().expect("encoder exists");

            let n = timeline.place(hdr.timestamp_ns, hdr.flags);
            if let Some(p) = prev_hdr {
                if n > 0 {
                    log::debug!("{n} tick(s) missed before frame {}, repeating frame {}", hdr.seq, p.seq);
                }
                for _ in 0..n {
                    e.write_frame(&prev[FRAME_HEADER_SIZE..FRAME_HEADER_SIZE + p.pixel_bytes()])?;
                }
                stats.frames_written.fetch_add(n, Ordering::Relaxed);
                stats.frames_repeated.fetch_add(n, Ordering::Relaxed);
            }
            e.write_frame(&cur[px])?;
            stats.frames_written.fetch_add(1, Ordering::Relaxed);

            prev_hdr = Some(hdr);
            std::mem::swap(&mut cur, &mut prev);
        }
        Ok(())
    })();

    // Finalize whatever was written, even after an error.
    let finished = enc.map(Encoder::finish).transpose();
    result?;
    finished?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const P: u64 = 33_333_333; // 30 fps

    fn frame(w: u32, h: u32, fill: [u8; 4]) -> Vec<u8> {
        fill.iter().copied().cycle().take((w * h * 4) as usize).collect()
    }

    #[test]
    fn black_detection() {
        let (w, h) = (640, 360);
        assert!(is_black(&frame(w, h, [0, 0, 0, 0]), w, h, w * 4));
        // X byte is ignored; near-black still counts as black.
        assert!(is_black(&frame(w, h, [3, 5, 8, 0xff]), w, h, w * 4));
        assert!(!is_black(&frame(w, h, [0, 0, 40, 0]), w, h, w * 4));
        // One bright region (where a sample lands) is content.
        let mut f = frame(w, h, [0, 0, 0, 0]);
        let o = (180 * w as usize + 320) * 4;
        f[o..o + 3].copy_from_slice(&[200, 200, 200]);
        assert!(!is_black(&f, w, h, w * 4));
    }

    #[test]
    fn consecutive_ticks_need_no_repeats() {
        let mut t = Timeline::new(30);
        assert_eq!(t.place(1_000, FRAME_DISCONT), 0);
        for k in 1..100 {
            assert_eq!(t.place(1_000 + k * P, 0), 0);
        }
    }

    #[test]
    fn gaps_are_filled_with_repeats() {
        let mut t = Timeline::new(30);
        t.place(0, FRAME_DISCONT);
        t.place(P, 0);
        // Ticks 2..=4 missing (overwritten, or skipped by the kernel).
        assert_eq!(t.place(5 * P, 0), 3);
        assert_eq!(t.place(6 * P, 0), 0);
    }

    #[test]
    fn discont_restarts_without_filling_the_pause() {
        let mut t = Timeline::new(30);
        t.place(0, FRAME_DISCONT);
        t.place(P, 0);
        // Resumed 10 minutes later: no repeats, new grid from here.
        let resume = 600_000_000_000 + 12_345;
        assert_eq!(t.place(resume, FRAME_DISCONT), 0);
        assert_eq!(t.place(resume + P, 0), 0);
        assert_eq!(t.place(resume + 3 * P, 0), 1);
    }

    #[test]
    fn huge_gap_restarts_and_never_goes_backwards() {
        let mut t = Timeline::new(30);
        t.place(0, FRAME_DISCONT);
        assert_eq!(t.place((MAX_REPEAT + 10) * P, 0), 0);
        assert_eq!(t.place((MAX_REPEAT + 11) * P, 0), 0);
        // A timestamp before the grid base restarts rather than underflow.
        assert_eq!(t.place(5, 0), 0);
        // Same tick twice: placed after the last one, not before it.
        let mut u = Timeline::new(30);
        u.place(0, FRAME_DISCONT);
        assert_eq!(u.place(0, 0), 0);
        assert_eq!(u.place(2 * P, 0), 0);
    }
}
