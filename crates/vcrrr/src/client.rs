// SPDX-License-Identifier: MIT OR Apache-2.0
//! Client of the `vcrrr-daemon` D-Bus service (`org.vcrrr.Monitor1` on the
//! session bus). The service is started on demand by D-Bus activation;
//! nothing needs to be running beforehand. Interface reference:
//! `plans/API.md`.
//!
//! ```no_run
//! # async fn demo() -> vcrrr::Result<()> {
//! use vcrrr::client::{Monitor1Proxy, StartOptions};
//!
//! let conn = zbus::Connection::session().await?;
//! let monitor = Monitor1Proxy::new(&conn).await?;
//! monitor.set_resolution(1920, 1080).await?;   // optional
//! monitor.open().await?;                        // plug the monitor in
//! let file = monitor
//!     .start_recording(StartOptions::new().output("/tmp/demo.mp4").into_dict())
//!     .await?;
//! // ... later
//! let (files, frames, repeated) = monitor.stop_recording().await?;
//! monitor.close().await?;                       // unplug when nobody holds it
//! # Ok(()) }
//! ```

use std::collections::HashMap;

use zbus::zvariant::Value;

use crate::audio::AudioSource;

pub const BUS_NAME: &str = "org.vcrrr.Monitor1";
pub const OBJECT_PATH: &str = "/org/vcrrr/Monitor1";

/// The `org.vcrrr.Monitor1` interface. `Monitor1Proxy::new(&conn)` talks to
/// the service at its well-known name and path.
#[zbus::proxy(
    interface = "org.vcrrr.Monitor1",
    default_service = "org.vcrrr.Monitor1",
    default_path = "/org/vcrrr/Monitor1"
)]
pub trait Monitor1 {
    /// Plug the monitor in (if not already) and hold it for this client
    /// until `close`, or until the client leaves the bus.
    fn open(&self) -> zbus::Result<()>;
    /// Release one `open`. Returns the files of a recording this stopped.
    fn close(&self) -> zbus::Result<Vec<String>>;
    /// Start recording; options from [`StartOptions`]. Returns the output
    /// file.
    fn start_recording(&self, options: HashMap<&str, Value<'_>>) -> zbus::Result<String>;
    /// Stop and finalize: (files, frames written, frames repeated).
    fn stop_recording(&self) -> zbus::Result<(Vec<String>, u64, u64)>;
    fn pause_recording(&self) -> zbus::Result<()>;
    fn resume_recording(&self) -> zbus::Result<()>;
    /// Monitor resolution (`0, 0`: standard modes). Before `open` it applies
    /// at plug-in.
    fn set_resolution(&self, width: u32, height: u32) -> zbus::Result<()>;
    /// Applications playing sound now: (application, binary, pid, media).
    fn list_audio_streams(&self) -> zbus::Result<Vec<(String, String, u32, String)>>;

    /// A recording ended (stopped, last client gone, or failed: `error`).
    #[zbus(signal)]
    fn recording_stopped(&self, files: Vec<String>, frames: u64, repeated: u64, error: String) -> zbus::Result<()>;

    #[zbus(property)]
    fn connected(&self) -> zbus::Result<bool>;
    #[zbus(property)]
    fn recording(&self) -> zbus::Result<bool>;
    #[zbus(property)]
    fn paused(&self) -> zbus::Result<bool>;
    #[zbus(property)]
    fn clients(&self) -> zbus::Result<u32>;
    /// What the monitor shows, "WIDTHxHEIGHT", "" if nothing.
    #[zbus(property)]
    fn resolution(&self) -> zbus::Result<String>;
    #[zbus(property)]
    fn output_file(&self) -> zbus::Result<String>;
    #[zbus(property)]
    fn frames_written(&self) -> zbus::Result<u64>;
    #[zbus(property)]
    fn frames_repeated(&self) -> zbus::Result<u64>;
    #[zbus(property)]
    fn waiting_for_content(&self) -> zbus::Result<bool>;
    #[zbus(property)]
    fn requested_resolution(&self) -> zbus::Result<String>;
}

/// Builder for `StartRecording`'s options dictionary. Unset options take
/// the service's defaults (`~/Videos/vcrrr-<time>.mp4`, H.264 CRF 18,
/// waiting for content after plug-in).
#[derive(Debug, Clone, Default)]
pub struct StartOptions {
    output: Option<String>,
    lossless: Option<bool>,
    crf: Option<u32>,
    wait_for_content: Option<bool>,
    audio: Option<AudioSource>,
}

impl StartOptions {
    pub fn new() -> Self {
        Self::default()
    }

    /// Absolute output path (relative paths are rejected by the service).
    pub fn output(mut self, path: impl Into<String>) -> Self {
        self.output = Some(path.into());
        self
    }

    /// Bit-exact RGB H.264 in MKV.
    pub fn lossless(mut self, on: bool) -> Self {
        self.lossless = Some(on);
        self
    }

    /// x264 CRF for lossy mode, 0-51.
    pub fn crf(mut self, crf: u32) -> Self {
        self.crf = Some(crf);
        self
    }

    /// Skip the compositor's black frames right after plug-in.
    pub fn wait_for_content(mut self, on: bool) -> Self {
        self.wait_for_content = Some(on);
        self
    }

    /// Sound to record: [`AudioSource::System`] (the service's default),
    /// [`AudioSource::None`], or [`AudioSource::Apps`] for only those
    /// applications.
    pub fn audio(mut self, source: AudioSource) -> Self {
        self.audio = Some(source);
        self
    }

    /// The `a{sv}` for `start_recording`.
    pub fn into_dict(self) -> HashMap<&'static str, Value<'static>> {
        let mut m = HashMap::new();
        if let Some(o) = self.output {
            m.insert("output", Value::from(o));
        }
        if let Some(v) = self.lossless {
            m.insert("lossless", Value::from(v));
        }
        if let Some(v) = self.crf {
            m.insert("crf", Value::from(v));
        }
        if let Some(v) = self.wait_for_content {
            m.insert("wait_for_content", Value::from(v));
        }
        match self.audio {
            None => {}
            Some(AudioSource::System) => {
                m.insert("audio", Value::from("system"));
            }
            Some(AudioSource::None) => {
                m.insert("audio", Value::from("none"));
            }
            Some(AudioSource::Apps(apps)) => {
                m.insert("audio", Value::from("apps"));
                m.insert("audio_apps", Value::from(apps));
            }
        }
        m
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn options_dict() {
        let d = StartOptions::new().output("/v/a.mp4").crf(20).into_dict();
        assert_eq!(d.len(), 2);
        assert_eq!(d["output"], Value::from("/v/a.mp4"));
        assert_eq!(d["crf"], Value::from(20u32));
        assert!(StartOptions::new().into_dict().is_empty());
        let d = StartOptions::new().audio(AudioSource::Apps(vec!["firefox".into()])).into_dict();
        assert_eq!(d["audio"], Value::from("apps"));
        assert_eq!(d["audio_apps"], Value::from(vec!["firefox".to_string()]));
        assert_eq!(StartOptions::new().audio(AudioSource::None).into_dict()["audio"], Value::from("none"));
    }
}
