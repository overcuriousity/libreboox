//! Splits a live microphone stream into utterances at the pauses, by loudness alone.
//!
//! The stream is judged in frames of 30 ms. A frame is loud when its RMS exceeds both
//! [`QUIET`] and [`OVER_NOISE`] times the noise floor: the quietest frame of the last 3 s (speech
//! has gaps at the noise level; steady noise has none far below itself). Three loud frames in a row
//! open an utterance, which keeps [`LEAD_MS`] of the audio before them; it closes after
//! `end_silence` ms without a loud frame, or at [`MAX_MS`]. Silence never leaves this module,
//! because speech models invent text for it.

use std::collections::VecDeque;

const FRAME_MS: usize = 30;
/// The RMS (of 16-bit samples) below which a frame is never speech. Low: in quiet recordings of real
/// speakers half the speech lies below 40.
const QUIET: f64 = 15.0;
const OVER_NOISE: f64 = 3.0;
/// The highest noise floor assumed until a second of audio has been heard.
const FIRST_FLOOR: f64 = 40.0;
const FLOOR_FRAMES: usize = 3000 / FRAME_MS;
const FLOOR_AFTER: usize = 1000 / FRAME_MS;
/// Loud frames in a row that open an utterance.
const ONSET: usize = 3;
/// Audio kept from before the first loud frame.
const LEAD_MS: usize = 300;
/// Silence kept at the end of a closed utterance.
const TAIL_MS: usize = 300;
/// The longest utterance; longer speech is cut here.
pub const MAX_MS: usize = 25_000;

/// One closed utterance: its samples and where they lie in the stream.
#[derive(Clone, PartialEq, Eq)]
pub struct Utterance {
    pub samples: Vec<i16>,
    pub start_ms: u64,
    pub end_ms: u64,
    /// Cut at [`MAX_MS`]: the speech goes on in the next one.
    pub cut: bool,
}

pub struct Segmenter {
    /// Samples per second.
    rate: usize,
    /// Samples per frame.
    frame: usize,
    /// Frames without a loud one that close an utterance.
    end_frames: usize,
    /// Samples not yet a whole frame.
    rest: Vec<i16>,
    /// Audio of the open utterance, or the lead kept while none is open.
    held: Vec<i16>,
    /// Samples taken in whole frames so far.
    taken: usize,
    levels: VecDeque<f64>,
    loud_run: usize,
    quiet_run: usize,
    open: bool,
}

impl Segmenter {
    /// `rate` in samples per second, `end_silence_ms` the pause that ends an utterance.
    pub fn new(rate: u32, end_silence_ms: u64) -> Self {
        let rate = rate as usize;
        let end = usize::try_from(end_silence_ms).unwrap_or(usize::MAX);
        Self {
            rate,
            frame: (rate * FRAME_MS / 1000).max(1),
            end_frames: (end / FRAME_MS).max(1),
            rest: Vec::new(),
            held: Vec::new(),
            taken: 0,
            levels: VecDeque::with_capacity(FLOOR_FRAMES),
            loud_run: 0,
            quiet_run: 0,
            open: false,
        }
    }

    fn samples(&self, ms: usize) -> usize {
        self.rate * ms / 1000
    }

    fn ms(&self, samples: usize) -> u64 {
        (samples * 1000 / self.rate) as u64
    }

    /// How much audio has been heard, in ms.
    pub fn heard_ms(&self) -> u64 {
        self.ms(self.taken + self.rest.len())
    }

    /// The utterance being spoken: its audio so far and where it starts.
    pub fn open(&self) -> Option<(&[i16], u64)> {
        self.open.then(|| (self.held.as_slice(), self.ms(self.taken - self.held.len())))
    }

    /// Takes more audio; the utterances it closed, in order.
    pub fn push(&mut self, samples: &[i16]) -> Vec<Utterance> {
        self.rest.extend_from_slice(samples);
        let mut out = Vec::new();
        let whole = self.rest.len() / self.frame * self.frame;
        let rest = self.rest.split_off(whole);
        for frame in std::mem::replace(&mut self.rest, rest).chunks_exact(self.frame) {
            out.extend(self.take(frame));
        }
        out
    }

    /// The stream has ended: the open utterance, if any.
    pub fn finish(&mut self) -> Option<Utterance> {
        let rest = std::mem::take(&mut self.rest);
        self.taken += rest.len();
        self.held.extend_from_slice(&rest);
        self.open.then(|| self.close(false))
    }

    fn take(&mut self, frame: &[i16]) -> Option<Utterance> {
        let level = rms(frame);
        let loud = level > QUIET.max(self.floor() * OVER_NOISE);
        if self.levels.len() == FLOOR_FRAMES {
            self.levels.pop_front();
        }
        self.levels.push_back(level);
        self.held.extend_from_slice(frame);
        self.taken += frame.len();
        if loud {
            self.loud_run += 1;
            self.quiet_run = 0;
        } else {
            self.loud_run = 0;
            self.quiet_run += 1;
        }
        if !self.open {
            self.open = self.loud_run >= ONSET;
            if !self.open {
                self.keep_last(self.samples(LEAD_MS) + self.loud_run * self.frame);
            }
            return None;
        }
        let paused = self.quiet_run >= self.end_frames;
        (paused || self.held.len() >= self.samples(MAX_MS)).then(|| self.close(!paused))
    }

    fn floor(&self) -> f64 {
        let most = if self.levels.len() < FLOOR_AFTER { FIRST_FLOOR } else { f64::INFINITY };
        self.levels.iter().copied().fold(most, f64::min)
    }

    fn keep_last(&mut self, n: usize) {
        let drop = self.held.len().saturating_sub(n);
        self.held.drain(..drop);
    }

    fn close(&mut self, cut: bool) -> Utterance {
        let start = self.taken - self.held.len();
        let mut samples = std::mem::take(&mut self.held);
        let silence = if cut { 0 } else { (self.quiet_run * self.frame).saturating_sub(self.samples(TAIL_MS)) };
        samples.truncate(samples.len().saturating_sub(silence));
        self.open = false;
        self.loud_run = 0;
        self.quiet_run = 0;
        Utterance { start_ms: self.ms(start), end_ms: self.ms(start + samples.len()), samples, cut }
    }
}

fn rms(frame: &[i16]) -> f64 {
    let sum: f64 = frame.iter().map(|s| f64::from(*s).powi(2)).sum();
    (sum / frame.len().max(1) as f64).sqrt()
}

#[cfg(test)]
mod tests {
    use super::*;

    const RATE: u32 = 16_000;

    /// `ms` of a square wave at `level`, broken by a short gap every 200 ms as speech is.
    fn voice(ms: usize, level: i16) -> Vec<i16> {
        (0..16 * ms)
            .map(|i| {
                let gap = i / 16 % 200 >= 160;
                let sign = if i / 40 % 2 == 0 { 1 } else { -1 };
                if gap { 10 * sign } else { level * sign }
            })
            .collect()
    }

    fn noise(ms: usize, level: i16) -> Vec<i16> {
        (0..16 * ms).map(|i| if i % 2 == 0 { level } else { -level }).collect()
    }

    /// Pushes in uneven pieces, as a network does.
    fn run(s: &mut Segmenter, audio: &[i16]) -> Vec<Utterance> {
        audio.chunks(777).flat_map(|c| s.push(c)).collect()
    }

    #[test]
    fn two_sentences_split_at_the_pause() {
        let mut s = Segmenter::new(RATE, 800);
        let audio = [noise(1000, 10), voice(1500, 3000), noise(1200, 10), voice(1000, 3000)].concat();
        let mut u = run(&mut s, &audio);
        assert_eq!(u.len(), 1);
        assert!(s.open().is_some());
        u.extend(s.finish());
        assert_eq!(u.len(), 2);
        assert!((600..=1000).contains(&u[0].start_ms), "{}", u[0].start_ms);
        assert!((2400..=2900).contains(&u[0].end_ms), "{}", u[0].end_ms);
        assert!((3200..=3700).contains(&u[1].start_ms), "{}", u[1].start_ms);
        assert_eq!(u[1].end_ms, 4700);
        for u in &u {
            assert_eq!(u.samples.len() as u64, (u.end_ms - u.start_ms) * 16);
        }
    }

    #[test]
    fn speech_from_the_first_sample_is_heard() {
        let mut s = Segmenter::new(RATE, 800);
        assert!(run(&mut s, &voice(600, 400)).is_empty());
        assert_eq!(s.finish().map(|u| (u.start_ms, u.end_ms)), Some((0, 600)));
    }

    /// Recordings of real speakers were this quiet.
    #[test]
    fn quiet_speech_is_heard_from_its_start() {
        for before in [100, 300, 2000] {
            let quiet: Vec<i16> = voice(1500, 40).iter().map(|s| if s.abs() == 10 { s / 5 } else { *s }).collect();
            let mut s = Segmenter::new(RATE, 800);
            let mut u = run(&mut s, &[noise(before, 2), quiet, noise(1200, 2)].concat());
            u.extend(s.finish());
            assert_eq!(u.len(), 1, "after {before} ms");
            assert!(u[0].start_ms <= before as u64 && u[0].end_ms >= before as u64 + 1400, "after {before} ms");
        }
    }

    #[test]
    fn silence_and_steady_noise_are_not_speech() {
        let mut s = Segmenter::new(RATE, 800);
        assert!(run(&mut s, &noise(5000, 20)).is_empty());
        assert!(s.finish().is_none());
        // Loud steady noise may open one utterance before its floor is known, not one after another.
        let mut s = Segmenter::new(RATE, 800);
        let n = run(&mut s, &noise(20_000, 500)).len() + usize::from(s.finish().is_some());
        assert!(n <= 1, "{n}");
    }

    #[test]
    fn long_speech_is_cut_and_loses_nothing() {
        let mut s = Segmenter::new(RATE, 800);
        let mut u = run(&mut s, &voice(60_000, 3000));
        u.extend(s.finish());
        assert_eq!(u.iter().map(|u| u.cut).collect::<Vec<_>>(), [true, true, false]);
        assert_eq!(u[0].end_ms as usize, MAX_MS.div_ceil(FRAME_MS) * FRAME_MS);
        assert!(u.windows(2).all(|w| w[1].start_ms - w[0].end_ms < 100), "no gap at a cut");
    }
}
