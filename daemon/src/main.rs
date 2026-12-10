//! vcrrr-daemon: records the vcrrr_monitor virtual display.
//!
//! `vcrrr-daemon serve` is the D-Bus service (started on demand by D-Bus
//! activation); every other subcommand is a client of it.

mod device;
mod encoder;
mod mirror;
mod recorder;
mod service;
mod uapi;

use std::collections::HashMap;
use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use futures_util::StreamExt;
use zbus::zvariant::Value;

#[derive(Parser)]
#[command(version, about = "Record the vcrrr_monitor virtual display")]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Run the D-Bus service (normally started by D-Bus activation).
    Serve,
    /// Plug the virtual monitor in and keep it until Ctrl-C.
    Monitor {
        /// Monitor resolution, e.g. 1366x768 (default: 3840x2160).
        #[arg(long, value_parser = parse_size)]
        size: Option<(u32, u32)>,
    },
    /// Mirror the main display onto the virtual monitor, at the main
    /// display's own resolution, until Ctrl-C (GNOME only). Record it with
    /// `record` from another terminal.
    Mirror,
    /// Record the virtual monitor until Ctrl-C, `stop`, or --duration.
    Record {
        /// Output file (default ~/Videos/vcrrr-<time>.mp4, or .mkv with
        /// --lossless).
        #[arg(short, long)]
        output: Option<PathBuf>,
        /// Bit-exact H.264 RGB (qp 0) into .mkv instead of H.264 CRF.
        #[arg(long)]
        lossless: bool,
        /// x264 CRF for lossy mode, 0-51, lower is better.
        #[arg(long, default_value_t = 18, value_parser = clap::value_parser!(u32).range(0..=51))]
        crf: u32,
        /// Stop after this many seconds.
        #[arg(long)]
        duration: Option<f64>,
        /// Seconds between plugging the monitor in and starting to record,
        /// e.g. to move windows onto it.
        #[arg(long, default_value_t = 0.0)]
        delay: f64,
        /// Record from the first frame, even the compositor's black
        /// placeholder right after plug-in.
        #[arg(long)]
        no_wait: bool,
        /// Monitor resolution if this plugs it in, e.g. 1366x768.
        #[arg(long, value_parser = parse_size)]
        size: Option<(u32, u32)>,
    },
    /// Pause the current recording.
    Pause,
    /// Resume the current recording.
    Resume,
    /// Stop the current recording and print its files.
    Stop,
    /// Show the service status.
    Info,
    /// Print property changes and RecordingStopped signals until Ctrl-C.
    Watch,
}

#[zbus::proxy(
    interface = "org.vcrrr.Monitor1",
    default_service = "org.vcrrr.Monitor1",
    default_path = "/org/vcrrr/Monitor1"
)]
trait Monitor1 {
    fn open(&self) -> zbus::Result<()>;
    fn close(&self) -> zbus::Result<Vec<String>>;
    fn start_recording(&self, options: HashMap<&str, Value<'_>>) -> zbus::Result<String>;
    fn stop_recording(&self) -> zbus::Result<(Vec<String>, u64, u64)>;
    fn pause_recording(&self) -> zbus::Result<()>;
    fn resume_recording(&self) -> zbus::Result<()>;
    fn set_resolution(&self, width: u32, height: u32) -> zbus::Result<()>;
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

async fn proxy() -> Result<(zbus::Connection, Monitor1Proxy<'static>)> {
    let conn = zbus::Connection::session().await.context("connecting to the session bus")?;
    // No property cache: commands read each value once, and `watch` uses
    // the PropertiesChanged signal directly.
    let p = Monitor1Proxy::builder(&conn)
        .cache_properties(zbus::proxy::CacheProperties::No)
        .build()
        .await?;
    Ok((conn, p))
}

fn secs(s: f64) -> Result<Duration> {
    Duration::try_from_secs_f64(s).context("invalid number of seconds")
}

async fn record(
    p: &Monitor1Proxy<'_>,
    output: Option<PathBuf>,
    lossless: bool,
    crf: u32,
    duration: Option<f64>,
    delay: f64,
    no_wait: bool,
) -> Result<()> {
    let mut opts: HashMap<&str, Value<'_>> = HashMap::new();
    if let Some(o) = output {
        let abs = std::path::absolute(&o).with_context(|| format!("resolving {}", o.display()))?;
        opts.insert("output", Value::from(abs.to_string_lossy().into_owned()));
    }
    opts.insert("lossless", Value::from(lossless));
    opts.insert("crf", Value::from(crf));
    opts.insert("wait_for_content", Value::from(!no_wait));

    // Subscribe before starting, so a quick failure is not missed.
    let mut stopped = p.receive_recording_stopped().await?;
    p.open().await?;
    let result = async {
        if delay > 0.0 {
            eprintln!("monitor plugged in; recording starts in {delay} s");
            tokio::time::sleep(secs(delay)?).await;
        }
        let file = p.start_recording(opts).await?;
        eprintln!("recording to {file} (Ctrl-C to stop)");
        let wait = async {
            match duration {
                Some(d) => tokio::time::sleep(secs(d)?).await,
                None => std::future::pending::<()>().await,
            }
            anyhow::Ok(())
        };
        tokio::select! {
            r = wait => r?,
            _ = tokio::signal::ctrl_c() => eprintln!(),
            // Stopped by someone else (`vcrrr-daemon stop`) or failed.
            sig = stopped.next() => {
                let sig = sig.context("signal stream ended")?;
                let a = sig.args()?;
                anyhow::ensure!(a.error.is_empty(), "recording failed: {} (files: {:?})", a.error, a.files);
                eprintln!("recording was stopped: {} frames ({} repeated)", a.frames, a.repeated);
                return anyhow::Ok(a.files.clone());
            }
        }
        let (files, frames, repeated) = p.stop_recording().await?;
        eprintln!("{frames} frames ({repeated} repeated for missed frames)");
        anyhow::Ok(files)
    }
    .await;
    // Always release our hold on the monitor.
    let closed = p.close().await;
    for f in result? {
        println!("{f}");
    }
    closed?;
    Ok(())
}

async fn info(p: &Monitor1Proxy<'_>) -> Result<()> {
    let res = p.resolution().await?;
    println!("Device:     {}", uapi::DEVICE_PATH);
    println!("Monitor:    {}", if p.connected().await? { "plugged in" } else { "unplugged" });
    println!("Showing:    {}", if res.is_empty() { "nothing" } else { &res });
    println!("Clients:    {}", p.clients().await?);
    if p.recording().await? {
        println!(
            "Recording:  {}{} ({} frames, {} repeated)",
            p.output_file().await?,
            if p.paused().await? {
                " [paused]"
            } else if p.waiting_for_content().await? {
                " [waiting for the monitor to show content]"
            } else {
                ""
            },
            p.frames_written().await?,
            p.frames_repeated().await?
        );
    } else {
        println!("Recording:  no");
    }
    Ok(())
}

/// "WIDTHxHEIGHT" -> (width, height).
fn parse_size(s: &str) -> Result<(u32, u32), String> {
    let (w, h) = s.split_once(['x', 'X']).ok_or("expected WIDTHxHEIGHT, e.g. 1366x768")?;
    let w = w.trim().parse().map_err(|_| format!("bad width in {s}"))?;
    let h = h.trim().parse().map_err(|_| format!("bad height in {s}"))?;
    service::validate_resolution(w, h).map_err(|e| e.to_string())?;
    Ok((w, h))
}

async fn mirror_cmd(conn: &zbus::Connection, p: &Monitor1Proxy<'_>) -> Result<()> {
    let ours = mirror::our_connector()?;
    let plan = mirror::plan(conn, &ours).await?;
    p.set_resolution(plan.width, plan.height).await?;
    p.open().await?;
    let applied = mirror::apply(conn, &ours, &plan).await;
    if let Err(e) = applied {
        let _ = p.close().await;
        return Err(e);
    }
    eprintln!(
        "mirroring {} ({}x{}) to {ours} (Ctrl-C to stop)",
        plan.main, plan.width, plan.height
    );
    tokio::signal::ctrl_c().await?;
    // Unplugging drops the temporary layout: GNOME restores the old one.
    for f in p.close().await? {
        println!("{f}");
    }
    Ok(())
}

/// Prints every PropertiesChanged and RecordingStopped from the service.
async fn watch(conn: &zbus::Connection, p: &Monitor1Proxy<'_>) -> Result<()> {
    let props = zbus::fdo::PropertiesProxy::builder(conn)
        .destination(service::BUS_NAME)?
        .path(service::OBJECT_PATH)?
        .build()
        .await?;
    let mut changes = props.receive_properties_changed().await?;
    let mut stopped = p.receive_recording_stopped().await?;
    eprintln!("watching {} (Ctrl-C to stop)", service::BUS_NAME);
    loop {
        tokio::select! {
            Some(c) = changes.next() => {
                let a = c.args()?;
                let mut kv: Vec<String> =
                    a.changed_properties().iter().map(|(k, v)| format!("{k}={v}")).collect();
                kv.sort();
                println!("changed: {}", kv.join(" "));
            }
            Some(s) = stopped.next() => {
                let a = s.args()?;
                println!(
                    "RecordingStopped: frames={} repeated={} error={:?} files={:?}",
                    a.frames, a.repeated, a.error, a.files
                );
            }
            _ = tokio::signal::ctrl_c() => return Ok(()),
        }
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info"))
        .format_timestamp_millis()
        .init();
    let cli = Cli::parse();

    if let Cmd::Serve = cli.cmd {
        return service::serve().await;
    }

    let (conn, p) = proxy().await?;
    match cli.cmd {
        Cmd::Serve => unreachable!(),
        Cmd::Monitor { size } => {
            if let Some((w, h)) = size {
                p.set_resolution(w, h).await?;
            }
            p.open().await?;
            eprintln!("monitor plugged in (Ctrl-C to unplug)");
            tokio::signal::ctrl_c().await?;
            for f in p.close().await? {
                println!("{f}");
            }
        }
        Cmd::Mirror => mirror_cmd(&conn, &p).await?,
        Cmd::Record { output, lossless, crf, duration, delay, no_wait, size } => {
            if let Some((w, h)) = size {
                p.set_resolution(w, h).await?;
            }
            record(&p, output, lossless, crf, duration, delay, no_wait).await?
        }
        Cmd::Pause => p.pause_recording().await?,
        Cmd::Resume => p.resume_recording().await?,
        Cmd::Stop => {
            let (files, frames, repeated) = p.stop_recording().await?;
            eprintln!("{frames} frames ({repeated} repeated for missed frames)");
            for f in files {
                println!("{f}");
            }
        }
        Cmd::Info => info(&p).await?,
        Cmd::Watch => watch(&conn, &p).await?,
    }
    Ok(())
}

#[cfg(test)]
mod cli_tests {
    use super::parse_size;

    #[test]
    fn sizes() {
        assert_eq!(parse_size("1366x768"), Ok((1366, 768)));
        assert_eq!(parse_size("1920X1080"), Ok((1920, 1080)));
        assert!(parse_size("1920").is_err());
        assert!(parse_size("axb").is_err());
        assert!(parse_size("7680x4320").is_err());
    }
}
