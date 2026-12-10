// SPDX-License-Identifier: GPL-2.0-only
//! The org.vcrrr.Monitor1 D-Bus service.
//!
//! Clients Open() to keep the virtual monitor plugged in and Close() when
//! done; a client that disappears from the bus is closed for it. The
//! monitor (the device's CONNECT) lasts while at least one client holds it.
//! One recording at a time, controllable by any client. With no clients and
//! no recording for IDLE_EXIT the process exits, which also unplugs the
//! monitor: D-Bus activation starts it again on the next call.
//!
//! Change notification: every property emits PropertiesChanged. The serve
//! loop publishes after each state change (methods signal `changed`) and
//! once a second (frame counters, resolution, a recorder that ended on its
//! own), emitting only values that differ from what it last published.
//! However a recording ends, RecordingStopped is emitted.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use futures_util::StreamExt;
use tokio::sync::{Mutex, Notify};
use zbus::fdo;
use zbus::message::Header;
use zbus::names::BusName;
use zbus::object_server::SignalEmitter;
use zbus::zvariant::{OwnedValue, Value};

use vcrrr::audio::AudioSource;
use vcrrr::client::{BUS_NAME, OBJECT_PATH};
use vcrrr::encode::EncodeOptions;
use vcrrr::record::{RecordOptions, Recording};
use vcrrr::uapi::DEVICE_PATH;
use vcrrr::{validate_resolution, Device};
pub const IDLE_EXIT: Duration = Duration::from_secs(10);
/// How long StartRecording waits for the compositor to show something.
const SCANOUT_WAIT: Duration = Duration::from_secs(10);
/// How long after plug-in black frames are taken for the compositor's
/// placeholder rather than content.
const CONTENT_WAIT: Duration = Duration::from_secs(10);

/// A finished recording, as reported by RecordingStopped.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Stopped {
    pub files: Vec<String>,
    pub frames: u64,
    pub repeated: u64,
    /// "" if the recording ended cleanly.
    pub error: String,
}

#[derive(Default)]
struct State {
    /// Open while any client holds the monitor; owns the CONNECT.
    device: Option<Device>,
    /// When the monitor was plugged in (CONNECT).
    connected_at: Option<Instant>,
    /// SetResolution request, applied at plug-in or right away.
    requested: Option<(u32, u32)>,
    /// Open() count per client (unique bus name).
    clients: HashMap<String, u32>,
    recording: Option<Recording>,
    paused: bool,
    last_busy: Option<Instant>,
    /// RecordingStopped signals not yet emitted.
    stopped: Vec<Stopped>,
}

impl State {
    fn busy(&self) -> bool {
        !self.clients.is_empty() || self.recording.is_some()
    }
}

/// Every property's value, to publish only what changed.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Snapshot {
    pub connected: bool,
    pub recording: bool,
    pub paused: bool,
    pub clients: u32,
    pub resolution: String,
    pub output_file: String,
    pub frames_written: u64,
    pub frames_repeated: u64,
    pub waiting_for_content: bool,
    pub requested_resolution: String,
}

#[derive(Clone)]
pub struct Monitor {
    state: Arc<Mutex<State>>,
    device_path: PathBuf,
    /// Woken after a state change, so the serve loop publishes right away.
    changed: Arc<Notify>,
}

fn failed(e: impl std::fmt::Display) -> fdo::Error {
    fdo::Error::Failed(e.to_string())
}

fn err_chain(e: impl Into<anyhow::Error>) -> fdo::Error {
    fdo::Error::Failed(format!("{:#}", e.into()))
}

fn sender(hdr: &Header<'_>) -> fdo::Result<String> {
    hdr.sender()
        .map(|s| s.to_string())
        .ok_or_else(|| failed("message has no sender"))
}

/// ~/Videos/vcrrr-<unix time>.<ext>, or the given path (".ext" added when it
/// has none). Relative paths are rejected: the daemon's cwd is not the
/// caller's.
pub fn output_path(requested: &str, opts: &EncodeOptions, now: SystemTime) -> Result<PathBuf> {
    let p = if requested.is_empty() {
        let home = std::env::var_os("HOME").context("HOME is not set")?;
        let secs = now.duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
        PathBuf::from(home).join("Videos").join(format!("vcrrr-{secs}"))
    } else {
        let p = PathBuf::from(requested);
        anyhow::ensure!(p.is_absolute(), "output path must be absolute: {requested}");
        p
    };
    Ok(if p.extension().is_none() { p.with_extension(opts.extension()) } else { p })
}

/// StartRecording options.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StartOptions {
    pub output: String,
    pub encode: EncodeOptions,
    pub wait_for_content: bool,
    pub audio: AudioSource,
}

impl Default for StartOptions {
    fn default() -> Self {
        Self {
            output: String::new(),
            encode: EncodeOptions::default(),
            wait_for_content: true,
            // The service records system sound unless told otherwise.
            audio: AudioSource::System,
        }
    }
}

/// Options: "output" (s), "lossless" (b), "crf" (u), "wait_for_content"
/// (b), "audio" (s: "system", "none" or "apps"), "audio_apps" (as: names
/// to match; implies "apps").
pub fn parse_options(opts: &HashMap<String, OwnedValue>) -> Result<StartOptions> {
    let mut o = StartOptions::default();
    let mut mode: Option<String> = None;
    let mut apps: Vec<String> = Vec::new();
    for (k, v) in opts {
        match (k.as_str(), &**v) {
            ("output", Value::Str(s)) => o.output = s.to_string(),
            ("lossless", Value::Bool(b)) => o.encode.lossless = *b,
            ("wait_for_content", Value::Bool(b)) => o.wait_for_content = *b,
            ("crf", Value::U32(n)) => {
                anyhow::ensure!(*n <= 51, "crf must be 0..=51, got {n}");
                o.encode.crf = *n;
            }
            ("audio", Value::Str(s)) => mode = Some(s.to_string()),
            ("audio_apps", Value::Array(a)) => {
                for item in a.iter() {
                    match item {
                        Value::Str(s) if !s.trim().is_empty() => apps.push(s.to_string()),
                        other => anyhow::bail!("audio_apps: expected app names, got {other:?}"),
                    }
                }
            }
            (k, v) => anyhow::bail!("unknown option or wrong type: {k} = {v:?}"),
        }
    }
    o.audio = match (mode.as_deref(), apps.is_empty()) {
        (None | Some("apps"), false) => AudioSource::Apps(apps),
        (Some("apps"), true) => anyhow::bail!("audio \"apps\" needs audio_apps"),
        (None | Some("system"), true) => AudioSource::System,
        (Some("none"), true) => AudioSource::None,
        (Some(m @ ("system" | "none")), false) => anyhow::bail!("audio \"{m}\" cannot be combined with audio_apps"),
        (Some(m), _) => anyhow::bail!("audio must be \"system\", \"none\" or \"apps\", got \"{m}\""),
    };
    Ok(o)
}

/// Until when a new recording drops leading black frames: the compositor
/// shows black on a freshly plugged-in monitor (~1-2 s, longer right after
/// login). Past CONTENT_WAIT after plug-in, black is real content.
pub fn content_deadline(wait: bool, connected_at: Instant) -> Option<Instant> {
    let deadline = connected_at + CONTENT_WAIT;
    (wait && Instant::now() < deadline).then_some(deadline)
}

impl Monitor {
    pub fn new(device_path: PathBuf) -> Self {
        let state = State { last_busy: Some(Instant::now()), ..Default::default() };
        Self { state: Arc::new(Mutex::new(state)), device_path, changed: Arc::new(Notify::new()) }
    }

    fn mark_changed(&self) {
        self.changed.notify_one();
    }

    /// Drops one Open() of `client` (all of them when `all`); unplugs when
    /// nobody is left, stopping a recording first.
    async fn release(&self, client: &str, all: bool) -> Option<Stopped> {
        let mut st = self.state.lock().await;
        match st.clients.get_mut(client) {
            None => return None,
            Some(n) if !all && *n > 1 => {
                *n -= 1;
                self.mark_changed();
                return None;
            }
            Some(_) => {
                st.clients.remove(client);
            }
        }
        self.mark_changed();
        if !st.clients.is_empty() {
            return None;
        }
        let stopped = stop_recording(&mut st).await;
        if let Some(dev) = st.device.take() {
            log::info!("last client gone: unplugging the monitor");
            let _ = dev.disconnect();
        }
        st.connected_at = None;
        // The kernel resets the mode at unplug; so does the request.
        st.requested = None;
        st.last_busy = Some(Instant::now());
        stopped
    }

    /// Closes clients that leave the bus without calling Close().
    pub async fn watch_clients(self, conn: zbus::Connection) -> Result<()> {
        let dbus = fdo::DBusProxy::new(&conn).await?;
        let mut changes = dbus.receive_name_owner_changed().await?;
        while let Some(sig) = changes.next().await {
            let args = sig.args()?;
            if args.new_owner().is_some() {
                continue;
            }
            if let BusName::Unique(name) = args.name() {
                if self.state.lock().await.clients.contains_key(name.as_str()) {
                    log::info!("client {name} left the bus");
                    self.release(name.as_str(), true).await;
                }
            }
        }
        Ok(())
    }

    /// Once a second: finalizes a recording whose thread ended on its own
    /// (e.g. ffmpeg exited) and reports whether the idle time is up.
    pub async fn housekeeping(&self) -> bool {
        let mut st = self.state.lock().await;
        if st.recording.as_ref().is_some_and(Recording::is_finished) {
            log::warn!("recorder ended on its own");
            stop_recording(&mut st).await;
            st.last_busy = Some(Instant::now());
        }
        !st.busy() && st.last_busy.is_some_and(|t| t.elapsed() >= IDLE_EXIT)
    }

    pub async fn snapshot(&self) -> Snapshot {
        let st = self.state.lock().await;
        let resolution = match st.device.as_ref().and_then(|d| d.info().ok()) {
            Some(i) if i.width > 0 => format!("{}x{}", i.width, i.height),
            _ => String::new(),
        };
        let rec = st.recording.as_ref();
        Snapshot {
            connected: st.device.is_some(),
            recording: rec.is_some(),
            paused: st.paused,
            clients: st.clients.values().sum(),
            resolution,
            output_file: rec.map(|r| r.output().to_string_lossy().into_owned()).unwrap_or_default(),
            frames_written: rec.map_or(0, |r| r.stats().frames_written.load(Ordering::Relaxed)),
            frames_repeated: rec.map_or(0, |r| r.stats().frames_repeated.load(Ordering::Relaxed)),
            waiting_for_content: rec.is_some_and(|r| r.stats().waiting_for_content.load(Ordering::Relaxed)),
            requested_resolution: st.requested.map(|(w, h)| format!("{w}x{h}")).unwrap_or_default(),
        }
    }

    /// Emits RecordingStopped for finished recordings and PropertiesChanged
    /// for every property that differs from `last`.
    pub async fn publish(&self, em: &SignalEmitter<'_>, last: &mut Snapshot) -> zbus::Result<()> {
        let stopped: Vec<Stopped> = std::mem::take(&mut self.state.lock().await.stopped);
        let now = self.snapshot().await;
        // Properties first: a client reacting to the signal sees Recording
        // already false.
        if now.connected != last.connected {
            self.connected_changed(em).await?;
        }
        if now.recording != last.recording {
            self.recording_changed(em).await?;
        }
        if now.paused != last.paused {
            self.paused_changed(em).await?;
        }
        if now.clients != last.clients {
            self.clients_changed(em).await?;
        }
        if now.resolution != last.resolution {
            self.resolution_changed(em).await?;
        }
        if now.output_file != last.output_file {
            self.output_file_changed(em).await?;
        }
        if now.frames_written != last.frames_written {
            self.frames_written_changed(em).await?;
        }
        if now.frames_repeated != last.frames_repeated {
            self.frames_repeated_changed(em).await?;
        }
        if now.waiting_for_content != last.waiting_for_content {
            self.waiting_for_content_changed(em).await?;
        }
        if now.requested_resolution != last.requested_resolution {
            self.requested_resolution_changed(em).await?;
        }
        *last = now;
        for s in stopped {
            Self::recording_stopped(em, s.files, s.frames, s.repeated, s.error).await?;
        }
        Ok(())
    }

    /// On SIGTERM/SIGINT: finish the recording and unplug.
    pub async fn shutdown(&self) {
        let mut st = self.state.lock().await;
        stop_recording(&mut st).await;
        if let Some(dev) = st.device.take() {
            let _ = dev.disconnect();
        }
    }
}

/// Stops the kernel capture, waits for the recorder to drain and the
/// encoder to finalize, and queues RecordingStopped.
async fn stop_recording(st: &mut State) -> Option<Stopped> {
    let rec = st.recording.take()?;
    if let Some(dev) = &st.device {
        if let Err(e) = dev.stop() {
            log::warn!("STOP: {e:#}");
        }
    }
    st.paused = false;
    let (summary, error) = match tokio::task::spawn_blocking(move || rec.join()).await {
        Ok((s, e)) => (Some(s), e.map(|e| format!("{e:#}"))),
        Err(e) => (None, Some(format!("recorder join: {e}"))),
    };
    let summary = summary.unwrap_or_default();
    let stopped = Stopped {
        files: summary.files.iter().map(|p| p.to_string_lossy().into_owned()).collect(),
        frames: summary.frames_written,
        repeated: summary.frames_repeated,
        error: error.unwrap_or_default(),
    };
    if stopped.error.is_empty() {
        log::info!("recording finished: {} frames ({} repeated) in {:?}", stopped.frames, stopped.repeated, stopped.files);
    } else {
        log::error!("recording failed after {} frames: {}", stopped.frames, stopped.error);
    }
    st.stopped.push(stopped.clone());
    Some(stopped)
}

#[zbus::interface(name = "org.vcrrr.Monitor1")]
impl Monitor {
    /// Plugs the virtual monitor in (if not already) and holds it for the
    /// caller until Close() or until the caller leaves the bus.
    async fn open(&self, #[zbus(header)] hdr: Header<'_>) -> fdo::Result<()> {
        let client = sender(&hdr)?;
        let mut st = self.state.lock().await;
        if st.device.is_none() {
            let dev = Device::open_path(&self.device_path, true).map_err(err_chain)?;
            // Before CONNECT, so the monitor appears at that size.
            if let Some((w, h)) = st.requested {
                dev.set_mode(w, h).map_err(err_chain)?;
            }
            dev.connect().map_err(err_chain)?;
            log::info!("monitor plugged in for {client}");
            st.device = Some(dev);
            st.connected_at = Some(Instant::now());
        }
        *st.clients.entry(client).or_default() += 1;
        self.mark_changed();
        Ok(())
    }

    /// Releases one Open(). Returns the files of a recording this stopped.
    async fn close(&self, #[zbus(header)] hdr: Header<'_>) -> fdo::Result<Vec<String>> {
        let client = sender(&hdr)?;
        Ok(self.release(&client, false).await.map(|s| s.files).unwrap_or_default())
    }

    /// Starts recording what the monitor shows. Waits (up to 10 s) for the
    /// compositor to put something on it. Options: "output" (s, absolute
    /// path; default ~/Videos/vcrrr-<time>.mp4), "lossless" (b), "crf" (u),
    /// "wait_for_content" (b, default true: within 10 s of plug-in, the
    /// recording starts at the first non-black frame; see
    /// WaitingForContent). Returns the output file, which is created when
    /// the recording actually starts.
    async fn start_recording(&self, options: HashMap<String, OwnedValue>) -> fdo::Result<String> {
        let opts = parse_options(&options).map_err(err_chain)?;
        let enc = opts.encode;
        let path = output_path(&opts.output, &enc, SystemTime::now()).map_err(err_chain)?;
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).map_err(|e| failed(format!("creating {}: {e}", dir.display())))?;
        }

        let mut st = self.state.lock().await;
        if st.recording.is_some() {
            return Err(failed("already recording"));
        }
        if st.device.is_none() {
            return Err(failed("monitor not open: call Open() first"));
        }

        // The compositor lights the monitor shortly after CONNECT.
        let deadline = Instant::now() + SCANOUT_WAIT;
        let info = loop {
            let info = st.device.as_ref().expect("checked").info().map_err(err_chain)?;
            if info.width > 0 {
                break info;
            }
            if Instant::now() >= deadline {
                return Err(failed("the compositor has not shown anything on the monitor"));
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        };

        // Reader first, so it starts at this recording's first frame; its
        // thread only after START (which allocates the ring it maps).
        let reader = Device::open_path(&self.device_path, false).map_err(err_chain)?;
        let dev = st.device.as_ref().expect("checked");
        dev.start().map_err(err_chain)?;
        let wait_until = st.connected_at.and_then(|t| content_deadline(opts.wait_for_content, t));
        let rec_opts = RecordOptions {
            output: path.clone(),
            encode: enc,
            fps: info.fps,
            wait_for_content_until: wait_until,
            audio: opts.audio.clone(),
        };
        let rec = match Recording::spawn(reader, rec_opts) {
            Ok(r) => r,
            Err(e) => {
                let _ = dev.stop();
                return Err(err_chain(e));
            }
        };
        log::info!("recording {}x{} to {}", info.width, info.height, path.display());
        st.recording = Some(rec);
        st.paused = false;
        self.mark_changed();
        Ok(path.to_string_lossy().into_owned())
    }

    /// Stops the recording and finalizes it. Returns its files (more than
    /// one if the resolution changed during the recording), the frames
    /// written, and how many of those repeat a frame that was missed. A
    /// recorder error is returned as a D-Bus error (RecordingStopped still
    /// carries the files).
    async fn stop_recording(&self) -> fdo::Result<(Vec<String>, u64, u64)> {
        let mut st = self.state.lock().await;
        if st.recording.is_none() {
            return Err(failed("not recording"));
        }
        let s = stop_recording(&mut st).await.unwrap_or_default();
        st.last_busy = Some(Instant::now());
        self.mark_changed();
        if !s.error.is_empty() {
            return Err(failed(format!("recording failed: {} (files: {:?})", s.error, s.files)));
        }
        Ok((s.files, s.frames, s.repeated))
    }

    /// Applications with sound, to choose names for the "audio_apps"
    /// option: (application name, binary, pid, playing now), playing first.
    async fn list_audio_streams(&self) -> fdo::Result<Vec<(String, String, u32, bool)>> {
        let streams = tokio::task::spawn_blocking(vcrrr::audio::list_streams)
            .await
            .map_err(failed)?
            .map_err(err_chain)?;
        Ok(streams.into_iter().map(|s| (s.application, s.binary, s.pid, s.playing)).collect())
    }

    /// Asks for a width x height monitor (0, 0: the standard modes). Before
    /// Open() it applies when the monitor is plugged in; while plugged in,
    /// the compositor is told to re-read the modes. Cleared at unplug.
    /// Width 320-7680, height 240-4320, at most 3840x2160 pixels.
    async fn set_resolution(&self, width: u32, height: u32) -> fdo::Result<()> {
        validate_resolution(width, height).map_err(err_chain)?;
        let mut st = self.state.lock().await;
        let req = (width != 0).then_some((width, height));
        if let Some(dev) = &st.device {
            dev.set_mode(width, height).map_err(err_chain)?;
        }
        st.requested = req;
        self.mark_changed();
        Ok(())
    }

    async fn pause_recording(&self) -> fdo::Result<()> {
        let mut st = self.state.lock().await;
        if st.recording.is_none() || st.paused {
            return Err(failed("not recording, or already paused"));
        }
        st.device.as_ref().expect("recording implies device").pause().map_err(err_chain)?;
        if let Some(rec) = &st.recording {
            rec.set_paused(true);
        }
        st.paused = true;
        self.mark_changed();
        Ok(())
    }

    async fn resume_recording(&self) -> fdo::Result<()> {
        let mut st = self.state.lock().await;
        if !st.paused {
            return Err(failed("not paused"));
        }
        st.device.as_ref().expect("paused implies device").resume().map_err(err_chain)?;
        if let Some(rec) = &st.recording {
            rec.set_paused(false);
        }
        st.paused = false;
        self.mark_changed();
        Ok(())
    }

    /// A recording ended: by StopRecording, by the last client leaving, or
    /// on its own (`error` says why; "" when it ended cleanly).
    #[zbus(signal)]
    async fn recording_stopped(
        emitter: &SignalEmitter<'_>,
        files: Vec<String>,
        frames: u64,
        repeated: u64,
        error: String,
    ) -> zbus::Result<()>;

    #[zbus(property)]
    async fn connected(&self) -> bool {
        self.state.lock().await.device.is_some()
    }

    #[zbus(property)]
    async fn recording(&self) -> bool {
        self.state.lock().await.recording.is_some()
    }

    #[zbus(property)]
    async fn paused(&self) -> bool {
        self.state.lock().await.paused
    }

    #[zbus(property)]
    async fn clients(&self) -> u32 {
        self.state.lock().await.clients.values().sum()
    }

    /// What the monitor currently shows, "WIDTHxHEIGHT", "" if nothing.
    #[zbus(property)]
    async fn resolution(&self) -> String {
        self.snapshot().await.resolution
    }

    /// Current recording's first file, "" when not recording.
    #[zbus(property)]
    async fn output_file(&self) -> String {
        self.snapshot().await.output_file
    }

    /// Change signals at most once a second while recording.
    #[zbus(property)]
    async fn frames_written(&self) -> u64 {
        self.snapshot().await.frames_written
    }

    /// Frames repeated in the output for ticks that were missed.
    #[zbus(property)]
    async fn frames_repeated(&self) -> u64 {
        self.snapshot().await.frames_repeated
    }

    /// SetResolution request in effect, "WIDTHxHEIGHT", "" for none.
    #[zbus(property)]
    async fn requested_resolution(&self) -> String {
        self.snapshot().await.requested_resolution
    }

    /// Recording, but still dropping the compositor's black placeholder
    /// frames: nothing written yet.
    #[zbus(property)]
    async fn waiting_for_content(&self) -> bool {
        self.snapshot().await.waiting_for_content
    }
}

/// Runs the service until it has been idle for IDLE_EXIT or is signalled.
pub async fn serve() -> Result<()> {
    let monitor = Monitor::new(PathBuf::from(DEVICE_PATH));
    // Fail early (and visibly in the journal) if the node is unusable.
    Device::open_path(DEVICE_PATH, false)?;

    let conn = zbus::connection::Builder::session()?
        .serve_at(OBJECT_PATH, monitor.clone())?
        .name(BUS_NAME)?
        .build()
        .await
        .context("claiming org.vcrrr.Monitor1 on the session bus")?;
    log::info!("serving {BUS_NAME}");
    let emitter = SignalEmitter::new(&conn, OBJECT_PATH)?;
    let mut published = Snapshot::default();

    let watcher = tokio::spawn(monitor.clone().watch_clients(conn.clone()));
    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    let mut tick = tokio::time::interval(Duration::from_secs(1));
    loop {
        tokio::select! {
            _ = tick.tick() => {
                if monitor.housekeeping().await {
                    log::info!("idle for {IDLE_EXIT:?}: exiting");
                    break;
                }
            }
            _ = monitor.changed.notified() => {}
            _ = term.recv() => { log::info!("SIGTERM"); break; }
            _ = tokio::signal::ctrl_c() => { log::info!("SIGINT"); break; }
        }
        if let Err(e) = monitor.publish(&emitter, &mut published).await {
            log::warn!("publishing changes: {e}");
        }
    }
    // Release the name first so a new call activates a fresh instance
    // rather than reaching this one while it shuts down.
    let _ = conn.release_name(BUS_NAME).await;
    monitor.shutdown().await;
    let _ = monitor.publish(&emitter, &mut published).await;
    watcher.abort();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_output_in_videos_with_extension() {
        std::env::set_var("HOME", "/home/u");
        let t = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        let p = output_path("", &EncodeOptions::default(), t).unwrap();
        assert_eq!(p, PathBuf::from("/home/u/Videos/vcrrr-1700000000.mp4"));
        let lossless = EncodeOptions { lossless: true, crf: 18 };
        assert_eq!(output_path("/x/clip", &lossless, t).unwrap(), PathBuf::from("/x/clip.mkv"));
        assert_eq!(output_path("/x/clip.mov", &lossless, t).unwrap(), PathBuf::from("/x/clip.mov"));
        assert!(output_path("rel.mp4", &lossless, t).is_err());
    }

    fn dict(pairs: &[(&str, Value<'_>)]) -> HashMap<String, OwnedValue> {
        pairs.iter().map(|(k, v)| (k.to_string(), v.try_to_owned().unwrap())).collect()
    }

    #[test]
    fn audio_options() {
        assert_eq!(parse_options(&dict(&[])).unwrap().audio, AudioSource::System);
        assert_eq!(parse_options(&dict(&[("audio", Value::from("none"))])).unwrap().audio, AudioSource::None);
        let apps = Value::from(vec!["firefox".to_string(), "mpv".to_string()]);
        assert_eq!(
            parse_options(&dict(&[("audio_apps", apps.try_clone().unwrap())])).unwrap().audio,
            AudioSource::Apps(vec!["firefox".into(), "mpv".into()])
        );
        assert!(parse_options(&dict(&[("audio", Value::from("none")), ("audio_apps", apps)])).is_err());
        assert!(parse_options(&dict(&[("audio", Value::from("apps"))])).is_err());
        assert!(parse_options(&dict(&[("audio", Value::from("loud"))])).is_err());
    }

    #[test]
    fn content_wait_only_right_after_plug_in() {
        let now = Instant::now();
        assert!(content_deadline(true, now).is_some());
        assert!(content_deadline(false, now).is_none());
        let long_ago = now.checked_sub(CONTENT_WAIT + Duration::from_secs(1));
        if let Some(t) = long_ago {
            assert!(content_deadline(true, t).is_none());
        }
    }

    #[test]
    fn options_parse_and_validate() {
        let mut m: HashMap<String, OwnedValue> = HashMap::new();
        m.insert("lossless".into(), OwnedValue::from(true));
        m.insert("crf".into(), OwnedValue::from(20u32));
        m.insert("output".into(), Value::from("/tmp/a.mkv").try_into().unwrap());
        let o = parse_options(&m).unwrap();
        assert_eq!(o.output, "/tmp/a.mkv");
        assert_eq!(o.encode, EncodeOptions { lossless: true, crf: 20 });
        assert!(o.wait_for_content, "waits for content by default");
        m.insert("wait_for_content".into(), OwnedValue::from(false));
        assert!(!parse_options(&m).unwrap().wait_for_content);

        m.insert("crf".into(), OwnedValue::from(99u32));
        assert!(parse_options(&m).is_err());
        m.remove("crf");
        m.insert("bogus".into(), OwnedValue::from(1u32));
        assert!(parse_options(&m).is_err());
    }
}
