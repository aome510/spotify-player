use super::config;
use crate::state::SharedState;
use librespot_playback::{
    audio_backend::{Sink, SinkResult},
    convert::Converter,
    decoder::AudioPacket,
};
use parking_lot::Mutex;
use ratatui::{
    layout::Rect,
    style::{Color, Style},
    widgets::{Bar, BarChart, BarGroup},
    Frame,
};
use rustfft::{num_complex::Complex, FftPlanner};
use std::collections::VecDeque;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// 4096 samples give 10.8 Hz bins at 44.1 kHz, enough to tell the bass bands apart.
const FFT_SIZE: usize = 4096;
/// New samples consumed per FFT frame (2.9 ms at 44.1 kHz).
const HOP_SIZE: usize = 128;
const NUM_BANDS: usize = 128;
/// Frequency range covered by the bands. Music has little content above 16 kHz.
const MIN_FREQ: f32 = 30.0;
const MAX_FREQ: f32 = 16_000.0;
/// Bands are tilted by +3 dB per octave around this frequency. Music loses about
/// that much as frequency rises, so without the tilt the chart always leans left.
const TILT_PIVOT_FREQ: f32 = 1_000.0;
const SAMPLE_RATE: f32 = librespot_playback::SAMPLE_RATE as f32;
const MAX_OUTPUT_LATENCY: Duration = Duration::from_secs(5);
/// Bound drift between the device clock and the monotonic clock during gapless playback.
const MAX_BACKEND_QUEUE: Duration = Duration::from_secs(1);
/// Keep another second of history for slow renders, even at the maximum delay.
const MAX_PENDING_FRAMES: usize = ((MAX_OUTPUT_LATENCY.as_secs() + MAX_BACKEND_QUEUE.as_secs() + 1)
    as usize
    * librespot_playback::SAMPLE_RATE as usize)
    .div_ceil(HOP_SIZE);

/// Height (in terminal rows) reserved for the audio visualization bar chart.
pub const VIS_HEIGHT: u16 = 8;

/// Per-hop decay of each band: 10% is left after 0.44 s.
const DECAY_FACTOR: f32 = 0.985;
/// Per-hop decay of the peak that bar heights are normalized against: 10% is left
/// after 4.5 s, so a quiet passage draws lower bars instead of filling the chart.
const DECAY_FACTOR_PEAK: f32 = 0.9985;

fn samples_duration(samples: usize) -> Duration {
    Duration::from_secs_f32(samples as f32 / SAMPLE_RATE)
}

/// `per_hop` decay compounded over `elapsed`.
fn decay(per_hop: f32, elapsed: Duration) -> f32 {
    per_hop.powf(elapsed.as_secs_f32() * SAMPLE_RATE / HOP_SIZE as f32)
}

/// Shared by one connection's sink and event handler, and by the UI while current.
pub type SharedVisBands = Arc<Mutex<VisBands>>;

/// Frequency bands for one streaming connection.
pub struct VisBands {
    values: [f32; NUM_BANDS],
    /// Playback time of the last frame merged into `values`.
    updated_at: Instant,
    /// Slowly decaying peak that bar heights are normalized against.
    peak_envelope: f32,
    /// `true` while librespot is playing. The UI hides the chart otherwise.
    pub is_active: bool,
    /// Analyzed frames with the time their audio plays, oldest first.
    pending: VecDeque<(Instant, [f32; NUM_BANDS])>,
}

impl Default for VisBands {
    fn default() -> Self {
        Self {
            values: [0.0; NUM_BANDS],
            updated_at: Instant::now(),
            peak_envelope: 1e-6,
            is_active: false,
            pending: VecDeque::new(),
        }
    }
}

impl VisBands {
    fn push(&mut self, due: Instant, bands: &[f32; NUM_BANDS]) {
        // Capping a burst of writes at the backend limit can overlap adjacent packets.
        let due = self.pending.back().map_or(due, |(last, _)| due.max(*last));
        if self.pending.len() == MAX_PENDING_FRAMES {
            self.pending.pop_front();
        }
        self.pending.push_back((due, *bands));
    }

    /// Merges every pending frame whose audio has played by `now`.
    fn advance(&mut self, now: Instant) {
        while let Some(&(due, fresh)) = self.pending.front() {
            if due > now {
                break;
            }
            self.pending.pop_front();
            let elapsed = due.saturating_duration_since(self.updated_at);
            let band_decay = decay(DECAY_FACTOR, elapsed);
            for (stored, fresh) in self.values.iter_mut().zip(fresh.iter()) {
                *stored = (*stored * band_decay).max(*fresh);
            }
            let frame_peak = fresh.iter().copied().fold(0.0_f32, f32::max);
            self.peak_envelope =
                (self.peak_envelope * decay(DECAY_FACTOR_PEAK, elapsed)).max(frame_peak);
            self.updated_at = due;
        }
    }
}

/// An audio sink wrapper that computes frequency bands from the decoded audio
/// and forwards every packet unchanged to the real backend.
///
/// Frame times estimate when queued audio will play. The sink cannot observe
/// the output clock, so resampling can cause drift during continuous playback.
pub struct VisualizationSink {
    inner: Box<dyn Sink>,
    /// Mono samples not yet consumed by a hop. The last one plays at `queued_until`.
    sample_buf: VecDeque<f32>,
    bands: SharedVisBands,
    fft: Arc<dyn rustfft::Fft<f32>>,
    hann_window: Vec<f32>,
    fft_buf: Vec<Complex<f32>>,
    fft_scratch: Vec<Complex<f32>>,
    magnitudes: Vec<f32>,
    band_weights: Vec<Vec<(usize, f32)>>,
    new_bands: [f32; NUM_BANDS],
    smooth_scratch: [f32; NUM_BANDS],
    packet_bands: Vec<(Instant, [f32; NUM_BANDS])>,
    /// Estimated time at which all audio written so far has played.
    queued_until: Instant,
    /// Output latency the backend cannot report, e.g. Bluetooth.
    output_latency: Duration,
}

impl VisualizationSink {
    pub fn new(inner: Box<dyn Sink>, bands: SharedVisBands, output_latency: Duration) -> Self {
        if output_latency > MAX_OUTPUT_LATENCY {
            tracing::warn!(
                "audio_visualization_delay_ms={} exceeds the limit; using {} ms",
                output_latency.as_millis(),
                MAX_OUTPUT_LATENCY.as_millis()
            );
        }
        // Reuse the window and FFT workspace to avoid trig and scratch allocation per hop.
        let fft = FftPlanner::<f32>::new().plan_fft_forward(FFT_SIZE);
        let fft_scratch = vec![Complex::default(); fft.get_inplace_scratch_len()];
        let hann_window = (0..FFT_SIZE)
            .map(|i| {
                0.5 * (1.0 - (2.0 * std::f32::consts::PI * i as f32 / (FFT_SIZE - 1) as f32).cos())
            })
            .collect();
        Self {
            inner,
            sample_buf: VecDeque::with_capacity(FFT_SIZE * 2),
            bands,
            fft,
            hann_window,
            fft_buf: vec![Complex::new(0.0, 0.0); FFT_SIZE],
            fft_scratch,
            magnitudes: vec![0.0; FFT_SIZE / 2],
            band_weights: band_weights(SAMPLE_RATE / FFT_SIZE as f32, FFT_SIZE / 2),
            new_bands: [0.0; NUM_BANDS],
            smooth_scratch: [0.0; NUM_BANDS],
            packet_bands: Vec::new(),
            queued_until: Instant::now(),
            output_latency: output_latency.min(MAX_OUTPUT_LATENCY),
        }
    }
}

impl Sink for VisualizationSink {
    fn start(&mut self) -> SinkResult<()> {
        self.inner.start()
    }

    fn stop(&mut self) -> SinkResult<()> {
        // rodio plays out its queue before it stops, so the bars stay until then.
        let result = self.inner.stop();
        *self.bands.lock() = VisBands::default();
        self.sample_buf.clear();
        self.queued_until = Instant::now();
        result
    }

    fn write(&mut self, packet: AudioPacket, converter: &mut Converter) -> SinkResult<()> {
        if let AudioPacket::Samples(ref samples) = packet {
            let now = Instant::now();
            // Tolerate scheduling jitter, but never span a whole missing window.
            // Already scheduled frames may still be playing on a delayed output.
            if now.saturating_duration_since(self.queued_until) >= samples_duration(FFT_SIZE) {
                self.sample_buf.clear();
            }

            // Samples are interleaved stereo. Mix them down to mono.
            let (frames, _) = samples.as_chunks::<2>();
            self.sample_buf
                .extend(frames.iter().map(|&[l, r]| f64::midpoint(l, r) as f32));
            // The backend plays what it is given in real time, so this packet
            // starts when the queued audio ends, or now if the queue ran dry.
            self.queued_until = (self.queued_until.max(now) + samples_duration(frames.len()))
                .min(now + MAX_BACKEND_QUEUE);
            let played_at = self.queued_until + self.output_latency;

            while self.sample_buf.len() >= FFT_SIZE {
                for (dst, (&s, &w)) in self
                    .fft_buf
                    .iter_mut()
                    .zip(self.sample_buf.iter().zip(&self.hann_window))
                {
                    *dst = Complex::new(s * w, 0.0);
                }
                self.fft
                    .process_with_scratch(&mut self.fft_buf, &mut self.fft_scratch);
                for (mag, c) in self.magnitudes.iter_mut().zip(&self.fft_buf) {
                    *mag = c.norm();
                }
                fill_bands(&self.magnitudes, &self.band_weights, &mut self.new_bands);
                smooth_bands(&mut self.new_bands, &mut self.smooth_scratch);

                // The Hann window weights the center most heavily. Timing the frame
                // at its end instead would put the bars half a window behind the audio.
                let after_center = self.sample_buf.len() - FFT_SIZE / 2;
                let due = played_at
                    .checked_sub(samples_duration(after_center))
                    .unwrap_or(played_at);
                self.packet_bands.push((due, self.new_bands));

                self.sample_buf.drain(..HOP_SIZE);
            }
            // Each hop keeps its timestamp, so we can lock the shared bands once
            // per packet and leave them available to the UI during the FFTs.
            let mut bands = self.bands.lock();
            for (due, values) in &self.packet_bands {
                bands.push(*due, values);
            }
            self.packet_bands.clear();
        }

        self.inner.write(packet, converter)
    }
}

/// `(bin, weight)` pairs per band, for log-spaced bands from `MIN_FREQ` to `MAX_FREQ`.
///
/// A band wider than one FFT bin averages the power of its bins. A narrower band,
/// as in the bass, interpolates between the two bins around its center, so that
/// neighboring bands do not repeat the same bin. The weights include the tilt.
fn band_weights(bin_hz: f32, num_bins: usize) -> Vec<Vec<(usize, f32)>> {
    let ratio = MAX_FREQ / MIN_FREQ;
    (0..NUM_BANDS)
        .map(|band| {
            let lo = MIN_FREQ * ratio.powf(band as f32 / NUM_BANDS as f32) / bin_hz;
            let hi = MIN_FREQ * ratio.powf((band + 1) as f32 / NUM_BANDS as f32) / bin_hz;
            let center = (lo * hi).sqrt();
            let tilt = center * bin_hz / TILT_PIVOT_FREQ;
            let (start, end) = (lo.round() as usize, (hi.round() as usize).min(num_bins));
            if end > start + 1 {
                let weight = tilt / (end - start) as f32;
                (start..end).map(|bin| (bin, weight)).collect()
            } else {
                let bin = (center as usize).min(num_bins - 2);
                let frac = (center - bin as f32).clamp(0.0, 1.0);
                vec![(bin, tilt * (1.0 - frac)), (bin + 1, tilt * frac)]
            }
        })
        .collect()
}

/// Fills `out` with each band's weighted RMS magnitude.
fn fill_bands(magnitudes: &[f32], band_weights: &[Vec<(usize, f32)>], out: &mut [f32]) {
    for (band_val, weights) in out.iter_mut().zip(band_weights) {
        let power: f32 = weights
            .iter()
            .map(|&(bin, w)| w * magnitudes[bin] * magnitudes[bin])
            .sum();
        *band_val = power.sqrt();
    }
}

/// Smooths adjacent bands with a [0.25, 0.5, 0.25] kernel to reduce jitter.
/// `scratch` must be as long as `bands`.
fn smooth_bands(bands: &mut [f32], scratch: &mut [f32]) {
    scratch.copy_from_slice(bands);
    let last = bands.len() - 1;
    for (i, band) in bands.iter_mut().enumerate() {
        let prev = scratch[i.saturating_sub(1)];
        let next = scratch[(i + 1).min(last)];
        *band = prev * 0.25 + scratch[i] * 0.5 + next * 0.25;
    }
}

/// Linearly interpolates between two RGB colors; selects the nearest endpoint
/// when either color is not an RGB color (e.g. an ANSI palette color).
fn lerp_color(a: Color, b: Color, t: f32) -> Color {
    match (a, b) {
        (Color::Rgb(r1, g1, b1), Color::Rgb(r2, g2, b2)) => Color::Rgb(
            (f32::from(r1) + (f32::from(r2) - f32::from(r1)) * t) as u8,
            (f32::from(g1) + (f32::from(g2) - f32::from(g1)) * t) as u8,
            (f32::from(b1) + (f32::from(b2) - f32::from(b1)) * t) as u8,
        ),
        (a, b) => {
            if t < 0.5 {
                a
            } else {
                b
            }
        }
    }
}

/// Maps a normalised amplitude `t` in [0, 1] to a color between the theme's
/// `low` (quiet), `mid` (medium) and `high` (loud) visualization stops.
fn bar_color(t: f32, low: Color, mid: Color, high: Color) -> Color {
    if t < 0.5 {
        lerp_color(low, mid, t * 2.0)
    } else {
        lerp_color(mid, high, (t - 0.5) * 2.0)
    }
}

/// Renders the bands as a bar chart, one bar per column, colored by amplitude
/// with the theme's `low`, `mid` and `high` visualization colors.
pub fn render_audio_visualization(
    frame: &mut Frame,
    state: &SharedState,
    theme: &config::Theme,
    rect: Rect,
) {
    let Some(vis_lock) = state.vis_bands.lock().clone() else {
        return;
    };
    let mut guard = vis_lock.lock();
    if !guard.is_active {
        return;
    }
    let now = Instant::now();
    guard.advance(now);
    // Decay the peak more slowly than the bands so normalization doesn't
    // cancel the fade between frames.
    let elapsed = now.saturating_duration_since(guard.updated_at);
    let display_decay = decay(DECAY_FACTOR, elapsed);
    let peak_norm = (guard.peak_envelope * decay(DECAY_FACTOR_PEAK, elapsed)).max(1e-6);
    let values = guard.values;
    // Let the audio thread publish the next packet while we build the chart.
    drop(guard);
    let vis_colors = theme.visualization();
    // ratatui draws bars in eighths of a row (▁▂▃▄▅▆▇█).
    let max_val = u64::from(rect.height) * 8;

    let bars: Vec<Bar> = resample_bands(&values, (rect.width as usize).max(1))
        .into_iter()
        .map(|value| {
            // The square root lifts quiet bands so they stay visible.
            let norm = (value * display_decay / peak_norm).clamp(0.0, 1.0).sqrt();
            let val = (norm * max_val as f32) as u64;
            Bar::default()
                .value(val)
                .text_value("")
                .style(Style::default().fg(bar_color(
                    norm,
                    vis_colors.low,
                    vis_colors.mid,
                    vis_colors.high,
                )))
        })
        .collect();

    let chart = BarChart::default()
        .data(BarGroup::default().bars(&bars))
        .bar_width(1)
        .bar_gap(0)
        .max(max_val);

    frame.render_widget(chart, rect);
}

/// Resamples `bands` to `columns` values so the chart fills the full width.
/// A wider chart interpolates between neighboring bands. A narrower chart
/// averages the bands that share a column, so short spikes are not dropped.
fn resample_bands(bands: &[f32], columns: usize) -> Vec<f32> {
    let len = bands.len();
    if columns >= len {
        let scale = len as f32 / columns as f32;
        (0..columns)
            .map(|i| {
                let pos = ((i as f32 + 0.5) * scale - 0.5).clamp(0.0, (len - 1) as f32);
                let lo = pos as usize;
                let hi = (lo + 1).min(len - 1);
                let t = pos - lo as f32;
                bands[lo] * (1.0 - t) + bands[hi] * t
            })
            .collect()
    } else {
        (0..columns)
            .map(|i| {
                let group = &bands[i * len / columns..(i + 1) * len / columns];
                group.iter().sum::<f32>() / group.len() as f32
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct NullSink;

    impl Sink for NullSink {
        fn write(&mut self, _: AudioPacket, _: &mut Converter) -> SinkResult<()> {
            Ok(())
        }
    }

    #[test]
    fn pink_noise_draws_flat_bands() {
        // The magnitude of pink noise falls by 3 dB per octave.
        let magnitudes: Vec<f32> = (0..FFT_SIZE / 2)
            .map(|k| if k == 0 { 0.0 } else { (k as f32).powf(-0.5) })
            .collect();
        let weights = band_weights(SAMPLE_RATE / FFT_SIZE as f32, FFT_SIZE / 2);
        let mut bands = [0.0; NUM_BANDS];
        fill_bands(&magnitudes, &weights, &mut bands);
        let db: Vec<f32> = bands.iter().map(|v| 20.0 * v.log10()).collect();
        let spread = db.iter().copied().fold(f32::MIN, f32::max)
            - db.iter().copied().fold(f32::MAX, f32::min);
        assert!(spread < 1.5, "pink noise spread is {spread} dB");
    }

    #[test]
    fn frames_show_only_once_played() {
        let mut vis = VisBands::default();
        let t0 = vis.updated_at;
        vis.push(t0 + Duration::from_millis(100), &[1.0; NUM_BANDS]);
        vis.advance(t0 + Duration::from_millis(50));
        assert_eq!(vis.values, [0.0; NUM_BANDS]);
        vis.advance(t0 + Duration::from_millis(100));
        assert_eq!(vis.values, [1.0; NUM_BANDS]);
    }

    #[test]
    fn maximum_delay_keeps_the_first_frame_until_playback() {
        let mut vis = VisBands::default();
        let delay = MAX_OUTPUT_LATENCY + MAX_BACKEND_QUEUE;
        let first = vis.updated_at + delay;
        vis.push(first, &[1.0; NUM_BANDS]);
        for hop in 1.. {
            let elapsed = samples_duration(hop * HOP_SIZE);
            if elapsed > delay {
                break;
            }
            vis.push(first + elapsed, &[0.0; NUM_BANDS]);
        }
        vis.advance(first);
        assert_eq!(vis.values, [1.0; NUM_BANDS]);
    }

    #[test]
    fn excessive_delay_and_clock_drift_are_bounded_separately() {
        let bands = Arc::new(Mutex::new(VisBands::default()));
        let mut sink = VisualizationSink::new(
            Box::new(NullSink),
            Arc::clone(&bands),
            Duration::from_millis(u64::MAX),
        );
        let start = Instant::now();
        sink.queued_until = start + Duration::from_secs(60);
        let packet = AudioPacket::Samples(vec![0.5; FFT_SIZE * 2]);
        sink.write(packet, &mut Converter::new(None)).unwrap();

        let end = Instant::now();
        let center_offset = samples_duration(FFT_SIZE / 2);
        let due = bands.lock().pending.front().unwrap().0;
        assert!(sink.queued_until <= end + Duration::from_secs(1));
        assert!(due >= start + Duration::from_secs(6) - center_offset);
        assert!(due <= end + Duration::from_secs(6) - center_offset);
    }

    #[test]
    fn underrun_discards_fft_overlap_but_preserves_delayed_frames() {
        let bands = Arc::new(Mutex::new(VisBands::default()));
        let mut sink = VisualizationSink::new(
            Box::new(NullSink),
            Arc::clone(&bands),
            Duration::from_secs(1),
        );
        let mut converter = Converter::new(None);
        let tone = (0..FFT_SIZE)
            .flat_map(|i| [(std::f64::consts::TAU * i as f64 / 64.0).sin(); 2])
            .collect();
        sink.write(AudioPacket::Samples(tone), &mut converter)
            .unwrap();
        let first = bands.lock().pending[0];
        assert!(first.1.iter().any(|&v| v > 0.0));

        // The backend ran dry, but the previous frame is still due on the delayed output.
        sink.queued_until = Instant::now() - Duration::from_millis(200);
        let silence = AudioPacket::Samples(vec![0.0; FFT_SIZE * 2]);
        sink.write(silence, &mut converter).unwrap();

        let vis = bands.lock();
        assert_eq!(vis.pending.len(), 2);
        assert_eq!(vis.pending[0], first);
        assert_eq!(vis.pending[1].1, [0.0; NUM_BANDS]);
    }

    #[test]
    fn retired_sink_cannot_clear_replacement_frames() {
        config::init_test_config();
        let state = crate::state::State::new(false, Arc::default());
        let app = config::AppConfig {
            enable_audio_visualization: true,
            ..config::AppConfig::default()
        };
        let mut converter = Converter::new(None);
        let packet = || AudioPacket::Samples(vec![0.5; FFT_SIZE * 2]);
        let connect = || {
            let bands = state.new_vis_bands(&app).unwrap();
            let mut sink = VisualizationSink::new(
                Box::new(NullSink),
                Arc::clone(&bands),
                Duration::from_millis(150),
            );
            sink.start().unwrap();
            bands.lock().is_active = true;
            *state.vis_bands.lock() = Some(bands);
            sink
        };

        let mut old = connect();
        let mut current = connect();
        current.write(packet(), &mut converter).unwrap();
        let visible = state.vis_bands.lock().clone().unwrap();
        // Shutdown is asynchronous; a final write and stop can both arrive late.
        old.write(packet(), &mut converter).unwrap();
        assert_eq!(visible.lock().pending.len(), 1);
        old.stop().unwrap();

        assert!(state.is_local_streaming_active());
        assert_eq!(visible.lock().pending.len(), 1);
        current.stop().unwrap();
        assert!(!state.is_local_streaming_active());
    }

    #[test]
    fn failed_stop_still_clears_visualization() {
        struct FailingStop;

        impl Sink for FailingStop {
            fn stop(&mut self) -> SinkResult<()> {
                Err(librespot_playback::audio_backend::SinkError::StateChange(
                    "stop failed".into(),
                ))
            }

            fn write(&mut self, _: AudioPacket, _: &mut Converter) -> SinkResult<()> {
                Ok(())
            }
        }

        let bands = Arc::new(Mutex::new(VisBands::default()));
        bands.lock().is_active = true;
        let mut sink =
            VisualizationSink::new(Box::new(FailingStop), Arc::clone(&bands), Duration::ZERO);
        let packet = AudioPacket::Samples(vec![0.5; FFT_SIZE * 2]);
        sink.write(packet, &mut Converter::new(None)).unwrap();
        assert!(sink.stop().is_err());
        assert!(sink.sample_buf.is_empty());
        assert!(sink.queued_until <= Instant::now());
        let vis = bands.lock();
        assert!(!vis.is_active);
        assert!(vis.pending.is_empty());
    }

    #[test]
    fn frames_are_due_when_their_audio_plays() {
        let bands = Arc::new(Mutex::new(VisBands::default()));
        let latency = Duration::from_millis(200);
        let mut sink = VisualizationSink::new(Box::new(NullSink), Arc::clone(&bands), latency);
        let window = samples_duration(FFT_SIZE);
        let mut converter = Converter::new(None);
        let start = Instant::now();
        // Two packets of one window each. The second queues behind the first.
        for _ in 0..2 {
            let packet = AudioPacket::Samples(vec![0.5; FFT_SIZE * 2]);
            sink.write(packet, &mut converter).unwrap();
        }

        let vis = bands.lock();
        let first = vis.pending.front().unwrap().0;
        let last = vis.pending.back().unwrap().0;
        let tolerance = Duration::from_millis(1);
        // The first frame is due when the center of the first window plays.
        assert!(first + tolerance >= start + window / 2 + latency);
        // The last frame is centered on the second window, one window later.
        let gap = last.duration_since(first);
        assert!(gap.abs_diff(window) < tolerance, "{gap:?}");
    }

    #[test]
    fn resample_same_width_is_identity() {
        let bands: Vec<f32> = (0..128).map(|i| i as f32).collect();
        assert_eq!(resample_bands(&bands, 128), bands);
    }

    #[test]
    fn resample_narrower_averages_groups() {
        assert_eq!(resample_bands(&[1.0, 3.0, 5.0, 7.0], 2), vec![2.0, 6.0]);
    }

    #[test]
    fn resample_wider_fills_every_column_within_range() {
        let bands: Vec<f32> = (0..128).map(|i| i as f32).collect();
        for columns in 1..=600 {
            let out = resample_bands(&bands, columns);
            assert_eq!(out.len(), columns);
            assert!(out.iter().all(|v| (0.0..=127.0).contains(v)));
        }
        assert_eq!(resample_bands(&[0.0, 4.0], 4), vec![0.0, 1.0, 3.0, 4.0]);
    }
}
