// SPDX-License-Identifier: MIT OR Apache-2.0
//! Audio capture from PipeWire, for muxing into a recording.
//!
//! - [`AudioSource::System`]: everything the default output plays (its
//!   monitor), following changes of the default output.
//! - [`AudioSource::Apps`]: only the playback streams of the named
//!   applications. A capture stream that PipeWire does not connect by
//!   itself is linked, port by port, to every matching application stream;
//!   a linker thread re-checks the graph every 250 ms, so streams an app
//!   opens later (a new tab, the next track) are picked up too. Everything
//!   else (notification sounds, other apps) never reaches the recording,
//!   and the apps still play to the speakers as usual.
//!
//! Uses the PipeWire command-line tools (`pw-record`, `pw-dump`, `pw-link`,
//! package `pipewire-bin`), so the crate needs no PipeWire library at build
//! time. Audio is raw 48 kHz stereo s16le.

use std::collections::HashSet;
use std::io::Read;
use std::os::fd::AsFd;
use std::process::{Child, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::Duration;

use nix::poll::{poll, PollFd, PollFlags, PollTimeout};
use serde_json::Value;

use crate::error::{Error, Result};

pub const RATE: u32 = 48_000;
pub const CHANNELS: u32 = 2;
/// Bytes per second of the raw stream (s16le stereo).
pub const BYTES_PER_SEC: usize = (RATE * CHANNELS * 2) as usize;

/// What to record.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum AudioSource {
    /// No audio track.
    None,
    /// Everything the default output plays.
    #[default]
    System,
    /// Only these applications. A name matches a stream whose
    /// `application.name` or `application.process.binary` equals it,
    /// ignoring case (e.g. "firefox", "Firefox", "spotify").
    Apps(Vec<String>),
}

/// An application stream currently playing, as listed by [`list_streams`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioStream {
    pub node_id: u32,
    pub application: String,
    pub binary: String,
    pub pid: u32,
    /// What it plays, if it says (`media.name`).
    pub media: String,
}

fn props(o: &Value) -> Option<&serde_json::Map<String, Value>> {
    o.get("info")?.get("props")?.as_object()
}

fn prop_str<'a>(p: &'a serde_json::Map<String, Value>, k: &str) -> &'a str {
    p.get(k).and_then(Value::as_str).unwrap_or("")
}

fn prop_u32(p: &serde_json::Map<String, Value>, k: &str) -> u32 {
    match p.get(k) {
        Some(Value::Number(n)) => n.as_u64().and_then(|v| u32::try_from(v).ok()).unwrap_or(0),
        Some(Value::String(s)) => s.parse().unwrap_or(0),
        _ => 0,
    }
}

fn direction(o: &Value) -> &str {
    o.get("info").and_then(|i| i.get("direction")).and_then(Value::as_str).unwrap_or("")
}

fn is_type(o: &Value, t: &str) -> bool {
    o.get("type").and_then(Value::as_str) == Some(t)
}

fn obj_id(o: &Value) -> u32 {
    o.get("id").and_then(Value::as_u64).and_then(|v| u32::try_from(v).ok()).unwrap_or(0)
}

/// Playback streams in a `pw-dump` graph.
pub fn streams_in(graph: &[Value]) -> Vec<AudioStream> {
    graph
        .iter()
        .filter(|o| is_type(o, "PipeWire:Interface:Node"))
        .filter_map(|o| {
            let p = props(o)?;
            (prop_str(p, "media.class") == "Stream/Output/Audio").then(|| AudioStream {
                node_id: obj_id(o),
                application: prop_str(p, "application.name").to_string(),
                binary: prop_str(p, "application.process.binary").to_string(),
                pid: prop_u32(p, "application.process.id"),
                media: prop_str(p, "media.name").to_string(),
            })
        })
        .collect()
}

/// Does this stream belong to one of `apps`?
pub fn matches(stream: &AudioStream, apps: &[String]) -> bool {
    apps.iter().any(|a| {
        let a = a.trim();
        !a.is_empty() && (stream.application.eq_ignore_ascii_case(a) || stream.binary.eq_ignore_ascii_case(a))
    })
}

/// Which of our two input channels an output channel goes to: stereo maps
/// straight, mono and centre to both, surround to its side.
fn targets(channel: &str) -> &'static [&'static str] {
    match channel {
        "FL" | "RL" | "SL" | "FLC" => &["FL"],
        "FR" | "RR" | "SR" | "FRC" => &["FR"],
        "MONO" | "FC" | "RC" => &["FL", "FR"],
        _ => &[],
    }
}

/// (output port, input port) pairs linking every output port of the
/// streams matching `apps` to the input ports of the node named `capture`.
pub fn links_for(graph: &[Value], apps: &[String], capture: &str) -> Vec<(u32, u32)> {
    let sources: HashSet<u32> =
        streams_in(graph).into_iter().filter(|s| matches(s, apps)).map(|s| s.node_id).collect();
    let capture_nodes: HashSet<u32> = graph
        .iter()
        .filter(|o| is_type(o, "PipeWire:Interface:Node"))
        .filter(|o| props(o).is_some_and(|p| prop_str(p, "node.name") == capture))
        .map(obj_id)
        .collect();
    let ports: Vec<(&Value, &serde_json::Map<String, Value>)> = graph
        .iter()
        .filter(|o| is_type(o, "PipeWire:Interface:Port"))
        .filter_map(|o| props(o).map(|p| (o, p)))
        .collect();
    let inputs: Vec<(String, u32)> = ports
        .iter()
        .filter(|(o, p)| direction(o) == "input" && capture_nodes.contains(&prop_u32(p, "node.id")))
        .map(|(o, p)| (prop_str(p, "audio.channel").to_string(), obj_id(o)))
        .collect();
    let mut out = Vec::new();
    for (o, p) in &ports {
        if direction(o) != "output" || !sources.contains(&prop_u32(p, "node.id")) {
            continue;
        }
        for want in targets(prop_str(p, "audio.channel")) {
            for (ch, input) in &inputs {
                if ch == want {
                    out.push((obj_id(o), *input));
                }
            }
        }
    }
    out
}

/// The current PipeWire graph (`pw-dump`).
pub fn graph() -> Result<Vec<Value>> {
    let out = Command::new("pw-dump")
        .stderr(Stdio::null())
        .output()
        .map_err(|e| Error::Audio(format!("running pw-dump (is pipewire-bin installed?): {e}")))?;
    if !out.status.success() {
        return Err(Error::Audio(format!("pw-dump failed ({})", out.status)));
    }
    serde_json::from_slice(&out.stdout).map_err(|e| Error::Audio(format!("parsing pw-dump: {e}")))
}

/// Application playback streams right now (to pick names for
/// [`AudioSource::Apps`]).
pub fn list_streams() -> Result<Vec<AudioStream>> {
    Ok(streams_in(&graph()?))
}

static CAPTURE_SEQ: AtomicU32 = AtomicU32::new(0);

/// A running capture: raw PCM from [`read`](Self::read) until dropped.
pub struct AudioCapture {
    child: Child,
    stdout: Option<ChildStdout>,
    stop: Arc<AtomicBool>,
    linker: Option<JoinHandle<()>>,
}

impl AudioCapture {
    /// Starts capturing `source` (not [`AudioSource::None`]).
    pub fn start(source: &AudioSource) -> Result<Self> {
        let name = format!("vcrrr-capture-{}-{}", std::process::id(), CAPTURE_SEQ.fetch_add(1, Ordering::Relaxed));
        let node_props = match source {
            AudioSource::None => return Err(Error::Audio("no audio source".into())),
            // The default sink's monitor, following default-sink changes.
            AudioSource::System => format!("{{ node.name = \"{name}\", stream.capture.sink = true }}"),
            // Linked by hand to the apps' streams only.
            AudioSource::Apps(_) => format!("{{ node.name = \"{name}\", node.autoconnect = false }}"),
        };
        let mut child = Command::new("pw-record")
            .args(["--raw", "--format", "s16", "--rate", &RATE.to_string(), "--channels", &CHANNELS.to_string()])
            .args(["-P", &node_props, "-"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| Error::Audio(format!("starting pw-record (is pipewire-bin installed?): {e}")))?;
        let stdout = child.stdout.take();

        let stop = Arc::new(AtomicBool::new(false));
        let linker = match source {
            AudioSource::Apps(apps) => {
                let (apps, stop2, name2) = (apps.clone(), stop.clone(), name.clone());
                Some(
                    std::thread::Builder::new()
                        .name("vcrrr-audio-linker".into())
                        .spawn(move || link_loop(&apps, &name2, &stop2))?,
                )
            }
            _ => None,
        };
        log::info!("audio capture {name}: {source:?}");
        Ok(Self { child, stdout, stop, linker })
    }

    /// Reads raw PCM; `Ok(0)` when the capture ended.
    pub fn read(&mut self, buf: &mut [u8]) -> Result<usize> {
        match &mut self.stdout {
            Some(s) => Ok(s.read(buf)?),
            None => Ok(0),
        }
    }

    /// Like [`read`](Self::read), but gives up after `timeout` with
    /// `Ok(None)`: PipeWire delivers nothing while nothing plays.
    pub fn read_timeout(&mut self, buf: &mut [u8], timeout: Duration) -> Result<Option<usize>> {
        let Some(s) = &mut self.stdout else { return Ok(Some(0)) };
        let ms = u16::try_from(timeout.as_millis()).unwrap_or(u16::MAX);
        let mut fds = [PollFd::new(s.as_fd(), PollFlags::POLLIN)];
        match poll(&mut fds, PollTimeout::from(ms)) {
            Ok(0) => Ok(None),
            Ok(_) => Ok(Some(s.read(buf)?)),
            Err(nix::errno::Errno::EINTR) => Ok(None),
            Err(e) => Err(Error::Audio(format!("poll: {e}"))),
        }
    }
}

/// Keeps every matching application stream linked to our capture node.
fn link_loop(apps: &[String], capture: &str, stop: &AtomicBool) {
    let mut linked: HashSet<(u32, u32)> = HashSet::new();
    while !stop.load(Ordering::Relaxed) {
        match graph() {
            Ok(g) => {
                let want: HashSet<(u32, u32)> = links_for(&g, apps, capture).into_iter().collect();
                for &(o, i) in want.difference(&linked) {
                    let ok = Command::new("pw-link")
                        .args([o.to_string(), i.to_string()])
                        .stdout(Stdio::null())
                        .stderr(Stdio::null())
                        .status()
                        .is_ok_and(|s| s.success());
                    // A failure is usually "already linked" or a port that
                    // just went away; the next round sorts it out.
                    if ok {
                        log::debug!("linked port {o} -> {i}");
                    }
                }
                // Ports that vanished take their links with them.
                linked = want;
            }
            Err(e) => log::warn!("audio linker: {e}"),
        }
        std::thread::sleep(Duration::from_millis(250));
    }
}

impl Drop for AudioCapture {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        self.stdout = None;
        let _ = self.child.kill();
        let _ = self.child.wait();
        if let Some(t) = self.linker.take() {
            let _ = t.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn node(id: u32, props: Value) -> Value {
        json!({ "id": id, "type": "PipeWire:Interface:Node", "info": { "props": props } })
    }

    fn port(id: u32, node: u32, dir: &str, ch: &str) -> Value {
        json!({ "id": id, "type": "PipeWire:Interface:Port",
                "info": { "direction": dir, "props": { "node.id": node, "audio.channel": ch } } })
    }

    fn graph() -> Vec<Value> {
        vec![
            node(10, json!({ "media.class": "Stream/Output/Audio", "application.name": "Firefox",
                             "application.process.binary": "firefox", "application.process.id": "4242",
                             "media.name": "Video" })),
            node(11, json!({ "media.class": "Stream/Output/Audio", "application.name": "GNOME Shell",
                             "application.process.binary": "gnome-shell" })),
            node(12, json!({ "media.class": "Stream/Output/Audio", "application.name": "mpv",
                             "application.process.binary": "mpv" })),
            node(20, json!({ "media.class": "Stream/Input/Audio", "node.name": "vcrrr-capture-1-0" })),
            port(100, 10, "output", "FL"),
            port(101, 10, "output", "FR"),
            port(110, 11, "output", "FL"),
            port(111, 11, "output", "FR"),
            port(120, 12, "output", "MONO"),
            port(200, 20, "input", "FL"),
            port(201, 20, "input", "FR"),
        ]
    }

    #[test]
    fn lists_streams() {
        let s = streams_in(&graph());
        assert_eq!(s.len(), 3);
        assert_eq!(s[0].application, "Firefox");
        assert_eq!((s[0].binary.as_str(), s[0].pid, s[0].media.as_str()), ("firefox", 4242, "Video"));
    }

    #[test]
    fn matching_is_by_name_or_binary_ignoring_case() {
        let s = streams_in(&graph());
        assert!(matches(&s[0], &["firefox".into()]));
        assert!(matches(&s[0], &["FIREFOX".into()]));
        assert!(!matches(&s[1], &["firefox".into()]));
        assert!(!matches(&s[0], &["".into()]));
    }

    #[test]
    fn links_only_the_chosen_apps() {
        let mut l = links_for(&graph(), &["firefox".into()], "vcrrr-capture-1-0");
        l.sort();
        assert_eq!(l, vec![(100, 200), (101, 201)]);
        // The notification sounds (GNOME Shell) are never linked.
        assert!(links_for(&graph(), &["firefox".into()], "vcrrr-capture-1-0")
            .iter()
            .all(|(o, _)| *o != 110 && *o != 111));
    }

    #[test]
    fn mono_goes_to_both_channels() {
        let mut l = links_for(&graph(), &["mpv".into()], "vcrrr-capture-1-0");
        l.sort();
        assert_eq!(l, vec![(120, 200), (120, 201)]);
    }

    #[test]
    fn no_capture_node_no_links() {
        assert!(links_for(&graph(), &["firefox".into()], "other").is_empty());
    }
}
