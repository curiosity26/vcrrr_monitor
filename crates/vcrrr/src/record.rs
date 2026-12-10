// SPDX-License-Identifier: MIT OR Apache-2.0
//! In-process recording: a thread that reads frames from the device and
//! feeds the encoder, keeping the output's timing real-time when frames are
//! missed. This is what `vcrrr-daemon` runs; use it directly to record
//! without the D-Bus service.

use std::fs::File;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::audio::{AudioCapture, AudioFormat, AudioSource};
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
    /// Sound to mux in ([`AudioSource::None`] for a silent video).
    pub audio: AudioSource,
}

impl RecordOptions {
    /// Defaults: H.264 CRF 18, 30 fps, no content wait, no audio.
    pub fn new(output: impl Into<PathBuf>) -> Self {
        Self {
            output: output.into(),
            encode: EncodeOptions::default(),
            fps: FPS,
            wait_for_content_until: None,
            audio: AudioSource::None,
        }
    }
}

type SharedPaths = Arc<Mutex<Vec<PathBuf>>>;

/// Where captured audio goes: the current segment's ffmpeg audio input.
/// `epoch` changes with every new segment, restarting the audio clock.
#[derive(Default)]
struct AudioSink {
    writer: Option<File>,
    epoch: u64,
}

type SharedSink = Arc<Mutex<AudioSink>>;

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
    paused: Arc<AtomicBool>,
    audio: Option<AudioThread>,
}

struct AudioThread {
    stop: Arc<AtomicBool>,
    thread: JoinHandle<()>,
}

impl Recording {
    /// Maps the ring and starts the recorder thread on `reader`. Open
    /// `reader` before START (so it starts at the recording's first frame)
    /// but call this only after START succeeded: START allocates the ring.
    /// The thread ends when the device reports end of stream (after STOP,
    /// or when the monitor is unplugged).
    ///
    /// Audio: with [`AudioSource::Apps`] a capture that cannot start is an
    /// error; with [`AudioSource::System`] the recording goes on silent
    /// (logged), since that is only the default.
    pub fn spawn(reader: Device, opts: RecordOptions) -> Result<Self> {
        let reader = RingReader::new(reader)?;
        let stats = Arc::new(Stats::default());
        stats.waiting_for_content.store(opts.wait_for_content_until.is_some(), Ordering::Relaxed);
        let files: SharedPaths = Default::default();
        let output = opts.output.clone();
        let paused = Arc::new(AtomicBool::new(false));

        let capture = match &opts.audio {
            AudioSource::None => None,
            src @ AudioSource::System => match AudioCapture::start(src) {
                Ok(c) => Some(c),
                Err(e) => {
                    log::warn!("recording without sound: {e}");
                    None
                }
            },
            src @ AudioSource::Apps(_) => Some(AudioCapture::start(src)?),
        };
        let sink: SharedSink = Default::default();
        let format = capture.as_ref().map(AudioCapture::format);
        let audio = match capture {
            Some(capture) => {
                let stop = Arc::new(AtomicBool::new(false));
                let (sk, ps, sp) = (sink.clone(), paused.clone(), stop.clone());
                let thread = std::thread::Builder::new()
                    .name("vcrrr-audio".into())
                    .spawn(move || pump_audio(capture, &sk, &ps, &sp))?;
                Some(AudioThread { stop, thread })
            }
            None => None,
        };
        let (st, fl) = (stats.clone(), files.clone());
        let thread = std::thread::Builder::new()
            .name("vcrrr-recorder".into())
            .spawn(move || run(reader, opts, &st, &fl, format.map(|f| (&sink, f))))?;
        Ok(Self { thread: Some(thread), stats, files, output, paused, audio })
    }

    /// Pauses (or resumes) the audio along with a device PAUSE (RESUME):
    /// sound while paused is dropped, as the video is. Call it right after
    /// the device ioctl.
    pub fn set_paused(&self, paused: bool) {
        self.paused.store(paused, Ordering::Relaxed);
    }

    /// True if this recording has a sound track.
    pub fn has_audio(&self) -> bool {
        self.audio.is_some()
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
        if let Some(a) = self.audio.take() {
            a.stop.store(true, Ordering::Relaxed);
            let _ = a.thread.join();
        }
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
fn run(
    mut reader: RingReader,
    opts: RecordOptions,
    stats: &Stats,
    files: &SharedPaths,
    audio: Option<(&SharedSink, AudioFormat)>,
) -> Result<()> {
    let format = audio.map(|(_, f)| f);
    let audio = audio.map(|(s, _)| s);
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
                    detach_audio(audio);
                    e.finish()?;
                }
                let index = files.lock().unwrap().len();
                let path = segment_path(&opts.output, index);
                let e = Encoder::spawn(&opts.encode, hdr.width, hdr.height, fps, format, path.clone())?;
                // Audio starts with the segment's first frame.
                if let Some(sink) = audio {
                    let mut s = sink.lock().unwrap();
                    s.writer = e.audio_writer();
                    s.epoch += 1;
                }
                enc = Some(e);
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

    // Finalize whatever was written, even after an error. The audio pipe
    // must close too, or ffmpeg waits on it.
    detach_audio(audio);
    let finished = enc.map(Encoder::finish).transpose();
    result?;
    finished?;
    Ok(())
}

fn detach_audio(audio: Option<&SharedSink>) {
    if let Some(sink) = audio {
        sink.lock().unwrap().writer = None;
    }
}

/// Writes `data` without blocking, in chunks of whole frames that fit in
/// PIPE_BUF (4 KiB), which a non-blocking pipe takes whole or not at all,
/// so samples are never split. Stops at the first chunk that does not fit
/// (the rest is dropped; the clock refills with silence). Adds what was
/// written to `written`; false if ffmpeg is gone.
fn write_audio(w: &mut File, data: &[u8], chunk: usize, written: &mut u64) -> bool {
    for part in data.chunks(chunk) {
        loop {
            match w.write(part) {
                Ok(n) if n == part.len() => {
                    *written += n as u64;
                    break;
                }
                // A partial write cannot happen for <= PIPE_BUF bytes;
                // treat it like a closed pipe rather than misalign samples.
                Ok(_) => return false,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => return true,
                Err(_) => return false,
            }
        }
    }
    true
}

/// Bytes of audio the clock says should have been written after `active`,
/// in whole frames.
fn audio_target(active: Duration, f: AudioFormat) -> u64 {
    let bytes = (active.as_secs_f64() * f.bytes_per_sec() as f64) as u64;
    bytes - bytes % f.frame_bytes() as u64
}

/// Forwards captured audio to the current segment, paced by the clock: if
/// less arrives than the clock says (the sound server stalls, or a mix
/// input lags), gaps longer than `MAX_BEHIND` are filled with silence, so
/// the sound stays in step with the video, whose timeline is the clock too.
/// Audio arriving more than `MAX_AHEAD` early is dropped. Paused time is
/// not counted, and its sound is dropped.
fn pump_audio(mut capture: AudioCapture, sink: &SharedSink, paused: &AtomicBool, stop: &AtomicBool) {
    const MAX_BEHIND: Duration = Duration::from_millis(100);
    const REFILL_TO: Duration = Duration::from_millis(50);
    const MAX_AHEAD: Duration = Duration::from_millis(200);
    let f = capture.format();
    let channels = usize::from(f.channels.max(1));
    let frame = f.frame_bytes();
    let chunk = (4096 / frame).max(1) * frame;
    let silence = vec![0u8; f.bytes_per_sec() / 10 / frame * frame];
    // Whole frames go out; a partial one (never expected) waits.
    let mut carry: Vec<f32> = Vec::new();
    let mut bytes: Vec<u8> = Vec::new();
    let mut epoch = 0;
    let mut written: u64 = 0;
    let mut active = Duration::ZERO;
    let mut last = Instant::now();

    while !stop.load(Ordering::Relaxed) {
        let Some(samples) = capture.read_timeout(Duration::from_millis(20)) else { break };
        let now = Instant::now();
        let dt = now - last;
        last = now;

        carry.extend_from_slice(&samples);
        let whole = carry.len() - carry.len() % channels;
        bytes.clear();
        bytes.extend(carry.drain(..whole).flat_map(f32::to_le_bytes));

        let mut s = sink.lock().unwrap();
        if s.epoch != epoch {
            epoch = s.epoch;
            written = 0;
            active = Duration::ZERO;
        }
        let Some(w) = s.writer.as_mut() else { continue };
        if paused.load(Ordering::Relaxed) {
            continue;
        }
        active += dt;
        let target = audio_target(active, f);

        let mut ok = true;
        if !bytes.is_empty() && written < target + audio_target(MAX_AHEAD, f) {
            ok = write_audio(w, &bytes, chunk, &mut written);
        }
        if ok && target > written + audio_target(MAX_BEHIND, f) {
            let mut gap = target - audio_target(REFILL_TO, f) - written;
            while ok && gap > 0 {
                let n = usize::try_from(gap).unwrap_or(usize::MAX).min(silence.len());
                let before = written;
                ok = write_audio(w, &silence[..n], chunk, &mut written);
                if written - before < n as u64 {
                    break; // pipe full: try again next round
                }
                gap -= n as u64;
            }
        }
        if !ok {
            // ffmpeg is gone; the video side reports why.
            s.writer = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const P: u64 = 33_333_333; // 30 fps

    fn frame(w: u32, h: u32, fill: [u8; 4]) -> Vec<u8> {
        fill.iter().copied().cycle().take((w * h * 4) as usize).collect()
    }

    #[test]
    fn audio_clock_counts_whole_frames() {
        let f = AudioFormat { rate: 44_100, channels: 6 };
        assert_eq!(audio_target(Duration::from_secs(1), f), 44_100 * 6 * 4);
        assert_eq!(audio_target(Duration::from_millis(7), f) % 24, 0);
        assert_eq!(audio_target(Duration::ZERO, f), 0);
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
