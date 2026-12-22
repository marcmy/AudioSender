//! The receive buffer and everything that happens inside the audio callback.
//!
//! # How buffering adapts
//!
//! Every block written to the ring carries its arrival time. When a block is played we know how
//! early it arrived: its *slack*. A device that fetches audio in periods of 10 ms needs 10 ms of
//! slack just to function. What matters is the rest: if it reaches zero the next delay is
//! audible, and whatever exceeds the safety margin is needless latency.
//!
//! The [`Estimator`] keeps the smallest slack of each recent second. The controller steers the
//! worst of them towards one period plus the safety margin by playing imperceptibly faster or
//! slower (at most 0.5 %), so the buffer grows when the network gets worse and shrinks when it
//! gets better. The same loop absorbs the difference between the two computers' clocks, which is
//! estimated separately so that it can be cancelled before it adds up.
//!
//! If audio runs out anyway, playback pauses just long enough that the same delay would not
//! interrupt it again, and spikes are remembered for longer.
//!
//! # Real-time rules
//!
//! [`Playout::render`] runs on the audio thread: no allocation, locks, logging or system calls.

use super::resampler::Resampler;
use super::types::{CHANNELS, FRAMES_PER_US, SAMPLE_RATE};
use cpal::{FromSample, Sample};
use rtrb::{Consumer, Producer, RingBuffer};
use std::cell::Cell;
use std::sync::atomic::{AtomicI32, AtomicU32, Ordering::Relaxed};
use std::sync::Arc;

/// One second: more than the largest configurable buffer.
const RING_FRAMES: usize = SAMPLE_RATE as usize;
const RING_MARKS: usize = 1024;
/// Extra audio collected before starting, until the network's behaviour is known.
const START_MARGIN: f64 = 480.0;
const MAX_CORRECTION: f64 = 0.005;
/// The correction would remove the whole error in this time.
const CORRECTION_SECONDS: f64 = 2.0;
const CORRECTION_SMOOTHING_SECONDS: f64 = 0.2;
/// Seconds of history required before the buffer may shrink.
const SETTLE_SECONDS: usize = 5;
/// Fade after a gap (2 ms), and decay of the last sample into it.
const RAMP: f32 = 1.0 / 96.0;
const TAIL_DECAY: f32 = 0.96;
const VOLUME_SMOOTHING: f32 = 0.005;
const NO_LATENCY: u32 = u32::MAX;

// ---- Shared with other threads ----------------------------------------------------------------

/// Controls and statistics. Plain atomics, so the audio thread never waits for anyone.
#[derive(Debug)]
pub struct PlayoutShared {
    volume: AtomicU32,
    safety_us: AtomicU32,
    max_us: AtomicU32,

    callbacks: AtomicU32,
    callback_frames: AtomicU32,
    buffered_us: AtomicU32,
    software_latency_us: AtomicU32,
    device_latency_us: AtomicU32,
    drift_ppb: AtomicI32,
    underruns: AtomicU32,
    outages: AtomicU32,
    trims: AtomicU32,
    peak: AtomicU32,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct PlayoutStats {
    /// Measured: from the sender's operating system handing over a sample to this computer's
    /// output device accepting it. `None` until the clocks are aligned.
    pub software_latency_ms: Option<f32>,
    /// As reported by the output device, not measured. Includes Bluetooth only if the operating
    /// system knows about it.
    pub device_latency_ms: f32,
    /// Audio waiting in the receive buffer right now.
    pub buffered_ms: f32,
    /// How much faster the sender's audio clock runs.
    pub drift_ppm: f32,
    /// Interruptions because audio arrived late.
    pub underruns: u32,
    /// Interruptions longer than the maximum buffer: sender paused, network gone.
    pub outages: u32,
    /// Times excess audio was skipped to stay below the maximum buffer.
    pub trims: u32,
    pub callbacks: u32,
    pub callback_frames: u32,
}

fn ms_to_us(ms: f32) -> u32 {
    (ms.max(0.0) * 1000.0) as u32
}

impl PlayoutShared {
    pub fn new(safety_ms: f32, max_ms: f32) -> Self {
        Self {
            volume: AtomicU32::new(1f32.to_bits()),
            safety_us: AtomicU32::new(ms_to_us(safety_ms)),
            max_us: AtomicU32::new(ms_to_us(max_ms)),
            callbacks: AtomicU32::new(0),
            callback_frames: AtomicU32::new(0),
            buffered_us: AtomicU32::new(0),
            software_latency_us: AtomicU32::new(NO_LATENCY),
            device_latency_us: AtomicU32::new(0),
            drift_ppb: AtomicI32::new(0),
            underruns: AtomicU32::new(0),
            outages: AtomicU32::new(0),
            trims: AtomicU32::new(0),
            peak: AtomicU32::new(0),
        }
    }

    pub fn set_volume(&self, volume: f32) {
        self.volume.store(volume.clamp(0.0, 1.0).to_bits(), Relaxed);
    }

    /// `safety_ms` is the slack kept at the worst recent moment; `max_ms` bounds the buffer.
    pub fn set_buffer(&self, safety_ms: f32, max_ms: f32) {
        self.safety_us.store(ms_to_us(safety_ms), Relaxed);
        self.max_us.store(ms_to_us(max_ms), Relaxed);
    }

    /// Loudest sample since the last call.
    pub fn take_peak(&self) -> f32 {
        f32::from_bits(self.peak.swap(0, Relaxed))
    }

    pub fn stats(&self) -> PlayoutStats {
        let ms = |a: &AtomicU32| a.load(Relaxed) as f32 / 1000.0;
        let latency = self.software_latency_us.load(Relaxed);
        PlayoutStats {
            software_latency_ms: (latency != NO_LATENCY).then_some(latency as f32 / 1000.0),
            device_latency_ms: ms(&self.device_latency_us),
            buffered_ms: ms(&self.buffered_us),
            drift_ppm: self.drift_ppb.load(Relaxed) as f32 / 1000.0,
            underruns: self.underruns.load(Relaxed),
            outages: self.outages.load(Relaxed),
            trims: self.trims.load(Relaxed),
            callbacks: self.callbacks.load(Relaxed),
            callback_frames: self.callback_frames.load(Relaxed),
        }
    }
}

// ---- Ring --------------------------------------------------------------------------------------

/// Describes the block of audio starting at ring position `start`.
#[derive(Clone, Copy)]
struct Mark {
    start: u64,
    arrival_us: u64,
    capture_us: Option<i64>,
    stream: u32,
}

/// Creates the two ends of a receive buffer feeding a device that runs at `device_rate`.
pub fn playout(shared: Arc<PlayoutShared>, device_rate: u32) -> (RingWriter, Playout) {
    let (samples_in, samples_out) = RingBuffer::new(RING_FRAMES * CHANNELS);
    let (marks_in, marks_out) = RingBuffer::new(RING_MARKS);
    let writer = RingWriter { samples: samples_in, marks: marks_in, position: 0, stream: 0 };
    shared.software_latency_us.store(NO_LATENCY, Relaxed);
    let playout = Playout {
        shared,
        samples: samples_out,
        marks: marks_out,
        resampler: Resampler::new(device_rate),
        position: 0,
        state: State::Starting,
        estimator: Estimator::new(),
        adjust: 0.0,
        anchor: None,
        stream: 0,
        period: 0.0,
        latency_us: None,
        smoother: Smoother::default(),
        splice_in: None,
    };
    (writer, playout)
}

/// Network side of the ring.
pub struct RingWriter {
    samples: Producer<f32>,
    marks: Producer<Mark>,
    position: u64,
    stream: u32,
}

impl RingWriter {
    /// Appends interleaved stereo. Returns false, dropping the block, if the output has stalled.
    pub fn write(&mut self, pcm: &[f32], arrival_us: u64, capture_us: Option<i64>) -> bool {
        if self.marks.slots() == 0 {
            return false;
        }
        let Ok(chunk) = self.samples.write_chunk_uninit(pcm.len()) else { return false };
        // The mark goes first so that the callback never sees audio without one.
        let mark = Mark { start: self.position, arrival_us, capture_us, stream: self.stream };
        let _ = self.marks.push(mark);
        chunk.fill_from_iter(pcm.iter().copied());
        self.position += (pcm.len() / CHANNELS) as u64;
        true
    }

    /// What follows is unrelated to what came before.
    pub fn restart(&mut self) {
        self.stream = self.stream.wrapping_add(1);
    }
}

// ---- Estimator ---------------------------------------------------------------------------------

const BUCKETS: usize = 128;
const MIN_WINDOW: usize = 10;
const MAX_WINDOW: usize = 120;
/// Seconds used to estimate drift.
const DRIFT_SECONDS: usize = 30;
const MAX_DRIFT: f64 = 0.001;

/// One second of slack readings, in frames, with all of our own corrections undone.
#[derive(Clone, Copy)]
struct Bucket {
    min: f64,
    sum: f64,
    count: u32,
}

const EMPTY: Bucket = Bucket { min: f64::INFINITY, sum: 0.0, count: 0 };

struct Estimator {
    buckets: [Bucket; BUCKETS],
    current: usize,
    /// Completed buckets, up to `BUCKETS - 1`.
    completed: usize,
    elapsed: f64,
    /// Input consumed so far beyond what the passage of time called for: positive after playing
    /// faster or skipping, negative after playing slower or inserting silence. Every frame of it
    /// reduces the slack of all later blocks, so adding it back makes old readings comparable.
    correction: f64,
    /// Sender clock relative to ours, as a fraction.
    drift: f64,
    /// Seconds for which a spike is remembered.
    window: usize,
    since_underrun: usize,
}

impl Estimator {
    fn new() -> Self {
        Self {
            buckets: [EMPTY; BUCKETS],
            current: 0,
            completed: 0,
            elapsed: 0.0,
            correction: 0.0,
            drift: 0.0,
            window: MIN_WINDOW,
            since_underrun: 0,
        }
    }

    /// Forgets all readings but keeps the drift, which is a property of the hardware.
    fn restart(&mut self) {
        *self = Self { drift: self.drift, window: self.window, ..Self::new() };
    }

    fn record(&mut self, slack: f64) {
        let reading = slack + self.correction;
        let bucket = &mut self.buckets[self.current];
        bucket.min = bucket.min.min(reading);
        bucket.sum += reading;
        bucket.count += 1;
    }

    fn bucket(&self, age: usize) -> &Bucket {
        &self.buckets[(self.current + BUCKETS - age) % BUCKETS]
    }

    /// Worst slack in the window, expressed as what it would be now.
    fn worst_slack(&self) -> f64 {
        let per_second = self.drift * SAMPLE_RATE as f64;
        (0..=self.completed.min(self.window))
            .map(|age| self.bucket(age).min + per_second * age as f64)
            .fold(f64::INFINITY, f64::min)
            - self.correction
    }

    fn advance(&mut self, frames: f64) {
        self.elapsed += frames;
        if self.elapsed < SAMPLE_RATE as f64 {
            return;
        }
        self.elapsed -= SAMPLE_RATE as f64;
        self.current = (self.current + 1) % BUCKETS;
        self.buckets[self.current] = EMPTY;
        self.completed = (self.completed + 1).min(BUCKETS - 1);
        self.fit_drift();

        self.since_underrun += 1;
        if self.window > MIN_WINDOW && self.since_underrun >= self.window * 2 {
            self.window = (self.window / 2).max(MIN_WINDOW);
            self.since_underrun = 0;
        }
    }

    /// Least-squares slope through the average slack of recent seconds.
    fn fit_drift(&mut self) {
        let (mut n, mut sx, mut sy, mut sxx, mut sxy) = (0.0, 0.0, 0.0, 0.0, 0.0);
        for age in 1..=self.completed.min(DRIFT_SECONDS) {
            let b = self.bucket(age);
            if b.count > 0 {
                let (x, y) = (-(age as f64), b.sum / b.count as f64);
                n += 1.0;
                sx += x;
                sy += y;
                sxx += x * x;
                sxy += x * y;
            }
        }
        if n >= 10.0 {
            let slope = (n * sxy - sx * sy) / (n * sxx - sx * sx);
            self.drift = (slope / SAMPLE_RATE as f64).clamp(-MAX_DRIFT, MAX_DRIFT);
        }
    }

    fn on_underrun(&mut self) {
        self.window = (self.window * 2).min(MAX_WINDOW);
        self.since_underrun = 0;
    }
}

// ---- Output smoothing --------------------------------------------------------------------------

/// Applies volume and hides discontinuities.
#[derive(Default)]
struct Smoother {
    volume: f32,
    /// Fade-in of new audio after a discontinuity, 0 to 1.
    ramp: f32,
    /// What remains of the sample before the discontinuity.
    tail: [f32; CHANNELS],
    /// Samples to keep silent before the fade-in starts.
    hold: usize,
    last: [f32; CHANNELS],
    peak: f32,
}

impl Smoother {
    /// The next sample does not continue the previous one.
    fn splice(&mut self) {
        self.splice_after(0);
    }

    /// The same, for new audio that only starts `hold` samples later.
    fn splice_after(&mut self, hold: usize) {
        self.tail = self.last;
        self.ramp = 0.0;
        self.hold = hold;
    }

    #[inline]
    fn next(&mut self, input: [f32; CHANNELS], volume: f32) -> [f32; CHANNELS] {
        self.volume += (volume - self.volume) * VOLUME_SMOOTHING;
        let gain = self.volume * self.ramp;
        if self.hold > 0 {
            self.hold -= 1;
        } else {
            self.ramp = (self.ramp + RAMP).min(1.0);
        }
        for c in 0..CHANNELS {
            self.peak = self.peak.max(input[c].abs());
            self.last[c] = input[c] * gain + self.tail[c];
            self.tail[c] *= TAIL_DECAY;
            if self.tail[c].abs() < 1e-6 {
                self.tail[c] = 0.0; // denormals are slow
            }
        }
        self.last
    }
}

/// Stereo to whatever the device has: mono gets the average, surround the front pair.
#[inline]
fn write_frame<T: Sample + FromSample<f32>>(out: &mut [T], [l, r]: [f32; CHANNELS]) {
    match out {
        [mono] => *mono = T::from_sample((l + r) * 0.5),
        [left, right, rest @ ..] => {
            *left = T::from_sample(l);
            *right = T::from_sample(r);
            rest.fill(T::EQUILIBRIUM);
        }
        [] => {}
    }
}

// ---- Audio callback ----------------------------------------------------------------------------

enum State {
    /// Collecting audio; nothing is known about the network.
    Starting,
    Playing,
    /// Ran out. `deadline_us` is when the first missing block was needed, `inserted` how much
    /// silence was played since.
    Starved {
        deadline_us: f64,
        inserted: f64,
        measured: bool,
    },
}

/// Audio-thread side of the ring.
pub struct Playout {
    shared: Arc<PlayoutShared>,
    samples: Consumer<f32>,
    marks: Consumer<Mark>,
    resampler: Resampler,
    /// Frames consumed from the ring.
    position: u64,
    state: State,
    estimator: Estimator,
    /// Current deviation from nominal speed.
    adjust: f64,
    /// A ring position and its capture time.
    anchor: Option<(u64, i64)>,
    stream: u32,
    /// Longest recent callback, in input frames.
    period: f64,
    latency_us: Option<f64>,
    smoother: Smoother,
    /// Output frames until the fade for a new stream that went into the resampler begins.
    splice_in: Option<usize>,
}

impl Playout {
    /// Fills `out` (interleaved, `channels` per frame).
    ///
    /// `now_us` must be on the clock used for arrival times. `device_latency_us` is how long the
    /// device says it takes until these samples are heard; it is only passed on as a statistic.
    pub fn render<T>(&mut self, out: &mut [T], channels: usize, now_us: u64, device_latency_us: u64)
    where
        T: Sample + FromSample<f32>,
    {
        let frames = out.len() / channels.max(1);
        if frames == 0 {
            return;
        }
        self.resampler.set_adjust(self.adjust);
        let need = self.resampler.input_needed(frames);
        let mut available = self.samples.slots() / CHANNELS;

        let us = |a: &AtomicU32| a.load(Relaxed) as f64 * FRAMES_PER_US;
        let safety = us(&self.shared.safety_us);
        let start_fill = safety + START_MARGIN;
        let max = us(&self.shared.max_us).max(start_fill);
        let nominal = frames as f64 * self.resampler.ratio();
        self.period = nominal.max(self.period * 0.999);
        let target = self.period + safety;

        if matches!(self.state, State::Starved { inserted, .. } if inserted > max) {
            // Not jitter. Adding this much latency would be pointless, so start afresh.
            self.shared.outages.fetch_add(1, Relaxed);
            self.state = State::Starting;
        }
        let excess = available as f64 - need as f64;
        if excess > max && !matches!(self.state, State::Starting) {
            let skip = (excess - start_fill) as usize;
            self.discard(skip);
            available -= skip;
            self.estimator.correction += skip as f64;
            self.smoother.splice();
            self.shared.trims.fetch_add(1, Relaxed);
        }

        // Decide how much silence to insert first and how many output frames can be filled.
        let (silence, play) = match self.state {
            State::Starting => {
                let wanted = need + start_fill as usize;
                if available < wanted {
                    (frames, 0)
                } else {
                    // Anything beyond the starting level would only be latency.
                    self.discard(available - wanted);
                    self.estimator.restart();
                    self.smoother.splice();
                    self.state = State::Playing;
                    (0, frames)
                }
            }
            State::Playing if available < need => {
                let play = self.resampler.output_possible(available).min(frames);
                let missing = need - self.resampler.input_needed(play);
                self.state = State::Starved {
                    deadline_us: now_us as f64 + available as f64 / FRAMES_PER_US,
                    inserted: missing as f64,
                    measured: false,
                };
                (frames - play, play)
            }
            State::Playing => (0, frames),
            State::Starved { deadline_us, inserted, measured } => {
                self.resume(deadline_us, inserted, measured, available, need, frames, target, max)
            }
        };

        let position_before = self.position;
        let starved = matches!(self.state, State::Starved { .. });
        let mut slots = out.chunks_exact_mut(channels);
        let volume = f32::from_bits(self.shared.volume.load(Relaxed));
        // Running out happens after the remaining audio, rebuffering before the new audio.
        if !starved {
            for slot in slots.by_ref().take(silence) {
                write_frame(slot, self.smoother.next([0.0; 2], volume));
            }
            if silence > 0 && play > 0 {
                self.smoother.splice();
            }
        }
        if play > 0 {
            self.play(play, silence, now_us, volume, &mut slots);
        }
        if starved {
            if play > 0 {
                self.smoother.splice();
            }
            for slot in slots {
                write_frame(slot, self.smoother.next([0.0; 2], volume));
            }
        }

        if !matches!(self.state, State::Starting) {
            self.estimator.correction += (self.position - position_before) as f64 - nominal;
        }
        self.estimator.advance(nominal);
        self.steer(nominal, target, max);
        self.publish(frames, device_latency_us);
    }

    /// Continues after an underrun. Returns (silent frames, played frames).
    #[allow(clippy::too_many_arguments)]
    fn resume(
        &mut self,
        deadline_us: f64,
        inserted: f64,
        mut measured: bool,
        available: usize,
        need: usize,
        frames: usize,
        target: f64,
        max: f64,
    ) -> (usize, usize) {
        if available > 0 {
            if let (false, Ok(mark)) = (measured, self.marks.peek()) {
                let lateness = (mark.arrival_us as f64 - deadline_us) * FRAMES_PER_US;
                // How early it would be if it were due now, after the silence.
                self.estimator.record(inserted - lateness);
                measured = true;
            }
            let room = (max - available as f64).max(0.0);
            let lead = (target - self.estimator.worst_slack()).clamp(0.0, room);
            let lead_frames = (lead / self.resampler.ratio()).ceil() as usize;
            if measured && lead_frames < frames {
                let play = frames - lead_frames;
                if available >= self.resampler.input_needed(play) {
                    self.estimator.on_underrun();
                    self.shared.underruns.fetch_add(1, Relaxed);
                    self.smoother.splice();
                    self.state = State::Playing;
                    return (lead_frames, play);
                }
            }
        }
        self.state = State::Starved { deadline_us, inserted: inserted + need as f64, measured };
        (frames, 0)
    }

    fn discard(&mut self, frames: usize) {
        if let Ok(chunk) = self.samples.read_chunk(frames * CHANNELS) {
            chunk.commit_all();
            self.position += frames as u64;
        }
    }

    /// Reads, converts and writes `count` output frames, then evaluates the blocks touched.
    fn play<'a, T>(
        &mut self,
        count: usize,
        silence_before: usize,
        now_us: u64,
        volume: f32,
        slots: &mut impl Iterator<Item = &'a mut [T]>,
    ) where
        T: Sample + FromSample<f32> + 'a,
    {
        let need = self.resampler.input_needed(count);
        let Ok(chunk) = self.samples.read_chunk(need * CHANNELS) else { return };
        // Where an unrelated stream begins within these frames, which is faded in. Looked at
        // without taking the marks, which are evaluated below.
        let end = self.position + need as u64;
        let boundary = self.marks.read_chunk(self.marks.slots()).ok().and_then(|marks| {
            let (a, b) = marks.as_slices();
            let new =
                a.iter().chain(b).take_while(|m| m.start < end).find(|m| m.stream != self.stream);
            new.map(|m| m.start.saturating_sub(self.position) as usize)
        });
        let (first, second) = chunk.as_slices();
        let mut input = first.chunks_exact(CHANNELS).chain(second.chunks_exact(CHANNELS));
        // Output mixes the old and the new stream while both are in the resampler's window.
        let mixed = (self.resampler.delay() * 2.0).ceil() as usize;
        let (mut taken, produced) = (0, Cell::new(0));
        let splice_at = Cell::new(self.splice_in.take());
        let smoother = &mut self.smoother;
        self.resampler.process(
            count,
            || {
                if Some(taken) == boundary {
                    splice_at.set(Some(produced.get()));
                }
                taken += 1;
                input.next().map_or([0.0; 2], |f| [f[0], f[1]])
            },
            |frame| {
                if splice_at.get() == Some(produced.get()) {
                    smoother.splice_after(mixed);
                }
                produced.set(produced.get() + 1);
                if let Some(slot) = slots.next() {
                    write_frame(slot, smoother.next(frame, volume));
                }
            },
        );
        chunk.commit_all();
        // Comes out during the next callback.
        self.splice_in =
            splice_at.get().filter(|&at| at >= produced.get()).map(|at| at - produced.get());
        let start = self.position;
        self.position += need as u64;

        // Blocks used for the first time.
        while let Ok(mark) = self.marks.peek().copied() {
            if mark.start >= self.position {
                break;
            }
            let _ = self.marks.pop();
            if mark.stream != self.stream {
                self.stream = mark.stream;
                self.estimator.restart();
                self.anchor = None;
            }
            if let Some(capture_us) = mark.capture_us {
                self.anchor = Some((mark.start, capture_us));
            }
            // Measured at the block's own place within the callback. Otherwise the reading would
            // jump by a whole callback as the two computers' clocks slide past each other.
            let offset = mark.start.saturating_sub(start) as f64;
            let age = (now_us as f64 - mark.arrival_us as f64) * FRAMES_PER_US;
            self.estimator.record(age + offset);
        }

        // Age of the first sample played.
        let playing = matches!(self.state, State::Playing);
        let heard = start as f64 - self.resampler.delay();
        let played_us =
            now_us as f64 + silence_before as f64 * self.resampler.ratio() / FRAMES_PER_US;
        self.latency_us = match self.anchor {
            Some((position, capture_us)) if playing => {
                let captured = capture_us as f64 + (heard - position as f64) / FRAMES_PER_US;
                let latency = played_us - captured;
                let smoothed = self.latency_us.map_or(latency, |l| l + (latency - l) * 0.05);
                Some(smoothed)
            }
            Some(_) => self.latency_us,
            None => None,
        };
    }

    /// Chooses the playback speed for the next callback.
    fn steer(&mut self, frames: f64, target: f64, max: f64) {
        if !matches!(self.state, State::Playing) {
            return;
        }
        let slack = self.estimator.worst_slack();
        let mut error = if slack.is_finite() { slack - target } else { 0.0 };
        if self.estimator.completed < SETTLE_SECONDS {
            error = error.min(0.0);
        }
        if (self.samples.slots() / CHANNELS) as f64 > max * 0.9 {
            error = error.max(0.0); // no room to grow
        }
        let correction = error / (CORRECTION_SECONDS * SAMPLE_RATE as f64);
        let speed = self.estimator.drift + correction.clamp(-MAX_CORRECTION, MAX_CORRECTION);
        let rate = (frames / (CORRECTION_SMOOTHING_SECONDS * SAMPLE_RATE as f64)).min(1.0);
        self.adjust += (speed - self.adjust) * rate;
    }

    fn publish(&mut self, frames: usize, device_latency_us: u64) {
        let s = &self.shared;
        let buffered = (self.samples.slots() / CHANNELS) as f64 / FRAMES_PER_US;
        s.buffered_us.store(buffered as u32, Relaxed);
        s.callback_frames.store(frames as u32, Relaxed);
        s.device_latency_us.store(device_latency_us.min(u32::MAX as u64) as u32, Relaxed);
        let latency = self.latency_us.map_or(NO_LATENCY, |l| l.clamp(0.0, 1e9) as u32);
        s.software_latency_us.store(latency, Relaxed);
        s.drift_ppb.store((self.estimator.drift * 1e9) as i32, Relaxed);
        // Positive floats order like their bit patterns.
        s.peak.fetch_max(std::mem::take(&mut self.smoother.peak).to_bits(), Relaxed);
        s.callbacks.fetch_add(1, Relaxed);
    }
}
