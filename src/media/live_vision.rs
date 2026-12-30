//! User-selected FFmpeg capture. Keep only the newest validated frame.
use super::realtime_files::{MAX_PNG_BYTES, decode_png};
use std::{
    process::Stdio,
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncRead, AsyncReadExt},
    process::Command,
    sync::watch,
};
use tokio_util::sync::CancellationToken;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Source {
    Screen,
    Camera,
}

impl Source {
    pub fn label(self) -> &'static str {
        match self {
            Self::Screen if cfg!(target_os = "macos") => "screen 0",
            Self::Screen if cfg!(windows) => "entire desktop",
            Self::Screen => "entire X11 display",
            Self::Camera => "camera /dev/video0",
        }
    }

    pub fn availability(self) -> Result<(), String> {
        match self {
            Self::Screen if cfg!(target_os = "linux") => x11_available(
                &std::env::var("DISPLAY").unwrap_or_default(),
                &std::env::var("WAYLAND_DISPLAY").unwrap_or_default(),
                &std::env::var("XDG_SESSION_TYPE").unwrap_or_default(),
            ),
            Self::Screen if cfg!(any(windows, target_os = "macos")) => Ok(()),
            Self::Camera if cfg!(target_os = "linux") => Ok(()),
            _ => Err("This vision source is unavailable on this platform".into()),
        }
    }

    pub fn command(self) -> Result<Command, String> {
        self.availability()?;
        let mut cmd = Command::new("ffmpeg");
        cmd.args(["-nostdin", "-loglevel", "error"]);
        match self {
            Self::Screen if cfg!(target_os = "linux") => {
                let display = std::env::var("DISPLAY").unwrap_or_default();
                cmd.args(["-f", "x11grab", "-framerate", "4", "-i", &display]);
            }
            Self::Screen if cfg!(windows) => {
                cmd.args(["-f", "gdigrab", "-framerate", "4", "-i", "desktop"]);
            }
            Self::Screen if cfg!(target_os = "macos") => {
                cmd.args([
                    "-f",
                    "avfoundation",
                    "-framerate",
                    "4",
                    "-i",
                    "Capture screen 0:none",
                ]);
            }
            Self::Camera if cfg!(target_os = "linux") => {
                cmd.args(["-f", "v4l2", "-i", "/dev/video0"]);
            }
            _ => return Err("This vision source is unavailable on this platform".into()),
        }
        Ok(cmd)
    }
}

fn x11_available(display: &str, wayland: &str, session: &str) -> Result<(), String> {
    if !wayland.is_empty() || session.eq_ignore_ascii_case("wayland") {
        return Err("Wayland screen sharing is not supported (including XWayland)".into());
    }
    if !display.starts_with(':')
        || display.len() < 2
        || !display[1..].chars().all(|c| c.is_ascii_digit() || c == '.')
    {
        return Err("Screen sharing requires a local X11 DISPLAY".into());
    }
    Ok(())
}

async fn read_png(reader: &mut (impl AsyncRead + Unpin)) -> Result<Vec<u8>, String> {
    let mut bytes = vec![0; 8];
    let closed = |_| "Vision stream closed · check FFmpeg, source and permissions".to_string();
    reader.read_exact(&mut bytes).await.map_err(closed)?;
    loop {
        let size = reader.read_u32().await.map_err(closed)?;
        if size as usize > MAX_PNG_BYTES.saturating_sub(bytes.len() + 12)
            || bytes.len() + 12 > MAX_PNG_BYTES
        {
            return Err("Vision frame too large".into());
        }
        bytes.extend_from_slice(&size.to_be_bytes());
        let start = bytes.len();
        bytes.resize(start + size as usize + 8, 0);
        reader
            .read_exact(&mut bytes[start..])
            .await
            .map_err(closed)?;
        if &bytes[start..start + 4] == b"IEND" {
            return decode_png(bytes).map_err(|e| e.to_string());
        }
    }
}

type Frame = (Instant, Vec<u8>);
pub struct Stream {
    latest: watch::Receiver<Result<Frame, String>>,
    cancel: CancellationToken,
    #[cfg(test)]
    worker: tokio::task::JoinHandle<()>,
    #[cfg(all(test, target_os = "linux"))]
    pid: u32,
}

impl Drop for Stream {
    fn drop(&mut self) {
        // Do not abort the worker: let it terminate and reap the FFmpeg
        // child even when the UI discards a stale generation.
        self.cancel.cancel();
    }
}

impl Stream {
    pub async fn open(mut cmd: Command, cancel: CancellationToken) -> Result<Self, String> {
        if cancel.is_cancelled() {
            return Err("Vision cancelled".into());
        }
        let cancel = cancel.child_token();
        let mut child = cmd
            .args([
                "-an",
                "-vf",
                "fps=4,scale=768:768:force_original_aspect_ratio=decrease",
                "-pix_fmt",
                "rgb24",
                "-c:v",
                "png",
                "-threads",
                "1",
                "-f",
                "image2pipe",
                "pipe:1",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .map_err(|e| format!("Cannot start FFmpeg: {e}"))?;
        #[cfg(all(test, target_os = "linux"))]
        let pid = child.id().expect("vision child pid");
        let Some(mut reader) = child.stdout.take() else {
            let _ = child.kill().await;
            return Err("Missing vision pipe".into());
        };
        // Cancel/time out while we still own the child. Dropping the startup
        // future would request a kill, but would not wait for reaping.
        let first = tokio::select! {
            biased;
            _ = cancel.cancelled() => Err("Vision cancelled".into()),
            result = tokio::time::timeout(Duration::from_secs(10), read_png(&mut reader)) => {
                result.unwrap_or_else(|_| Err("Vision startup timed out".into()))
            }
        };
        let first = match first {
            Ok(frame) => frame,
            Err(error) => {
                let _ = child.kill().await;
                return Err(error);
            }
        };
        let (tx, latest) = watch::channel(Ok((Instant::now(), first)));
        let stop = cancel.clone();
        let worker = tokio::spawn(async move {
            loop {
                tokio::select! {
                    biased;
                    _ = stop.cancelled() => break,
                    result = read_png(&mut reader) => {
                        let failed = result.is_err();
                        if tx.send(result.map(|png| (Instant::now(), png))).is_err() || failed {
                            break;
                        }
                    }
                }
            }
            // Dropping the sender immediately disables any stale snapshot.
            drop(tx);
            let _ = child.kill().await;
        });
        #[cfg(not(test))]
        drop(worker); // Detach, with the stream's token controlling its lifetime.
        Ok(Self {
            latest,
            cancel,
            #[cfg(test)]
            worker,
            #[cfg(all(test, target_os = "linux"))]
            pid,
        })
    }

    pub fn snapshot(&self) -> Result<Vec<u8>, String> {
        if self.cancel.is_cancelled() {
            return Err("Vision cancelled".into());
        }
        let frame = self.latest.borrow();
        let (at, png) = frame.as_ref().map_err(Clone::clone)?;
        if at.elapsed() > Duration::from_secs(1) || self.latest.has_changed().is_err() {
            return Err("Vision stream stalled".into());
        }
        Ok(png.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn invalid_and_truncated_frames_fail_closed() {
        assert!(read_png(&mut &[0; 9][..]).await.is_err());
        assert!(read_png(&mut &[255; 12][..]).await.is_err());
        let token = CancellationToken::new();
        token.cancel();
        assert!(
            matches!(Stream::open(Command::new("missing"),token).await,Err(e) if e=="Vision cancelled")
        );
    }

    #[test]
    fn wayland_or_nonlocal_display_is_never_offered_as_x11_capture() {
        assert!(x11_available(":0", "", "x11").is_ok());
        assert!(x11_available(":0.1", "", "").is_ok());
        assert!(
            x11_available(":0", "wayland-0", "x11")
                .unwrap_err()
                .contains("Wayland")
        );
        assert!(
            x11_available(":0", "", "WAYLAND")
                .unwrap_err()
                .contains("Wayland")
        );
        assert!(x11_available("host:0", "", "x11").is_err());
        assert!(x11_available("", "", "").is_err());
    }

    #[tokio::test]
    async fn synthetic_ffmpeg_frames_and_cancellation() {
        // Mandatory on Linux native CI (see workflow); optional on developer
        // hosts and other platforms without FFmpeg installed.
        if std::process::Command::new("ffmpeg")
            .arg("-version")
            .output()
            .is_err()
        {
            assert!(
                std::env::var_os("TOT_TEST_REQUIRE_FFMPEG").is_none_or(|value| value.is_empty()),
                "FFmpeg required"
            );
            return;
        }
        let mut cmd = Command::new("ffmpeg");
        cmd.args(["-re", "-f", "lavfi", "-i", "testsrc=size=160x100:rate=4"]);
        let token = CancellationToken::new();
        let mut stream = Stream::open(cmd, token.clone()).await.unwrap();
        let first = stream.snapshot().unwrap();
        assert!(first.starts_with(b"\x89PNG"));
        tokio::time::timeout(Duration::from_secs(4), stream.latest.changed())
            .await
            .unwrap()
            .unwrap();
        assert_ne!(stream.snapshot().unwrap(), first);
        token.cancel();
        tokio::time::timeout(Duration::from_secs(2), &mut stream.worker)
            .await
            .unwrap()
            .unwrap();
        assert!(stream.snapshot().is_err());
        #[cfg(target_os = "linux")]
        assert!(
            !std::path::Path::new(&format!("/proc/{}", stream.pid)).exists(),
            "FFmpeg must be reaped"
        );
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn opening_invalid_or_cancelled_frame_reaps_producer() {
        // A shell fixture only writes its PID and then emits malformed bytes
        // or blocks. No physical input is opened.
        for block in [false, true] {
            let tmp = tempfile::tempdir().unwrap();
            let path = tmp.path().join("pid");
            let token = CancellationToken::new();
            let mut cmd = Command::new("sh");
            let script = if block {
                r#"echo $$ > "$1"; exec sleep 30"#
            } else {
                r#"echo $$ > "$1"; printf "not png frame"; exec sleep 30"#
            };
            cmd.args(["-c", script, "fixture"]).arg(&path);
            let opening = tokio::spawn(Stream::open(cmd, token.clone()));
            let pid = tokio::time::timeout(Duration::from_secs(2), async {
                loop {
                    if let Ok(value) = std::fs::read_to_string(&path)
                        && let Ok(pid) = value.trim().parse::<u32>()
                    {
                        break pid;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap();
            if block {
                token.cancel();
            }
            assert!(
                tokio::time::timeout(Duration::from_secs(2), opening)
                    .await
                    .unwrap()
                    .unwrap()
                    .is_err()
            );
            assert!(
                !std::path::Path::new(&format!("/proc/{pid}")).exists(),
                "producer must be reaped"
            );
        }
    }
}
