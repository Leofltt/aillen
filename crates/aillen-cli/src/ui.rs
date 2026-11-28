use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
use std::io::{stdout, Write};
use std::time::{Instant, Duration};
use crossterm::{
    cursor, execute,
    terminal::{self, ClearType},
    style::Print,
};

const UI_WIDTH: usize = 80;
const UI_HEIGHT: usize = 27; // 14 track rows + 1 border + 12 master/scope rows
const DISPLAY_SLOTS: usize = 4; // 4 track cells (2 rows x 2 cols), each holding up to 2 tracks

const TRACK_ROWS: usize = 7; // 2 bands of 7 rows each -> rows 0..14
const MASTER_START_ROW: usize = 15; // Rows 15..26

const MASTER_COLS: usize = 60; // 60 cols for master, 20 cols for scope
const TRACK_WAVEFORM_COLS: usize = 38; // Horizontal spectrogram width per track
const MASTER_WAVEFORM_COLS: usize = 58; // Length for master horizontal waveform
const SPEC_FFT_SIZE: usize = 256;
const SPEC_BANDS: usize = 5;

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

/// Computes 5 log-spaced spectral energy bands (0.0..=1.0) from a 256-sample mono window.
fn compute_5band_spectrum(samples: &[f32; SPEC_FFT_SIZE]) -> [f32; SPEC_BANDS] {
    let mags = compute_fft_magnitudes(samples);

    // Aggregate magnitudes into 5 log-spaced bands (bass -> highs)
    let band_ranges: [(usize, usize, f32); SPEC_BANDS] = [
        (1, 2, 1.0),
        (3, 6, 1.4),
        (7, 16, 2.0),
        (17, 40, 2.8),
        (41, 127, 3.8),
    ];
    let mut out = [0.0f32; SPEC_BANDS];
    for (b_idx, &(lo, hi, tilt)) in band_ranges.iter().enumerate() {
        let mut sum = 0.0f32;
        let count = (hi - lo + 1) as f32;
        for bin in lo..=hi {
            sum += mags[bin];
        }
        let avg_norm = (sum / count) / 64.0;
        out[b_idx] = (avg_norm * tilt * 4.5).min(1.0).sqrt();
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
                if self.track_spectra[idx].len() >= TRACK_WAVEFORM_COLS {
                    self.track_spectra[idx].pop_front();
                }
                self.track_spectra[idx].push_back(frame);
                if frame.iter().any(|&v| v > 1e-3) {
                    changed = true;
                }
            }
        }
        if changed {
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

    /// Computes 5-band FFT spectra from each track's lock-free ring buffer.
    pub fn drain_spectra(&self, out_spectra: &mut [[f32; SPEC_BANDS]]) {
        let count = out_spectra.len().min(self.track_rings.len());
        let mut window = [0.0f32; SPEC_FFT_SIZE];
        for i in 0..count {
            let head = self.track_ring_pos[i].load(Ordering::Relaxed);
            for k in 0..SPEC_FFT_SIZE {
                let idx = (head.wrapping_sub(SPEC_FFT_SIZE) + k) & (SPEC_FFT_SIZE - 1);
                window[k] = f32::from_bits(self.track_rings[i][idx].load(Ordering::Relaxed));
            }
            out_spectra[i] = compute_5band_spectrum(&window);
        }
    }

    /// Computes 58-column Master frequency spectroscope from the lock-free master ring buffer.
    pub fn drain_master_spectrum(&self) -> [f32; MASTER_WAVEFORM_COLS] {
        let mut window = [0.0f32; SPEC_FFT_SIZE];
        let head = self.master_ring_pos.load(Ordering::Relaxed);
        for k in 0..SPEC_FFT_SIZE {
            let idx = (head.wrapping_sub(SPEC_FFT_SIZE) + k) & (SPEC_FFT_SIZE - 1);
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

/// Spawns the UI rendering loop thread at ~30 FPS (renders ONLY when dirty).
pub fn start_ui_thread(ui_handle: UiHandle, num_tracks: usize) {
    std::thread::spawn(move || {
        let mut stdout = stdout();
        let _ = execute!(stdout, terminal::Clear(ClearType::All), cursor::Hide);

        let update_interval = Duration::from_millis(33); // ~30 FPS
        let mut track_peaks_scratch = vec![(0.0f32, 0.0f32); num_tracks];
        let mut track_spectra_scratch = vec![[0.0f32; SPEC_BANDS]; num_tracks];

        loop {
            std::thread::sleep(update_interval);

            // Drain audio frame peaks & compute FFT spectra into UI state
            let (ml, mr) = ui_handle.drain_peaks(&mut track_peaks_scratch);
            ui_handle.drain_spectra(&mut track_spectra_scratch);
            let master_spec = ui_handle.drain_master_spectrum();

            let data_arc = ui_handle.data.clone();
            let mut data_guard = match data_arc.lock() {
                Ok(g) => g,
                Err(_) => break,
            };

            data_guard.push_samples(&track_peaks_scratch, ml, mr);
            data_guard.push_spectra(&track_spectra_scratch);
            data_guard.push_master_spectrum(&master_spec);

            // Check 15-second inactivity timeout for clearing messages
            data_guard.check_inactivity_timeouts();

            // Only redraw UI if state is dirty (something changed)
            if !data_guard.dirty {
                continue;
            }
            data_guard.dirty = false;

            // Prepare 80 cols x UI_HEIGHT rows grid buffer + optional RGB fg color
            type Rgb = (u8, u8, u8);
            const MED_GRAY1: Rgb = (0x55, 0x55, 0x55);
            const MED_GRAY2: Rgb = (0x88, 0x88, 0x88);
            const LIGHT_GRAY2: Rgb = (0xDC, 0xDC, 0xDC);
            const LILAC: Rgb = (0xD3, 0xB1, 0xE6);
            const GRAY_RAMP: [Rgb; 5] = [
                (0x55, 0x55, 0x55),
                (0x88, 0x88, 0x88),
                (0xB4, 0xB4, 0xB4),
                (0xD8, 0xD8, 0xD8),
                (0xF0, 0xF0, 0xF0),
            ];
            const LILAC_RAMP: [Rgb; 5] = [
                (0x45, 0x38, 0x5A),
                (0x8A, 0x7F, 0xA8),
                (0xB0, 0xA4, 0xCF),
                (0xCB, 0xB8, 0xE6),
                (0xD3, 0xB1, 0xE6),
            ];

            let mut grid = vec![vec![' '; UI_WIDTH]; UI_HEIGHT];
            let mut color_grid: Vec<Vec<Option<Rgb>>> = vec![vec![None; UI_WIDTH]; UI_HEIGHT];

            // 1. TRACKS SECTION – 2x2 grid showing 4 cells (each holding up to 2 tracks)
            let tracks_per_row: usize = 2;
            let display_count = data_guard.display_slots.len().min(DISPLAY_SLOTS);
            let num_bands = ((display_count + tracks_per_row - 1) / tracks_per_row).max(1);
            let tracks_bottom_row = num_bands * TRACK_ROWS;

            // Horizontal borders for all bands
            for b in 0..=num_bands {
                let r = b * TRACK_ROWS;
                for c in 0..UI_WIDTH {
                    grid[r][c] = '─';
                }
                if b == 0 {
                    grid[r][0] = '┌';
                    grid[r][UI_WIDTH - 1] = '┐';
                } else {
                    grid[r][0] = '├';
                    grid[r][UI_WIDTH - 1] = '┤';
                }
            }

            // Outer vertical walls for all track rows
            for r in 1..tracks_bottom_row {
                grid[r][0] = '│';
                grid[r][UI_WIDTH - 1] = '│';
            }

            // Take a snapshot of which tracks to display in each slot
            let slots_snapshot: Vec<Vec<usize>> = data_guard.display_slots.iter().take(DISPLAY_SLOTS).cloned().collect();

            // Render each band of tracks
            let track_width = (UI_WIDTH - 2) / tracks_per_row;
            for band in 0..num_bands {
                let row_offset = band * TRACK_ROWS;
                let band_start = band * tracks_per_row;
                let band_end = (band_start + tracks_per_row).min(display_count);
                let band_count = band_end - band_start;

                for slot_in_band in 0..band_count {
                    let display_slot = band_start + slot_in_band;
                    let slot_tracks = &slots_snapshot[display_slot];
                    let left_col = 1 + slot_in_band * track_width;
                    let right_col = if slot_in_band == tracks_per_row - 1 { UI_WIDTH - 2 } else { left_col + track_width - 1 };
                    let inner_end_col = if slot_in_band < band_count - 1 { right_col } else { right_col + 1 };
                    let width = inner_end_col.saturating_sub(left_col);

                    // Draw column separator between tracks in the same band
                    if slot_in_band < band_count - 1 {
                        for r in (row_offset + 1)..(row_offset + TRACK_ROWS) {
                            grid[r][right_col] = '│';
                        }
                        grid[row_offset][right_col] = if band == 0 { '┬' } else { '┼' };
                        grid[row_offset + TRACK_ROWS][right_col] = if band + 1 == num_bands { '┴' } else { '┼' };
                    }

                    // Header: "Track n : name" or "Track n + m : name1 + name2" with matching track colors
                    let header_row = row_offset + 1;
                    let name_for = |t: usize| -> String {
                        data_guard
                            .track_names
                            .get(t)
                            .filter(|s| !s.is_empty())
                            .cloned()
                            .unwrap_or_else(|| format!("T{}", t))
                    };
                    let segments: Vec<(String, Rgb)> = match slot_tracks.as_slice() {
                        [t] => vec![
                            (format!("Track {}", t), LIGHT_GRAY2),
                            (" : ".to_string(), MED_GRAY2),
                            (name_for(*t), LIGHT_GRAY2),
                        ],
                        [t1, t2, ..] => vec![
                            (format!("Track {}", t1), LIGHT_GRAY2),
                            (" + ".to_string(), MED_GRAY2),
                            (format!("{}", t2), LILAC),
                            (" : ".to_string(), MED_GRAY2),
                            (name_for(*t1), LIGHT_GRAY2),
                            (" + ".to_string(), MED_GRAY2),
                            (name_for(*t2), LILAC),
                        ],
                        [] => Vec::new(),
                    };
                    let total_len: usize = segments.iter().map(|(s, _)| s.chars().count()).sum();
                    let clipped_len = total_len.min(width);
                    let mut col_cursor = left_col + (width.saturating_sub(clipped_len)) / 2;
                    for (seg_str, seg_color) in segments {
                        for ch in seg_str.chars() {
                            if col_cursor >= inner_end_col {
                                break;
                            }
                            grid[header_row][col_cursor] = ch;
                            color_grid[header_row][col_cursor] = Some(seg_color);
                            col_cursor += 1;
                        }
                    }

                    // Horizontal scrolling 5-band FFT spectrogram (bottom = bass, top = highs)
                    // Track 1 uses grayscale; Track 2 (when paired) uses muted lilac.
                    let spec_start_row = row_offset + 2;
                    let spec_rows = (TRACK_ROWS - 2).min(SPEC_BANDS);
                    let num_s = slot_tracks
                        .iter()
                        .filter_map(|&t| data_guard.track_spectra.get(t).map(|q| q.len()))
                        .min()
                        .unwrap_or(0)
                        .min(width);
                    for col_idx in 0..num_s {
                        let col = left_col + col_idx;
                        if col >= inner_end_col { break; }
                        let mut band_primary = [0.0f32; SPEC_BANDS];
                        let mut band_secondary = [0.0f32; SPEC_BANDS];
                        if let Some(&t1) = slot_tracks.first() {
                            if let Some(q) = data_guard.track_spectra.get(t1) {
                                let start_idx = q.len().saturating_sub(num_s);
                                band_primary = q[start_idx + col_idx];
                            }
                        }
                        if let Some(&t2) = slot_tracks.get(1) {
                            if let Some(q) = data_guard.track_spectra.get(t2) {
                                let start_idx = q.len().saturating_sub(num_s);
                                band_secondary = q[start_idx + col_idx];
                            }
                        }
                        for b_idx in 0..spec_rows {
                            let r = spec_start_row + spec_rows - 1 - b_idx;
                            let e1 = band_primary[b_idx];
                            let e2 = band_secondary[b_idx];
                            let (e, ramp) = if e2 > e1 {
                                (e2, &LILAC_RAMP)
                            } else {
                                (e1, &GRAY_RAMP)
                            };
                            let (ch, color) = if e < 0.03 {
                                (' ', None)
                            } else if e < 0.16 {
                                ('·', Some(ramp[0]))
                            } else if e < 0.35 {
                                ('░', Some(ramp[1]))
                            } else if e < 0.58 {
                                ('▒', Some(ramp[2]))
                            } else if e < 0.80 {
                                ('▓', Some(ramp[3]))
                            } else {
                                ('█', Some(ramp[4]))
                            };
                            grid[r][col] = ch;
                            color_grid[r][col] = color;
                        }
                    }
                }
            }

            // 2. MASTER & VECTORSCOPE SECTION (Rows MASTER_START_ROW .. UI_HEIGHT)
            let master_inner_top = MASTER_START_ROW + 2;
            let master_inner_bottom = UI_HEIGHT - 2;
            let master_center_row = MASTER_START_ROW + 6;

            // Top & bottom borders for Master & Vectorscope (Divider at Col 60)
            for c in 0..UI_WIDTH {
                grid[MASTER_START_ROW][c] = '─';
                grid[UI_HEIGHT - 1][c] = '─';
            }
            grid[MASTER_START_ROW][0] = '├';
            grid[MASTER_START_ROW][UI_WIDTH - 1] = '┤';
            grid[MASTER_START_ROW][MASTER_COLS] = '┬';

            grid[UI_HEIGHT - 1][0] = '└';
            grid[UI_HEIGHT - 1][UI_WIDTH - 1] = '┘';
            grid[UI_HEIGHT - 1][MASTER_COLS] = '┴';

            // Outer vertical walls & divider at Col 60
            for r in (MASTER_START_ROW + 1)..(UI_HEIGHT - 1) {
                grid[r][0] = '│';
                grid[r][MASTER_COLS] = '│';
                grid[r][UI_WIDTH - 1] = '│';
            }

            // Master Header (Col 0..60)
            let m_hdr = "MASTER OUTPUT (L+R)";
            for (j, ch) in m_hdr.chars().enumerate() {
                if 2 + j < MASTER_COLS {
                    grid[MASTER_START_ROW + 1][2 + j] = ch;
                }
            }

            // Background layer: subtle muted-lilac frequency spectroscope across Master Output
            let master_spec_rows = master_inner_bottom.saturating_sub(master_inner_top) + 1;
            let bg_lilac_ramp: [Rgb; 3] = [
                (0x45, 0x38, 0x5A),
                (0x6E, 0x5E, 0x88),
                (0x9D, 0x91, 0xBD),
            ];
            for c_idx in 0..MASTER_WAVEFORM_COLS {
                let col = 1 + c_idx;
                let e = data_guard.master_spectrum[c_idx];
                if e < 0.04 {
                    continue;
                }
                let bar_h = (e * master_spec_rows as f32).round() as usize;
                for r_from_bottom in 0..bar_h.min(master_spec_rows) {
                    let r = master_inner_bottom - r_from_bottom;
                    let color = if r_from_bottom < master_spec_rows / 3 {
                        bg_lilac_ramp[0]
                    } else if r_from_bottom < (master_spec_rows * 2) / 3 {
                        bg_lilac_ramp[1]
                    } else {
                        bg_lilac_ramp[2]
                    };
                    grid[r][col] = if r_from_bottom + 1 == bar_h { '░' } else { '▒' };
                    color_grid[r][col] = Some(color);
                }
            }

            // Single Master horizontal waveform combining (L + R) / 2 (foreground)
            for c in 1..MASTER_COLS {
                if grid[master_center_row][c] == ' ' {
                    grid[master_center_row][c] = '─';
                    color_grid[master_center_row][c] = Some(MED_GRAY1);
                }
            }

            let num_m = data_guard.master_l_samples.len().min(MASTER_WAVEFORM_COLS);
            for c_idx in 0..num_m {
                let col = 1 + c_idx;
                let s_l = data_guard.master_l_samples[c_idx];
                let s_r = data_guard.master_r_samples[c_idx];
                let combined = (s_l + s_r) * 0.5;

                // Scale vertical displacement to fill ±4 rows
                let disp = scale_amplitude(combined, 4.0).round() as i32;
                let target_row = (master_center_row as i32 - disp)
                    .clamp(master_inner_top as i32, master_inner_bottom as i32) as usize;

                if disp > 0 {
                    for r in (target_row..=master_center_row).rev() {
                        if r == target_row {
                            grid[r][col] = '•';
                            color_grid[r][col] = Some(LIGHT_GRAY2);
                        } else {
                            grid[r][col] = '│';
                            color_grid[r][col] = Some(MED_GRAY2);
                        }
                    }
                } else if disp < 0 {
                    for r in master_center_row..=target_row {
                        if r == target_row {
                            grid[r][col] = '•';
                            color_grid[r][col] = Some(LIGHT_GRAY2);
                        } else {
                            grid[r][col] = '│';
                            color_grid[r][col] = Some(MED_GRAY2);
                        }
                    }
                } else if grid[master_center_row][col] == ' ' {
                    grid[master_center_row][col] = '─';
                    color_grid[master_center_row][col] = Some(MED_GRAY1);
                }
            }

            // Master recent OSC messages printed line-by-line on newlines
            for (i, line) in data_guard.master_osc_msgs.iter().enumerate().take(4) {
                let r = master_inner_top + i;
                let display_text = if line.len() > MASTER_COLS - 2 { &line[..MASTER_COLS - 2] } else { line };
                for (j, ch) in display_text.chars().enumerate() {
                    grid[r][2 + j] = ch;
                }
            }

            // 3. Bottom-Right XY Vectorscope / Goniometer (Cols 60..80)
            let v_hdr = "L x R Scope";
            let v_start = MASTER_COLS + 1 + (20 - 1 - v_hdr.len()) / 2;
            for (j, ch) in v_hdr.chars().enumerate() {
                if v_start + j < UI_WIDTH - 1 {
                    grid[MASTER_START_ROW + 1][v_start + j] = ch;
                }
            }

            // Vectorscope Center Axes
            let vec_center_col = 70;
            let vec_center_row = master_center_row;
            for r in master_inner_top..=master_inner_bottom {
                grid[r][vec_center_col] = '│';
            }
            for c in (MASTER_COLS + 1)..(UI_WIDTH - 1) {
                grid[vec_center_row][c] = '─';
            }
            grid[vec_center_row][vec_center_col] = '┼';

            // 45° Goniometer / Stereo Vectorscope:
            let s_len = data_guard.master_l_samples.len();
            for i in 0..s_len {
                let l = data_guard.master_l_samples[i];
                let r = data_guard.master_r_samples[i];

                if l.abs() < 1e-4 && r.abs() < 1e-4 {
                    continue;
                }

                let side = (l - r) * 0.70710678;
                let mid = (l + r) * 0.70710678;

                let scaled_side = scale_amplitude(side, 8.5);
                let scaled_mid = scale_amplitude(mid, 3.5);

                // X maps Side -> cols [61, 78] (center 70)
                let x_col = (vec_center_col as f32 + scaled_side).round().clamp(61.0, 78.0) as usize;
                // Y maps Mid -> upward positive
                let y_row = (vec_center_row as f32 - scaled_mid)
                    .round()
                    .clamp(master_inner_top as f32, master_inner_bottom as f32) as usize;

                grid[y_row][x_col] = '*';
            }

            // Render 80 cols x UI_HEIGHT rows without trailing newline on last row (prevents terminal scroll)
            let mut output_str = String::with_capacity(UI_WIDTH * UI_HEIGHT + 512);
            let mut active_color: Option<Rgb> = None;
            for r in 0..UI_HEIGHT {
                for c in 0..UI_WIDTH {
                    let g = color_grid[r][c];
                    if g != active_color {
                        match g {
                            Some((cr, cg, cb)) => {
                                use std::fmt::Write as _;
                                let _ = write!(output_str, "\x1b[38;2;{};{};{}m", cr, cg, cb);
                            }
                            None => output_str.push_str("\x1b[0m"),
                        }
                        active_color = g;
                    }
                    output_str.push(grid[r][c]);
                }
                if active_color.is_some() {
                    output_str.push_str("\x1b[0m");
                    active_color = None;
                }
                if r < UI_HEIGHT - 1 {
                    output_str.push('\n');
                }
            }

            let _ = execute!(stdout, cursor::MoveTo(0, 0), Print(output_str), cursor::MoveTo(0, UI_HEIGHT as u16));
            let _ = stdout.flush();
        }
    });
}
