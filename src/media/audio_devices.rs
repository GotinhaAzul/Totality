//! Isolate native device-capability probes from the frontend's output.
//! Some CPAL hosts write diagnostics to stderr while listing devices. A PTY
//! combines stdout and stderr, so even a harmless diagnostic can corrupt a
//! native TSP frame. Only the self-process probe owns its backend handles;
//! it never builds a capture or playback stream or loads a user config.

use super::audio::{self, AudioDevice, DeviceDirection};
use anyhow::{Result, bail};
use tokio_util::sync::CancellationToken;

const MAX_DEVICES: usize = 512;
const MAX_NAME_BYTES: usize = 1024;
const MAX_JSON_BYTES: usize = 1024 * 1024;

#[derive(Debug)]
pub(crate) struct DeviceScan {
    pub devices: Vec<AudioDevice>,
    pub diagnostics: bool,
}

fn validate(devices: &[AudioDevice]) -> Result<()> {
    if devices.len() > MAX_DEVICES
        || devices
            .iter()
            .any(|device| device.name.len() > MAX_NAME_BYTES)
    {
        bail!("Audio device list exceeds the supported size");
    }
    Ok(())
}

/// Hidden entry point for the self-process probe. Called before paths,
/// configuration or model discovery; stdout contains only bounded JSON.
pub(crate) fn emit(direction: DeviceDirection) -> Result<()> {
    use std::io::Write as _;
    let devices = audio::list_devices(direction)?;
    validate(&devices)?;
    let bytes = serde_json::to_vec(&devices)?;
    if bytes.len() > MAX_JSON_BYTES {
        bail!("Audio device list exceeds the supported size");
    }
    std::io::stdout().lock().write_all(&bytes)?;
    Ok(())
}

#[cfg(not(feature = "omni-audio"))]
pub(crate) async fn query(
    direction: DeviceDirection,
    cancel: &CancellationToken,
) -> Result<DeviceScan, String> {
    if cancel.is_cancelled() {
        return Err("Audio device discovery cancelled".into());
    }
    // The text-only backend never calls CPAL or emits host diagnostics.
    audio::list_devices(direction)
        .map(|devices| DeviceScan {
            devices,
            diagnostics: false,
        })
        .map_err(|error| error.to_string())
}

#[cfg(feature = "omni-audio")]
pub(crate) async fn query(
    direction: DeviceDirection,
    cancel: &CancellationToken,
) -> Result<DeviceScan, String> {
    use std::process::Stdio;
    use std::time::Duration;
    use tokio::io::{AsyncRead, AsyncReadExt};
    use tokio::process::Command;

    const MAX_DIAGNOSTIC_BYTES: usize = 64 * 1024;
    const TIMEOUT: Duration = Duration::from_secs(5);

    async fn read_bounded(reader: impl AsyncRead + Unpin, limit: usize) -> Result<Vec<u8>, String> {
        let mut bytes = Vec::new();
        reader
            .take(limit as u64 + 1)
            .read_to_end(&mut bytes)
            .await
            .map_err(|_| "Audio device discovery output unreadable".to_string())?;
        if bytes.len() > limit {
            return Err("Audio device discovery output exceeds the supported size".into());
        }
        Ok(bytes)
    }

    fn diagnostic(bytes: &[u8]) -> String {
        let text = String::from_utf8_lossy(bytes);
        let line = text
            .lines()
            .rev()
            .find(|line| line.trim_start().starts_with("error:"))
            .or_else(|| text.lines().rev().find(|line| !line.trim().is_empty()))
            .unwrap_or("");
        crate::sanitize::display(line)
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .chars()
            .take(240)
            .collect()
    }

    if cancel.is_cancelled() {
        return Err("Audio device discovery cancelled".into());
    }
    let exe = std::env::current_exe()
        .map_err(|_| "Audio device discovery executable unavailable".to_string())?;
    let mut command = Command::new(exe);
    command
        .arg("audio-devices")
        .arg(direction.to_string())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    crate::platform::program::quiet_stdin(&mut command);
    let mut child = command
        .spawn()
        .map_err(|_| "Could not start audio device discovery".to_string())?;
    let stdout = child
        .stdout
        .take()
        .ok_or("Audio device discovery stdout unavailable")?;
    let stderr = child
        .stderr
        .take()
        .ok_or("Audio device discovery stderr unavailable")?;
    let result = tokio::select! {
        biased;
        _ = cancel.cancelled() => Err("Audio device discovery cancelled".into()),
        result = tokio::time::timeout(TIMEOUT, async {
            let (stdout, stderr) = tokio::try_join!(
                read_bounded(stdout, MAX_JSON_BYTES),
                read_bounded(stderr, MAX_DIAGNOSTIC_BYTES),
            )?;
            let status = child.wait().await.map_err(|_| "Audio device discovery wait failed".to_string())?;
            Ok::<_, String>((status, stdout, stderr))
        }) => result.map_err(|_| "Audio device discovery timed out".to_string()).and_then(|result| result),
    };
    let (status, stdout, stderr) = match result {
        Ok(output) => output,
        Err(error) => {
            // Reap on cancellation, timeout or an exceeded pipe bound;
            // kill_on_drop covers abrupt task cancellation as well.
            let _ = child.kill().await;
            let _ = child.wait().await;
            return Err(error);
        }
    };
    if !status.success() {
        let message = diagnostic(&stderr);
        return Err(if message.is_empty() {
            "Audio device discovery failed".into()
        } else {
            format!("Audio device discovery failed: {message}")
        });
    }
    let devices: Vec<AudioDevice> = serde_json::from_slice(&stdout)
        .map_err(|_| "Invalid audio device discovery response".to_string())?;
    validate(&devices).map_err(|error| error.to_string())?;
    // Nonfatal host diagnostics are kept out of both terminal streams.
    // The settings panel can still tell the user that probes reported them.
    Ok(DeviceScan {
        devices,
        diagnostics: !stderr.is_empty(),
    })
}

/// Reject an explicitly saved missing or ambiguous device without running
/// the native host's noisy enumeration inside either interactive frontend.
/// Auto deliberately continues to the host's real default-device lookup.
/// The actual stream still validates its selection to cover hotplug races.
pub(crate) async fn check_selected(
    direction: DeviceDirection,
    name: Option<&str>,
    cancel: &CancellationToken,
) -> Result<(), String> {
    let Some(name) = name else {
        return Ok(());
    };
    let devices = query(direction, cancel).await?.devices;
    let count = devices.iter().filter(|device| device.name == name).count();
    match count {
        1 => Ok(()),
        0 => Err(audio::AudioError::DeviceNotFound(direction, name.into()).to_string()),
        _ => Err(audio::AudioError::AmbiguousDevice(direction, name.into()).to_string()),
    }
}
