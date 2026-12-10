// SPDX-License-Identifier: MIT OR Apache-2.0
//! Records the virtual monitor for a few seconds through the vcrrr-daemon
//! D-Bus service (started on demand), printing status changes.
//!
//!     cargo run -p vcrrr --example record_dbus -- /tmp/clip.mp4 5
//!
//! Needs vcrrr-daemon installed (`make install-user`).

use std::time::Duration;

use vcrrr::client::{Monitor1Proxy, StartOptions};

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args().skip(1);
    let out = args.next().unwrap_or_else(|| "/tmp/vcrrr-example.mp4".into());
    let secs: u64 = args.next().map(|s| s.parse()).transpose()?.unwrap_or(5);
    let out = std::path::absolute(&out)?.to_string_lossy().into_owned();

    let conn = zbus::Connection::session().await?;
    let monitor = Monitor1Proxy::new(&conn).await?;

    monitor.open().await?;
    let file = monitor.start_recording(StartOptions::new().output(out).into_dict()).await?;
    println!("recording to {file} for {secs} s");
    tokio::time::sleep(Duration::from_secs(secs)).await;

    let (files, frames, repeated) = monitor.stop_recording().await?;
    println!("{frames} frames ({repeated} repeated) in {files:?}");
    monitor.close().await?;
    Ok(())
}
