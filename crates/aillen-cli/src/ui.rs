use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
use std::io::stdout;
use std::time::{Instant, Duration};
use crossterm::{
    cursor, execute,
    terminal::{self, EnterAlternateScreen},
};
use ratatui::backend::CrosstermBackend;
use ratatui::layout::{Constraint, Direction, Layout};
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders};
use ratatui::{Frame, Terminal};

const DISPLAY_SLOTS: usize = 4; // 4 track cells (2 rows x 2 cols), each holding up to 2 tracks
const TRACK_WAVEFORM_COLS: usize = 128; // Horizontal spectrogram history per track
const MASTER_WAVEFORM_COLS: usize = 128; // Length for master horizontal waveform & spectrum
const SPEC_FFT_SIZE: usize = 256;
const SPEC_BANDS: usize = 10;

const INACTIVITY_TIMEOUT: Duration = Duration::from_secs(15);

/// Computes FFT bin magnitudes (bins 0..128) from a 256-sample mono window.
fn compute_fft_magnitudes(samples: &[f32; SPEC_FFT_SIZE]) -> [f32; SPEC_FFT_SIZE / 2] {
    let mut re = [0.0f32; SPEC_FFT_SIZE];
    let mut im = [0.0f32; SPEC_FFT_SIZE];

    // Apply Hann window and bit-reversed copy
    let n = SPEC_FFT_SIZE;
    let log2_n = 8usize;
    for i in 0..n {
        let win = 0.5 * (1.0 - (2.0 * std::f32::consts::PI * i as f32 / n as f32).cos());
        let rev = i.reverse_bits() >> (usize::BITS as usize - log2_n);
        re[rev] = samples[i] * win;
    }

    // In-place iterative Radix-2 Cooley-Tukey FFT
    let mut size = 2;
    while size <= n {
        let half = size / 2;
        let angle_step = -2.0 * std::f32::consts::PI / size as f32;
        for start in (0..n).step_by(size) {
            for k in 0..half {
                let angle = angle_step * k as f32;
                let (sin_a, cos_a) = angle.sin_cos();
                let even_idx = start + k;
                let odd_idx = even_idx + half;
                let t_re = cos_a * re[odd_idx] - sin_a * im[odd_idx];
                let t_im = sin_a * re[odd_idx] + cos_a * im[odd_idx];
                re[odd_idx] = re[even_idx] - t_re;
                im[odd_idx] = im[even_idx] - t_im;
                re[even_idx] += t_re;
                im[even_idx] += t_im;
            }
        }
        size *= 2;
    }

    let mut mags = [0.0f32; SPEC_FFT_SIZE / 2];
    for bin in 0..(SPEC_FFT_SIZE / 2) {
        mags[bin] = (re[bin] * re[bin] + im[bin] * im[bin]).sqrt();
    }
    mags
}

/// Computes `SPEC_BANDS` (10) log-spaced spectral energy bands (0.0..=1.0) from a 256-sample mono window.
fn compute_track_spectrum(samples: &[f32; SPEC_FFT_SIZE]) -> [f32; SPEC_BANDS] {
    let mags = compute_fft_magnitudes(samples);
    let mut out = [0.0f32; SPEC_BANDS];
    let min_bin = 1.0f32;
    let max_bin = 127.0f32;
    for b_idx in 0..SPEC_BANDS {
        let t0 = b_idx as f32 / SPEC_BANDS as f32;
        let t1 = (b_idx + 1) as f32 / SPEC_BANDS as f32;
        let lo = (min_bin * (max_bin / min_bin).powf(t0)).floor() as usize;
        let hi = (min_bin * (max_bin / min_bin).powf(t1)).ceil() as usize;
        let lo = lo.clamp(1, 127);
        let hi = hi.clamp(lo, 127);
        let mut sum = 0.0f32;
        for bin in lo..=hi {
            sum += mags[bin];
        }
        let avg_norm = (sum / (hi - lo + 1) as f32) / 64.0;
        let tilt = 1.0 + t0 * 2.6;
        out[b_idx] = (avg_norm * tilt * 4.2).min(1.0).sqrt();
    }
    out
}

/// Computes a 58-column log-spaced spectroscope (0.0..=1.0) for the Master output background.
fn compute_master_spectrum(samples: &[f32; SPEC_FFT_SIZE]) -> [f32; MASTER_WAVEFORM_COLS] {
    let mags = compute_fft_magnitudes(samples);
    let mut out = [0.0f32; MASTER_WAVEFORM_COLS];
    let min_bin = 1.0f32;
    let max_bin = 127.0f32;
    for col in 0..MASTER_WAVEFORM_COLS {
        let t0 = col as f32 / MASTER_WAVEFORM_COLS as f32;
        let t1 = (col + 1) as f32 / MASTER_WAVEFORM_COLS as f32;
        let lo = (min_bin * (max_bin / min_bin).powf(t0)).floor() as usize;
        let hi = (min_bin * (max_bin / min_bin).powf(t1)).ceil() as usize;
        let lo = lo.clamp(1, 127);
        let hi = hi.clamp(lo, 127);
        let mut sum = 0.0f32;
        for bin in lo..=hi {
            sum += mags[bin];
        }
        let avg_norm = (sum / (hi - lo + 1) as f32) / 64.0;
        let tilt = 1.0 + t0 * 2.5;
        out[col] = (avg_norm * tilt * 3.5).min(1.0).sqrt();
    }
    out
}

/// Applies soft gain boost & square-root compression for prominent visual waveform scaling.
fn scale_amplitude(sample: f32, max_range: f32) -> f32 {
    let mag = sample.abs();
    if mag < 1e-4 {
        0.0
    } else {
        // 3.5x gain boost with sqrt curve to amplify low-to-medium audio signals
        let boosted = (mag * 3.5).min(1.0).sqrt();
        sample.signum() * boosted * max_range
    }
}

/// Shared UI data structure protected by Mutex.
pub struct UiData {
    pub track_names: Vec<String>,
    pub track_l_samples: Vec<VecDeque<f32>>,
    pub track_r_samples: Vec<VecDeque<f32>>,
    pub track_spectra: Vec<VecDeque<[f32; SPEC_BANDS]>>,
    pub track_osc_msgs: Vec<VecDeque<String>>,
    pub track_last_osc_time: Vec<Option<Instant>>,
    /// Per-track last activity timestamp (audio or OSC) for LRU display selection.
    pub track_last_activity: Vec<Option<Instant>>,
    /// The track IDs currently occupying the 4 display slots (up to 2 tracks per slot).
    pub display_slots: Vec<Vec<usize>>,
    /// Per-track memory of the last slot occupied (for sticky positioning).
    pub preferred_slot: Vec<Option<usize>>,
    pub master_l_samples: VecDeque<f32>,
    pub master_r_samples: VecDeque<f32>,
    pub master_spectrum: [f32; MASTER_WAVEFORM_COLS],
    pub master_waveform: [f32; SPEC_FFT_SIZE],
    pub master_osc_msgs: VecDeque<String>,
    pub master_last_osc_time: Option<Instant>,
    pub dirty: bool,
}

impl UiData {
    pub fn new(num_tracks: usize) -> Self {
        let mut track_names = Vec::with_capacity(num_tracks);
        let mut track_l_samples = Vec::with_capacity(num_tracks);
        let mut track_r_samples = Vec::with_capacity(num_tracks);
        let mut track_spectra = Vec::with_capacity(num_tracks);
        let mut track_osc_msgs = Vec::with_capacity(num_tracks);
        let mut track_last_osc_time = Vec::with_capacity(num_tracks);
        let mut track_last_activity = Vec::with_capacity(num_tracks);
        let mut preferred_slot = Vec::with_capacity(num_tracks);

        for i in 0..num_tracks {
            let name = match i {
                0 => "TwoOp".to_string(),
                1 => "Sampler".to_string(),
                2 => "Sampler".to_string(),
                3 => "Sampler".to_string(),
                4 => "KP".to_string(),
                5 => "Sampler".to_string(),
                6 => "303".to_string(),
                7 => "Hubass".to_string(),
                8 => "Swave".to_string(),
                9 => "Sampler".to_string(),
                10 => "Sampler".to_string(),
                _ => "".to_string(),
            };
            track_names.push(name);
            track_l_samples.push(VecDeque::from(vec![0.0; TRACK_WAVEFORM_COLS]));
            track_r_samples.push(VecDeque::from(vec![0.0; TRACK_WAVEFORM_COLS]));
            track_spectra.push(VecDeque::from(vec![[0.0; SPEC_BANDS]; TRACK_WAVEFORM_COLS]));
            track_osc_msgs.push(VecDeque::new());
            track_last_osc_time.push(None);
            track_last_activity.push(None);
            // Seed preferred slots for the initial display tracks
            if i < DISPLAY_SLOTS {
                preferred_slot.push(Some(i));
            } else {
                preferred_slot.push(None);
            }
        }

        // Seed the initial 4 display slots with the first N tracks (up to DISPLAY_SLOTS)
        let initial_slots: Vec<Vec<usize>> = (0..DISPLAY_SLOTS.min(num_tracks))
            .map(|i| vec![i])
            .collect();

        Self {
            track_names,
            track_l_samples,
            track_r_samples,
            track_spectra,
            track_osc_msgs,
            track_last_osc_time,
            track_last_activity,
            display_slots: initial_slots,
            preferred_slot,
            master_l_samples: VecDeque::from(vec![0.0; MASTER_WAVEFORM_COLS]),
            master_r_samples: VecDeque::from(vec![0.0; MASTER_WAVEFORM_COLS]),
            master_spectrum: [0.0; MASTER_WAVEFORM_COLS],
            master_waveform: [0.0; SPEC_FFT_SIZE],
            master_osc_msgs: VecDeque::new(),
            master_last_osc_time: None,
            dirty: true, // Render initial frame
        }
    }

    /// Mark a track as active. If it is not in the current display slots:
    /// 1) Prefer replacing an inactive/stale slot (never active or timed out).
    /// 2) If all 4 slots are active, pair into a solo slot (up to 2 tracks per cell).
    /// 3) If all 4 slots already have 2 tracks, replace the least-recently-active track.
    pub fn touch_track(&mut self, track_id: usize) {
        let now = Instant::now();
        if track_id < self.track_last_activity.len() {
            self.track_last_activity[track_id] = Some(now);
        }

        // Already displayed in any slot? Nothing to swap.
        if self.display_slots.iter().any(|s| s.contains(&track_id)) {
            return;
        }
        if self.display_slots.is_empty() {
            return;
        }

        let is_stale = |tid: usize| -> bool {
            match self.track_last_activity.get(tid).copied().flatten() {
                None => true,
                Some(t) => now.duration_since(t) >= INACTIVITY_TIMEOUT,
            }
        };

        let slot_latest = |slot: &[usize]| -> Option<Instant> {
            slot.iter()
                .filter_map(|&tid| self.track_last_activity.get(tid).copied().flatten())
                .max()
        };

        // 1) Look for an empty or fully stale slot (preferring preferred_slot if stale)
        if let Some(Some(pref)) = self.preferred_slot.get(track_id).copied() {
            if pref < self.display_slots.len() && self.display_slots[pref].iter().all(|&t| is_stale(t)) {
                for &old_t in &self.display_slots[pref] {
                    if old_t < self.preferred_slot.len() {
                        self.preferred_slot[old_t] = Some(pref);
                    }
                }
                self.display_slots[pref] = vec![track_id];
                if track_id < self.preferred_slot.len() {
                    self.preferred_slot[track_id] = Some(pref);
                }
                self.dirty = true;
                return;
            }
        }

        let mut stale_slot: Option<(usize, Option<Instant>)> = None;
        for (idx, slot) in self.display_slots.iter().enumerate() {
            if slot.is_empty() || slot.iter().all(|&t| is_stale(t)) {
                let latest = slot_latest(slot);
                let replace = match (stale_slot, latest) {
                    (None, _) => true,
                    (Some((_, Some(_))), None) => true,
                    (Some((_, Some(best))), Some(cur)) if cur < best => true,
                    _ => false,
                };
                if replace {
                    stale_slot = Some((idx, latest));
                }
            }
        }

        if let Some((slot_idx, _)) = stale_slot {
            for &old_t in &self.display_slots[slot_idx] {
                if old_t < self.preferred_slot.len() {
                    self.preferred_slot[old_t] = Some(slot_idx);
                }
            }
            self.display_slots[slot_idx] = vec![track_id];
            if track_id < self.preferred_slot.len() {
                self.preferred_slot[track_id] = Some(slot_idx);
            }
            self.dirty = true;
            return;
        }

        // 2) All 4 slots are active: pair into a slot that currently has 1 track
        let mut solo_target: Option<(usize, Option<Instant>)> = None;
        for (idx, slot) in self.display_slots.iter().enumerate() {
            if slot.len() < 2 {
                let latest = slot_latest(slot);
                let replace = match (solo_target, latest) {
                    (None, _) => true,
                    (Some((_, Some(best))), Some(cur)) if cur < best => true,
                    _ => false,
                };
                if replace {
                    solo_target = Some((idx, latest));
                }
            }
        }

        if let Some((slot_idx, _)) = solo_target {
            self.display_slots[slot_idx].push(track_id);
            if track_id < self.preferred_slot.len() {
                self.preferred_slot[track_id] = Some(slot_idx);
            }
            self.dirty = true;
            return;
        }

        // 3) All 4 slots already have 2 tracks: replace the single oldest track across all slots
        let mut oldest: Option<(usize, usize, Option<Instant>)> = None;
        for (s_idx, slot) in self.display_slots.iter().enumerate() {
            for (t_pos, &tid) in slot.iter().enumerate() {
                let t = self.track_last_activity.get(tid).copied().flatten();
                let replace = match (oldest, t) {
                    (None, _) => true,
                    (Some((_, _, Some(_))), None) => true,
                    (Some((_, _, Some(best))), Some(cur)) if cur < best => true,
                    _ => false,
                };
                if replace {
                    oldest = Some((s_idx, t_pos, t));
                }
            }
        }

        if let Some((s_idx, t_pos, _)) = oldest {
            let evicted = self.display_slots[s_idx][t_pos];
            if evicted < self.preferred_slot.len() {
                self.preferred_slot[evicted] = Some(s_idx);
            }
            self.display_slots[s_idx][t_pos] = track_id;
            if track_id < self.preferred_slot.len() {
                self.preferred_slot[track_id] = Some(s_idx);
            }
            self.dirty = true;
        }
    }

    pub fn push_samples(&mut self, track_outputs: &[(f32, f32)], master_l: f32, master_r: f32) {
        let mut changed = false;

        for (idx, &(l, r)) in track_outputs.iter().enumerate() {
            if idx < self.track_l_samples.len() {
                if self.track_l_samples[idx].len() >= TRACK_WAVEFORM_COLS {
                    self.track_l_samples[idx].pop_front();
                }
                self.track_l_samples[idx].push_back(l);

                if self.track_r_samples[idx].len() >= TRACK_WAVEFORM_COLS {
                    self.track_r_samples[idx].pop_front();
                }
                self.track_r_samples[idx].push_back(r);

                if l.abs() > 1e-4 || r.abs() > 1e-4 {
                    changed = true;
                    self.touch_track(idx);
                }
            }
        }

        if self.master_l_samples.len() >= MASTER_WAVEFORM_COLS {
            self.master_l_samples.pop_front();
        }
        self.master_l_samples.push_back(master_l);

        if self.master_r_samples.len() >= MASTER_WAVEFORM_COLS {
            self.master_r_samples.pop_front();
        }
        self.master_r_samples.push_back(master_r);

        if master_l.abs() > 1e-4 || master_r.abs() > 1e-4 {
            changed = true;
        }

        if changed {
            self.dirty = true;
        }
    }

    pub fn push_spectra(&mut self, spectra: &[[f32; SPEC_BANDS]]) {
        let mut changed = false;
        for (idx, &frame) in spectra.iter().enumerate() {
            if idx < self.track_spectra.len() {
                let mut smoothed = frame;
                if let Some(&prev) = self.track_spectra[idx].back() {
                    for b in 0..SPEC_BANDS {
                        smoothed[b] = frame[b].max(prev[b] * 0.55);
                        if smoothed[b] < 1e-3 {
                            smoothed[b] = 0.0;
                        }
                    }
                }
                if self.track_spectra[idx].len() >= TRACK_WAVEFORM_COLS {
                    self.track_spectra[idx].pop_front();
                }
                self.track_spectra[idx].push_back(smoothed);
                if smoothed.iter().any(|&v| v > 1e-3) {
                    changed = true;
                }
            }
        }
        if changed {
            self.dirty = true;
        }
    }

    pub fn push_master_waveform(&mut self, wf: &[f32; SPEC_FFT_SIZE]) {
        if wf.iter().any(|&s| s.abs() > 1e-4) || self.master_waveform.iter().any(|&s| s.abs() > 1e-4) {
            self.master_waveform = *wf;
            self.dirty = true;
        }
    }

    pub fn push_master_spectrum(&mut self, spec: &[f32; MASTER_WAVEFORM_COLS]) {
        let mut changed = false;
        for (i, &val) in spec.iter().enumerate() {
            let smoothed = val.max(self.master_spectrum[i] * 0.80);
            let final_val = if smoothed < 1e-3 { 0.0 } else { smoothed };
            if (final_val - self.master_spectrum[i]).abs() > 1e-3 {
                changed = true;
            }
            self.master_spectrum[i] = final_val;
        }
        if changed {
            self.dirty = true;
        }
    }

    pub fn push_track_osc_msg(&mut self, track_id: usize, msg: String) {
        if track_id < self.track_osc_msgs.len() {
            for line in msg.lines() {
                if self.track_osc_msgs[track_id].len() >= 12 {
                    self.track_osc_msgs[track_id].pop_front();
                }
                self.track_osc_msgs[track_id].push_back(line.to_string());
            }
            self.track_last_osc_time[track_id] = Some(Instant::now());
            self.touch_track(track_id);
            self.dirty = true;
        }
    }

    pub fn clear_track_osc_msg(&mut self, track_id: usize) {
        if track_id < self.track_osc_msgs.len() {
            if !self.track_osc_msgs[track_id].is_empty() {
                self.track_osc_msgs[track_id].clear();
                self.track_last_osc_time[track_id] = None;
                self.dirty = true;
            }
        }
    }

    pub fn push_master_osc_msg(&mut self, msg: String) {
        for line in msg.lines() {
            if self.master_osc_msgs.len() >= 6 {
                self.master_osc_msgs.pop_front();
            }
            self.master_osc_msgs.push_back(line.to_string());
        }
        self.master_last_osc_time = Some(Instant::now());
        self.dirty = true;
    }

    pub fn check_inactivity_timeouts(&mut self) {
        let now = Instant::now();

        for t in 0..self.track_osc_msgs.len() {
            if let Some(last_t) = self.track_last_osc_time[t] {
                if now.duration_since(last_t) >= INACTIVITY_TIMEOUT {
                    if !self.track_osc_msgs[t].is_empty() {
                        self.track_osc_msgs[t].clear();
                        self.track_last_osc_time[t] = None;
                        self.dirty = true;
                    }
                }
            }
        }

        if let Some(last_m) = self.master_last_osc_time {
            if now.duration_since(last_m) >= INACTIVITY_TIMEOUT {
                if !self.master_osc_msgs.is_empty() {
                    self.master_osc_msgs.clear();
                    self.master_last_osc_time = None;
                    self.dirty = true;
                }
            }
        }

        // Un-pair stale tracks from 2-track slots when one goes inactive
        for slot in &mut self.display_slots {
            if slot.len() > 1 {
                let any_active = slot.iter().any(|&tid| {
                    self.track_last_activity
                        .get(tid)
                        .copied()
                        .flatten()
                        .map(|t| now.duration_since(t) < INACTIVITY_TIMEOUT)
                        .unwrap_or(false)
                });
                if any_active {
                    let before = slot.len();
                    slot.retain(|&tid| {
                        self.track_last_activity
                            .get(tid)
                            .copied()
                            .flatten()
                            .map(|t| now.duration_since(t) < INACTIVITY_TIMEOUT)
                            .unwrap_or(false)
                    });
                    if slot.len() != before {
                        self.dirty = true;
                    }
                }
            }
        }
    }
}

// Helper to atomically maximize an f32 represented as an AtomicU32 holding IEEE-754 bits
fn atomic_max_f32(atomic: &AtomicU32, val: f32) {
    let mut current_bits = atomic.load(Ordering::Relaxed);
    loop {
        let current_val = f32::from_bits(current_bits);
        if val <= current_val {
            break;
        }
        match atomic.compare_exchange_weak(
            current_bits,
            val.to_bits(),
            Ordering::Relaxed,
            Ordering::Relaxed,
        ) {
            Ok(_) => break,
            Err(actual) => current_bits = actual,
        }
    }
}

// Atomically reset and fetch value
fn atomic_swap_f32(atomic: &AtomicU32) -> f32 {
    let bits = atomic.swap(0.0f32.to_bits(), Ordering::Relaxed);
    f32::from_bits(bits)
}

#[derive(Clone)]
pub struct UiHandle {
    pub data: Arc<Mutex<UiData>>,
    // Lock-free telemetry for the real-time audio callback:
    // Tracks L & R maximum absolute peaks
    track_peaks_l: Arc<Vec<AtomicU32>>,
    track_peaks_r: Arc<Vec<AtomicU32>>,
    // Per-track mono ring buffers for 256-point FFT spectrogram
    track_rings: Arc<Vec<Vec<AtomicU32>>>,
    track_ring_pos: Arc<Vec<AtomicUsize>>,
    // Master L & R instantaneous raw signed audio samples + mono FFT ring buffer
    master_sample_l: Arc<AtomicU32>,
    master_sample_r: Arc<AtomicU32>,
    master_ring: Arc<Vec<AtomicU32>>,
    master_ring_pos: Arc<AtomicUsize>,
}

impl UiHandle {
    pub fn new(num_tracks: usize) -> Self {
        let mut track_peaks_l = Vec::with_capacity(num_tracks);
        let mut track_peaks_r = Vec::with_capacity(num_tracks);
        let mut track_rings = Vec::with_capacity(num_tracks);
        let mut track_ring_pos = Vec::with_capacity(num_tracks);
        for _ in 0..num_tracks {
            track_peaks_l.push(AtomicU32::new(0.0f32.to_bits()));
            track_peaks_r.push(AtomicU32::new(0.0f32.to_bits()));
            let mut ring = Vec::with_capacity(SPEC_FFT_SIZE);
            for _ in 0..SPEC_FFT_SIZE {
                ring.push(AtomicU32::new(0.0f32.to_bits()));
            }
            track_rings.push(ring);
            track_ring_pos.push(AtomicUsize::new(0));
        }

        let mut master_ring = Vec::with_capacity(SPEC_FFT_SIZE);
        for _ in 0..SPEC_FFT_SIZE {
            master_ring.push(AtomicU32::new(0.0f32.to_bits()));
        }

        Self {
            data: Arc::new(Mutex::new(UiData::new(num_tracks))),
            track_peaks_l: Arc::new(track_peaks_l),
            track_peaks_r: Arc::new(track_peaks_r),
            track_rings: Arc::new(track_rings),
            track_ring_pos: Arc::new(track_ring_pos),
            master_sample_l: Arc::new(AtomicU32::new(0.0f32.to_bits())),
            master_sample_r: Arc::new(AtomicU32::new(0.0f32.to_bits())),
            master_ring: Arc::new(master_ring),
            master_ring_pos: Arc::new(AtomicUsize::new(0)),
        }
    }

    /// Hard real-time safe audio frame telemetry. Zero allocations, zero mutex locks.
    pub fn record_audio_frame(&self, track_outputs: &[(f32, f32)], master_l: f32, master_r: f32) {
        for (idx, &(l, r)) in track_outputs.iter().enumerate() {
            if idx < self.track_peaks_l.len() {
                atomic_max_f32(&self.track_peaks_l[idx], l.abs());
                atomic_max_f32(&self.track_peaks_r[idx], r.abs());
                let pos = self.track_ring_pos[idx].fetch_add(1, Ordering::Relaxed);
                let mono = (l + r) * 0.5;
                self.track_rings[idx][pos & (SPEC_FFT_SIZE - 1)]
                    .store(mono.to_bits(), Ordering::Relaxed);
            }
        }
        // Store actual raw signed audio samples without rectification
        self.master_sample_l.store(master_l.to_bits(), Ordering::Relaxed);
        self.master_sample_r.store(master_r.to_bits(), Ordering::Relaxed);
        let mpos = self.master_ring_pos.fetch_add(1, Ordering::Relaxed);
        let m_mono = (master_l + master_r) * 0.5;
        self.master_ring[mpos & (SPEC_FFT_SIZE - 1)]
            .store(m_mono.to_bits(), Ordering::Relaxed);
    }

    /// Computes 10-band FFT spectra from each track's lock-free ring buffer.
    pub fn drain_spectra(&self, out_spectra: &mut [[f32; SPEC_BANDS]]) {
        let count = out_spectra.len().min(self.track_rings.len());
        let mut window = [0.0f32; SPEC_FFT_SIZE];
        for i in 0..count {
            let head = self.track_ring_pos[i].load(Ordering::Relaxed);
            for k in 0..SPEC_FFT_SIZE {
                let idx = head.wrapping_sub(SPEC_FFT_SIZE).wrapping_add(k) & (SPEC_FFT_SIZE - 1);
                window[k] = f32::from_bits(self.track_rings[i][idx].load(Ordering::Relaxed));
            }
            out_spectra[i] = compute_track_spectrum(&window);
        }
    }

    /// Reads the latest 256 mono samples from the Master ring buffer for the oscilloscope.
    pub fn drain_master_waveform(&self) -> [f32; SPEC_FFT_SIZE] {
        let mut window = [0.0f32; SPEC_FFT_SIZE];
        let head = self.master_ring_pos.load(Ordering::Relaxed);
        for k in 0..SPEC_FFT_SIZE {
            let idx = head.wrapping_sub(SPEC_FFT_SIZE).wrapping_add(k) & (SPEC_FFT_SIZE - 1);
            window[k] = f32::from_bits(self.master_ring[idx].load(Ordering::Relaxed));
        }
        window
    }

    /// Computes 58-column Master frequency spectroscope from the lock-free master ring buffer.
    pub fn drain_master_spectrum(&self) -> [f32; MASTER_WAVEFORM_COLS] {
        let mut window = [0.0f32; SPEC_FFT_SIZE];
        let head = self.master_ring_pos.load(Ordering::Relaxed);
        for k in 0..SPEC_FFT_SIZE {
            let idx = head.wrapping_sub(SPEC_FFT_SIZE).wrapping_add(k) & (SPEC_FFT_SIZE - 1);
            window[k] = f32::from_bits(self.master_ring[idx].load(Ordering::Relaxed));
        }
        compute_master_spectrum(&window)
    }

    /// Drains track peaks and fetches the latest raw master L/R audio samples
    pub fn drain_peaks(&self, out_track_peaks: &mut [(f32, f32)]) -> (f32, f32) {
        let count = out_track_peaks.len().min(self.track_peaks_l.len());
        for i in 0..count {
            let l = atomic_swap_f32(&self.track_peaks_l[i]);
            let r = atomic_swap_f32(&self.track_peaks_r[i]);
            out_track_peaks[i] = (l, r);
        }
        let ml = f32::from_bits(self.master_sample_l.load(Ordering::Relaxed));
        let mr = f32::from_bits(self.master_sample_r.load(Ordering::Relaxed));
        (ml, mr)
    }

    pub fn push_track_osc(&self, track_id: usize, msg: String) {
        if let Ok(mut data) = self.data.lock() {
            data.push_track_osc_msg(track_id, msg);
        }
    }

    pub fn clear_track_osc(&self, track_id: usize) {
        if let Ok(mut data) = self.data.lock() {
            data.clear_track_osc_msg(track_id);
        }
    }

    pub fn push_master_osc(&self, msg: String) {
        if let Ok(mut data) = self.data.lock() {
            data.push_master_osc_msg(msg);
        }
    }
}

/// Spawns the ratatui UI rendering loop thread at ~30 FPS (renders when dirty or resized).
pub fn start_ui_thread(ui_handle: UiHandle, num_tracks: usize) {
    std::thread::spawn(move || {
        let mut out = stdout();
        let _ = execute!(out, EnterAlternateScreen, cursor::Hide);
        let backend = CrosstermBackend::new(out);
        let mut terminal = match Terminal::new(backend) {
            Ok(t) => t,
            Err(_) => return,
        };
        let _ = terminal.clear();

        let update_interval = Duration::from_millis(33); // ~30 FPS
        let mut track_peaks_scratch = vec![(0.0f32, 0.0f32); num_tracks];
        let mut track_spectra_scratch = vec![[0.0f32; SPEC_BANDS]; num_tracks];
        let mut last_size = terminal::size().unwrap_or((80, 27));
        let mut startup_frames: u32 = 0;

        loop {
            std::thread::sleep(update_interval);
            startup_frames = startup_frames.saturating_add(1);
            if startup_frames == 10 {
                let _ = terminal.clear();
            }

            // Drain audio frame peaks & compute FFT spectra into UI state
            let (ml, mr) = ui_handle.drain_peaks(&mut track_peaks_scratch);
            ui_handle.drain_spectra(&mut track_spectra_scratch);
            let master_spec = ui_handle.drain_master_spectrum();
            let master_wf = ui_handle.drain_master_waveform();

            let data_arc = ui_handle.data.clone();
            let mut data_guard = match data_arc.lock() {
                Ok(g) => g,
                Err(_) => break,
            };

            data_guard.push_samples(&track_peaks_scratch, ml, mr);
            data_guard.push_spectra(&track_spectra_scratch);
            data_guard.push_master_spectrum(&master_spec);
            data_guard.push_master_waveform(&master_wf);
            data_guard.check_inactivity_timeouts();

            let cur_size = terminal::size().unwrap_or(last_size);
            if cur_size != last_size {
                last_size = cur_size;
                data_guard.dirty = true;
            }

            if startup_frames == 10 {
                data_guard.dirty = true;
            }
            if !data_guard.dirty {
                continue;
            }
            data_guard.dirty = false;

            let _ = terminal.draw(|frame| render_ui(frame, &data_guard));
        }
    });
}

fn render_ui(frame: &mut Frame, data: &UiData) {
    use ratatui::style::Color;

    const MED_GRAY1: Color = Color::Rgb(0x55, 0x55, 0x55);
    const MED_GRAY2: Color = Color::Rgb(0x88, 0x88, 0x88);
    const LIGHT_GRAY1: Color = Color::Rgb(0xC0, 0xC0, 0xC0);
    const LIGHT_GRAY2: Color = Color::Rgb(0xDC, 0xDC, 0xDC);
    const LILAC: Color = Color::Rgb(0xD3, 0xB1, 0xE6);
    const GRAY_RAMP: [Color; 5] = [
        Color::Rgb(0x55, 0x55, 0x55),
        Color::Rgb(0x88, 0x88, 0x88),
        Color::Rgb(0xB4, 0xB4, 0xB4),
        Color::Rgb(0xD8, 0xD8, 0xD8),
        Color::Rgb(0xF0, 0xF0, 0xF0),
    ];
    const LILAC_RAMP: [Color; 5] = [
        Color::Rgb(0x45, 0x38, 0x5A),
        Color::Rgb(0x8A, 0x7F, 0xA8),
        Color::Rgb(0xB0, 0xA4, 0xCF),
        Color::Rgb(0xCB, 0xB8, 0xE6),
        Color::Rgb(0xD3, 0xB1, 0xE6),
    ];
    const BG_LILAC_RAMP: [Color; 3] = [
        Color::Rgb(0x45, 0x38, 0x5A),
        Color::Rgb(0x6E, 0x5E, 0x88),
        Color::Rgb(0x9D, 0x91, 0xBD),
    ];

    let root = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Percentage(55), Constraint::Percentage(45)])
        .split(frame.area());

    // 1. TRACKS SECTION — 2x2 grid of 4 cells (up to 2 tracks per cell)
    let track_rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Percentage(50), Constraint::Percentage(50)])
        .split(root[0]);

    let mut slot_areas = Vec::with_capacity(DISPLAY_SLOTS);
    for row_area in track_rows.iter() {
        let cols = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Percentage(50), Constraint::Percentage(50)])
            .split(*row_area);
        slot_areas.push(cols[0]);
        slot_areas.push(cols[1]);
    }

    for (slot_idx, &area) in slot_areas.iter().enumerate() {
        let slot_tracks = data.display_slots.get(slot_idx).map(Vec::as_slice).unwrap_or(&[]);
        let name_for = |t: usize| -> String {
            data.track_names
                .get(t)
                .filter(|s| !s.is_empty())
                .cloned()
                .unwrap_or_else(|| format!("T{}", t))
        };

        let title_spans: Vec<Span> = match slot_tracks {
            [t] => vec![
                Span::styled(format!(" Track {}", t), Style::default().fg(LIGHT_GRAY2)),
                Span::styled(" : ", Style::default().fg(MED_GRAY2)),
                Span::styled(format!("{} ", name_for(*t)), Style::default().fg(LIGHT_GRAY2)),
            ],
            [t1, t2, ..] => vec![
                Span::styled(format!(" Track {}", t1), Style::default().fg(LIGHT_GRAY2)),
                Span::styled(" + ", Style::default().fg(MED_GRAY2)),
                Span::styled(format!("{}", t2), Style::default().fg(LILAC)),
                Span::styled(" : ", Style::default().fg(MED_GRAY2)),
                Span::styled(name_for(*t1), Style::default().fg(LIGHT_GRAY2)),
                Span::styled(" + ", Style::default().fg(MED_GRAY2)),
                Span::styled(format!("{} ", name_for(*t2)), Style::default().fg(LILAC)),
            ],
            [] => vec![Span::raw(" ")],
        };

        let block = Block::default()
            .borders(Borders::ALL)
            .border_style(Style::default().fg(MED_GRAY1))
            .title(Line::from(title_spans));
        let inner = block.inner(area);
        frame.render_widget(block, area);

        if inner.width == 0 || inner.height == 0 || slot_tracks.is_empty() {
            continue;
        }

        let spec_rows = inner.height as usize;
        let width = inner.width as usize;
        let num_s = slot_tracks
            .iter()
            .filter_map(|&t| data.track_spectra.get(t).map(|q| q.len()))
            .min()
            .unwrap_or(0)
            .min(width);
        let buf = frame.buffer_mut();

        for col_idx in 0..num_s {
            let x = inner.x + col_idx as u16;
            let mut band_primary = [0.0f32; SPEC_BANDS];
            let mut band_secondary = [0.0f32; SPEC_BANDS];
            if let Some(&t1) = slot_tracks.first() {
                if let Some(q) = data.track_spectra.get(t1) {
                    let start_idx = q.len().saturating_sub(num_s);
                    band_primary = q[start_idx + col_idx];
                }
            }
            if let Some(&t2) = slot_tracks.get(1) {
                if let Some(q) = data.track_spectra.get(t2) {
                    let start_idx = q.len().saturating_sub(num_s);
                    band_secondary = q[start_idx + col_idx];
                }
            }

            for r_from_bottom in 0..spec_rows {
                let b_idx = (r_from_bottom * SPEC_BANDS) / spec_rows.max(1);
                let y = inner.y + (spec_rows - 1 - r_from_bottom) as u16;
                let e1 = band_primary[b_idx];
                let e2 = band_secondary[b_idx];
                let (e, ramp) = if e2 > e1 {
                    (e2, &LILAC_RAMP)
                } else {
                    (e1, &GRAY_RAMP)
                };
                let (sym, fg) = if e < 0.03 {
                    (" ", Color::Reset)
                } else if e < 0.16 {
                    ("·", ramp[0])
                } else if e < 0.35 {
                    ("░", ramp[1])
                } else if e < 0.58 {
                    ("▒", ramp[2])
                } else if e < 0.80 {
                    ("▓", ramp[3])
                } else {
                    ("█", ramp[4])
                };
                if let Some(cell) = buf.cell_mut((x, y)) {
                    cell.set_symbol(sym);
                    cell.set_style(Style::default().fg(fg));
                }
            }
        }
    }

    // 2. MASTER & VECTORSCOPE SECTION
    let bottom = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(75), Constraint::Percentage(25)])
        .split(root[1]);

    // 2a. Master Output (spectroscope background + waveform foreground + OSC log)
    let master_block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(MED_GRAY1))
        .title(" MASTER OUTPUT (L+R) ");
    let m_inner = master_block.inner(bottom[0]);
    frame.render_widget(master_block, bottom[0]);

    if m_inner.width > 0 && m_inner.height > 0 {
        let buf = frame.buffer_mut();
        let m_rows = m_inner.height as usize;
        let m_cols = m_inner.width as usize;

        // Background: muted-lilac log-spaced spectroscope
        for c in 0..m_cols {
            let spec_idx = (c * MASTER_WAVEFORM_COLS) / m_cols.max(1);
            let e = data.master_spectrum[spec_idx.min(MASTER_WAVEFORM_COLS - 1)];
            if e < 0.04 {
                continue;
            }
            let bar_h = (e * m_rows as f32).round() as usize;
            let x = m_inner.x + c as u16;
            for r_from_bottom in 0..bar_h.min(m_rows) {
                let y = m_inner.y + (m_rows - 1 - r_from_bottom) as u16;
                let color = if r_from_bottom < m_rows / 3 {
                    BG_LILAC_RAMP[0]
                } else if r_from_bottom < (m_rows * 2) / 3 {
                    BG_LILAC_RAMP[1]
                } else {
                    BG_LILAC_RAMP[2]
                };
                if let Some(cell) = buf.cell_mut((x, y)) {
                    cell.set_symbol(if r_from_bottom + 1 == bar_h { "░" } else { "▒" });
                    cell.set_style(Style::default().fg(color));
                }
            }
        }

        // Foreground: 2x vertical sub-cell oscilloscope trace with rising zero-crossing trigger
        let sub_rows = m_rows * 2;
        let center_sub = m_rows as f32;
        let max_sub_disp = (m_rows as f32 - 0.5).max(1.0);
        let wf = &data.master_waveform;
        let mut trigger = 0usize;
        for i in 1..(SPEC_FFT_SIZE / 2) {
            if wf[i - 1] <= 0.0 && wf[i] > 0.0 {
                trigger = i;
                break;
            }
        }
        let avail = SPEC_FFT_SIZE - trigger;
        let mut prev_sub: Option<usize> = None;

        for c in 0..m_cols {
            let x = m_inner.x + c as u16;
            let s_idx = trigger + (c * avail) / m_cols.max(1);
            let sample = wf[s_idx.min(SPEC_FFT_SIZE - 1)];
            let disp = scale_amplitude(sample, max_sub_disp);
            let sub_y = (center_sub - disp)
                .round()
                .clamp(0.0, (sub_rows - 1) as f32) as usize;

            let (min_sub, max_sub) = match prev_sub {
                Some(p) => (p.min(sub_y), p.max(sub_y)),
                None => (sub_y, sub_y),
            };
            prev_sub = Some(sub_y);

            let row_start = min_sub / 2;
            let row_end = max_sub / 2;
            for r in row_start..=row_end {
                let y = m_inner.y + r as u16;
                let top_sub = r * 2;
                let bot_sub = r * 2 + 1;
                let top_on = top_sub >= min_sub && top_sub <= max_sub;
                let bot_on = bot_sub >= min_sub && bot_sub <= max_sub;
                let is_sample_row = r == sub_y / 2;

                let (sym, fg) = if sample.abs() < 1e-4 && min_sub == max_sub {
                    ("─", MED_GRAY1)
                } else if top_on && bot_on {
                    ("│", if is_sample_row { LIGHT_GRAY1 } else { MED_GRAY2 })
                } else if top_on {
                    ("▀", LIGHT_GRAY1)
                } else {
                    ("▄", LIGHT_GRAY1)
                };

                if let Some(cell) = buf.cell_mut((x, y)) {
                    if !(sym == "─" && cell.symbol() != " ") {
                        cell.set_symbol(sym);
                        cell.set_style(Style::default().fg(fg));
                    }
                }
            }
        }

        // Master recent OSC messages
        for (i, line) in data.master_osc_msgs.iter().enumerate().take(4.min(m_rows)) {
            let y = m_inner.y + i as u16;
            for (j, ch) in line.chars().take(m_cols.saturating_sub(1)).enumerate() {
                if let Some(cell) = buf.cell_mut((m_inner.x + 1 + j as u16, y)) {
                    let mut tmp = [0u8; 4];
                    cell.set_symbol(ch.encode_utf8(&mut tmp));
                    cell.set_style(Style::default().fg(LIGHT_GRAY2));
                }
            }
        }
    }

    // 2b. L x R Scope (45° Goniometer)
    let scope_block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(MED_GRAY1))
        .title(" L x R Scope ");
    let s_inner = scope_block.inner(bottom[1]);
    frame.render_widget(scope_block, bottom[1]);

    if s_inner.width > 0 && s_inner.height > 0 {
        let buf = frame.buffer_mut();
        let s_rows = s_inner.height as usize;
        let s_cols = s_inner.width as usize;
        let cx = s_cols / 2;
        let cy = s_rows / 2;

        for r in 0..s_rows {
            if let Some(cell) = buf.cell_mut((s_inner.x + cx as u16, s_inner.y + r as u16)) {
                cell.set_symbol("│");
                cell.set_style(Style::default().fg(MED_GRAY1));
            }
        }
        for c in 0..s_cols {
            if let Some(cell) = buf.cell_mut((s_inner.x + c as u16, s_inner.y + cy as u16)) {
                cell.set_symbol(if c == cx { "┼" } else { "─" });
                cell.set_style(Style::default().fg(MED_GRAY1));
            }
        }

        let max_x = (cx as f32 - 0.5).max(1.0);
        let max_y = (cy as f32 - 0.5).max(1.0);
        let s_len = data.master_l_samples.len();
        for i in 0..s_len {
            let l = data.master_l_samples[i];
            let r = data.master_r_samples[i];
            if l.abs() < 1e-4 && r.abs() < 1e-4 {
                continue;
            }
            let side = (l - r) * 0.70710678;
            let mid = (l + r) * 0.70710678;
            let x_col = (cx as f32 + scale_amplitude(side, max_x))
                .round()
                .clamp(0.0, (s_cols - 1) as f32) as u16;
            let y_row = (cy as f32 - scale_amplitude(mid, max_y))
                .round()
                .clamp(0.0, (s_rows - 1) as f32) as u16;

            if let Some(cell) = buf.cell_mut((s_inner.x + x_col, s_inner.y + y_row)) {
                cell.set_symbol("*");
                cell.set_style(Style::default().fg(LIGHT_GRAY2));
            }
        }
    }
}
