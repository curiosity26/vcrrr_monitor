// SPDX-License-Identifier: MIT OR Apache-2.0
//! Audio capture, for muxing into a recording.
//!
//! - [`AudioSource::System`]: everything the default output plays (its
//!   monitor).
//! - [`AudioSource::Apps`]: only the named applications. Each name is
//!   matched against the running processes (binary name, or the app name
//!   the sound server reports) and every matching application is captured
//!   with its child processes running the same program, through its own
//!   playback streams only: notification sounds and other apps never reach
//!   the recording, and the apps still play to the speakers as usual.
//!   Several apps are mixed. An app must have a playback stream open when
//!   the capture starts (start playback first); streams it opens later are
//!   picked up.
//!
//! The capture itself is Sound Scraper's `sound_scraper_capture` crate
//! (PulseAudio client API, which PipeWire also serves through
//! pipewire-pulse): event-driven, streams an app opens later are picked up
//! at once, and silence is delivered while nothing plays. Building needs
//! `libpulse-dev` (feature `audio`, on by default).

use std::collections::VecDeque;
use std::time::Duration;

use crate::error::Result;

/// What to record.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum AudioSource {
    /// No audio track.
    None,
    /// Everything the default output plays.
    #[default]
    System,
    /// Only these applications: each name matches a running app by its
    /// binary (e.g. "firefox") or the name it reports to the sound server
    /// (e.g. "Firefox"), ignoring case.
    Apps(Vec<String>),
}

/// An application with sound, as listed by [`list_streams`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioStream {
    pub application: String,
    pub binary: String,
    pub pid: u32,
    /// Producing sound right now (an app can hold a paused stream).
    pub playing: bool,
}

/// Format of the captured samples: interleaved f32 at the output's rate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AudioFormat {
    pub rate: u32,
    pub channels: u16,
}

impl AudioFormat {
    /// Bytes per second of interleaved f32.
    pub fn bytes_per_sec(&self) -> usize {
        self.rate as usize * self.channels as usize * 4
    }

    /// Bytes per frame (one sample for every channel).
    pub fn frame_bytes(&self) -> usize {
        self.channels as usize * 4
    }
}

fn basename(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

/// Does `name` select an app called `app_name` whose binary is `binary`?
pub fn name_matches(name: &str, app_name: &str, binary: &str) -> bool {
    let name = name.trim();
    !name.is_empty() && (name.eq_ignore_ascii_case(app_name) || name.eq_ignore_ascii_case(basename(binary)))
}

/// Mixes per-app queues of interleaved samples: emits as many samples as
/// every live queue has (each capture delivers silence while its app is
/// quiet, so they advance together). A queue more than `max_lag` samples
/// behind the fullest one counts as silent rather than stalling the mix.
pub fn mix(queues: &mut [VecDeque<f32>], max_lag: usize) -> Vec<f32> {
    let Some(longest) = queues.iter().map(VecDeque::len).max() else { return Vec::new() };
    let live: Vec<bool> = queues.iter().map(|q| q.len() + max_lag >= longest).collect();
    let n = queues.iter().zip(&live).filter(|(_, l)| **l).map(|(q, _)| q.len()).min().unwrap_or(0);
    let mut out = vec![0.0f32; n];
    for (q, l) in queues.iter_mut().zip(live) {
        let take = if l { n } else { q.len().min(n) };
        for (o, s) in out.iter_mut().zip(q.drain(..take)) {
            *o += s;
        }
    }
    for o in &mut out {
        *o = o.clamp(-1.0, 1.0);
    }
    out
}

#[cfg(all(feature = "audio", target_os = "linux"))]
mod backend {
    use std::collections::VecDeque;
    use std::sync::mpsc::{sync_channel, Receiver, RecvTimeoutError};
    use std::time::{Duration, Instant};

    use sound_scraper_capture::{default_backend, AppTarget, AudioChunk, CaptureBackend, CaptureSource, Session};

    use super::{mix, name_matches, AudioFormat, AudioSource, AudioStream};
    use crate::error::{Error, Result};

    /// Chunks buffered per capture before the backend starts dropping
    /// (~20 ms each).
    const QUEUE: usize = 256;

    pub struct Capture {
        backend: Box<dyn CaptureBackend>,
        sessions: Vec<Session>,
        rx: Vec<Receiver<AudioChunk>>,
        queues: Vec<VecDeque<f32>>,
        format: AudioFormat,
        warned: bool,
    }

    /// The processes to capture for `names`: the sound server's apps first
    /// (they carry the reported app names), then any running process whose
    /// binary matches, top-level ones only (a capture includes children).
    fn targets(backend: &dyn CaptureBackend, names: &[String]) -> Result<Vec<AppTarget>> {
        let mut out: Vec<AppTarget> = Vec::new();
        let procs = processes();
        for name in names {
            let before = out.len();
            for app in backend.list_audio_apps() {
                let binary = app.bundle_id.clone().unwrap_or_default();
                if name_matches(name, &app.name, &binary) && !out.iter().any(|t| t.pid == app.pid) {
                    out.push(app);
                }
            }
            for p in &procs {
                if !name_matches(name, &p.comm, &p.exe) || out.iter().any(|t| t.pid == p.pid) {
                    continue;
                }
                // Skip children of a match: the capture follows them.
                if procs.iter().any(|q| q.pid == p.ppid && name_matches(name, &q.comm, &q.exe)) {
                    continue;
                }
                out.push(AppTarget {
                    pid: p.pid,
                    bundle_id: Some(p.exe.clone()),
                    name: p.comm.clone(),
                    icon: None,
                    is_playing: false,
                });
            }
            if out.len() == before {
                return Err(Error::Audio(format!(
                    "no running application matches \"{name}\" (see `vcrrr-daemon audio-apps`)"
                )));
            }
        }
        Ok(out)
    }

    struct Proc {
        pid: u32,
        ppid: u32,
        comm: String,
        exe: String,
    }

    /// Every process we can see.
    fn processes() -> Vec<Proc> {
        let Ok(dir) = std::fs::read_dir("/proc") else { return Vec::new() };
        dir.filter_map(|e| e.ok()?.file_name().to_str()?.parse::<u32>().ok())
            .filter_map(|pid| {
                let comm = std::fs::read_to_string(format!("/proc/{pid}/comm")).ok()?.trim().to_string();
                let exe = std::fs::read_link(format!("/proc/{pid}/exe"))
                    .map(|p| p.to_string_lossy().into_owned())
                    .unwrap_or_default();
                let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
                // "pid (comm) state ppid ...": comm may contain spaces and ')'.
                let ppid = stat.rsplit_once(')')?.1.split_whitespace().nth(1)?.parse().ok()?;
                Some(Proc { pid, ppid, comm, exe })
            })
            .collect()
    }

    impl Capture {
        pub fn start(source: &AudioSource) -> Result<Self> {
            let mut backend = default_backend();
            let sources: Vec<CaptureSource> = match source {
                AudioSource::None => return Err(Error::Audio("no audio source".into())),
                AudioSource::System => vec![CaptureSource::System { device: None }],
                AudioSource::Apps(names) => targets(backend.as_ref(), names)?
                    .into_iter()
                    .map(|app| CaptureSource::App { app })
                    .collect(),
            };
            // An app is only capturable while it has a playback stream
            // (later ones are picked up). If a name matches several apps,
            // the ones not playing are skipped; none at all is an error.
            let mut sessions = Vec::new();
            let mut rx = Vec::new();
            let mut first_err = None;
            for s in sources {
                let what = match &s {
                    CaptureSource::App { app } => format!("{} (pid {})", app.name, app.pid),
                    CaptureSource::System { .. } => "system audio".to_string(),
                };
                let (tx, r) = sync_channel(QUEUE);
                match backend.start(s, tx) {
                    Ok(session) => {
                        log::info!("audio capture: {what}");
                        sessions.push(session);
                        rx.push(r);
                    }
                    Err(e) => {
                        log::info!("audio capture: skipping {what}: {e}");
                        first_err.get_or_insert(e);
                    }
                }
            }
            if sessions.is_empty() {
                let e = first_err.map(|e| e.to_string()).unwrap_or_else(|| "nothing to capture".into());
                return Err(Error::Audio(e));
            }
            let queues = vec![VecDeque::new(); rx.len()];
            let format = AudioFormat { rate: 48_000, channels: 2 };
            let mut c = Self { backend, sessions, rx, queues, format, warned: false };
            c.learn_format()?;
            Ok(c)
        }

        /// The first chunk says the output's rate and channel count; the
        /// backend delivers silence within ~100 ms when nothing plays.
        fn learn_format(&mut self) -> Result<()> {
            let deadline = Instant::now() + Duration::from_secs(2);
            for i in 0..self.rx.len() {
                let left = deadline.saturating_duration_since(Instant::now());
                let chunk = self.rx[i]
                    .recv_timeout(left)
                    .map_err(|_| Error::Audio("no audio arrived from the sound server".into()))?;
                if i == 0 {
                    self.format = AudioFormat { rate: chunk.sample_rate, channels: chunk.channels.max(1) };
                }
                self.queue(i, chunk);
            }
            Ok(())
        }

        fn queue(&mut self, i: usize, chunk: AudioChunk) {
            if chunk.sample_rate != self.format.rate || chunk.channels != self.format.channels {
                if !self.warned {
                    log::warn!(
                        "audio format changed to {} Hz x{} (recording at {} Hz x{}): dropping it",
                        chunk.sample_rate,
                        chunk.channels,
                        self.format.rate,
                        self.format.channels
                    );
                    self.warned = true;
                }
                return;
            }
            self.queues[i].extend(chunk.samples);
        }

        pub fn format(&self) -> AudioFormat {
            self.format
        }

        pub fn read_timeout(&mut self, timeout: Duration) -> Option<Vec<f32>> {
            let mut alive = false;
            for i in 0..self.rx.len() {
                let wait = if i == 0 { timeout } else { Duration::ZERO };
                match self.rx[i].recv_timeout(wait) {
                    Ok(c) => {
                        alive = true;
                        self.queue(i, c);
                        while let Ok(c) = self.rx[i].try_recv() {
                            self.queue(i, c);
                        }
                    }
                    Err(RecvTimeoutError::Timeout) => alive = true,
                    Err(RecvTimeoutError::Disconnected) => {}
                }
            }
            if !alive {
                return None;
            }
            // 100 ms of lag before a queue counts as silent.
            let lag = self.format.rate as usize / 10 * self.format.channels as usize;
            Some(mix(&mut self.queues, lag))
        }
    }

    impl Drop for Capture {
        fn drop(&mut self) {
            for s in self.sessions.drain(..) {
                self.backend.stop(s);
            }
        }
    }

    pub fn list_streams() -> Result<Vec<AudioStream>> {
        Ok(default_backend()
            .list_audio_apps()
            .into_iter()
            .map(|a| AudioStream {
                binary: a.bundle_id.as_deref().map(|b| super::basename(b).to_string()).unwrap_or_default(),
                application: a.name,
                pid: a.pid,
                playing: a.is_playing,
            })
            .collect())
    }
}

#[cfg(not(all(feature = "audio", target_os = "linux")))]
mod backend {
    use std::time::Duration;

    use super::{AudioFormat, AudioSource, AudioStream};
    use crate::error::{Error, Result};

    fn unavailable() -> Error {
        Error::Audio("vcrrr was built without the `audio` feature".into())
    }

    pub struct Capture;

    impl Capture {
        pub fn start(_: &AudioSource) -> Result<Self> {
            Err(unavailable())
        }
        pub fn format(&self) -> AudioFormat {
            AudioFormat { rate: 48_000, channels: 2 }
        }
        pub fn read_timeout(&mut self, _: Duration) -> Option<Vec<f32>> {
            None
        }
    }

    pub fn list_streams() -> Result<Vec<AudioStream>> {
        Err(unavailable())
    }
}

/// Applications with sound right now (names for [`AudioSource::Apps`]),
/// the ones playing first.
pub fn list_streams() -> Result<Vec<AudioStream>> {
    backend::list_streams()
}

/// A running capture: mixed interleaved f32 samples in
/// [`format`](Self::format).
pub struct AudioCapture(backend::Capture);

impl AudioCapture {
    /// Starts capturing `source` (not [`AudioSource::None`]). Returns once
    /// the first audio arrived, so the format is known.
    pub fn start(source: &AudioSource) -> Result<Self> {
        backend::Capture::start(source).map(Self)
    }

    pub fn format(&self) -> AudioFormat {
        self.0.format()
    }

    /// Samples that arrived within `timeout` (possibly none); `None` once
    /// the capture has ended.
    pub fn read_timeout(&mut self, timeout: Duration) -> Option<Vec<f32>> {
        self.0.read_timeout(timeout)
    }
}

impl std::fmt::Debug for AudioCapture {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AudioCapture").field("format", &self.format()).finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_match_app_name_or_binary() {
        assert!(name_matches("firefox", "Firefox", "/usr/lib/firefox/firefox"));
        assert!(name_matches("Firefox", "", "/usr/lib/firefox/firefox"));
        assert!(name_matches("spotify", "Spotify", ""));
        assert!(!name_matches("fire", "Firefox", "/usr/lib/firefox/firefox"));
        assert!(!name_matches("  ", "", ""));
    }

    #[test]
    fn mix_sums_and_clamps() {
        let mut q = vec![VecDeque::from(vec![0.25, 0.5, 0.9]), VecDeque::from(vec![0.25, 0.75])];
        assert_eq!(mix(&mut q, 10), vec![0.5, 1.0]);
        assert_eq!(q[0].len(), 1);
        assert!(q[1].is_empty());
    }

    #[test]
    fn a_stalled_queue_does_not_stall_the_mix() {
        let mut q = vec![VecDeque::from(vec![0.1; 100]), VecDeque::new()];
        let out = mix(&mut q, 10);
        assert_eq!(out.len(), 100);
        assert!(q[0].is_empty());
    }

    #[test]
    fn format_sizes() {
        let f = AudioFormat { rate: 48_000, channels: 2 };
        assert_eq!(f.bytes_per_sec(), 384_000);
        assert_eq!(f.frame_bytes(), 8);
    }
}
