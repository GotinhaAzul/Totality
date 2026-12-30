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

    pub fn command(self) -> Result<Command, String> {
        let mut cmd = Command::new("ffmpeg");
        cmd.args(["-nostdin", "-loglevel", "error"]);
        match self {
            Self::Screen if cfg!(target_os = "linux") => {
                let display = std::env::var("DISPLAY").unwrap_or_default();
                if !display.starts_with(':')
                    || display.len() < 2
                    || !display[1..].chars().all(|c| c.is_ascii_digit() || c == '.')
                {
                    return Err("Screen sharing requires a local X11 DISPLAY".into());
                }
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
    worker: tokio::task::JoinHandle<()>,
}

impl Drop for Stream {
    fn drop(&mut self) {
        self.worker.abort();
    }
}

impl Stream {
    pub async fn open(cmd: Command, cancel: CancellationToken) -> Result<Self, String> {
        tokio::select! {
            biased;
            _ = cancel.cancelled()=>Err("Vision cancelled".into()),
            result=tokio::time::timeout(Duration::from_secs(10),Self::start(cmd, cancel.clone()))=>result.map_err(|_|"Vision startup timed out")?
        }
    }

    async fn start(mut cmd: Command, cancel: CancellationToken) -> Result<Self, String> {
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
        let mut reader = child.stdout.take().ok_or("Missing vision pipe")?;
        let first = read_png(&mut reader).await?;
        let (tx, latest) = watch::channel(Ok((Instant::now(), first)));
        let worker = tokio::spawn(async move {
            let _child = child;
            loop {
                tokio::select! {
                    biased;
                    _=cancel.cancelled()=>break,
                    result=read_png(&mut reader)=>{
                        let failed=result.is_err();
                        if tx.send(result.map(|png|(Instant::now(),png))).is_err() || failed {break;}
                    }
                }
            }
        });
        Ok(Self { latest, worker })
    }

    pub fn snapshot(&self) -> Result<Vec<u8>, String> {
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

    #[tokio::test]
    async fn synthetic_ffmpeg_frames_and_cancellation() {
        if std::process::Command::new("ffmpeg")
            .arg("-version")
            .output()
            .is_err()
        {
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
    }
}
