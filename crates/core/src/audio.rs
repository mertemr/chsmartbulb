//! Sound-reactive effects and the analysis behind them, as in `chsmartbulb.music`.
//!
//! [`Analyzer`] turns PCM into band levels and onset strengths; it runs wherever the
//! sound is captured (a phone's playback or microphone, a computer, an agent).
//! [`AudioSource`] holds what the effects read: the levels and beats, delayed so the
//! light lines up with an output that plays late, as a Bluetooth speaker does.
//!
//! In every effect here the sound and the light's brightness decide how bright it gets;
//! a colour given to one says only which colour, so a dark one is taken at full.

use std::collections::VecDeque;
use std::f64::consts::PI;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Instant;

use rustfft::num_complex::Complex;
use rustfft::{Fft, FftPlanner};

use crate::color::{Color, OFF};
use crate::effects::{along, Effect};
use crate::error::{invalid, Result};

pub const RATE: u32 = 22050;
/// 23 ms per analysis step at [`RATE`].
pub const BLOCK: usize = 512;
pub const DEFAULT_SENSITIVITY: f64 = 0.5;
pub const MAX_DELAY: f64 = 2.0;

const BANDS_HZ: [(f64, f64); 3] = [(40.0, 250.0), (250.0, 2000.0), (2000.0, 8000.0)];
/// Seconds for the automatic gain to forget a loud passage.
const GAIN_HALF_LIFE: f64 = 4.0;
const SILENCE: f64 = 1e-4;
/// A microphone's sound must stand this many times above the room's noise.
const ROOM_MARGIN: f64 = 2.0;
/// Seconds for the estimate of that noise to double while nothing dips below it.
const ROOM_DOUBLING: f64 = 30.0;
/// Seconds; caps detection at 400 bpm.
const BEAT_GAP: f64 = 0.15;
/// A beat needs the bass above this fraction of its recent peak.
const BEAT_FLOOR: f64 = 0.05;
const ONSET_CAP: f64 = 100.0;
const DARK: f64 = 1.0 / 255.0;
/// The loudness shown at full brightness. The levels are relative to the recent peak, so
/// ordinary loud music sits a little below this and only single moments come near 1.
const LOUD: f64 = 0.8;
/// A source of seconds on a steady time base.
pub type Clock = Arc<dyn Fn() -> f64 + Send + Sync>;

/// Seconds since the first call, on the monotonic clock.
pub fn monotonic() -> Clock {
    static START: OnceLock<Instant> = OnceLock::new();
    let start = *START.get_or_init(Instant::now);
    Arc::new(move || start.elapsed().as_secs_f64())
}

/// How far the bass must rise above its recent average to count as a beat.
///
/// 1.5 at the default sensitivity; 5 at 0 (only the hardest hits), barely above 1 at 1.
pub fn beat_ratio(sensitivity: f64) -> f64 {
    1.0 + 0.5 * 8.0f64.powf(1.0 - 2.0 * sensitivity)
}

/// Band loudness relative to the recent peak, each 0..1, and where the sound sits.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Levels {
    pub bass: f64,
    pub mid: f64,
    pub treble: f64,
    /// -1 all left, +1 all right.
    pub balance: f64,
}

impl Levels {
    fn loudness(&self) -> f64 {
        self.bass.max(self.mid).max(self.treble)
    }
}

/// How far (0..1) to open the light for a loudness: squared for contrast, so quiet parts stay
/// dim, and fully open from [`LOUD`] on.
pub(crate) fn opened(loudness: f64) -> f64 {
    (loudness / LOUD).powi(2).min(1.0)
}

/// `mixed` out of `colors`, at full: halfway between two pure colours each LED is at a half,
/// which would dim the light for no reason in the sound. Black among them is there to dim it.
fn lifted(mixed: Color, colors: &[Color]) -> Color {
    if colors.iter().any(Color::is_off) {
        mixed
    } else {
        mixed.full()
    }
}

/// Where a measurement stands between the lowest and the highest it has lately been.
///
/// How loud a passage is on average, or how far the sound leans, differs from song to song and
/// moves little within one, so fixed limits show most music as one end or as one middle.
struct Range {
    low: f64,
    high: f64,
    /// The narrowest the range gets: less than this is noise, not a change in the music.
    least: f64,
}

/// Seconds for the range to close in on what the music does now.
const RANGE_MEMORY: f64 = 15.0;

impl Range {
    fn new(low: f64, high: f64, least: f64) -> Self {
        Self { low, high, least }
    }

    /// Take in `value` (0..1), `step` seconds after the last one, and place it, 0..1.
    fn place(&mut self, value: f64, step: f64) -> f64 {
        let forget = 1.0 - (-step / RANGE_MEMORY).exp();
        self.low = value.min(self.low + (value - self.low) * forget);
        self.high = value.max(self.high + (value - self.high) * forget);
        let span = (self.high - self.low).max(self.least);
        // steady music sits in the middle, but silence is the low end and full scale the high one
        let middle = ((self.low + self.high) / 2.0).clamp(span / 2.0, 1.0 - span / 2.0);
        ((value - middle) / span + 0.5).clamp(0.0, 1.0)
    }
}

struct Published {
    held: VecDeque<(f64, Levels, bool)>,
    last_onset: f64,
    delay: f64,
    sensitivity: f64,
    levels: Levels,
    beats: u64,
    last_beat: f64,
}

/// Levels and beats as the effects see them.
///
/// `delay` holds them back by that many seconds: the capture hears the sound before
/// a Bluetooth speaker plays it, so without a delay the light runs ahead of what you
/// hear. `sensitivity` (0..1) decides which onsets count as beats.
pub struct AudioSource {
    clock: Clock,
    state: Mutex<Published>,
}

/// What an effect reads from an [`AudioSource`] for one frame.
#[derive(Debug, Clone, Copy)]
pub struct Heard {
    pub levels: Levels,
    pub beats: u64,
    pub last_beat: f64,
    pub now: f64,
}

impl AudioSource {
    pub fn new(clock: Clock) -> Arc<Self> {
        Arc::new(Self {
            clock,
            state: Mutex::new(Published {
                held: VecDeque::new(),
                last_onset: f64::NEG_INFINITY,
                delay: 0.0,
                sensitivity: DEFAULT_SENSITIVITY,
                levels: Levels::default(),
                beats: 0,
                last_beat: f64::NEG_INFINITY,
            }),
        })
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Published> {
        self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub fn now(&self) -> f64 {
        (self.clock)()
    }

    pub fn set_delay(&self, delay: f64) -> Result<()> {
        if !(0.0..=MAX_DELAY).contains(&delay) {
            return Err(invalid(format!("delay must be within 0..{MAX_DELAY} seconds")));
        }
        self.lock().delay = delay;
        Ok(())
    }

    pub fn set_sensitivity(&self, sensitivity: f64) -> Result<()> {
        if !(0.0..=1.0).contains(&sensitivity) {
            return Err(invalid("sensitivity must be within 0..1"));
        }
        self.lock().sensitivity = sensitivity;
        Ok(())
    }

    /// Take one analysed block; `onset` is the bass relative to its recent average.
    pub fn publish(&self, levels: Levels, onset: f64) {
        let now = self.now();
        let mut state = self.lock();
        let beat = onset >= beat_ratio(state.sensitivity) && now - state.last_onset > BEAT_GAP;
        if beat {
            state.last_onset = now;
        }
        let due = now + state.delay;
        state.held.push_back((due, levels, beat));
        Self::release(&mut state, now);
    }

    fn release(state: &mut Published, now: f64) {
        while state.held.front().is_some_and(|(due, _, _)| *due <= now) {
            let (due, levels, beat) = state.held.pop_front().expect("checked above");
            state.levels = levels;
            if beat {
                state.beats += 1;
                state.last_beat = due;
            }
        }
    }

    /// Forget what was pending and go silent, for when the feed stops.
    pub fn clear(&self) {
        let mut state = self.lock();
        state.held.clear();
        state.levels = Levels::default();
    }

    pub fn heard(&self) -> Heard {
        let now = self.now();
        let mut state = self.lock();
        Self::release(&mut state, now); // a delayed block falls due even when no new one arrives
        Heard { levels: state.levels, beats: state.beats, last_beat: state.last_beat, now }
    }
}

/// Analyses signed 16-bit PCM into band levels and onsets, block by block.
///
/// A microphone hears the room as well as the music, so with `mic` the steady
/// noise of the room is estimated and taken off each band.
pub struct Analyzer {
    rate: u32,
    block: usize,
    channels: usize,
    mic: bool,
    window: Vec<f64>,
    bins: [(usize, usize); 3],
    decay: f64,
    room_rise: f64,
    room: [f64; 3],
    peaks: [f64; 3],
    bass_average: f64,
    pending: Vec<i16>,
    fft: Arc<dyn Fft<f64>>,
    scratch: Vec<Complex<f64>>,
}

impl Analyzer {
    /// Size the analysis for `rate`; without `block`, pick one of about 23 ms or more.
    pub fn new(rate: u32, channels: usize, mic: bool, block: Option<usize>) -> Self {
        let block = block.unwrap_or_else(|| {
            let mut block = BLOCK;
            while rate as f64 / block as f64 > 60.0 {
                block *= 2; // keep the bins near 45 Hz wide so the bass band stays resolved
            }
            block
        });
        let hz_per_bin = rate as f64 / block as f64;
        let edge = |hz: f64| crate::color::round(hz / hz_per_bin) as usize;
        let bins = BANDS_HZ.map(|(lo, hi)| (edge(lo).max(1), edge(hi)));
        // numpy.hanning
        let window = (0..block).map(|n| 0.5 - 0.5 * (2.0 * PI * n as f64 / (block as f64 - 1.0)).cos()).collect();
        let seconds = block as f64 / rate as f64;
        Self {
            rate,
            block,
            channels: channels.max(1),
            mic,
            window,
            bins,
            decay: 0.5f64.powf(seconds / GAIN_HALF_LIFE),
            room_rise: 2.0f64.powf(seconds / ROOM_DOUBLING),
            room: [f64::INFINITY; 3],
            peaks: [0.0; 3],
            bass_average: 0.0,
            pending: Vec::new(),
            fft: FftPlanner::new().plan_fft_forward(block),
            scratch: vec![Complex::default(); block],
        }
    }

    pub fn rate(&self) -> u32 {
        self.rate
    }

    pub fn channels(&self) -> usize {
        self.channels
    }

    pub fn block(&self) -> usize {
        self.block
    }

    /// Consume interleaved samples; returns each analysed block as levels and onset strength.
    pub fn feed(&mut self, pcm: &[i16]) -> Vec<(Levels, f64)> {
        self.pending.extend_from_slice(pcm);
        let size = self.block * self.channels;
        let mut blocks = Vec::new();
        while self.pending.len() >= size {
            let samples: Vec<i16> = self.pending.drain(..size).collect();
            blocks.push(self.analyse(&samples));
        }
        blocks
    }

    /// Like [`feed`](Self::feed), from little-endian bytes as most capture APIs deliver them.
    pub fn feed_bytes(&mut self, pcm: &[u8]) -> Vec<(Levels, f64)> {
        let samples: Vec<i16> = pcm.as_chunks::<2>().0.iter().map(|pair| i16::from_le_bytes(*pair)).collect();
        self.feed(&samples)
    }

    fn balance(&self, samples: &[i16]) -> f64 {
        if self.channels < 2 {
            return 0.0;
        }
        let rms = |side: usize| {
            let sum: f64 =
                samples.chunks_exact(self.channels).map(|frame| (frame[side] as f64 / 32768.0).powi(2)).sum();
            (sum / self.block as f64).sqrt()
        };
        let (left, right) = (rms(0), rms(1));
        let total = left + right;
        if total > SILENCE {
            (right - left) / total
        } else {
            0.0
        }
    }

    fn analyse(&mut self, samples: &[i16]) -> (Levels, f64) {
        let channels = self.channels;
        for (i, frame) in samples.chunks_exact(channels).enumerate() {
            let mean = frame.iter().map(|&s| s as f64 / 32768.0).sum::<f64>() / channels as f64;
            self.scratch[i] = Complex::new(mean * self.window[i], 0.0);
        }
        self.fft.process(&mut self.scratch);
        let half = self.block as f64 / 2.0;
        let spectrum_len = self.block / 2 + 1;
        let mut values = [0.0f64; 3];
        for (band, &(lo, hi)) in self.bins.iter().enumerate() {
            let hi = hi.min(spectrum_len);
            values[band] = if hi > lo {
                self.scratch[lo..hi].iter().map(|c| c.norm() / half).sum::<f64>() / (hi - lo) as f64
            } else {
                0.0
            };
        }
        if self.mic {
            for (band, value) in values.iter_mut().enumerate() {
                *value = self.above_room(band, *value);
            }
        }
        let mut levels = [0.0f64; 3];
        for (i, &value) in values.iter().enumerate() {
            let heard = value > SILENCE;
            // the gain holds through a pause, or the first faint sound after it would read as full level
            if heard {
                self.peaks[i] = value.max(self.peaks[i] * self.decay);
                levels[i] = value / self.peaks[i];
            }
        }
        let bass = values[0];
        let mut onset = 0.0;
        if levels[0] >= BEAT_FLOOR {
            // something faint after a loud passage is not a beat
            onset = if self.bass_average > 0.0 { ONSET_CAP.min(bass / self.bass_average) } else { ONSET_CAP };
        }
        // fast enough to catch up with a sustained note before the gap allows another beat
        self.bass_average += 0.25 * (bass - self.bass_average);
        let result = Levels { bass: levels[0], mid: levels[1], treble: levels[2], balance: self.balance(samples) };
        (result, onset)
    }

    /// What of `value` stands out of the room's noise, the least the band has held lately.
    fn above_room(&mut self, band: usize, value: f64) -> f64 {
        self.room[band] = value.min(self.room[band].max(SILENCE / 10.0) * self.room_rise);
        (value - ROOM_MARGIN * self.room[band]).max(0.0)
    }
}

/// How a beat shows: the flash falls at `decay` per second and the light never drops
/// below `floor` of its brightness.
///
/// Without a colour the hue turns `step` degrees on every beat, at `saturation`.
#[derive(Debug, Clone, Copy)]
pub struct Beat {
    /// Degrees the hue turns on each beat, when the colour is not given.
    pub step: f64,
    /// How fast the flash falls, per second.
    pub decay: f64,
    /// The brightness (0..1) kept between beats.
    pub floor: f64,
    /// How colourful the stepped hue is (0..1), when the colour is not given.
    pub saturation: f64,
}

/// Flash on every beat and glow with the bass in between.
///
/// Without a `color` the hue steps to a new one on each beat.
pub fn music_beat(
    source: Arc<AudioSource>,
    color: Option<Color>,
    beat: Beat,
    delay: f64,
    sensitivity: f64,
) -> Result<Effect> {
    let Beat { step, decay, floor, saturation } = beat;
    if !(1.0..=180.0).contains(&step) {
        return Err(invalid("step must be within 1..180 degrees"));
    }
    if decay <= 0.0 {
        return Err(invalid("decay must be positive"));
    }
    if !(0.0..=1.0).contains(&floor) {
        return Err(invalid("floor must be within 0..1"));
    }
    if !(0.0..=1.0).contains(&saturation) {
        return Err(invalid("saturation must be within 0..1"));
    }
    source.set_delay(delay)?;
    source.set_sensitivity(sensitivity)?;
    let color = color.map(|color| color.full());
    Ok(Box::new(move |_t| {
        let heard = source.heard();
        let flash = (-decay * (heard.now - heard.last_beat)).exp();
        let level = (floor + (1.0 - floor) * flash.max(0.6 * heard.levels.bass)).min(1.0);
        if level < DARK {
            return OFF; // scaled() never rounds a lit channel to zero, silence should be dark
        }
        match color {
            Some(color) => color.scaled(level),
            None => Color::from_hsv(heard.beats as f64 * step, saturation, 1.0).scaled(level),
        }
    }))
}

/// What the colour of [`music_blend`] follows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Follow {
    /// Where the sound sits between left and right.
    Balance,
    /// Whether the weight of the sound lies in the bass or in the treble.
    Brightness,
}

/// The names [`Follow`] goes by, in the order front ends offer them.
pub const FOLLOWS: [&str; 2] = ["brightness", "balance"];

impl Follow {
    pub fn from_name(name: &str) -> Option<Self> {
        Some(match name {
            "balance" => Follow::Balance,
            "brightness" => Follow::Brightness,
            _ => return None,
        })
    }
}

/// How [`music_blend`] reads the sound and moves between its two colours.
#[derive(Debug, Clone, Copy)]
pub struct Blend {
    /// What the colour follows.
    pub follow: Follow,
    /// The colour at the low end of what is followed, and at the high end.
    pub low: Color,
    pub high: Color,
    /// Seconds the colour takes to settle on a new position.
    pub smoothing: f64,
    /// How fast the brightness falls after a loud moment, per second.
    pub release: f64,
}

/// Blend between two colours by one measurement of the sound; brightness follows the loudness.
///
/// The ends are the furthest the music has lately leaned either way. Silence says nothing
/// about the position, so the last one is kept until a sound comes back.
pub fn music_blend(source: Arc<AudioSource>, blend: Blend, delay: f64) -> Result<Effect> {
    let Blend { follow, low, high, smoothing, release } = blend;
    if smoothing < 0.0 {
        return Err(invalid("smoothing must not be negative"));
    }
    if release <= 0.0 {
        return Err(invalid("release must be positive"));
    }
    source.set_delay(delay)?;
    let (low, high) = (low.full(), high.full());
    let mut range = match follow {
        Follow::Brightness => Range::new(0.35, 0.65, 0.15),
        Follow::Balance => Range::new(0.45, 0.55, 0.05),
    };
    let mut position = 0.5;
    let mut shown = 0.0f64;
    let mut last = 0.0;
    Ok(Box::new(move |t| {
        let step = (t - last).max(0.0);
        last = t;
        let levels = source.heard().levels;
        let loudness = levels.loudness();
        let faded = (shown - release * step).max(0.0);
        if loudness > 0.0 {
            let lean = match follow {
                Follow::Balance => 0.5 + 0.5 * levels.balance,
                Follow::Brightness => (0.5 * levels.mid + levels.treble) / (levels.bass + levels.mid + levels.treble),
            };
            let target = range.place(lean, step);
            if opened(faded) < DARK || smoothing <= 0.0 {
                position = target; // out of the dark a sound starts where it is
            } else {
                position += (target - position) * (1.0 - (-step / smoothing).exp());
            }
        }
        shown = loudness.max(faded);
        let level = opened(shown);
        if level >= DARK {
            lifted(low.mix(&high, position), &[low, high]).scaled(level)
        } else {
            OFF
        }
    }))
}

/// A calm colour that breathes every `period` seconds, with `accent` flashing on the beats.
///
/// Never dark: in silence it is only the breathing.
pub fn music_ambient(
    source: Arc<AudioSource>,
    base: Color,
    accent: Color,
    period: f64,
    decay: f64,
    delay: f64,
    sensitivity: f64,
) -> Result<Effect> {
    if period <= 0.0 {
        return Err(invalid("period must be positive"));
    }
    if decay <= 0.0 {
        return Err(invalid("decay must be positive"));
    }
    source.set_delay(delay)?;
    source.set_sensitivity(sensitivity)?;
    let (base, accent) = (base.full(), accent.full());
    Ok(Box::new(move |t| {
        let heard = source.heard();
        let swell = 0.5 - 0.5 * (2.0 * PI * t / period).cos();
        let flash = (-decay * (heard.now - heard.last_beat)).exp();
        base.scaled(0.5 + 0.5 * swell).mix(&accent, flash)
    }))
}

/// What to multiply the squared levels of `bands` by so that the loudest shows as [`opened`]
/// says and the others keep their proportion to it.
fn band_gain(bands: &[f64]) -> f64 {
    let loudest = bands.iter().copied().fold(0.0, f64::max);
    if loudest > 0.0 {
        opened(loudest) / (loudest * loudest)
    } else {
        0.0
    }
}

/// Bass drives red, mids green and treble blue; `release` is the fall rate per second.
pub fn music_spectrum(source: Arc<AudioSource>, release: f64, delay: f64) -> Result<Effect> {
    source.set_delay(delay)?;
    let mut shown = [0.0f64; 3];
    let mut last = 0.0;
    Ok(Box::new(move |t| {
        let fall = release * (t - last).max(0.0);
        last = t;
        let levels = source.heard().levels;
        for (shown, target) in shown.iter_mut().zip([levels.bass, levels.mid, levels.treble]) {
            *shown = target.max(*shown - fall);
        }
        // all three by the same gain, or a loud passage would wash out to white
        let gain = band_gain(&shown);
        let channel = |value: f64| crate::color::round(255.0 * gain * value * value).clamp(0.0, 255.0) as u8;
        Color::rgb(channel(shown[0]), channel(shown[1]), channel(shown[2]))
    }))
}

/// One colour whose brightness follows the loudness; `floor` is kept in silence.
pub fn music_volume(source: Arc<AudioSource>, color: Color, release: f64, floor: f64, delay: f64) -> Result<Effect> {
    source.set_delay(delay)?;
    if !(0.0..=1.0).contains(&floor) {
        return Err(invalid("floor must be within 0..1"));
    }
    let color = color.full();
    let mut shown = 0.0f64;
    let mut last = 0.0;
    Ok(Box::new(move |t| {
        shown = source.heard().levels.loudness().max(shown - release * (t - last).max(0.0));
        last = t;
        let level = floor + (1.0 - floor) * opened(shown);
        if level >= DARK {
            color.scaled(level)
        } else {
            OFF
        }
    }))
}

/// The bass in one colour and the treble in another, each as bright as its band is loud.
///
/// The two add up, so a kick and a hi-hat at once show both colours mixed.
pub fn music_bands(source: Arc<AudioSource>, low: Color, high: Color, release: f64, delay: f64) -> Result<Effect> {
    source.set_delay(delay)?;
    if release <= 0.0 {
        return Err(invalid("release must be positive"));
    }
    let (low, high) = (low.full(), high.full());
    let mut shown = [0.0f64; 2];
    let mut last = 0.0;
    Ok(Box::new(move |t| {
        let fall = release * (t - last).max(0.0);
        last = t;
        let levels = source.heard().levels;
        shown = [levels.bass.max(shown[0] - fall), levels.treble.max(shown[1] - fall)];
        let gain = band_gain(&shown);
        let lit = |color: Color, level: f64| if level >= DARK { color.scaled(level) } else { OFF };
        let (low, high) = (lit(low, gain * shown[0] * shown[0]), lit(high, gain * shown[1] * shown[1]));
        Color::rgbw(
            low.r.saturating_add(high.r),
            low.g.saturating_add(high.g),
            low.b.saturating_add(high.b),
            low.w.saturating_add(high.w),
        )
    }))
}

/// Default colours of the bands effect.
pub const BANDS_LOW: Color = Color::rgb(255, 0, 40);
pub const BANDS_HIGH: Color = Color::rgb(0, 120, 255);

/// How loud the music has been lately picks the colour: the first of `colors` for a calm
/// passage, the last for an intense one, by the standards of the music itself. The brightness follows the sound as it is now.
///
/// `smoothing` is how many seconds of music the colour looks back on.
pub fn music_energy(
    source: Arc<AudioSource>,
    colors: &[Color],
    smoothing: f64,
    floor: f64,
    delay: f64,
) -> Result<Effect> {
    source.set_delay(delay)?;
    if colors.is_empty() {
        return Err(invalid("colors must not be empty"));
    }
    if smoothing <= 0.0 {
        return Err(invalid("smoothing must be positive"));
    }
    if !(0.0..=1.0).contains(&floor) {
        return Err(invalid("floor must be within 0..1"));
    }
    let colors: Vec<Color> = colors.iter().map(Color::full).collect();
    let mut energy = 0.0f64;
    let mut range = Range::new(0.15, 0.7, 0.2);
    let mut shown = 0.0f64;
    let mut last = 0.0;
    Ok(Box::new(move |t| {
        let step = (t - last).max(0.0);
        last = t;
        let loudness = source.heard().levels.loudness();
        energy += (loudness - energy) * (1.0 - (-step / smoothing).exp());
        let place = range.place(energy, step);
        shown = loudness.max(shown - ENERGY_RELEASE * step);
        let level = floor + (1.0 - floor) * opened(shown);
        if level < DARK {
            return OFF;
        }
        lifted(along(&colors, place), &colors).scaled(level)
    }))
}

/// How fast the brightness of the energy effect falls, per second.
const ENERGY_RELEASE: f64 = 3.0;
/// Default colours of the energy effect, calm to intense.
pub const ENERGY_COLORS: [Color; 3] = [Color::rgb(0, 60, 255), Color::rgb(200, 0, 255), Color::rgb(255, 30, 0)];

/// A colour that wanders around the wheel, swelling and sinking with the music instead of
/// flashing on it: no beats, only how loud it is, taken slowly.
///
/// `smoothing` is how many seconds the brightness takes to follow the sound, both ways.
pub fn music_chill(
    source: Arc<AudioSource>,
    period: f64,
    saturation: f64,
    floor: f64,
    smoothing: f64,
    delay: f64,
) -> Result<Effect> {
    source.set_delay(delay)?;
    if period <= 0.0 {
        return Err(invalid("period must be positive"));
    }
    if !(0.0..=1.0).contains(&saturation) {
        return Err(invalid("saturation must be within 0..1"));
    }
    if !(0.0..=1.0).contains(&floor) {
        return Err(invalid("floor must be within 0..1"));
    }
    if smoothing < 0.0 {
        return Err(invalid("smoothing must not be negative"));
    }
    let mut shown = 0.0f64;
    let mut range = Range::new(0.15, 0.7, 0.2);
    let mut last = 0.0;
    Ok(Box::new(move |t| {
        let step = (t - last).max(0.0);
        last = t;
        let loudness = source.heard().levels.loudness();
        let blend = if smoothing > 0.0 { 1.0 - (-step / smoothing).exp() } else { 1.0 };
        shown += (loudness - shown) * blend;
        let level = floor + (1.0 - floor) * range.place(shown, step);
        if level < DARK {
            return OFF;
        }
        Color::from_hsv(360.0 * t / period, saturation, 1.0).scaled(level)
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::color::{BLUE, RED, WHITE};
    use crate::effects::WARM;
    use std::sync::atomic::{AtomicU64, Ordering};

    fn manual_clock() -> (Clock, Arc<AtomicU64>) {
        let now = Arc::new(AtomicU64::new(0f64.to_bits()));
        let read = now.clone();
        (Arc::new(move || f64::from_bits(read.load(Ordering::SeqCst))), now)
    }

    fn set(now: &AtomicU64, value: f64) {
        now.store(value.to_bits(), Ordering::SeqCst);
    }

    #[test]
    fn beat_ratio_spans_the_sensitivity() {
        assert!((beat_ratio(0.5) - 1.5).abs() < 1e-12);
        assert!((beat_ratio(0.0) - 5.0).abs() < 1e-12);
    }

    #[test]
    fn delay_holds_levels_back() {
        let (clock, now) = manual_clock();
        let source = AudioSource::new(clock);
        source.set_delay(0.5).unwrap();
        source.publish(Levels { bass: 1.0, ..Levels::default() }, 10.0);
        assert_eq!(source.heard().levels.bass, 0.0);
        set(&now, 0.6);
        let heard = source.heard();
        assert_eq!(heard.levels.bass, 1.0);
        assert_eq!(heard.beats, 1);
        assert!((heard.last_beat - 0.5).abs() < 1e-12);
    }

    #[test]
    fn beats_need_a_gap() {
        let (clock, now) = manual_clock();
        let source = AudioSource::new(clock);
        source.publish(Levels::default(), 10.0);
        set(&now, 0.1);
        source.publish(Levels::default(), 10.0);
        set(&now, 0.3);
        source.publish(Levels::default(), 10.0);
        assert_eq!(source.heard().beats, 2);
    }

    #[test]
    fn analyzer_hears_bass_and_beats() {
        let mut analyzer = Analyzer::new(RATE, 1, false, None);
        let silence = vec![0i16; BLOCK * 4];
        assert!(analyzer.feed(&silence).iter().all(|(levels, onset)| levels.bass == 0.0 && *onset == 0.0));
        let tone: Vec<i16> =
            (0..BLOCK * 2).map(|i| ((2.0 * PI * 100.0 * i as f64 / RATE as f64).sin() * 16000.0) as i16).collect();
        let blocks = analyzer.feed(&tone);
        assert_eq!(blocks.len(), 2);
        let (levels, onset) = blocks[0];
        assert!(levels.bass > 0.99, "{levels:?}");
        assert!(levels.treble < 0.5, "{levels:?}");
        assert_eq!(onset, ONSET_CAP);
        // a steady note is no longer a beat
        assert!(blocks[1].1 < 5.0);
    }

    #[test]
    fn stereo_balance_reads_the_louder_side() {
        let mut analyzer = Analyzer::new(RATE, 2, false, None);
        let pcm: Vec<i16> = (0..BLOCK)
            .flat_map(|i| {
                let s = ((2.0 * PI * 440.0 * i as f64 / RATE as f64).sin() * 10000.0) as i16;
                [s / 4, s]
            })
            .collect();
        let (levels, _) = analyzer.feed(&pcm)[0];
        assert!(levels.balance > 0.5, "{levels:?}");
    }

    #[test]
    fn beat_flashes_in_one_colour_and_goes_dark() {
        let (clock, now) = manual_clock();
        let source = AudioSource::new(clock);
        let beat = Beat { step: 47.0, decay: 5.0, floor: 0.0, saturation: 1.0 };
        let mut effect = music_beat(source.clone(), Some(RED), beat, 0.0, 0.5).unwrap();
        assert_eq!(effect(0.0), OFF);
        source.publish(Levels::default(), 10.0);
        assert_eq!(effect(0.0), RED);
        set(&now, 3.0);
        assert_eq!(effect(3.0), OFF);
    }

    #[test]
    fn beat_steps_the_hue_and_keeps_a_floor() {
        let (clock, now) = manual_clock();
        let source = AudioSource::new(clock);
        let beat = Beat { step: 120.0, decay: 5.0, floor: 0.2, saturation: 1.0 };
        let mut effect = music_beat(source.clone(), None, beat, 0.0, 0.5).unwrap();
        assert_eq!(effect(0.0), Color::rgb(51, 0, 0)); // never beat and silent: the floor, in red
        set(&now, 10.0);
        source.publish(Levels::default(), 10.0); // a beat, the bass silent
        assert_eq!(effect(0.0), Color::rgb(0, 255, 0));
        set(&now, 13.0);
        assert_eq!(effect(3.0), Color::rgb(0, 51, 0));
        source.publish(Levels::default(), 10.0);
        assert_eq!(effect(3.0), Color::rgb(0, 0, 255));
    }

    #[test]
    fn beat_refuses_what_does_not_fit() {
        let (clock, _) = manual_clock();
        let source = AudioSource::new(clock);
        for (step, decay, floor, saturation, delay, sensitivity) in [
            (0.0, 5.0, 0.1, 1.0, 0.0, 0.5),
            (200.0, 5.0, 0.1, 1.0, 0.0, 0.5),
            (47.0, 0.0, 0.1, 1.0, 0.0, 0.5),
            (47.0, 5.0, 2.0, 1.0, 0.0, 0.5),
            (47.0, 5.0, 0.1, -1.0, 0.0, 0.5),
            (47.0, 5.0, 0.1, 1.0, 5.0, 0.5),
            (47.0, 5.0, 0.1, 1.0, 0.0, 2.0),
        ] {
            let beat = Beat { step, decay, floor, saturation };
            assert!(music_beat(source.clone(), None, beat, delay, sensitivity).is_err());
        }
    }

    fn blending(follow: Follow, low: Color, high: Color) -> Blend {
        Blend { follow, low, high, smoothing: 0.0, release: 2.0 }
    }

    #[test]
    fn range_fits_itself_to_the_music() {
        let mut range = Range::new(0.15, 0.7, 0.2);
        assert_eq!(range.place(0.0, 0.05), 0.0); // silence
                                                 // a song that only moves between 0.6 and 0.9 still uses all of it
        let mut placed = vec![];
        for frame in 0..2400 {
            let value = if (frame / 40) % 2 == 0 { 0.6 } else { 0.9 };
            placed.push(range.place(value, 0.05));
        }
        assert!(placed[2320] < 0.1 && placed[2360] > 0.9, "{} {}", placed[2320], placed[2360]);
        for _ in 0..4000 {
            range.place(0.6, 0.05);
        }
        assert!((range.place(0.6, 0.05) - 0.5).abs() < 0.01); // steady: the middle
        assert!(range.place(0.61, 0.05) < 0.6); // and noise stays small
    }

    #[test]
    fn blend_follows_where_the_weight_lies() {
        let (clock, _) = manual_clock();
        let source = AudioSource::new(clock);
        let mut effect = music_blend(source.clone(), blending(Follow::Brightness, RED, BLUE), 0.0).unwrap();
        assert_eq!(effect(0.0), OFF); // silent: dark, and no division by zero
        source.publish(Levels { bass: 1.0, ..Levels::default() }, 0.0);
        assert_eq!(effect(1.0), RED);
        source.publish(Levels { treble: 1.0, ..Levels::default() }, 0.0);
        assert_eq!(effect(1.05), BLUE);
        source.publish(Levels::default(), 0.0);
        assert_eq!(effect(1.35), Color::rgb(0, 0, 64)); // silence: fallen to 0.4, the colour stays
        assert_eq!(effect(3.0), OFF);
        let smooth = Blend { smoothing: 0.5, ..blending(Follow::Brightness, RED, BLUE) };
        let mut effect = music_blend(source.clone(), smooth, 0.0).unwrap();
        source.publish(Levels { bass: 1.0, ..Levels::default() }, 0.0);
        assert_eq!(effect(0.0), RED); // out of the dark it starts where the sound is
        source.publish(Levels { treble: 1.0, ..Levels::default() }, 0.0);
        let turning = effect(0.1);
        assert!(turning.r == 255 && turning.b > 0, "{turning:?}");
    }

    #[test]
    fn blend_follows_the_balance_between_the_sides() {
        let (clock, _) = manual_clock();
        let source = AudioSource::new(clock);
        let mut effect = music_blend(source.clone(), blending(Follow::Balance, BLUE, RED), 0.0).unwrap();
        source.publish(Levels { bass: 1.0, balance: -0.2, ..Levels::default() }, 0.0);
        assert_eq!(effect(1.0), BLUE); // the furthest left it has been
        source.publish(Levels { bass: 1.0, balance: 0.2, ..Levels::default() }, 0.0);
        assert_eq!(effect(2.0), RED);
    }

    #[test]
    fn blend_refuses_what_does_not_fit() {
        let (clock, _) = manual_clock();
        let source = AudioSource::new(clock);
        let good = blending(Follow::Brightness, RED, BLUE);
        for (blend, delay) in
            [(Blend { smoothing: -1.0, ..good }, 0.0), (Blend { release: 0.0, ..good }, 0.0), (good, 5.0)]
        {
            assert!(music_blend(source.clone(), blend, delay).is_err());
        }
    }

    #[test]
    fn ambient_breathes_and_never_goes_dark() {
        let (clock, now) = manual_clock();
        let source = AudioSource::new(clock);
        let mut effect = music_ambient(source.clone(), Color::rgb(100, 0, 0), BLUE, 6.0, 5.0, 0.0, 0.5).unwrap();
        assert_eq!(effect(0.0), Color::rgb(128, 0, 0)); // never beat and silent: half of the full red
        assert_eq!(effect(3.0), RED); // half way through the swell
        set(&now, 10.0);
        source.publish(Levels::default(), 10.0);
        assert_eq!(effect(3.0), BLUE); // a beat shows the accent
        set(&now, 20.0);
        assert_eq!(effect(3.0), RED); // and the breathing is back
    }

    #[test]
    fn ambient_refuses_what_does_not_fit() {
        let (clock, _) = manual_clock();
        let source = AudioSource::new(clock);
        for (period, decay, delay, sensitivity) in
            [(0.0, 5.0, 0.0, 0.5), (6.0, 0.0, 0.0, 0.5), (6.0, 5.0, 5.0, 0.5), (6.0, 5.0, 0.0, 2.0)]
        {
            assert!(music_ambient(source.clone(), WARM, WHITE, period, decay, delay, sensitivity).is_err());
        }
    }

    #[test]
    fn ordinary_loud_music_opens_the_light_fully() {
        let (clock, _) = manual_clock();
        let source = AudioSource::new(clock);
        let dark = Color::rgb(0, 122, 31); // says only which green
        let mut volume = music_volume(source.clone(), dark, 3.0, 0.0, 0.0).unwrap();
        let mut energy = music_energy(source.clone(), &[dark], 4.0, 0.0, 0.0).unwrap();
        let mut bands = music_bands(source.clone(), dark, BLUE, 3.0, 0.0).unwrap();
        let mut spectrum = music_spectrum(source.clone(), 3.0, 0.0).unwrap();
        let blend = blending(Follow::Balance, dark, dark);
        let mut blend = music_blend(source.clone(), blend, 0.0).unwrap();
        source.publish(Levels { bass: LOUD, ..Levels::default() }, 0.0);
        let green = Color::rgb(0, 255, 65);
        for effect in [&mut volume, &mut energy, &mut bands, &mut blend] {
            assert_eq!(effect(0.0), green);
        }
        assert_eq!(spectrum(0.0), RED);
        let mut mixed = music_blend(source.clone(), blending(Follow::Balance, RED, BLUE), 0.0).unwrap();
        assert_eq!(mixed(0.0), Color::rgb(255, 0, 255)); // halfway is no dimmer than the ends
        let mut fading = music_blend(source.clone(), blending(Follow::Balance, RED, OFF), 0.0).unwrap();
        assert_eq!(fading(0.0), Color::rgb(128, 0, 0)); // unless an end is black

        // half as loud is a quarter as bright: the contrast is still there
        source.publish(Levels { bass: LOUD / 2.0, ..Levels::default() }, 0.0);
        assert_eq!(volume(10.0), green.scaled(0.25));
    }

    #[test]
    fn spectrum_keeps_its_hue_in_a_loud_passage() {
        let (clock, _) = manual_clock();
        let source = AudioSource::new(clock);
        let mut effect = music_spectrum(source.clone(), 3.0, 0.0).unwrap();
        source.publish(Levels { bass: 1.0, mid: 0.8, ..Levels::default() }, 0.0);
        assert_eq!(effect(0.0), Color::rgb(255, 163, 0)); // the mids are at LOUD too, but not full
    }

    #[test]
    fn bands_show_the_bass_and_the_treble_in_their_own_colours() {
        let (clock, _) = manual_clock();
        let source = AudioSource::new(clock);
        let mut effect = music_bands(source.clone(), RED, BLUE, 2.0, 0.0).unwrap();
        assert_eq!(effect(0.0), OFF);
        source.publish(Levels { bass: 1.0, ..Levels::default() }, 0.0);
        assert_eq!(effect(0.1), RED);
        source.publish(Levels { treble: 1.0, mid: 1.0, ..Levels::default() }, 0.0);
        assert_eq!(effect(0.35), Color::rgb(64, 0, 255)); // the bass has fallen to a half, squared, next to a full treble
        source.publish(Levels::default(), 0.0);
        assert_eq!(effect(5.0), OFF);
        assert!(music_bands(source, RED, BLUE, 0.0, 0.0).is_err());
    }

    #[test]
    fn energy_picks_the_colour_by_how_loud_it_has_been() {
        let (clock, _) = manual_clock();
        let source = AudioSource::new(clock);
        let mut effect = music_energy(source.clone(), &[BLUE, RED], 2.0, 0.0, 0.0).unwrap();
        assert_eq!(effect(0.0), OFF);
        source.publish(Levels { mid: 1.0, ..Levels::default() }, 0.0);
        let first = effect(0.05);
        assert!(first.b == 255 && first.r < 20, "{first:?}"); // loud just now, calm until now
        let later = effect(1.0);
        assert!(later.r > 100 && later.b > 30, "{later:?}"); // on its way
        assert_eq!(effect(30.0), RED);
        let mut lit = music_energy(source.clone(), &[BLUE, RED], 2.0, 0.5, 0.0).unwrap();
        source.publish(Levels::default(), 0.0);
        assert_eq!(lit(0.0), Color::rgb(0, 0, 128)); // the floor, in the calm colour
        assert!(music_energy(source.clone(), &[], 2.0, 0.0, 0.0).is_err());
        assert!(music_energy(source, &[BLUE], 0.0, 0.0, 0.0).is_err());
    }

    #[test]
    fn chill_swells_slowly_and_keeps_its_floor() {
        let (clock, _) = manual_clock();
        let source = AudioSource::new(clock);
        let mut effect = music_chill(source.clone(), 60.0, 1.0, 0.2, 1.0, 0.0).unwrap();
        assert_eq!(effect(0.0), Color::rgb(51, 0, 0)); // silent: the floor, at the start of the wheel
        source.publish(Levels { bass: 1.0, ..Levels::default() }, 0.0);
        let soon = effect(0.1).r;
        assert!((51..=80).contains(&soon), "{soon}"); // a loud moment does not flash
        assert!(effect(10.0).r.max(effect(10.0).g) >= 250);
        source.publish(Levels::default(), 0.0);
        let sinking = effect(10.1);
        assert!(sinking.r.max(sinking.g) > 150, "{sinking:?}"); // nor does it drop at once
        for (period, saturation, floor, smoothing) in
            [(0.0, 1.0, 0.2, 1.0), (60.0, 2.0, 0.2, 1.0), (60.0, 1.0, 2.0, 1.0), (60.0, 1.0, 0.2, -1.0)]
        {
            assert!(music_chill(source.clone(), period, saturation, floor, smoothing, 0.0).is_err());
        }
    }
}
