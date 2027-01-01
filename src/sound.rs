//! What may be done to the sound on its way out: equalizer, limiter, tempo, silence trimming,
//! and measuring how loud it is. Pure arithmetic on stereo samples, no files and no devices.
use std::{
    f64::consts::{PI, TAU},
    sync::atomic::{AtomicBool, AtomicU32, Ordering::*},
};

/// Centres of the equalizer's bands, in Hz.
pub const BANDS: [f64; 10] = [32.0, 64.0, 125.0, 250.0, 500.0, 1000.0, 2000.0, 4000.0, 8000.0, 16000.0];
/// One octave wide each.
const Q: f64 = 1.41;
/// The equalizer moves a little every so many frames, this many times per change: 40 ms in all.
const TICK: u32 = 32;
const STEPS: u32 = 60;

/// Equalizer settings as the interface left them, read by the sound card's thread without waiting.
#[derive(Default)]
pub struct EqSet {
    on: AtomicBool,
    gains: [AtomicU32; 10],
    version: AtomicU32,
}

impl EqSet {
    pub fn set(&self, on: bool, gains: [f32; 10]) {
        for (a, g) in self.gains.iter().zip(gains) {
            a.store(if g.is_finite() { g.clamp(-12.0, 12.0) } else { 0.0 }.to_bits(), Relaxed);
        }
        self.on.store(on, Relaxed);
        self.version.fetch_add(1, Release);
    }
}

#[derive(Clone, Copy, Default)]
struct Band {
    cos: f64,
    alpha: f64,
    db: f64,
    to: f64,
    b: [f64; 3],
    a: [f64; 2],
    s: [[f64; 2]; 2],
    on: bool,
}

impl Band {
    fn shape(&mut self) {
        let g = 10f64.powf(self.db / 40.0);
        let n = 1.0 / (1.0 + self.alpha / g);
        self.b = [(1.0 + self.alpha * g) * n, -2.0 * self.cos * n, (1.0 - self.alpha * g) * n];
        self.a = [self.b[1], (1.0 - self.alpha / g) * n];
    }
    /// Power gain at a frequency given as (cos w, cos 2w).
    fn power(&self, c1: f64, c2: f64) -> f64 {
        let f = |x: f64, y: f64, z: f64| x * x + y * y + z * z + 2.0 * (x * y + y * z) * c1 + 2.0 * x * z * c2;
        f(self.b[0], self.b[1], self.b[2]) / f(1.0, self.a[0], self.a[1])
    }
}

/// Ten peaking filters in a row, turned down as much as they boost.
pub struct Eq {
    rate: f64,
    seen: u32,
    /// Off means not one sample is touched.
    live: bool,
    bands: [Band; 10],
    /// Headroom in dB, and the same as a factor on its way there.
    head: f64,
    head_to: f64,
    gain: f64,
    slope: f64,
    left: u32,
    tick: u32,
}

impl Eq {
    pub fn new(rate: u32) -> Self {
        let mut bands = [Band::default(); 10];
        for (b, f) in bands.iter_mut().zip(BANDS) {
            // Bands this sample rate cannot carry stay flat.
            if f < rate as f64 * 0.45 {
                let w = TAU * f / rate as f64;
                (b.cos, b.alpha) = (w.cos(), w.sin() / (2.0 * Q));
            }
        }
        Eq { rate: rate as f64, seen: 0, live: false, bands, head: 0.0, head_to: 0.0, gain: 1.0, slope: 0.0, left: 0, tick: 0 }
    }

    /// Looks for new settings; called once per buffer.
    pub fn check(&mut self, set: &EqSet) {
        let v = set.version.load(Acquire);
        if v == self.seen {
            return;
        }
        self.seen = v;
        let on = set.on.load(Relaxed);
        let mut goal = self.bands;
        for (g, s) in goal.iter_mut().zip(&set.gains) {
            g.to = if on && g.alpha > 0.0 { f32::from_bits(s.load(Relaxed)) as f64 } else { 0.0 };
            g.db = g.to;
            g.shape();
        }
        for (b, g) in self.bands.iter_mut().zip(&goal) {
            b.to = g.to;
            if b.to != 0.0 && !b.on {
                b.on = true;
                b.shape();
            }
        }
        self.head_to = -loudest(&goal, self.rate);
        self.left = STEPS;
        self.tick = 0;
        self.live |= self.bands.iter().any(|b| b.on);
    }

    fn glide(&mut self) {
        if self.left > 0 {
            for b in self.bands.iter_mut().filter(|b| b.on) {
                b.db += (b.to - b.db) / self.left as f64;
                b.shape();
            }
            self.head += (self.head_to - self.head) / self.left as f64;
            self.left -= 1;
            self.slope = (10f64.powf(self.head / 20.0) - self.gain) / TICK as f64;
            return;
        }
        (self.gain, self.slope) = (10f64.powf(self.head / 20.0), 0.0);
        // A band back at zero still rings for a moment; it leaves once that has died away.
        for b in self.bands.iter_mut().filter(|b| b.on && b.to == 0.0) {
            if b.s.iter().flatten().all(|s| s.abs() < 1e-7) {
                (b.on, b.db, b.s) = (false, 0.0, Default::default());
            }
        }
        self.live = self.bands.iter().any(|b| b.on);
    }

    #[inline]
    pub fn run(&mut self, l: f32, r: f32) -> (f32, f32) {
        if !self.live {
            return (l, r);
        }
        if self.tick == 0 {
            self.glide();
            self.tick = TICK;
        }
        self.tick -= 1;
        self.gain += self.slope;
        let mut x = [l as f64 * self.gain, r as f64 * self.gain];
        for b in self.bands.iter_mut().filter(|b| b.on) {
            for c in 0..2 {
                let y = b.b[0] * x[c] + b.s[0][c];
                b.s[0][c] = b.b[1] * x[c] - b.a[0] * y + b.s[1][c];
                b.s[1][c] = b.b[2] * x[c] - b.a[1] * y;
                x[c] = y;
            }
        }
        (x[0] as f32, x[1] as f32)
    }
}

/// The highest point of the whole curve in dB, never below zero.
fn loudest(bands: &[Band; 10], rate: f64) -> f64 {
    let top = (0..=200).map(|i| 20.0 * 1000f64.powf(i as f64 / 200.0)).chain(BANDS).filter(|f| *f < rate / 2.0);
    let peak = top.map(|f| {
        let w = TAU * f / rate;
        bands.iter().map(|b| b.power(w.cos(), (2.0 * w).cos())).product::<f64>()
    });
    10.0 * peak.fold(1.0, f64::max).log10()
}

/// Catches the odd peak above full scale. Sound that fits passes through untouched, bit for bit.
pub struct Limit {
    env: f32,
    fall: f32,
}

impl Limit {
    pub fn new(rate: u32) -> Self {
        Limit { env: 1.0, fall: 1.0 / (rate as f32 * 0.08) }
    }
    #[inline]
    pub fn run(&mut self, l: f32, r: f32) -> (f32, f32) {
        let peak = l.abs().max(r.abs());
        if peak <= 1.0 && self.env == 1.0 {
            return (l, r);
        }
        self.env = peak.max(self.env - (self.env - 1.0) * self.fall - 1e-7).max(1.0);
        (l / self.env, r / self.env)
    }
}

/// Changes tempo and keeps pitch (WSOLA): cuts the sound into pieces and joins them where the
/// waves line up. Works on interleaved stereo.
pub struct Stretch {
    pub speed: f64,
    input: Vec<f32>,
    /// Where the next piece ought to come from, in frames into `input`.
    want: f64,
    /// Where the last piece would have gone on.
    on: Option<usize>,
    lap: usize,
    seek: usize,
    rate: f64,
    thin: usize,
    a: Vec<f32>,
    b: Vec<f32>,
}

impl Stretch {
    pub fn new(rate: u32, speed: f64) -> Self {
        Stretch {
            speed,
            input: Vec::new(),
            want: 0.0,
            on: None,
            lap: rate as usize / 100,
            // Wide enough to find a match for a deep voice.
            seek: rate as usize / 50,
            rate: rate as f64,
            thin: (rate as usize / 12000).max(1),
            a: Vec::new(),
            b: Vec::new(),
        }
    }

    /// Frames taken in that have not been accounted for in the output yet.
    pub fn held(&self) -> f64 {
        self.input.len() as f64 / 2.0 - self.want
    }

    pub fn run(&mut self, input: &[f32], out: &mut Vec<f32>) {
        self.input.extend_from_slice(input);
        let have = self.input.len() / 2;
        // Longer pieces when slowing down, shorter when hurrying.
        let hop = (self.rate * (0.07 - 0.02 * self.speed).clamp(0.03, 0.06)) as usize;
        loop {
            let near = self.want as usize;
            let low = near.saturating_sub(self.seek / 2);
            let far = (low + self.seek + self.lap.max(hop)).max(self.on.map_or(0, |o| o + self.lap));
            if far > have {
                break;
            }
            let from = match self.on {
                None => near,
                Some(o) => {
                    let from = self.find(o, low);
                    for i in 0..self.lap {
                        let w = (i as f32 + 0.5) / self.lap as f32;
                        for c in 0..2 {
                            let (x, y) = (self.input[(o + i) * 2 + c], self.input[(from + i) * 2 + c]);
                            out.push(x + (y - x) * w);
                        }
                    }
                    from
                }
            };
            let start = if self.on.is_some() { from + self.lap } else { from };
            out.extend_from_slice(&self.input[start * 2..(from + hop) * 2]);
            self.on = Some(from + hop);
            self.want += hop as f64 * self.speed;
        }
        // Forget what no later piece can reach, but not on every call.
        let used = (self.want as usize).saturating_sub(self.seek / 2).min(self.on.unwrap_or(0)).min(have);
        if used > self.rate as usize / 10 {
            self.input.drain(..used * 2);
            self.want -= used as f64;
            self.on = self.on.map(|o| o - used);
        }
    }

    /// The start between `low` and `low + seek` that carries on best from `o`.
    fn find(&mut self, o: usize, low: usize) -> usize {
        let (t, s) = (self.thin, &self.input);
        let mono = |i: usize| s[i * 2] + s[i * 2 + 1];
        let thin = |to: &mut Vec<f32>, at: usize, n: usize| {
            to.clear();
            to.extend((0..n / t).map(|i| (0..t).map(|k| mono(at + i * t + k)).sum::<f32>()));
        };
        thin(&mut self.a, o, self.lap);
        thin(&mut self.b, low, self.lap + self.seek);
        let rough = best(&self.a, &self.b) * t;
        // Then to the exact sample.
        let first = rough.saturating_sub(t);
        let n = (rough + t).min(self.seek) - first;
        self.a.clear();
        self.a.extend((0..self.lap).map(|i| mono(o + i)));
        self.b.clear();
        self.b.extend((0..self.lap + n).map(|i| mono(low + first + i)));
        low + first + best(&self.a, &self.b)
    }

    /// Hands over everything still inside, at normal speed, joining on without a seam.
    pub fn flush(&mut self, out: &mut Vec<f32>) {
        let from = self.on.take().unwrap_or(self.want as usize) * 2;
        out.extend_from_slice(&self.input[from.min(self.input.len())..]);
        self.input.clear();
        self.want = 0.0;
    }
}

/// Offset in `b` where it looks most like `a`.
fn best(a: &[f32], b: &[f32]) -> usize {
    let mut power: f32 = b[..a.len()].iter().map(|v| v * v).sum();
    let (mut top, mut at) = (f32::MIN, 0);
    for k in 0..=b.len() - a.len() {
        if k > 0 {
            power += b[k + a.len() - 1].powi(2) - b[k - 1].powi(2);
        }
        let mut sum = [0f32; 8];
        let (x, y) = (a.chunks_exact(8), b[k..k + a.len()].chunks_exact(8));
        for (p, q) in x.zip(y) {
            for i in 0..8 {
                sum[i] += p[i] * q[i];
            }
        }
        let c: f32 = sum.iter().sum();
        let score = c * c.abs() / (power.max(0.0) + 1e-6);
        if score > top {
            (top, at) = (score, k);
        }
    }
    at
}

/// Shortens long pauses to about a third of a second.
pub struct Trim {
    /// Samples in one 10 ms block.
    block: usize,
    part: Vec<f32>,
    /// Quiet blocks that may turn out to be the run-up to the next word.
    held: Vec<f32>,
    /// What came right after the last sound let through, to blend into the run-up.
    seam: Vec<f32>,
    quiet: usize,
    /// Usual power of the voice.
    level: f32,
    dropped: u64,
}
/// Blocks of quiet kept after a word and before the next.
const AFTER: usize = 20;
const BEFORE: usize = 10;

impl Trim {
    pub fn new(rate: u32) -> Self {
        Trim { block: rate as usize / 100 * 2, part: Vec::new(), held: Vec::new(), seam: Vec::new(), quiet: 0, level: 0.0, dropped: 0 }
    }

    /// `cut` hears of every jump: the length of `out` when it happens and the frames left out.
    pub fn run(&mut self, mut input: &[f32], out: &mut Vec<f32>, mut cut: impl FnMut(usize, u64)) {
        while !input.is_empty() {
            let n = (self.block - self.part.len()).min(input.len());
            self.part.extend_from_slice(&input[..n]);
            input = &input[n..];
            if self.part.len() < self.block {
                return;
            }
            let power = self.part.iter().map(|v| v * v).sum::<f32>() / self.block as f32;
            // Thirty dB under the voice, but between -60 and -38 dB whatever happens.
            if power > (self.level * 1e-3).clamp(1e-6, 1.6e-4) {
                self.level += (power - self.level) * if power > self.level { 0.2 } else { 0.005 };
                self.quiet = 0;
                self.let_go(out, &mut cut);
                out.append(&mut self.part);
                continue;
            }
            self.quiet += 1;
            if self.quiet <= AFTER {
                out.append(&mut self.part);
                continue;
            }
            self.held.append(&mut self.part);
            if self.held.len() > self.block * BEFORE {
                if self.dropped == 0 {
                    self.seam.clear();
                    self.seam.extend_from_slice(&self.held[..self.block]);
                }
                self.held.drain(..self.block);
                self.dropped += self.block as u64 / 2;
            }
        }
    }

    fn let_go(&mut self, out: &mut Vec<f32>, cut: &mut impl FnMut(usize, u64)) {
        if self.dropped > 0 {
            cut(out.len(), self.dropped);
            self.dropped = 0;
            let n = self.block as f32;
            for (i, (h, s)) in self.held.iter_mut().zip(&self.seam).enumerate() {
                *h = s + (*h - s) * i as f32 / n;
            }
        }
        out.append(&mut self.held);
    }

    /// Lets everything out, for a new song or when this is switched off.
    pub fn flush(&mut self, out: &mut Vec<f32>, mut cut: impl FnMut(usize, u64)) {
        self.let_go(out, &mut cut);
        out.append(&mut self.part);
        self.quiet = 0;
    }
}

/// Loudness as in ITU-R BS.1770 / EBU R128.
pub struct Meter {
    f: [[f64; 5]; 2],
    s: [[[f64; 2]; 2]; 2],
    /// Power of 100 ms steps; four in a row make one block.
    step: usize,
    n: usize,
    sum: f64,
    steps: Vec<f32>,
    pub peak: f32,
}

impl Meter {
    pub fn new(rate: u32) -> Self {
        let r = rate as f64;
        // Head shelf, then a high pass, worked out for any sample rate.
        let k = (PI * 1681.974450955533 / r).tan();
        let (q, vh) = (0.7071752369554196, 10f64.powf(3.999843853973347 / 20.0));
        let vb = vh.powf(0.4996667741545416);
        let a0 = 1.0 + k / q + k * k;
        let shelf = [(vh + vb * k / q + k * k) / a0, 2.0 * (k * k - vh) / a0, (vh - vb * k / q + k * k) / a0, 2.0 * (k * k - 1.0) / a0, (1.0 - k / q + k * k) / a0];
        let k = (PI * 38.13547087602444 / r).tan();
        let q = 0.5003270373238773;
        let a0 = 1.0 + k / q + k * k;
        let pass = [1.0, -2.0, 1.0, 2.0 * (k * k - 1.0) / a0, (1.0 - k / q + k * k) / a0];
        Meter { f: [shelf, pass], s: Default::default(), step: rate as usize / 10, n: 0, sum: 0.0, steps: Vec::new(), peak: 0.0 }
    }

    pub fn add(&mut self, sound: &[f32]) {
        for p in sound.chunks_exact(2) {
            self.peak = self.peak.max(p[0].abs()).max(p[1].abs());
            let mut x = [p[0] as f64, p[1] as f64];
            for (f, s) in self.f.iter().zip(&mut self.s) {
                for c in 0..2 {
                    let y = f[0] * x[c] + s[0][c];
                    s[0][c] = f[1] * x[c] - f[3] * y + s[1][c];
                    s[1][c] = f[2] * x[c] - f[4] * y;
                    x[c] = y;
                }
            }
            self.sum += x[0] * x[0] + x[1] * x[1];
            self.n += 1;
            if self.n == self.step {
                self.steps.push((self.sum / self.n as f64) as f32);
                (self.n, self.sum) = (0, 0.0);
            }
        }
    }

    /// Integrated loudness in LUFS. None for silence or less than half a second of sound.
    pub fn loudness(&self) -> Option<f64> {
        let blocks: Vec<f64> = self.steps.windows(4).map(|w| w.iter().map(|v| *v as f64).sum::<f64>() / 4.0).collect();
        let mean = |over: f64| {
            let (n, sum) = blocks.iter().filter(|b| **b > over).fold((0, 0.0), |a, b| (a.0 + 1, a.1 + b));
            (n > 0).then(|| sum / n as f64)
        };
        let lufs = |p: f64| -0.691 + 10.0 * p.log10();
        let floor = 10f64.powf((-70.0 + 0.691) / 10.0);
        let gate = mean(floor)? * 0.1;
        Some(lufs(mean(gate.max(floor))?))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tone(hz: f64, rate: u32, secs: f64, amp: f64) -> Vec<f32> {
        (0..(secs * rate as f64) as usize).flat_map(|i| [(amp * (TAU * hz * i as f64 / rate as f64).sin()) as f32; 2]).collect()
    }
    fn db(x: f64) -> f64 {
        20.0 * x.log10()
    }
    /// Level of one frequency in the left channel.
    fn level(s: &[f32], hz: f64, rate: u32) -> f64 {
        let n = s.len() / 2;
        let (mut re, mut im) = (0.0, 0.0);
        for i in 0..n {
            let (a, w) = (TAU * hz * i as f64 / rate as f64, 0.5 - 0.5 * (TAU * i as f64 / n as f64).cos());
            re += s[i * 2] as f64 * a.cos() * w;
            im += s[i * 2] as f64 * a.sin() * w;
        }
        (re * re + im * im).sqrt() * 4.0 / n as f64
    }

    /// Each band alone gives its own gain at its own centre, less the headroom taken off.
    #[test]
    fn eq_gain_at_each_centre() {
        for rate in [44100, 48000, 96000] {
            for (i, f) in BANDS.iter().enumerate() {
                for want in [12.0f32, 6.0, -12.0] {
                    let set = EqSet::default();
                    let mut g = [0.0; 10];
                    g[i] = want;
                    set.set(true, g);
                    let mut eq = Eq::new(rate);
                    eq.check(&set);
                    let input = tone(*f, rate, 1.5, 0.25);
                    let out: Vec<f32> = input.chunks(2).flat_map(|p| { let o = eq.run(p[0], p[1]); [o.0, o.1] }).collect();
                    let half = rate as usize;
                    let got = db(level(&out[half..], *f, rate) / level(&input[half..], *f, rate)) - eq.head;
                    assert!((got - want as f64).abs() < 0.05, "{f} Hz at {rate}: {got:.3} dB, wanted {want}");
                    assert!((eq.head + want.max(0.0) as f64).abs() < 0.05, "headroom {}", eq.head);
                }
            }
        }
    }

    /// Everything at full boost with full-scale sound must not go over.
    #[test]
    fn eq_does_not_clip_or_click() {
        let set = EqSet::default();
        let mut eq = Eq::new(48000);
        let mut top = 0f32;
        for (i, f) in BANDS.iter().enumerate() {
            set.set(true, if i % 2 == 0 { [12.0; 10] } else { [0.0, 12.0, 0.0, 12.0, 0.0, 12.0, 0.0, 12.0, 0.0, 12.0] });
            for (n, p) in tone(*f, 48000, 1.0, 1.0).chunks(2).enumerate() {
                if n % 480 == 0 {
                    eq.check(&set);
                }
                let o = eq.run(p[0], p[1]);
                if n > 9600 {
                    top = top.max(o.0.abs());
                }
            }
        }
        println!("full boost, full scale in: peak {top:.4}");
        assert!(top <= 1.001, "{top}");
        // Bass switched on, off and on again in the middle of a low tone: no sample-to-sample jump
        // bigger than the tone's own slope.
        let input = tone(60.0, 48000, 2.0, 0.5);
        let mut eq = Eq::new(48000);
        let (mut last, mut worst, mut n) = (0f32, 0f32, 0);
        let slope = 0.5 * (TAU * 60.0 / 48000.0) as f32;
        for p in input.chunks(2) {
            if n % 12000 == 0 {
                set.set(n % 24000 == 0, [12.0, -12.0, 12.0, -12.0, 0.0, 0.0, 0.0, 0.0, 0.0, 12.0]);
                eq.check(&set);
            }
            let o = eq.run(p[0], p[1]).0;
            worst = worst.max((o - last).abs());
            last = o;
            n += 1;
        }
        println!("switching: biggest step {worst:.5}, the tone's own {slope:.5}");
        assert!(worst < slope * 1.6, "{worst} against {slope}");
    }

    /// Off or flat leaves every bit alone, also after having been on.
    #[test]
    fn eq_off_is_untouched() {
        let set = EqSet::default();
        let mut eq = Eq::new(48000);
        let input = tone(440.0, 48000, 1.0, 0.7);
        set.set(true, [6.0; 10]);
        eq.check(&set);
        input.chunks(2).for_each(|p| { eq.run(p[0], p[1]); });
        set.set(false, [6.0; 10]);
        eq.check(&set);
        for _ in 0..3 {
            tone(440.0, 48000, 1.0, 0.0).chunks(2).for_each(|p| { eq.run(p[0], p[1]); });
        }
        assert!(!eq.live);
        assert!(input.chunks(2).all(|p| eq.run(p[0], p[1]) == (p[0], p[1])));
        set.set(true, [0.0; 10]);
        eq.check(&set);
        assert!(!eq.live);
    }

    #[test]
    fn limiter_leaves_sound_that_fits() {
        let mut l = Limit::new(48000);
        assert!(tone(300.0, 48000, 0.2, 1.0).chunks(2).all(|p| l.run(p[0], p[1]) == (p[0], p[1])));
        assert!(tone(300.0, 48000, 0.2, 3.0).chunks(2).all(|p| l.run(p[0], p[1]).0.abs() <= 1.0));
        tone(300.0, 48000, 2.0, 0.5).chunks(2).for_each(|p| { l.run(p[0], p[1]); });
        assert_eq!(l.env, 1.0);
    }

    /// A tone keeps its pitch and level, and lasts as long as the speed says.
    #[test]
    fn stretch_keeps_pitch() {
        for rate in [44100u32, 48000] {
            for speed in [0.5, 0.8, 1.25, 1.5, 2.0, 3.0] {
                for hz in [90.0, 220.0, 1000.0, 3100.0] {
                    let input = tone(hz, rate, 10.0, 0.5);
                    let mut s = Stretch::new(rate, speed);
                    let mut out = Vec::new();
                    input.chunks(2304).for_each(|c| s.run(c, &mut out));
                    s.flush(&mut out);
                    let secs = out.len() as f64 / 2.0 / rate as f64;
                    assert!((secs - 10.0 / speed).abs() < 0.12, "{speed}x lasts {secs}");
                    // Pitch from upward zero crossings, steady parts only.
                    let up: Vec<f64> = (1..out.len() / 2)
                        .filter(|i| out[i * 2 - 2] < 0.0 && out[i * 2] >= 0.0)
                        .map(|i| i as f64 - out[i * 2] as f64 / (out[i * 2] - out[i * 2 - 2]) as f64)
                        .collect();
                    let got = (up.len() - 1) as f64 * rate as f64 / (up[up.len() - 1] - up[0]);
                    assert!((got / hz - 1.0).abs() < 0.004, "{hz} Hz at {speed}x became {got}");
                    let l = level(&out[..rate as usize], got, rate);
                    assert!(db(l / 0.5).abs() < 0.8, "{hz} Hz at {speed}x: level {:.2} dB", db(l / 0.5));
                }
            }
        }
    }

    /// Slipping into and out of a changed speed leaves no jump.
    #[test]
    fn stretch_joins_smoothly() {
        let input = tone(200.0, 48000, 3.0, 0.5);
        let (a, b, c) = (&input[..96000], &input[96000..192000], &input[192000..]);
        let mut out = a.to_vec();
        let mut s = Stretch::new(48000, 1.5);
        s.run(b, &mut out);
        s.flush(&mut out);
        out.extend_from_slice(c);
        let worst = (1..out.len() / 2).map(|i| (out[i * 2] - out[i * 2 - 2]).abs()).fold(0.0, f32::max);
        let slope = 0.5 * (TAU * 200.0 / 48000.0) as f32;
        assert!(worst < slope * 1.1, "{worst} against {slope}");
    }

    /// Two seconds of near silence become 0.3 s; short pauses and the sound itself stay.
    #[test]
    fn pauses_are_shortened() {
        let mut input = tone(200.0, 48000, 1.0, 0.3);
        input.extend(tone(50.0, 48000, 2.0, 0.001));
        input.extend(tone(200.0, 48000, 1.0, 0.3));
        input.extend(tone(50.0, 48000, 0.25, 0.001));
        input.extend(tone(200.0, 48000, 1.0, 0.3));
        let (mut t, mut out, mut cuts) = (Trim::new(48000), Vec::new(), Vec::new());
        for c in input.chunks(2000) {
            t.run(c, &mut out, |at, n| cuts.push((at, n)));
        }
        t.flush(&mut out, |at, n| cuts.push((at, n)));
        assert_eq!(out.len() as u64 / 2 + cuts.iter().map(|c| c.1).sum::<u64>(), input.len() as u64 / 2);
        assert_eq!(cuts.len(), 1);
        let secs = out.len() as f64 / 96000.0;
        assert!((secs - 3.55).abs() < 0.021, "{secs}");
        // The last word is there untouched.
        assert_eq!(out[out.len() - 90000..], input[input.len() - 90000..]);
    }

    /// 0 dBFS at 997 Hz in one channel reads -3.01 LUFS by definition, so in both it reads 0.
    #[test]
    fn loudness_of_a_known_tone() {
        for rate in [44100, 48000, 96000] {
            for want in [0.0, -14.0, -23.0] {
                let mut m = Meter::new(rate);
                m.add(&tone(997.0, rate, 5.0, 10f64.powf(want / 20.0)));
                let got = m.loudness().unwrap();
                assert!((got - want).abs() < 0.05, "{rate}: {got:.3}, wanted {want}");
            }
        }
        // EBU 3341 case 3: the quiet ends are gated out.
        let mut m = Meter::new(48000);
        for (l, s) in [(-36.0, 10.0), (-23.0, 60.0), (-36.0, 10.0)] {
            m.add(&tone(1000.0, 48000, s, 10f64.powf(l / 20.0)));
        }
        let got = m.loudness().unwrap();
        assert!((got + 23.0).abs() < 0.1, "{got}");
        assert_eq!(Meter::new(48000).loudness(), None);
    }
}
