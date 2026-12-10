// SPDX-License-Identifier: MIT OR Apache-2.0
//! Live encoding: raw XRGB8888 frames piped into an `ffmpeg` child process.
//!
//! Needs `ffmpeg` with libx264 on `PATH`.

use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::{AsFd, AsRawFd};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::thread::JoinHandle;

use nix::fcntl::OFlag;

use crate::audio::AudioFormat;
use crate::error::{Error, Result};

/// Size asked for the pipes into ffmpeg (the unprivileged maximum by
/// default).
const PIPE_BYTES: i32 = 1 << 20;

fn set_pipe_size(pipe: &impl AsFd) {
    if let Err(e) = nix::fcntl::fcntl(pipe, nix::fcntl::FcntlArg::F_SETPIPE_SZ(PIPE_BYTES)) {
        log::debug!("F_SETPIPE_SZ: {e}");
    }
}

/// How frames are encoded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EncodeOptions {
    /// Bit-exact H.264 in RGB (libx264rgb, qp 0) into .mkv. Otherwise
    /// H.264 4:2:0 BT.709 at `crf` into fragmented .mp4.
    pub lossless: bool,
    /// x264 constant rate factor (0..=51, lower is better) for lossy mode.
    pub crf: u32,
}

impl Default for EncodeOptions {
    fn default() -> Self {
        Self { lossless: false, crf: 18 }
    }
}

impl EncodeOptions {
    pub fn extension(&self) -> &'static str {
        if self.lossless {
            "mkv"
        } else {
            "mp4"
        }
    }
}

/// ffmpeg arguments for one segment of `width`x`height` frames at `fps`.
/// With `audio`, raw interleaved f32 in that format comes on file
/// descriptor 3 and is muxed in (AAC, or FLAC when lossless).
pub fn ffmpeg_args(
    opts: &EncodeOptions,
    width: u32,
    height: u32,
    fps: u32,
    audio: Option<AudioFormat>,
    out: &Path,
) -> Vec<String> {
    let mut a: Vec<String> = [
        "-hide_banner", "-nostdin", "-loglevel", "error", "-y",
        "-f", "rawvideo", "-pix_fmt", "bgr0",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    a.extend([
        "-video_size".into(),
        format!("{width}x{height}"),
        "-framerate".into(),
        fps.to_string(),
        "-i".into(),
        "pipe:0".into(),
    ]);
    if let Some(af) = audio {
        // The format is given, so no probing: ffmpeg would otherwise read
        // ~5 s of (real-time) audio before touching the video, and the
        // stalled video pipe makes the kernel drop frames.
        a.extend(["-thread_queue_size", "1024", "-probesize", "32", "-analyzeduration", "0", "-f", "f32le"].map(String::from));
        a.extend(["-ar".into(), af.rate.to_string(), "-ac".into(), af.channels.to_string()]);
        a.extend(["-i", "pipe:3", "-map", "0:v", "-map", "1:a"].map(String::from));
        if opts.lossless {
            a.extend(["-c:a", "flac"].map(String::from));
        } else {
            a.extend(["-c:a", "aac", "-b:a", "192k"].map(String::from));
        }
    }
    if opts.lossless {
        // Same bytes in, same bytes out: no colour conversion at all.
        a.extend(["-c:v", "libx264rgb", "-preset", "ultrafast", "-qp", "0"].map(String::from));
    } else {
        // swscale would otherwise convert with BT.601 coefficients and tag
        // nothing, which players read as BT.709: colours shift. Convert to
        // BT.709 limited range and tag all four properties on the frames
        // (setparams): with ffmpeg 8 the frames' unset tags win over the
        // -color_* encoder options. yuv420p needs even dimensions.
        a.extend([
            "-vf".into(),
            "crop=trunc(iw/2)*2:trunc(ih/2)*2,scale=out_color_matrix=bt709:out_range=tv,\
             setparams=colorspace=bt709:color_primaries=bt709:color_trc=bt709:range=tv"
                .into(),
        ]);
        a.extend(
            [
                "-c:v", "libx264", "-preset", "ultrafast", "-pix_fmt", "yuv420p",
                "-colorspace", "bt709", "-color_primaries", "bt709", "-color_trc", "bt709",
                "-color_range", "tv",
                // Fragmented, a fragment every second whatever the keyframe
                // interval (x264 puts one only every 250 frames), each
                // packet flushed: a killed recording is still playable up
                // to its last second.
                "-movflags", "+empty_moov+default_base_moof",
                "-frag_duration", "1000000", "-flush_packets", "1",
            ]
            .map(String::from),
        );
        a.extend(["-crf".into(), opts.crf.min(51).to_string()]);
    }
    a.push(out.to_string_lossy().into_owned());
    a
}

/// One output file being written by an ffmpeg process.
pub struct Encoder {
    child: Child,
    stdin: Option<ChildStdin>,
    /// Write end of ffmpeg's audio input (its fd 3), if it has one.
    audio: Option<File>,
    stderr: Option<JoinHandle<String>>,
    pub path: PathBuf,
    pub width: u32,
    pub height: u32,
}

impl Encoder {
    pub fn spawn(
        opts: &EncodeOptions,
        width: u32,
        height: u32,
        fps: u32,
        audio: Option<AudioFormat>,
        path: PathBuf,
    ) -> Result<Self> {
        let mut cmd = Command::new("ffmpeg");
        cmd.args(ffmpeg_args(opts, width, height, fps, audio, &path))
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        let mut audio_w = None;
        let mut audio_r = None;
        if audio.is_some() {
            // Both ends close-on-exec; the child gets the read end as fd 3.
            let (r, w) = nix::unistd::pipe2(OFlag::O_CLOEXEC).map_err(|e| Error::Encoder(format!("pipe: {e}")))?;
            let rfd = r.as_raw_fd();
            // SAFETY: only async-signal-safe calls between fork and exec.
            unsafe {
                cmd.pre_exec(move || {
                    if rfd == 3 {
                        // dup2(3, 3) would keep FD_CLOEXEC: clear it instead.
                        if libc::fcntl(3, libc::F_SETFD, 0) < 0 {
                            return Err(std::io::Error::last_os_error());
                        }
                    } else if libc::dup2(rfd, 3) < 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                    Ok(())
                });
            }
            let w = File::from(w);
            set_pipe_size(&w);
            // Never block the audio thread on a stalled ffmpeg (it holds
            // the lock the recorder needs to switch segments): it writes
            // in PIPE_BUF chunks, which a non-blocking pipe takes whole or
            // not at all.
            nix::fcntl::fcntl(&w, nix::fcntl::FcntlArg::F_SETFL(OFlag::O_NONBLOCK))
                .map_err(|e| Error::Encoder(format!("O_NONBLOCK: {e}")))?;
            audio_w = Some(w);
            audio_r = Some(r);
        }
        let spawned = cmd.spawn();
        // Our copy of the read end: only ffmpeg reads it.
        drop(audio_r);
        let mut child = spawned.map_err(|e| Error::Encoder(format!("starting ffmpeg (is it installed?): {e}")))?;
        let stdin = child.stdin.take();
        if let Some(pipe) = &stdin {
            // A 33 MB frame through the default 64 KiB pipe is ~500
            // write/wake round trips; 1 MiB cuts that 16-fold.
            set_pipe_size(pipe);
        }
        let mut err = child.stderr.take().ok_or_else(|| Error::Encoder("no stderr pipe".into()))?;
        // Drain stderr so ffmpeg never blocks on it; keep the tail for errors.
        let stderr = std::thread::spawn(move || {
            let mut s = String::new();
            let _ = err.read_to_string(&mut s);
            let tail_start = s.len().saturating_sub(2000);
            let tail_start = (tail_start..s.len()).find(|&i| s.is_char_boundary(i)).unwrap_or(s.len());
            s[tail_start..].to_string()
        });
        log::info!("encoding {width}x{height} to {}", path.display());
        Ok(Self { child, stdin, audio: audio_w, stderr: Some(stderr), path, width, height })
    }

    /// A handle to write raw audio (interleaved f32le) into this
    /// segment, if it was spawned with audio. Drop it before
    /// [`finish`](Self::finish).
    pub fn audio_writer(&self) -> Option<File> {
        self.audio.as_ref().and_then(|f| f.try_clone().ok())
    }

    pub fn write_frame(&mut self, pixels: &[u8]) -> Result<()> {
        let stdin = self.stdin.as_mut().ok_or_else(|| Error::Encoder("encoder already finished".into()))?;
        if let Err(e) = stdin.write_all(pixels) {
            let tail = self.collect_stderr();
            return Err(Error::Encoder(format!("stopped accepting frames ({e}): {}", tail.trim())));
        }
        Ok(())
    }

    fn collect_stderr(&mut self) -> String {
        // Closing its inputs first lets an ffmpeg that is still running exit.
        self.stdin = None;
        self.audio = None;
        let _ = self.child.wait();
        self.stderr.take().and_then(|h| h.join().ok()).unwrap_or_default()
    }

    /// Ends the stream and waits for ffmpeg to finalize the file.
    pub fn finish(mut self) -> Result<PathBuf> {
        self.stdin = None;
        self.audio = None;
        let status = self.child.wait()?;
        let tail = self.stderr.take().and_then(|h| h.join().ok()).unwrap_or_default();
        if !status.success() {
            return Err(Error::Encoder(format!("failed ({status}): {}", tail.trim())));
        }
        Ok(std::mem::take(&mut self.path))
    }
}

impl Drop for Encoder {
    fn drop(&mut self) {
        if self.stdin.is_some() || self.stderr.is_some() {
            let _ = self.collect_stderr();
        }
    }
}

/// Path of segment `index` (0-based): `base` itself, then `stem-2.ext`, ...
pub fn segment_path(base: &Path, index: usize) -> PathBuf {
    if index == 0 {
        return base.to_path_buf();
    }
    let stem = base.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    let name = match base.extension() {
        Some(ext) => format!("{stem}-{}.{}", index + 1, ext.to_string_lossy()),
        None => format!("{stem}-{}", index + 1),
    };
    base.with_file_name(name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn segment_paths() {
        let b = Path::new("/v/rec.mp4");
        assert_eq!(segment_path(b, 0), PathBuf::from("/v/rec.mp4"));
        assert_eq!(segment_path(b, 1), PathBuf::from("/v/rec-2.mp4"));
        assert_eq!(segment_path(Path::new("/v/rec"), 2), PathBuf::from("/v/rec-3"));
    }

    #[test]
    fn lossy_args_tag_bt709_and_fragment() {
        let a = ffmpeg_args(&EncodeOptions::default(), 3840, 2160, 30, None, Path::new("/o.mp4"));
        let s = a.join(" ");
        assert!(s.contains("-pix_fmt bgr0 -video_size 3840x2160 -framerate 30 -i pipe:0"));
        assert!(s.contains("out_color_matrix=bt709"));
        assert!(s.contains("setparams=colorspace=bt709:color_primaries=bt709:color_trc=bt709:range=tv"));
        assert!(s.contains("-colorspace bt709"));
        assert!(s.contains("-crf 18"));
        assert!(s.contains("-frag_duration 1000000"));
        assert!(s.contains("+empty_moov"));
        assert_eq!(a.last().unwrap(), "/o.mp4");
    }

    #[test]
    fn audio_args() {
        let af = Some(AudioFormat { rate: 44_100, channels: 2 });
        let lossy = ffmpeg_args(&EncodeOptions::default(), 1920, 1080, 30, af, Path::new("/o.mp4")).join(" ");
        assert!(lossy.contains("-probesize 32 -analyzeduration 0 -f f32le -ar 44100 -ac 2 -i pipe:3 -map 0:v -map 1:a"));
        assert!(lossy.contains("-c:a aac -b:a 192k"));
        let lossless = EncodeOptions { lossless: true, crf: 18 };
        let l = ffmpeg_args(&lossless, 1920, 1080, 30, af, Path::new("/o.mkv")).join(" ");
        assert!(l.contains("-c:a flac"));
        assert!(!ffmpeg_args(&lossless, 1920, 1080, 30, None, Path::new("/o.mkv")).join(" ").contains("pipe:3"));
    }

    #[test]
    fn lossless_args_skip_conversion() {
        let o = EncodeOptions { lossless: true, crf: 18 };
        let s = ffmpeg_args(&o, 1920, 1080, 30, None, Path::new("/o.mkv")).join(" ");
        assert!(s.contains("libx264rgb"));
        assert!(s.contains("-qp 0"));
        assert!(!s.contains("scale="));
        assert_eq!(o.extension(), "mkv");
    }
}
