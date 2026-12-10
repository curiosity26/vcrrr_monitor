//! One recording: a thread that reads frames from the device and feeds the
//! encoder, keeping the output's timing real-time when frames are dropped.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;

use anyhow::{Context, Result};

use crate::device::Device;
use crate::encoder::{segment_path, EncodeOptions, Encoder, SharedPaths};
use crate::uapi::{FrameHeader, FRAME_HEADER_SIZE};

/// A gap longer than this (10 s at 30 fps) is not padded with repeats.
pub const MAX_REPEAT: u64 = 300;

/// How many times to repeat the previous frame before writing frame `seq`
/// so that the output keeps one frame per capture tick. The kernel numbers
/// frames consecutively; a gap means frames were overwritten before we read
/// them (we, or ffmpeg behind us, were too slow).
pub fn repeats_before(last_seq: Option<u64>, seq: u64) -> u64 {
    match last_seq {
        Some(last) if seq > last + 1 => (seq - last - 1).min(MAX_REPEAT),
        _ => 0,
    }
}

#[derive(Default)]
pub struct Stats {
    /// Frames written to the output, repeats included.
    pub frames_written: AtomicU64,
    /// Of those, repeats standing in for frames we missed.
    pub frames_repeated: AtomicU64,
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
    pub fn spawn(reader: Device, opts: EncodeOptions, fps: u32, max_frame: u32, base_path: PathBuf) -> Result<Self> {
        let stats = Arc::new(Stats::default());
        let files: SharedPaths = Default::default();
        let (st, fl, bp) = (stats.clone(), files.clone(), base_path.clone());
        let thread = std::thread::Builder::new()
            .name("vcrrr-recorder".into())
            .spawn(move || run(reader, opts, fps, max_frame as usize, &bp, &st, &fl))
            .context("starting recorder thread")?;
        Ok(Self { thread: Some(thread), stats, files, base_path })
    }

    /// Waits for the thread, which ends once the device reports EOF (after
    /// STOP, or when the monitor is unplugged).
    pub fn join(mut self) -> Result<Summary> {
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
        result.map(|()| summary)
    }
}

fn run(
    dev: Device,
    opts: EncodeOptions,
    fps: u32,
    max_frame: usize,
    base: &Path,
    stats: &Stats,
    files: &SharedPaths,
) -> Result<()> {
    let mut cur = vec![0u8; FRAME_HEADER_SIZE + max_frame];
    let mut prev = vec![0u8; FRAME_HEADER_SIZE + max_frame];
    let mut prev_hdr: Option<FrameHeader> = None;
    let mut enc: Option<Encoder> = None;

    let result = (|| -> Result<()> {
        while let Some(hdr) = dev.read_frame(&mut cur)? {
            let px = FRAME_HEADER_SIZE..FRAME_HEADER_SIZE + hdr.pixel_bytes();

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
            }
            let e = enc.as_mut().expect("encoder exists");

            if let Some(p) = prev_hdr {
                let n = repeats_before(Some(p.seq), hdr.seq);
                if n > 0 {
                    log::debug!("frames {}..{} missed, repeating {n}", p.seq + 1, hdr.seq);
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

    #[test]
    fn repeats_fill_gaps_only() {
        assert_eq!(repeats_before(None, 5), 0);
        assert_eq!(repeats_before(Some(5), 6), 0);
        assert_eq!(repeats_before(Some(5), 9), 3);
        assert_eq!(repeats_before(Some(5), 5), 0);
        assert_eq!(repeats_before(Some(1), 10_000), MAX_REPEAT);
    }
}
