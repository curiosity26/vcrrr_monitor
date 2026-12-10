//! vcrrr-daemon: records the vcrrr_monitor virtual display.
//!
//! `vcrrr-daemon serve` is the D-Bus service (started on demand by D-Bus
//! activation); every other subcommand is a client of it.

mod device;
mod encoder;
mod recorder;
mod service;
mod uapi;

use std::collections::HashMap;
use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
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
    Monitor,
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
    },
    /// Pause the current recording.
    Pause,
    /// Resume the current recording.
    Resume,
    /// Stop the current recording and print its files.
    Stop,
    /// Show the service status.
    Info,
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
}

async fn proxy() -> Result<(zbus::Connection, Monitor1Proxy<'static>)> {
    let conn = zbus::Connection::session().await.context("connecting to the session bus")?;
    // Properties are not cached: the service does not emit change signals.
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
) -> Result<()> {
    let mut opts: HashMap<&str, Value<'_>> = HashMap::new();
    if let Some(o) = output {
        let abs = std::path::absolute(&o).with_context(|| format!("resolving {}", o.display()))?;
        opts.insert("output", Value::from(abs.to_string_lossy().into_owned()));
    }
    opts.insert("lossless", Value::from(lossless));
    opts.insert("crf", Value::from(crf));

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
        // Also return if someone else stopped it (`vcrrr-daemon stop`).
        let stopped_elsewhere = async {
            loop {
                tokio::time::sleep(Duration::from_millis(500)).await;
                if !p.recording().await.unwrap_or(false) {
                    break;
                }
            }
        };
        tokio::select! {
            r = wait => r?,
            _ = tokio::signal::ctrl_c() => eprintln!(),
            _ = stopped_elsewhere => {
                eprintln!("recording was stopped");
                return anyhow::Ok(Vec::new());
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
            if p.paused().await? { " [paused]" } else { "" },
            p.frames_written().await?,
            p.frames_repeated().await?
        );
    } else {
        println!("Recording:  no");
    }
    Ok(())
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

    let (_conn, p) = proxy().await?;
    match cli.cmd {
        Cmd::Serve => unreachable!(),
        Cmd::Monitor => {
            p.open().await?;
            eprintln!("monitor plugged in (Ctrl-C to unplug)");
            tokio::signal::ctrl_c().await?;
            for f in p.close().await? {
                println!("{f}");
            }
        }
        Cmd::Record { output, lossless, crf, duration, delay } => {
            record(&p, output, lossless, crf, duration, delay).await?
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
    }
    Ok(())
}
