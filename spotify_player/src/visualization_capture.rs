//! Feeds the audio visualization from another application's `PipeWire` output,
//! for setups where that application plays the audio instead of the integrated player.

use std::{
    io::Read,
    process::{Command, Stdio},
    sync::Arc,
    time::{Duration, Instant},
};

use anyhow::{Context, Result};
use parking_lot::Mutex;
use serde_json::Value;

use crate::{
    config,
    state::SharedState,
    ui::streaming::{BandAnalyzer, VisBands},
};

const SAMPLE_RATE: u16 = 44_100;
const CHANNELS: usize = 2;
const BYTES_PER_FRAME: usize = CHANNELS * size_of::<f32>();

/// Peak amplitude below which audio counts as silence.
const SILENCE_THRESHOLD: f32 = 1e-4;
/// Silence this long hides the visualization.
const HIDE_AFTER: Duration = Duration::from_secs(2);
/// Silence this long restarts the recorder, in case the application replaced its stream.
const RESTART_AFTER: Duration = Duration::from_secs(5);
const POLL_INTERVAL: Duration = Duration::from_millis(200);
const RETRY_INTERVAL: Duration = Duration::from_secs(1);

/// Starts the capture thread if the configs ask for it.
pub fn start(state: &SharedState) -> Result<()> {
    let Some(app) = config::get_config()
        .app_config
        .audio_visualization_capture_app
        .clone()
        .filter(|app| !app.is_empty())
    else {
        return Ok(());
    };
    let Some(bands) = state.vis_bands.clone() else {
        tracing::warn!(
            "`audio_visualization_capture_app` requires `enable_audio_visualization = true`"
        );
        return Ok(());
    };
    // The integrated player and the capture would otherwise write the same bands.
    if state.is_streaming_enabled() {
        tracing::warn!("`audio_visualization_capture_app` is ignored while streaming is enabled");
        return Ok(());
    }

    std::thread::Builder::new()
        .name("visualization-capture".to_string())
        .spawn(move || run(&app, bands))?;
    Ok(())
}

fn run(app: &str, bands: Arc<Mutex<VisBands>>) {
    let mut visualizer = Visualizer {
        analyzer: BandAnalyzer::new(bands, f32::from(SAMPLE_RATE)),
        last_audible: None,
    };
    let mut last_error = None;

    loop {
        let result = find_stream(app).and_then(|stream| match stream {
            Some(serial) => capture(serial, &mut visualizer),
            None => Ok(()),
        });
        // Only log changes: a persistent failure would otherwise flood the log.
        let error = result.err().map(|err| format!("{err:#}"));
        if error != last_error {
            if let Some(ref err) = error {
                tracing::error!("Failed to capture the audio of `{app}`: {err}");
            }
            last_error = error;
        }

        visualizer.hide_if_silent();
        std::thread::sleep(RETRY_INTERVAL);
    }
}

/// Returns the serial of the `PipeWire` output stream owned by `app`, if any.
fn find_stream(app: &str) -> Result<Option<u64>> {
    let output = Command::new("pw-dump")
        .stdin(Stdio::null())
        .output()
        .context("run `pw-dump`")?;
    if !output.status.success() {
        anyhow::bail!("`pw-dump` exited with {}", output.status);
    }
    parse_stream(&output.stdout, app)
}

fn parse_stream(dump: &[u8], app: &str) -> Result<Option<u64>> {
    const BINARY: &str = "application.process.binary";

    let objects: Vec<Value> = serde_json::from_slice(dump).context("parse `pw-dump` output")?;
    // Native `PipeWire` applications declare their binary on the client, not on the stream.
    let clients: Vec<u64> = objects
        .iter()
        .filter(|o| o["info"]["props"][BINARY] == app)
        .filter(|o| o["type"] == "PipeWire:Interface:Client")
        .filter_map(|o| o["id"].as_u64())
        .collect();

    Ok(objects
        .iter()
        .filter(|o| o["type"] == "PipeWire:Interface:Node")
        .filter(|o| {
            let props = &o["info"]["props"];
            props["media.class"] == "Stream/Output/Audio"
                && (props[BINARY] == app
                    || props["client.id"]
                        .as_u64()
                        .is_some_and(|id| clients.contains(&id)))
        })
        .filter_map(|o| {
            let serial = o["info"]["props"]["object.serial"].as_u64()?;
            Some((o["info"]["state"] == "running", serial))
        })
        .max()
        .map(|(_, serial)| serial))
}

/// Records the stream until it disappears or stays silent for `RESTART_AFTER`.
fn capture(serial: u64, visualizer: &mut Visualizer) -> Result<()> {
    let mut recorder = Command::new("pw-record")
        .args(["--target", &serial.to_string()])
        .args(["--rate", &SAMPLE_RATE.to_string()])
        .args(["--channels", &CHANNELS.to_string()])
        .args(["--format", "f32", "--raw", "--latency", "20ms"])
        // Never let the session manager link the recorder to anything else,
        // such as the microphone, when the target stream is gone.
        .args([
            "--properties",
            "{ node.name = spotify-player-visualization \
               node.dont-reconnect = true \
               node.dont-fallback = true \
               node.dont-move = true }",
        ])
        .arg("-")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .context("run `pw-record`")?;
    let mut stdout = recorder.stdout.take().context("get `pw-record` stdout")?;

    // Reading blocks while the stream is paused, so it happens on its own thread
    // to keep the silence timeouts running.
    let (sender, receiver) = flume::bounded::<Vec<u8>>(64);
    let reader = std::thread::spawn(move || {
        let mut buf = [0; 4096];
        while let Ok(len @ 1..) = stdout.read(&mut buf) {
            if sender.send(buf[..len].to_vec()).is_err() {
                break;
            }
        }
    });

    let started = Instant::now();
    let mut decoder = PcmDecoder::default();
    loop {
        match receiver.recv_timeout(POLL_INTERVAL) {
            Ok(bytes) => visualizer.push(&decoder.decode(&bytes)),
            Err(flume::RecvTimeoutError::Timeout) => {}
            Err(flume::RecvTimeoutError::Disconnected) => break,
        }
        visualizer.hide_if_silent();
        let last_heard = visualizer.last_audible.map_or(started, |t| t.max(started));
        if last_heard.elapsed() >= RESTART_AFTER {
            break;
        }
    }

    // The recorder may have already exited, in which case killing it fails harmlessly.
    let _ = recorder.kill();
    recorder.wait().context("wait for `pw-record`")?;
    drop(receiver);
    if reader.join().is_err() {
        anyhow::bail!("the `pw-record` reader thread panicked");
    }
    Ok(())
}

struct Visualizer {
    analyzer: BandAnalyzer,
    last_audible: Option<Instant>,
}

impl Visualizer {
    fn push(&mut self, samples: &[f32]) {
        if samples.iter().any(|s| s.abs() > SILENCE_THRESHOLD) {
            self.last_audible = Some(Instant::now());
        }
        if self.is_audible() {
            self.analyzer.push(samples.iter().copied());
            self.analyzer.set_active();
        }
    }

    fn hide_if_silent(&mut self) {
        if !self.is_audible() {
            self.analyzer.reset();
        }
    }

    fn is_audible(&self) -> bool {
        self.last_audible.is_some_and(|t| t.elapsed() < HIDE_AFTER)
    }
}

/// Converts interleaved little-endian `f32` PCM into mono samples.
#[derive(Default)]
struct PcmDecoder {
    /// Bytes of a frame split across two reads.
    pending: Vec<u8>,
}

impl PcmDecoder {
    fn decode(&mut self, bytes: &[u8]) -> Vec<f32> {
        self.pending.extend_from_slice(bytes);
        let (frames, rest) = self.pending.as_chunks::<BYTES_PER_FRAME>();
        let rest = rest.len();
        let samples = frames
            .iter()
            .map(|frame| {
                let (values, _) = frame.as_chunks::<{ size_of::<f32>() }>();
                let sum: f32 = values.iter().map(|&b| f32::from_le_bytes(b)).sum();
                sum / CHANNELS as f32
            })
            .collect();
        self.pending.drain(..self.pending.len() - rest);
        samples
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DUMP: &str = r#"[
        {"id": 10, "type": "PipeWire:Interface:Client",
         "info": {"props": {"application.process.binary": "soloist"}}},
        {"id": 11, "type": "PipeWire:Interface:Node", "info": {"state": "running",
         "props": {"media.class": "Stream/Output/Audio", "client.id": 10, "object.serial": 100}}},
        {"id": 12, "type": "PipeWire:Interface:Node", "info": {"state": "idle",
         "props": {"media.class": "Stream/Output/Audio", "client.id": 10, "object.serial": 200}}},
        {"id": 13, "type": "PipeWire:Interface:Node", "info": {"state": "running",
         "props": {"media.class": "Stream/Output/Audio", "application.process.binary": "player",
                   "object.serial": 300}}},
        {"id": 14, "type": "PipeWire:Interface:Node", "info": {"state": "running",
         "props": {"media.class": "Stream/Input/Audio", "client.id": 10, "object.serial": 400}}}
    ]"#;

    #[test]
    fn prefers_the_running_output_stream_of_the_app() {
        assert_eq!(parse_stream(DUMP.as_bytes(), "soloist").unwrap(), Some(100));
    }

    #[test]
    fn matches_the_binary_declared_on_the_stream() {
        assert_eq!(parse_stream(DUMP.as_bytes(), "player").unwrap(), Some(300));
    }

    #[test]
    fn finds_nothing_for_an_absent_app() {
        assert_eq!(parse_stream(DUMP.as_bytes(), "other").unwrap(), None);
    }

    #[test]
    fn decodes_frames_split_across_reads() {
        let bytes: Vec<u8> = [0.5_f32, 0.25, -1.0, 0.0]
            .iter()
            .flat_map(|s| s.to_le_bytes())
            .collect();
        let mut decoder = PcmDecoder::default();
        assert!(decoder.decode(&bytes[..5]).is_empty());
        assert_eq!(decoder.decode(&bytes[5..]), vec![0.375, -0.5]);
    }
}
