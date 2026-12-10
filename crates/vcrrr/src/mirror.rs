// SPDX-License-Identifier: MIT OR Apache-2.0
//! `vcrrr-daemon mirror`: show the main display on the virtual monitor too,
//! at the main display's own resolution, through GNOME's (Mutter's)
//! org.gnome.Mutter.DisplayConfig. GNOME-specific; the recorder itself is
//! not.
//!
//! Mirroring in Mutter is one logical monitor holding several monitors of
//! the same size (refresh rates may differ). The virtual monitor only
//! offers that size after SetResolution, so: ask for the main display's
//! current size, plug the monitor in, then apply a temporary layout that
//! puts it into the primary logical monitor. Temporary layouts are dropped
//! when the monitor set changes, so unplugging restores the previous layout
//! and the main display never changes mode.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use zbus::zvariant::{OwnedValue, Value};

use crate::error::{Error, Result};

fn err(msg: impl Into<String>) -> Error {
    Error::Other(msg.into())
}

/// (connector, vendor, product, serial)
pub type MonitorSpec = (String, String, String, String);
/// (id, width, height, refresh, preferred scale, supported scales, props)
pub type ModeInfo = (String, i32, i32, f64, f64, Vec<f64>, HashMap<String, OwnedValue>);
/// (spec, modes, props)
pub type MonitorInfo = (MonitorSpec, Vec<ModeInfo>, HashMap<String, OwnedValue>);
/// (x, y, scale, transform, primary, monitors, props)
pub type LogicalInfo = (i32, i32, f64, u32, bool, Vec<MonitorSpec>, HashMap<String, OwnedValue>);
/// GetCurrentState: (serial, monitors, logical monitors, props)
pub type State = (u32, Vec<MonitorInfo>, Vec<LogicalInfo>, HashMap<String, OwnedValue>);

/// One logical monitor for ApplyMonitorsConfig: (x, y, scale, transform,
/// primary, [(connector, mode id, props)]).
#[derive(Debug, Clone, PartialEq)]
pub struct LogicalConfig {
    pub x: i32,
    pub y: i32,
    pub scale: f64,
    pub transform: u32,
    pub primary: bool,
    pub monitors: Vec<(String, String)>,
}

#[zbus::proxy(
    interface = "org.gnome.Mutter.DisplayConfig",
    default_service = "org.gnome.Mutter.DisplayConfig",
    default_path = "/org/gnome/Mutter/DisplayConfig"
)]
trait DisplayConfig {
    fn get_current_state(&self) -> zbus::Result<State>;
    #[allow(clippy::type_complexity)]
    fn apply_monitors_config(
        &self,
        serial: u32,
        method: u32,
        logical_monitors: Vec<(i32, i32, f64, u32, bool, Vec<(String, String, HashMap<&str, Value<'_>>)>)>,
        properties: HashMap<&str, Value<'_>>,
    ) -> zbus::Result<()>;
}

/// ApplyMonitorsConfig method: apply without saving; dropped when the
/// monitor set changes.
const METHOD_TEMPORARY: u32 = 1;

fn is_current(mode: &ModeInfo) -> bool {
    matches!(mode.6.get("is-current").map(|v| &**v), Some(Value::Bool(true)))
}

fn current_mode(mon: &MonitorInfo) -> Option<&ModeInfo> {
    mon.1.iter().find(|m| is_current(m))
}

fn monitor<'a>(state: &'a State, connector: &str) -> Option<&'a MonitorInfo> {
    state.1.iter().find(|m| m.0 .0 == connector)
}

/// The monitor to mirror: the first one of the primary logical monitor
/// that is not ours, and its current (id, width, height).
pub fn main_display(state: &State, ours: &str) -> Result<(String, String, u32, u32)> {
    let primary = state.2.iter().find(|l| l.4).ok_or_else(|| err("no primary logical monitor"))?;
    for spec in &primary.5 {
        if spec.0 == ours {
            continue;
        }
        let mon = monitor(state, &spec.0).ok_or_else(|| err(format!("monitor {} not listed", spec.0)))?;
        let mode = current_mode(mon).ok_or_else(|| err(format!("{} has no current mode", spec.0)))?;
        let size = |v: i32| u32::try_from(v).map_err(|_| err(format!("bad mode size in {}", mode.0)));
        return Ok((spec.0.clone(), mode.0.clone(), size(mode.1)?, size(mode.2)?));
    }
    Err(err(format!("the primary logical monitor has no monitor besides {ours}")))
}

/// The id of our monitor's mode of exactly width x height, if listed yet.
pub fn our_mode(state: &State, ours: &str, width: u32, height: u32) -> Option<String> {
    let mon = monitor(state, ours)?;
    mon.1
        .iter()
        .find(|m| u32::try_from(m.1) == Ok(width) && u32::try_from(m.2) == Ok(height))
        .map(|m| m.0.clone())
}

/// The current layout with `ours` moved into the primary logical monitor
/// (as `our_mode`). Every other logical monitor keeps its place and its
/// monitors' current modes; one that held only `ours` disappears.
pub fn mirror_layout(state: &State, ours: &str, our_mode: &str) -> Result<Vec<LogicalConfig>> {
    let mut out = Vec::new();
    for l in &state.2 {
        let mut monitors = Vec::new();
        for spec in &l.5 {
            if spec.0 == ours {
                continue;
            }
            let mon = monitor(state, &spec.0).ok_or_else(|| err(format!("monitor {} not listed", spec.0)))?;
            let mode = current_mode(mon).ok_or_else(|| err(format!("{} has no current mode", spec.0)))?;
            monitors.push((spec.0.clone(), mode.0.clone()));
        }
        if l.4 {
            monitors.push((ours.to_string(), our_mode.to_string()));
        }
        if monitors.is_empty() {
            continue;
        }
        out.push(LogicalConfig { x: l.0, y: l.1, scale: l.2, transform: l.3, primary: l.4, monitors });
    }
    if !out.iter().any(|l| l.primary) {
        return Err(err("no primary logical monitor"));
    }
    Ok(out)
}

/// Our connector's name as GNOME shows it ("Virtual-17"), from sysfs.
pub fn our_connector() -> Result<String> {
    let base = std::path::Path::new("/sys/devices/platform/vcrrr_monitor/drm");
    for card in std::fs::read_dir(base)? {
        let card = card?;
        let card_name = card.file_name().to_string_lossy().into_owned();
        if !card_name.starts_with("card") {
            continue;
        }
        for entry in std::fs::read_dir(card.path())? {
            let name = entry?.file_name().to_string_lossy().into_owned();
            if let Some(conn) = name.strip_prefix(&format!("{card_name}-")) {
                return Ok(conn.to_string());
            }
        }
    }
    Err(err(format!("no vcrrr_monitor connector in {}", base.display())))
}

/// What [`plan`] found: the display to mirror and its size.
#[derive(Debug, Clone)]
pub struct Plan {
    pub main: String,
    pub width: u32,
    pub height: u32,
}

/// Reads the main display's size (step 1, before plugging in).
pub async fn plan(conn: &zbus::Connection, ours: &str) -> Result<Plan> {
    let dc = DisplayConfigProxy::new(conn).await?;
    let state = dc.get_current_state().await?;
    let (main, _, width, height) = main_display(&state, ours)?;
    Ok(Plan { main, width, height })
}

/// Waits for the plugged-in monitor to offer the plan's size, then applies
/// the mirrored layout (step 2, after SetResolution + Open).
pub async fn apply(conn: &zbus::Connection, ours: &str, plan: &Plan) -> Result<()> {
    let dc = DisplayConfigProxy::new(conn).await?;
    let deadline = Instant::now() + Duration::from_secs(10);
    let (state, mode) = loop {
        let state = dc.get_current_state().await?;
        if let Some(m) = our_mode(&state, ours, plan.width, plan.height) {
            break (state, m);
        }
        if Instant::now() >= deadline {
            return Err(err(format!("{ours} did not offer {}x{} within 10 s", plan.width, plan.height)));
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    };
    let layout = mirror_layout(&state, ours, &mode)?;
    let lms = layout
        .into_iter()
        .map(|l| {
            let mons = l.monitors.into_iter().map(|(c, m)| (c, m, HashMap::new())).collect();
            (l.x, l.y, l.scale, l.transform, l.primary, mons)
        })
        .collect();
    dc.apply_monitors_config(state.0, METHOD_TEMPORARY, lms, HashMap::new()).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec(c: &str) -> MonitorSpec {
        (c.into(), "v".into(), "p".into(), "s".into())
    }

    fn mode(id: &str, w: i32, h: i32, current: bool) -> ModeInfo {
        let mut props = HashMap::new();
        if current {
            props.insert("is-current".to_string(), OwnedValue::from(true));
        }
        (id.into(), w, h, 60.0, 1.0, vec![1.0], props)
    }

    /// Main display Virtual-1 at 1504x1046, ours extended to its right at 4K.
    fn extended() -> State {
        let monitors = vec![
            (spec("Virtual-1"), vec![mode("1920x1080@60", 1920, 1080, false), mode("1504x1046@60", 1504, 1046, true)], HashMap::new()),
            (spec("Virtual-17"), vec![mode("3840x2160@30", 3840, 2160, false), mode("1504x1046@30", 1504, 1046, true)], HashMap::new()),
        ];
        let logical = vec![
            (0, 0, 1.0, 0, true, vec![spec("Virtual-1")], HashMap::new()),
            (1504, 0, 1.0, 0, false, vec![spec("Virtual-17")], HashMap::new()),
        ];
        (7, monitors, logical, HashMap::new())
    }

    #[test]
    fn finds_the_main_display_and_our_mode() {
        let s = extended();
        let (main, id, w, h) = main_display(&s, "Virtual-17").unwrap();
        assert_eq!((main.as_str(), id.as_str(), w, h), ("Virtual-1", "1504x1046@60", 1504, 1046));
        assert_eq!(our_mode(&s, "Virtual-17", 1504, 1046).as_deref(), Some("1504x1046@30"));
        assert_eq!(our_mode(&s, "Virtual-17", 1366, 768), None);
    }

    #[test]
    fn mirror_layout_joins_the_primary_and_drops_our_own() {
        let l = mirror_layout(&extended(), "Virtual-17", "1504x1046@30").unwrap();
        assert_eq!(
            l,
            vec![LogicalConfig {
                x: 0,
                y: 0,
                scale: 1.0,
                transform: 0,
                primary: true,
                monitors: vec![("Virtual-1".into(), "1504x1046@60".into()), ("Virtual-17".into(), "1504x1046@30".into())],
            }]
        );
    }

    #[test]
    fn other_displays_keep_their_place() {
        let mut s = extended();
        s.1.push((spec("HDMI-1"), vec![mode("2560x1440@60", 2560, 1440, true)], HashMap::new()));
        s.2.push((-2560, 0, 1.0, 0, false, vec![spec("HDMI-1")], HashMap::new()));
        let l = mirror_layout(&s, "Virtual-17", "m").unwrap();
        assert_eq!(l.len(), 2);
        assert_eq!(l[1].monitors, vec![("HDMI-1".to_string(), "2560x1440@60".to_string())]);
        assert_eq!((l[1].x, l[1].primary), (-2560, false));
    }

    #[test]
    fn no_main_display_is_an_error() {
        let mut s = extended();
        s.2[0].5 = vec![spec("Virtual-17")];
        assert!(main_display(&s, "Virtual-17").is_err());
    }
}
