// SPDX-License-Identifier: MIT OR Apache-2.0
//! In-process recording: a thread that reads frames from the device and
//! feeds the encoder, keeping the output's timing real-time when frames are
//! missed. This is what `vcrrr-daemon` runs; use it directly to record
//! without the D-Bus service.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Instant;

use crate::device::{Device, RingReader};
use crate::encode::{segment_path, EncodeOptions, Encoder};
use crate::error::{Error, Result};
use crate::uapi::{FRAME_DISCONT, FPS};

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

/// Live counters of a [`Recording`].
#[derive(Debug, Default)]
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

/// What a finished [`Recording`] wrote.
#[derive(Debug, Clone, Default)]
pub struct Summary {
    /// Output files: more than one if the resolution changed mid-recording.
    pub files: Vec<PathBuf>,
    pub frames_written: u64,
    pub frames_repeated: u64,
}

/// How to record.
#[derive(Debug, Clone)]
pub struct RecordOptions {
    /// Output file; with a resolution change, later files are named
    /// `stem-2.ext`, `stem-3.ext`, ...
    pub output: PathBuf,
    pub encode: EncodeOptions,
    /// Frame rate of the capture (the device's `Info::fps`).
    pub fps: u32,
    /// Drop leading all-black frames until the first frame with content or
    /// this deadline, whichever comes first (a compositor shows black on a
    /// freshly plugged-in monitor). `None`: record from the first frame.
    pub wait_for_content_until: Option<Instant>,
}

impl RecordOptions {
    pub fn new(output: impl Into<PathBuf>) -> Self {
        Self { output: output.into(), encode: EncodeOptions::default(), fps: FPS, wait_for_content_until: None }
    }
}

type SharedPaths = Arc<Mutex<Vec<PathBuf>>>;

/// A running recording.
///
/// ```no_run
/// use vcrrr::{record::{RecordOptions, Recording}, Device};
///
/// let control = Device::open(true)?;
/// control.connect()?;                  // plug the monitor in
/// // ... wait until control.info()?.width > 0 (the compositor shows it)
/// let reader = Device::open(false)?;   // before START: starts at frame 1
/// control.start()?;
/// let rec = Recording::spawn(reader, RecordOptions::new("/tmp/clip.mp4"))?;
/// std::thread::sleep(std::time::Duration::from_secs(5));
/// control.stop()?;                     // the recorder drains and finishes
/// let (summary, error) = rec.join();
/// # Ok::<(), vcrrr::Error>(())
/// ```
pub struct Recording {
    thread: Option<JoinHandle<Result<()>>>,
    stats: Arc<Stats>,
    files: SharedPaths,
    output: PathBuf,
}

impl Recording {
    /// Maps the ring and starts the recorder thread on `reader`. Open
    /// `reader` before START (so it starts at the recording's first frame)
    /// but call this only after START succeeded: START allocates the ring.
    /// The thread ends when the device reports end of stream (after STOP,
    /// or when the monitor is unplugged).
    pub fn spawn(reader: Device, opts: RecordOptions) -> Result<Self> {
        let reader = RingReader::new(reader)?;
        let stats = Arc::new(Stats::default());
        stats.waiting_for_content.store(opts.wait_for_content_until.is_some(), Ordering::Relaxed);
        let files: SharedPaths = Default::default();
        let output = opts.output.clone();
        let (st, fl) = (stats.clone(), files.clone());
        let thread = std::thread::Builder::new()
            .name("vcrrr-recorder".into())
            .spawn(move || run(reader, opts, &st, &fl))?;
        Ok(Self { thread: Some(thread), stats, files, output })
    }

    /// Live counters.
    pub fn stats(&self) -> &Stats {
        &self.stats
    }

    /// The first output file (created when the first frame is written).
    pub fn output(&self) -> &Path {
        &self.output
    }

    /// Files written so far.
    pub fn files(&self) -> Vec<PathBuf> {
        self.files.lock().unwrap().clone()
    }

    /// True if the thread has ended on its own (an error, e.g. ffmpeg died,
    /// or EOF) rather than being stopped.
    pub fn is_finished(&self) -> bool {
        self.thread.as_ref().is_none_or(|t| t.is_finished())
    }

    /// Waits for the thread, which ends once the device reports EOF (after
    /// STOP, or when the monitor is unplugged). What was written is in the
    /// summary even when the thread failed.
    pub fn join(mut self) -> (Summary, Option<Error>) {
        let result = self
            .thread
            .take()
            .map(|t| t.join().unwrap_or_else(|_| Err(Error::Other("recorder thread panicked".into()))))
            .unwrap_or(Ok(()));
        let summary = Summary {
            files: self.files.lock().unwrap().clone(),
            frames_written: self.stats.frames_written.load(Ordering::Relaxed),
            frames_repeated: self.stats.frames_repeated.load(Ordering::Relaxed),
        };
        (summary, result.err())
    }
}

/// Frames come straight out of the kernel's ring (see [`RingReader`]), so
/// each frame is copied once, into ffmpeg's pipe. A gap is filled by
/// repeating the frame that follows it: the one before is no longer pinned
/// and may already be overwritten. At 1/30 s per frame the difference is
/// not visible, and the duration stays right.
fn run(mut reader: RingReader, opts: RecordOptions, stats: &Stats, files: &SharedPaths) -> Result<()> {
    let fps = opts.fps;
    let mut wait_until = opts.wait_for_content_until;
    let mut enc: Option<Encoder> = None;
    let mut timeline = Timeline::new(fps);

    let result = (|| -> Result<()> {
        while let Some(frame) = reader.next_frame()? {
            let hdr = frame.header;
            let px = frame.pixels;

            if let Some(deadline) = wait_until {
                if Instant::now() < deadline && is_black(px, hdr.width, hdr.height, hdr.stride) {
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
                let path = segment_path(&opts.output, index);
                enc = Some(Encoder::spawn(&opts.encode, hdr.width, hdr.height, fps, path.clone())?);
                files.lock().unwrap().push(path);
                timeline = Timeline::new(fps);
            }
            let e = enc.as_mut().expect("encoder exists");

            let n = timeline.place(hdr.timestamp_ns, hdr.flags);
            if n > 0 {
                log::debug!("{n} tick(s) missed before frame {}: repeating it", hdr.seq);
            }
            for _ in 0..=n {
                e.write_frame(px)?;
            }
            stats.frames_written.fetch_add(n + 1, Ordering::Relaxed);
            stats.frames_repeated.fetch_add(n, Ordering::Relaxed);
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
