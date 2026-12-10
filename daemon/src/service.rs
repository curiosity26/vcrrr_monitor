//! The org.vcrrr.Monitor1 D-Bus service.
//!
//! Clients Open() to keep the virtual monitor plugged in and Close() when
//! done; a client that disappears from the bus is closed for it. The
//! monitor (the device's CONNECT) lasts while at least one client holds it.
//! One recording at a time, controllable by any client. With no clients and
//! no recording for IDLE_EXIT the process exits, which also unplugs the
//! monitor: D-Bus activation starts it again on the next call.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use futures_util::StreamExt;
use tokio::sync::Mutex;
use zbus::fdo;
use zbus::message::Header;
use zbus::names::BusName;
use zbus::zvariant::{OwnedValue, Value};

use crate::device::Device;
use crate::encoder::EncodeOptions;
use crate::recorder::{Recording, Summary};
use crate::uapi::DEVICE_PATH;

pub const BUS_NAME: &str = "org.vcrrr.Monitor1";
pub const OBJECT_PATH: &str = "/org/vcrrr/Monitor1";
pub const IDLE_EXIT: Duration = Duration::from_secs(10);
/// How long StartRecording waits for the compositor to show something.
const SCANOUT_WAIT: Duration = Duration::from_secs(10);

#[derive(Default)]
struct State {
    /// Open while any client holds the monitor; owns the CONNECT.
    device: Option<Device>,
    /// Open() count per client (unique bus name).
    clients: HashMap<String, u32>,
    recording: Option<Recording>,
    paused: bool,
    last_busy: Option<Instant>,
}

impl State {
    fn busy(&self) -> bool {
        !self.clients.is_empty() || self.recording.is_some()
    }
}

#[derive(Clone)]
pub struct Monitor {
    state: Arc<Mutex<State>>,
    device_path: PathBuf,
}

fn failed(e: impl std::fmt::Display) -> fdo::Error {
    fdo::Error::Failed(e.to_string())
}

fn err_chain(e: anyhow::Error) -> fdo::Error {
    fdo::Error::Failed(format!("{e:#}"))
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

/// Options: "output" (s), "lossless" (b), "crf" (u).
pub fn parse_options(opts: &HashMap<String, OwnedValue>) -> Result<(String, EncodeOptions)> {
    let mut out = String::new();
    let mut enc = EncodeOptions::default();
    for (k, v) in opts {
        match (k.as_str(), &**v) {
            ("output", Value::Str(s)) => out = s.to_string(),
            ("lossless", Value::Bool(b)) => enc.lossless = *b,
            ("crf", Value::U32(n)) => {
                anyhow::ensure!(*n <= 51, "crf must be 0..=51, got {n}");
                enc.crf = *n;
            }
            (k, v) => anyhow::bail!("unknown option or wrong type: {k} = {v:?}"),
        }
    }
    Ok((out, enc))
}

impl Monitor {
    pub fn new(device_path: PathBuf) -> Self {
        let state = State { last_busy: Some(Instant::now()), ..Default::default() };
        Self { state: Arc::new(Mutex::new(state)), device_path }
    }

    /// Drops one Open() of `client` (all of them when `all`); unplugs when
    /// nobody is left, stopping a recording first.
    async fn release(&self, client: &str, all: bool) -> Result<Option<Summary>> {
        let mut st = self.state.lock().await;
        match st.clients.get_mut(client) {
            None => return Ok(None),
            Some(n) if !all && *n > 1 => {
                *n -= 1;
                return Ok(None);
            }
            Some(_) => {
                st.clients.remove(client);
            }
        }
        if !st.clients.is_empty() {
            return Ok(None);
        }
        let summary = stop_recording(&mut st).await?;
        if let Some(dev) = st.device.take() {
            log::info!("last client gone: unplugging the monitor");
            let _ = dev.disconnect();
        }
        st.last_busy = Some(Instant::now());
        Ok(summary)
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
                    if let Err(e) = self.release(name.as_str(), true).await {
                        log::warn!("releasing {name}: {e:#}");
                    }
                }
            }
        }
        Ok(())
    }

    /// True once the service has been idle for IDLE_EXIT.
    pub async fn idle_expired(&self) -> bool {
        let st = self.state.lock().await;
        !st.busy() && st.last_busy.is_some_and(|t| t.elapsed() >= IDLE_EXIT)
    }

    /// On SIGTERM/SIGINT: finish the recording and unplug.
    pub async fn shutdown(&self) {
        let mut st = self.state.lock().await;
        if let Err(e) = stop_recording(&mut st).await {
            log::warn!("stopping recording at shutdown: {e:#}");
        }
        if let Some(dev) = st.device.take() {
            let _ = dev.disconnect();
        }
    }
}

/// Stops the kernel capture and waits for the recorder to drain and the
/// encoder to finalize.
async fn stop_recording(st: &mut State) -> Result<Option<Summary>> {
    let Some(rec) = st.recording.take() else { return Ok(None) };
    if let Some(dev) = &st.device {
        if let Err(e) = dev.stop() {
            log::warn!("STOP: {e:#}");
        }
    }
    st.paused = false;
    let summary = tokio::task::spawn_blocking(move || rec.join()).await.context("recorder join")??;
    log::info!(
        "recording finished: {} frames ({} repeated) in {:?}",
        summary.frames_written, summary.frames_repeated, summary.files
    );
    Ok(Some(summary))
}

#[zbus::interface(name = "org.vcrrr.Monitor1")]
impl Monitor {
    /// Plugs the virtual monitor in (if not already) and holds it for the
    /// caller until Close() or until the caller leaves the bus.
    async fn open(&self, #[zbus(header)] hdr: Header<'_>) -> fdo::Result<()> {
        let client = sender(&hdr)?;
        let mut st = self.state.lock().await;
        if st.device.is_none() {
            let dev = Device::open(&self.device_path, true).map_err(err_chain)?;
            dev.connect().map_err(err_chain)?;
            log::info!("monitor plugged in for {client}");
            st.device = Some(dev);
        }
        *st.clients.entry(client).or_default() += 1;
        Ok(())
    }

    /// Releases one Open(). Returns the files of a recording this stopped.
    async fn close(&self, #[zbus(header)] hdr: Header<'_>) -> fdo::Result<Vec<String>> {
        let client = sender(&hdr)?;
        let summary = self.release(&client, false).await.map_err(err_chain)?;
        Ok(files_of(summary))
    }

    /// Starts recording what the monitor shows. Waits (up to 10 s) for the
    /// compositor to put something on it. Options: "output" (s, absolute
    /// path; default ~/Videos/vcrrr-<time>.mp4), "lossless" (b), "crf" (u).
    /// Returns the output file.
    async fn start_recording(&self, options: HashMap<String, OwnedValue>) -> fdo::Result<String> {
        let (requested, enc) = parse_options(&options).map_err(err_chain)?;
        let path = output_path(&requested, &enc, SystemTime::now()).map_err(err_chain)?;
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
        // thread only after START (before START, read() reports EOF).
        let reader = Device::open(&self.device_path, false).map_err(err_chain)?;
        let dev = st.device.as_ref().expect("checked");
        dev.start().map_err(err_chain)?;
        let rec = match Recording::spawn(reader, enc, info.fps, info.max_frame_size, path.clone()) {
            Ok(r) => r,
            Err(e) => {
                let _ = dev.stop();
                return Err(err_chain(e));
            }
        };
        log::info!("recording {}x{} to {}", info.width, info.height, path.display());
        st.recording = Some(rec);
        st.paused = false;
        Ok(path.to_string_lossy().into_owned())
    }

    /// Stops the recording and finalizes it. Returns its files (more than
    /// one if the resolution changed during the recording), the frames
    /// written, and how many of those repeat a frame that was missed.
    async fn stop_recording(&self) -> fdo::Result<(Vec<String>, u64, u64)> {
        let mut st = self.state.lock().await;
        if st.recording.is_none() {
            return Err(failed("not recording"));
        }
        let summary = stop_recording(&mut st).await.map_err(err_chain)?;
        st.last_busy = Some(Instant::now());
        let (written, repeated) = summary.as_ref().map_or((0, 0), |s| (s.frames_written, s.frames_repeated));
        Ok((files_of(summary), written, repeated))
    }

    async fn pause_recording(&self) -> fdo::Result<()> {
        let mut st = self.state.lock().await;
        if st.recording.is_none() || st.paused {
            return Err(failed("not recording, or already paused"));
        }
        st.device.as_ref().expect("recording implies device").pause().map_err(err_chain)?;
        st.paused = true;
        Ok(())
    }

    async fn resume_recording(&self) -> fdo::Result<()> {
        let mut st = self.state.lock().await;
        if !st.paused {
            return Err(failed("not paused"));
        }
        st.device.as_ref().expect("paused implies device").resume().map_err(err_chain)?;
        st.paused = false;
        Ok(())
    }

    /// Properties are computed on read (no change signals): poll them.
    #[zbus(property(emits_changed_signal = "false"))]
    async fn connected(&self) -> bool {
        self.state.lock().await.device.is_some()
    }

    #[zbus(property(emits_changed_signal = "false"))]
    async fn recording(&self) -> bool {
        self.state.lock().await.recording.is_some()
    }

    #[zbus(property(emits_changed_signal = "false"))]
    async fn paused(&self) -> bool {
        self.state.lock().await.paused
    }

    #[zbus(property(emits_changed_signal = "false"))]
    async fn clients(&self) -> u32 {
        self.state.lock().await.clients.values().sum()
    }

    /// What the monitor currently shows, "WIDTHxHEIGHT", "" if nothing.
    #[zbus(property(emits_changed_signal = "false"))]
    async fn resolution(&self) -> String {
        let st = self.state.lock().await;
        match st.device.as_ref().and_then(|d| d.info().ok()) {
            Some(i) if i.width > 0 => format!("{}x{}", i.width, i.height),
            _ => String::new(),
        }
    }

    /// Current recording's first file, "" when not recording.
    #[zbus(property(emits_changed_signal = "false"))]
    async fn output_file(&self) -> String {
        let st = self.state.lock().await;
        st.recording.as_ref().map(|r| r.base_path.to_string_lossy().into_owned()).unwrap_or_default()
    }

    #[zbus(property(emits_changed_signal = "false"))]
    async fn frames_written(&self) -> u64 {
        let st = self.state.lock().await;
        st.recording.as_ref().map(|r| r.stats.frames_written.load(Ordering::Relaxed)).unwrap_or(0)
    }

    /// Frames repeated in the output because they were missed (too slow).
    #[zbus(property(emits_changed_signal = "false"))]
    async fn frames_repeated(&self) -> u64 {
        let st = self.state.lock().await;
        st.recording.as_ref().map(|r| r.stats.frames_repeated.load(Ordering::Relaxed)).unwrap_or(0)
    }
}

fn files_of(summary: Option<Summary>) -> Vec<String> {
    summary
        .map(|s| s.files.iter().map(|p| p.to_string_lossy().into_owned()).collect())
        .unwrap_or_default()
}

/// Runs the service until it has been idle for IDLE_EXIT or is signalled.
pub async fn serve() -> Result<()> {
    let monitor = Monitor::new(PathBuf::from(DEVICE_PATH));
    // Fail early (and visibly in the journal) if the node is unusable.
    Device::open(Path::new(DEVICE_PATH), false)?;

    let conn = zbus::connection::Builder::session()?
        .serve_at(OBJECT_PATH, monitor.clone())?
        .name(BUS_NAME)?
        .build()
        .await
        .context("claiming org.vcrrr.Monitor1 on the session bus")?;
    log::info!("serving {BUS_NAME}");

    let watcher = tokio::spawn(monitor.clone().watch_clients(conn.clone()));
    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    let mut tick = tokio::time::interval(Duration::from_secs(1));
    loop {
        tokio::select! {
            _ = tick.tick() => {
                if monitor.idle_expired().await {
                    log::info!("idle for {IDLE_EXIT:?}: exiting");
                    break;
                }
            }
            _ = term.recv() => { log::info!("SIGTERM"); break; }
            _ = tokio::signal::ctrl_c() => { log::info!("SIGINT"); break; }
        }
    }
    // Release the name first so a new call activates a fresh instance
    // rather than reaching this one while it shuts down.
    let _ = conn.release_name(BUS_NAME).await;
    monitor.shutdown().await;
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

    #[test]
    fn options_parse_and_validate() {
        let mut m: HashMap<String, OwnedValue> = HashMap::new();
        m.insert("lossless".into(), OwnedValue::from(true));
        m.insert("crf".into(), OwnedValue::from(20u32));
        m.insert("output".into(), Value::from("/tmp/a.mkv").try_into().unwrap());
        let (out, enc) = parse_options(&m).unwrap();
        assert_eq!(out, "/tmp/a.mkv");
        assert_eq!(enc, EncodeOptions { lossless: true, crf: 20 });

        m.insert("crf".into(), OwnedValue::from(99u32));
        assert!(parse_options(&m).is_err());
        m.remove("crf");
        m.insert("bogus".into(), OwnedValue::from(1u32));
        assert!(parse_options(&m).is_err());
    }
}
