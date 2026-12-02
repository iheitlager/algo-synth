//! The modular voice (ADR-0021, ADR-0024, #216): a program of unit
//! generators, built from a SuperCollider SynthDef by `sc`, played per note
//! by the voice pool.
//!
//! A program is a fixed array of nodes, children before parents, with fixed
//! slots for the oscillators, filters, envelopes and delays; the state those
//! slots need is sized for the synth when its code is set (`VoiceState`). A
//! voice copies the program when a note starts, so a changed program takes
//! the next note while the old one finishes. `render` evaluates the array
//! once a sample with no allocation and no transcendental call: sines read
//! the sine table, and ranges and cutoffs use a fast `exp2`/`log2`
//! (ADR-0002).

use crate::chip::{nes, sid};
use crate::mono::env::{Env, EnvTimes, Stage};
use crate::mono::ladder::{Ladder, MAX_K};
use crate::mono::model::{Filter, MOOG, Model, Setting, SvfVoicing};
use crate::mono::noise::Noise;
use crate::mono::osc::{Osc, Waveform, naive};
use crate::mono::svf::{OnePole, Svf};
use crate::mono::voice::MonoCtx;
use crate::mono::voice::VoiceSet;
use crate::table::{TABLES, USER_TABLES};
use crate::voice::lookup;

pub mod complete;
pub mod lex;
pub mod sc;
pub mod verb;

/// Most nodes in a voice, and most of each kind of state it may hold.
pub const MAX_NODES: usize = 1024;
pub const MAX_OSCS: usize = 64;
pub const MAX_PHASES: usize = 64;
pub const MAX_FILTERS: usize = 8;
pub const MAX_ENVS: usize = 8;
/// Most random numbers a voice draws when its note starts (`Rand`, `ExpRand`).
pub const MAX_RANDS: usize = 64;
/// Most `Latch`es, `Decimator`s, `LFNoise`s and `lag`s in a voice: each
/// holds a value.
pub const MAX_HOLDS: usize = 64;
/// Most reverbs a voice runs (`FreeVerb2`): each holds about 100 KB.
pub const MAX_VERBS: usize = 2;
/// Most resonators in a voice (`Ringz`, one per partial of a `Klank`).
pub const MAX_RESONATORS: usize = 32;
/// Most chip parts in a voice (`SidOsc`, `SidEnv`, `SidFilter`, `NesPulse`,
/// `NesTri`, `NesNoise`, `NesDmc`, #112).
pub const MAX_CHIPS: usize = 16;
/// Most `delay`s in a voice, and the longest one in samples (about 21 ms at
/// 48 kHz: combs, flangers and chorus, not echoes).
pub const MAX_DELAYS: usize = 32;
pub const MAX_DELAY: usize = 1024;
/// Most inputs to one `Mix` node.
const MAX_MIX: usize = 8;
/// No input: an optional argument left out.
const NONE: u16 = u16::MAX;
/// No release node in a breakpoint envelope.
const NO_RELEASE: u8 = u8::MAX;
/// A resonator at rest: no output yet, its coefficients due.
const RING_REST: [f32; 6] = [0.0, 0.0, 0.0, 0.0, f32::NAN, f32::NAN];
/// `log2(0.001)`: a decay time is the time to fall 60 dB.
const LOG2_MILLI: f32 = -9.965_784;
/// Output level, as the other voices'.
const OUT_GAIN: f32 = 0.5;
/// The resonance of a filter that names none.
const RES: f32 = 0.2;
/// The modular filter: resonant, short of screaming.
const VOICING: SvfVoicing = SvfVoicing {
    osc_at: 1.0,
    k_min: 0.0,
    ceiling: 1.0,
};
/// The filter classes a voicing word is given to: `MoogFF`, the 12 dB
/// low-pass and band classes (`RLPF`, `RHPF`, `LPF`), `HPF`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Class {
    Ladder,
    Lp12,
    Hp,
}

impl Class {
    /// The class of a SuperCollider filter.
    pub(crate) fn of(ugen: &str) -> Class {
        match ugen {
            "MoogFF" => Class::Ladder,
            "HPF" => Class::Hp,
            _ => Class::Lp12,
        }
    }

    /// The words the class takes, for an error; a test holds it to `VOICINGS`.
    pub(crate) fn words(self) -> &'static str {
        match self {
            Class::Ladder => {
                "a MoogFF voicing is \\arp2600 \\minimoog \\proone \\prophet5 \\sh101 \\juno106 \\jupiter8 \\matrix12 \\ppgwave \\d50 \\odyssey \\tb303 \\prophet5rev1 or \\odysseyrev2"
            }
            Class::Lp12 => {
                "a filter voicing is \\ms20 \\cs15 \\polymoog \\jupiter8 \\matrix12 or \\odysseyrev1"
            }
            Class::Hp => {
                "an HPF voicing is \\ms20 \\cs15 \\odyssey \\juno106 \\jupiter8 or \\matrix12"
            }
        }
    }
}

/// Every voicing word (#307, #316, #321): a synth's lowercase name, with
/// `revN` for a revision other than its own, naming its filter of a class
/// at a setting of its switches: its ladder for `MoogFF`, its 12 dB filter
/// (the two-pole setting where it has a slope switch) for `RLPF`, `RHPF`
/// and `LPF`, its high-pass for `HPF`.
pub(crate) const VOICINGS: [(&str, Class, Model, Setting); 26] = [
    ("arp2600", Class::Ladder, Model::Arp2600, Setting::OWN),
    ("minimoog", Class::Ladder, Model::Minimoog, Setting::OWN),
    ("proone", Class::Ladder, Model::ProOne, Setting::OWN),
    ("prophet5", Class::Ladder, Model::Prophet5, Setting::OWN),
    ("sh101", Class::Ladder, Model::Sh101, Setting::OWN),
    ("juno106", Class::Ladder, Model::Juno106, Setting::OWN),
    ("jupiter8", Class::Ladder, Model::Jupiter8, Setting::OWN),
    ("matrix12", Class::Ladder, Model::Matrix12, Setting::OWN),
    ("ppgwave", Class::Ladder, Model::PpgWave, Setting::OWN),
    ("d50", Class::Ladder, Model::D50, Setting::OWN),
    ("odyssey", Class::Ladder, Model::Odyssey, Setting::OWN),
    ("tb303", Class::Ladder, Model::Tb303, Setting::OWN),
    (
        "prophet5rev1",
        Class::Ladder,
        Model::Prophet5,
        Setting::rev(1),
    ),
    (
        "odysseyrev2",
        Class::Ladder,
        Model::Odyssey,
        Setting::rev(2),
    ),
    ("ms20", Class::Lp12, Model::Ms20, Setting::OWN),
    ("cs15", Class::Lp12, Model::Cs15, Setting::OWN),
    ("polymoog", Class::Lp12, Model::PolyMoog, Setting::OWN),
    ("jupiter8", Class::Lp12, Model::Jupiter8, Setting::SLOPE12),
    ("matrix12", Class::Lp12, Model::Matrix12, Setting::SLOPE12),
    ("odysseyrev1", Class::Lp12, Model::Odyssey, Setting::rev(1)),
    ("ms20", Class::Hp, Model::Ms20, Setting::OWN),
    ("cs15", Class::Hp, Model::Cs15, Setting::OWN),
    ("odyssey", Class::Hp, Model::Odyssey, Setting::OWN),
    ("juno106", Class::Hp, Model::Juno106, Setting::OWN),
    ("jupiter8", Class::Hp, Model::Jupiter8, Setting::OWN),
    ("matrix12", Class::Hp, Model::Matrix12, Setting::OWN),
];
/// The `drive` of a ladder that names none: unity, as `Param::Drive` at 0.
const DRIVE: f32 = 0.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Op {
    Add,
    Sub,
    Mul,
    Div,
    /// SuperCollider's `**` on a signal: |x|^y with x's sign, so a negative
    /// base stays finite.
    Pow,
    Min,
    Max,
    /// SuperCollider's `round`: to the nearest multiple of the right side,
    /// halves up; a step of 0 passes the left side.
    Round,
}

/// An envelope's shape: the synth's ADSR, or the SynthDef's own.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Shape {
    Adsr,
    /// Attack, decay, sustain and release from nodes (numbers or controls),
    /// read when the gate moves, so a knob changes the next note's shape
    /// (ADR-0024).
    Nodes([u16; 4]),
    /// SuperCollider's `Env(levels, times, curves, releaseNode)`.
    Brk(Brk),
}

/// A breakpoint envelope: up to eight levels and seven segments, each with
/// a time and a curve; levels and times are nodes (numbers or knobs).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Brk {
    pub levels: [u16; 8],
    pub times: [u16; 7],
    /// Each segment's curve: 0 linear, 1 a curvature (`curves`), 2
    /// exponential, 3 a step.
    pub kinds: [u8; 7],
    pub curves: [f32; 7],
    pub n: u8,
    /// The node it holds at while the gate is open, `NO_RELEASE` for none.
    pub release: u8,
}

/// Which output of a state-variable filter a node takes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Pass {
    Low,
    High,
    /// `BPF` (#547).
    Band,
}

/// One unit generator; `u16` fields index earlier nodes, `slot` its state.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Ugen {
    Num(f32),
    Freq,
    Gate,
    Vel,
    /// The mod wheel, 0..1 (#439).
    Wheel,
    /// A band-limited saw, triangle or pulse; `width` is `NONE` for a half.
    Osc {
        wave: Waveform,
        freq: u16,
        width: u16,
        slot: u8,
    },
    Sin {
        freq: u16,
        slot: u8,
    },
    Lfo {
        rate: u16,
        wave: Waveform,
        slot: u8,
    },
    Noise,
    Svf {
        input: u16,
        pass: Pass,
        cutoff: u16,
        res: u16,
        slot: u8,
        /// `res` is SuperCollider's `rq` (bandwidth over cutoff): small is sharp.
        rq: bool,
    },
    Env {
        slot: u8,
    },
    /// A synth's 6 dB high-pass (`HPF … voicing: \odyssey`, #321).
    PoleHp {
        input: u16,
        cutoff: u16,
        slot: u8,
    },
    /// The shared 24 dB ladder: `res` 0..1 up to self-oscillation.
    Ladder {
        input: u16,
        cutoff: u16,
        res: u16,
        slot: u8,
        /// `res` is `MoogFF`'s gain, 0..4: 4 is the top of the knob (#342).
        gain: bool,
        /// 0..1, 0 to +18 dB into the saturator, as `Param::Drive`.
        drive: u16,
    },
    /// A sine phase-modulated by a sine: `index` in radians. Two phases.
    Fm {
        carrier: u16,
        modulator: u16,
        index: u16,
        slot: u8,
    },
    /// A feedback comb: the input plus the output `time` seconds ago times
    /// `feedback`.
    Delay {
        input: u16,
        time: u16,
        feedback: u16,
        /// `feedback` is a `CombL` decay time in seconds: the echoes fall
        /// 60 dB in it.
        decay: bool,
        /// Its first line among the voice's delays, and how many lines it
        /// spans: `MAX_DELAY` samples each, one after another (#323).
        slot: u8,
        lines: u8,
        /// Only the delayed signal comes out (SuperCollider's delays and
        /// combs), not the input with it.
        wet: bool,
    },
    /// SuperCollider's shapers on a signal: 0 `tanh`, 1 `softclip`, 2 `distort`,
    /// 3 `atan`, 4 `abs`, 5 `sqrt` (with the sign, as the server's), 6
    /// `squared`, 7 `cubed`, 8 `log2` (of 0 and below, the least positive's),
    /// 9 `floor`, 10 `ceil`.
    Clip {
        input: u16,
        kind: u8,
    },
    /// Up to eight inputs added (SuperCollider's `Mix`), or their mean.
    Mix {
        inputs: [u16; MAX_MIX],
        n: u8,
        mean: bool,
    },
    /// One of up to eight inputs, picked by `which` (SuperCollider's
    /// `Select`): truncated to a whole number and clipped to the inputs.
    /// The others run on, so switching back finds them where they were.
    Select {
        which: u16,
        inputs: [u16; MAX_MIX],
        n: u8,
    },
    /// A number drawn when the note starts, between `lo` and `hi`
    /// (SuperCollider's `Rand` and `ExpRand`), from a seeded generator.
    Rand {
        lo: u16,
        hi: u16,
        exp: bool,
        slot: u8,
    },
    /// `input` held from one rising edge of `trig` (from 0 or below to
    /// above 0) to the next, as SuperCollider's `Latch`.
    Latch {
        input: u16,
        trig: u16,
        slot: u8,
    },
    /// `input` sampled `rate` times a second and held between, quantized to
    /// `2^bits` levels from −1 to 1 (sc3-plugins' `Decimator`): `bits` 1 is
    /// two levels, 24 and above passes the input as it is.
    Decimator {
        input: u16,
        rate: u16,
        bits: u16,
        slot: u8,
    },
    /// A random value in −1..1 drawn `freq` times a second (`LFNoise0`),
    /// or the same points joined by straight lines when `smooth`
    /// (`LFNoise1`); drawn from the note's seed, as `Rand`.
    LfNoise {
        freq: u16,
        smooth: bool,
        slot: u8,
    },
    /// A DC blocker (SuperCollider's `LeakDC`): y = x − x₋₁ + coef · y₋₁.
    LeakDc {
        input: u16,
        coef: u16,
        slot: u8,
    },
    /// `input` smoothed by a one-pole falling 60 dB in `time` seconds
    /// (SuperCollider's `lag`), from its first value; 0 passes it.
    Lag {
        input: u16,
        time: u16,
        slot: u8,
    },
    /// A wavetable oscillator on the user tables (spec 010 Req 11): `pos`'s
    /// whole part is the slot, its fraction the place across the waves
    /// (`VOsc`), or the first wave alone when `first` (`Osc`).
    Wave {
        pos: u16,
        freq: u16,
        slot: u8,
        first: bool,
    },
    /// A two-pole resonator ringing `decay` seconds down to −60 dB
    /// (SuperCollider's `Ringz`; a `Klank` is a bank of them).
    Ring {
        input: u16,
        freq: u16,
        decay: u16,
        slot: u8,
    },
    /// 1 once a cycle of `freq`, else 0, the first at the note's start
    /// (`Impulse`; at 0 Hz a single click).
    Impulse {
        freq: u16,
        slot: u8,
    },
    /// A SID oscillator (#112): `freq` onto the 16-bit register of a PAL
    /// chip, the waveform bits, the 12-bit pulse width, the chip's DAC (0
    /// the 6581, 1 the 8580), and a sync and a ring input that act while
    /// above 0 (sync on its rising edge). Band-limited; −1..1.
    SidOsc {
        freq: u16,
        wave: u16,
        width: u16,
        chip: u16,
        sync: u16,
        ring: u16,
        slot: u8,
    },
    /// A SID envelope: the 4-bit rates and sustain through the chip's rate
    /// counter and 8-bit level, read through its DAC; 0..1.
    SidEnv {
        gate: u16,
        attack: u16,
        decay: u16,
        sustain: u16,
        release: u16,
        chip: u16,
        slot: u8,
    },
    /// The SID's filter: the 11-bit cutoff, 4-bit resonance and mode bits
    /// (1 LP, 2 BP, 4 HP), with each chip's curve, and the 6581's bias in
    /// octaves.
    SidFilter {
        input: u16,
        cutoff: u16,
        res: u16,
        mode: u16,
        chip: u16,
        bias: u16,
        slot: u8,
    },
    /// A NES pulse (#112): `freq` onto the 11-bit timer of an NTSC 2A03,
    /// the duty (0..3) and the 4-bit volume; −1..1.
    NesPulse {
        freq: u16,
        duty: u16,
        volume: u16,
        slot: u8,
    },
    /// The NES triangle: its 32 4-bit steps at `freq`; −1..1.
    NesTri {
        freq: u16,
        slot: u8,
    },
    /// The NES noise: the period index (0..15), the short mode while above
    /// 0.5, the 4-bit volume; −1..1.
    NesNoise {
        period: u16,
        short: u16,
        volume: u16,
        slot: u8,
    },
    /// The NES DMC on a signal: `input` delta-encoded a bit at a time at the
    /// rate index (0..15), or written as 7-bit levels when `direct` is above
    /// 0.5; −1..1.
    NesDmc {
        input: u16,
        rate: u16,
        direct: u16,
        slot: u8,
    },
    /// Semitones as a frequency ratio, `2^(x/12)`.
    MidiRatio(u16),
    /// One side of an equal-power pan (`Pan2`), `pos` −1 left to 1 right.
    Pan {
        input: u16,
        pos: u16,
        right: bool,
    },
    /// A stereo reverb (`FreeVerb2`): this node is its left side and keeps
    /// the right for its `VerbR`.
    Verb {
        left: u16,
        right: u16,
        mix: u16,
        room: u16,
        damp: u16,
        slot: u8,
    },
    VerbR {
        slot: u8,
    },
    /// A knob of the code: the synth's `Param::Ctl1`… value, held in its
    /// range.
    Ctl {
        index: u8,
        lo: f32,
        hi: f32,
    },
    Neg(u16),
    Bin(Op, u16, u16),
    /// `of` mapped onto lo..hi from −1..1, or from 0..1 when `uni` (an
    /// envelope, the gate, the velocity), as SuperCollider's `range`.
    Range {
        of: u16,
        lo: u16,
        hi: u16,
        exp: bool,
        uni: bool,
    },
}

/// A compiled voice: its nodes (the last is the output) and its envelopes.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Program {
    nodes: [Ugen; MAX_NODES],
    len: u16,
    /// The voice sets its own level (a SuperCollider `amp`): no velocity
    /// and output gain on top.
    own_amp: bool,
    /// The right side's node of a stereo program (the last node is the
    /// left), `NONE` for a mono one.
    right: u16,
    envs: [Shape; MAX_ENVS],
    /// Each filter slot's voicing, chosen when the program is built.
    voicings: [Filter; MAX_FILTERS],
    counts: Counts,
}

/// How many of each kind of state a program uses.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Counts {
    oscs: u8,
    phases: u8,
    filters: u8,
    envs: u8,
    delays: u8,
    rands: u8,
    verbs: u8,
    holds: u8,
    rings: u8,
    chips: u8,
}

impl Default for Program {
    /// The voice a Modular synth plays before it is given one: a saw.
    fn default() -> Program {
        let mut nodes = [Ugen::Num(0.0); MAX_NODES];
        let [f, o, ..] = &mut nodes;
        *f = Ugen::Freq;
        *o = Ugen::Osc {
            wave: Waveform::Saw,
            freq: 0,
            width: NONE,
            slot: 0,
        };
        Program {
            nodes,
            len: 2,
            own_amp: false,
            right: NONE,
            envs: [Shape::Adsr; MAX_ENVS],
            voicings: [Filter::Ladder(MOOG); MAX_FILTERS],
            counts: Counts {
                oscs: 1,
                ..Counts::default()
            },
        }
    }
}

impl Program {
    fn node(&self, i: u16) -> Option<Ugen> {
        self.nodes.get(usize::from(i)).copied()
    }

    /// Whether the program has two sides: its synth plays a stereo bus.
    pub fn is_stereo(&self) -> bool {
        self.right != NONE
    }

    /// The most voices of this program a synth sounds at once: a budget of
    /// work per synth over a rough cost per voice (a band-limited oscillator
    /// the unit), from 1 to 16; `make bench` checks it.
    pub fn voice_cap(&self) -> usize {
        const BUDGET: f32 = 1000.0;
        let c = self.counts;
        let cost = 4.0 * f32::from(c.oscs)
            + 12.0 * f32::from(c.verbs)
            + 2.0 * f32::from(c.filters)
            + f32::from(c.phases)
            + 1.5 * f32::from(c.delays)
            + 1.5 * f32::from(c.rings)
            + 3.0 * f32::from(c.chips)
            + 0.25 * f32::from(self.len);
        ((BUDGET / cost.max(1.0)) as usize).clamp(1, crate::poly::MAX_VOICES)
    }
}

/// `log2(x)` for `x > 0`, within about 1e-7: the exponent from the bits,
/// and an odd series in `(m - 1) / (m + 1)` for a mantissa near 1.
pub fn fast_log2(x: f32) -> f32 {
    let bits = x.max(f32::MIN_POSITIVE).to_bits();
    let mut exp = ((bits >> 23) & 0xff) as i32 - 127;
    let mut m = f32::from_bits((bits & 0x007f_ffff) | 0x3f80_0000);
    if m > std::f32::consts::SQRT_2 {
        m *= 0.5;
        exp += 1;
    }
    let t = (m - 1.0) / (m + 1.0);
    let t2 = t * t;
    let series = t * (1.0 + t2 * (1.0 / 3.0 + t2 * (0.2 + t2 / 7.0)));
    exp as f32 + 2.0 * std::f32::consts::LOG2_E * series
}

/// `2^x`, within about 1e-5 relative: the nearest whole number into the
/// exponent, a series for the rest.
pub fn fast_exp2(x: f32) -> f32 {
    const L: f32 = std::f32::consts::LN_2;
    let x = x.clamp(-126.0, 126.0);
    let whole = x.round();
    let f = x - whole;
    let poly = 1.0
        + f * (L + f
            * (L * L / 2.0
                + f * (L * L * L / 6.0
                    + f * (L * L * L * L / 24.0 + f * L * L * L * L * L / 120.0))));
    f32::from_bits(((whole as i32 + 127) as u32) << 23) * poly
}

/// What a note of a program holds that is sized by the program: one per
/// voice slot of a pool, allocated with the synth's program, outside
/// `render` (ADR-0024). It only grows, so a sounding voice keeps its own.
#[derive(Clone, Default)]
pub struct VoiceState {
    /// The program the note plays, copied when it starts.
    prog: Program,
    /// A row of `SUB` frames per node (#476).
    vals: Vec<f32>,
    oscs: Vec<Osc>,
    phases: Vec<f32>,
    filters: Vec<Svf>,
    ladders: Vec<Ladder>,
    poles: Vec<OnePole>,
    /// Each filter's last cutoff in hertz and as a note, so a steady
    /// cutoff is converted once.
    cutoffs: Vec<(f32, f32)>,
    /// The delays' lines, `MAX_DELAY` each, and where each writes next (a
    /// delay spanning several lines keeps its place in the first).
    lines: Vec<f32>,
    writes: Vec<usize>,
    /// The numbers drawn when the note started, and how many notes this
    /// slot has started: a voice is rebuilt per note, its slot's state is not.
    rands: Vec<f32>,
    notes: u32,
    /// Each `Latch`, `Decimator`, `LFNoise` and `lag`: the value held, and
    /// the trigger last sample (a latch), the share of a sample left until
    /// the next (a decimator, a noise, with its last and next value and its
    /// draws) or whether it started (a lag).
    holds: Vec<[f32; 4]>,
    /// Each resonator's last two outputs, its two coefficients and the
    /// frequency and decay they were worked out for.
    rings: Vec<[f32; 6]>,
    /// The reverbs, and the right side's row each left node keeps for its partner.
    verbs: Vec<verb::FreeVerb>,
    verb_r: Vec<f32>,
    /// Each chip part's state (#112).
    chips: Vec<ChipPart>,
    /// The program's nodes in order, split when the note starts (#318):
    /// those steady over a block, evaluated once a block, and the rest,
    /// every sample. Room for `MAX_NODES` each, so sorting never allocates.
    steady: Vec<u16>,
    moving: Vec<u16>,
}

impl VoiceState {
    /// State with room for `prog`.
    pub fn for_program(prog: &Program) -> VoiceState {
        let mut st = VoiceState::default();
        st.grow(prog, 48_000.0);
        st
    }

    /// Room for `prog`, keeping what is there.
    pub fn grow(&mut self, prog: &Program, sample_rate: f32) {
        let c = prog.counts;
        while self.verbs.len() < usize::from(c.verbs) {
            self.verbs.push(verb::FreeVerb::new(sample_rate));
        }
        self.verb_r.resize(self.verbs.len() * SUB, 0.0);
        let up = |n: usize, now: usize| n.max(now);
        self.vals
            .resize(up(usize::from(prog.len) * SUB, self.vals.len()), 0.0);
        self.oscs
            .resize(up(usize::from(c.oscs), self.oscs.len()), Osc::default());
        self.phases
            .resize(up(usize::from(c.phases), self.phases.len()), 0.0);
        let f = up(usize::from(c.filters), self.filters.len());
        self.filters.resize(f, Svf::new());
        self.ladders.resize(f, Ladder::new());
        self.poles.resize(f, OnePole::default());
        self.cutoffs.resize(f, (f32::NAN, 0.0));
        let d = up(usize::from(c.delays), self.writes.len());
        self.writes.resize(d, 0);
        self.lines.resize(d * MAX_DELAY, 0.0);
        self.rands
            .resize(up(usize::from(c.rands), self.rands.len()), 0.0);
        self.holds
            .resize(up(usize::from(c.holds), self.holds.len()), [0.0; 4]);
        self.rings
            .resize(up(usize::from(c.rings), self.rings.len()), RING_REST);
        self.chips.resize(
            up(usize::from(c.chips), self.chips.len()),
            ChipPart::default(),
        );
        for order in [&mut self.steady, &mut self.moving] {
            order.reserve_exact(MAX_NODES.saturating_sub(order.len()));
        }
    }

    /// Split the program's nodes (#318): steady are the numbers, knobs,
    /// the note's pitch, gate, velocity and random draws, the mod wheel,
    /// and arithmetic, shaping, panning and picking of only those; they
    /// hold over a block. The rest moves every sample.
    fn sort(&mut self) {
        let len = usize::from(self.prog.len).min(MAX_NODES);
        let mut steady = [false; MAX_NODES];
        self.steady.clear();
        self.moving.clear();
        for i in 0..len {
            let s = |n: &u16| steady.get(usize::from(*n)).copied().unwrap_or(false);
            let is = match self.prog.nodes.get(i).copied() {
                Some(
                    Ugen::Num(_)
                    | Ugen::Freq
                    | Ugen::Gate
                    | Ugen::Vel
                    | Ugen::Wheel
                    | Ugen::Ctl { .. }
                    | Ugen::Rand { .. },
                ) => true,
                Some(Ugen::Neg(a) | Ugen::MidiRatio(a) | Ugen::Clip { input: a, .. }) => s(&a),
                Some(
                    Ugen::Bin(_, a, b)
                    | Ugen::Pan {
                        input: a, pos: b, ..
                    },
                ) => s(&a) && s(&b),
                Some(Ugen::Range { of, lo, hi, .. }) => s(&of) && s(&lo) && s(&hi),
                Some(Ugen::Mix { inputs, n, .. }) => inputs.iter().take(usize::from(n)).all(s),
                Some(Ugen::Select { which, inputs, n }) => {
                    s(&which) && inputs.iter().take(usize::from(n)).all(s)
                }
                _ => false,
            };
            if let Some(x) = steady.get_mut(i) {
                *x = is;
            }
            // Within the room `grow` made, so this never allocates.
            let order = if is {
                &mut self.steady
            } else {
                &mut self.moving
            };
            // A filter is marked: `render` runs a run of them frame by frame.
            let filter = matches!(
                self.prog.nodes.get(i),
                Some(Ugen::Ladder { .. } | Ugen::Svf { .. } | Ugen::PoleHp { .. })
            );
            if order.len() < order.capacity() {
                order.push(i as u16 | if filter { FILTER } else { 0 });
            }
        }
    }

    /// The value of a number or a control node, read outside the sample loop
    /// (an envelope's times, a random number's bounds).
    fn fixed(&self, i: u16, ctx: &MonoCtx) -> f32 {
        match self.prog.node(i) {
            Some(Ugen::Num(v)) => v,
            Some(Ugen::Ctl { index, lo, hi }) => ctx
                .params
                .ctl
                .get(usize::from(index))
                .copied()
                .unwrap_or(lo)
                .clamp(lo, hi),
            _ => 0.0,
        }
    }
}

/// A breakpoint envelope's state: the segment it is in and how it moves
/// (SuperCollider's `EnvGen`: worked out once per segment, a multiply or
/// an add per sample).
#[derive(Clone, Copy, Default)]
struct BrkState {
    seg: u8,
    left: u32,
    level: f32,
    /// Linear step, or the curve's `a2 - b1` with `b1 *= grow`, or `level *= grow`.
    inc: f32,
    a2: f32,
    b1: f32,
    grow: f32,
    kind: u8,
    target: f32,
    /// Holding at its release node with the gate open.
    holding: bool,
    done: bool,
}

/// A note playing a program; what the program sizes is in the pool's
/// [`VoiceState`] for its slot.
#[derive(Clone, Copy)]
pub struct GraphVoice {
    note: f32,
    velocity: f32,
    gate: bool,
    retrigger: bool,
    /// The note starts on a silent voice: its state starts afresh.
    fresh: bool,
    /// Pitch trim in semitones from the pool (unison, analog variance).
    pub trim: f32,
    pub cutoff_trim: f32,
    /// Its note's own envelope times (ADR-0038), for the amplifier's ADSR.
    pub set: VoiceSet,
    /// The voice's slot in its pool: its state, and the number of a list it takes.
    slot: usize,
    /// What `active` needs of the program: its envelopes and their kinds.
    envs_used: u8,
    shapes: [Shape; MAX_ENVS],
    envs: [Env; MAX_ENVS],
    brks: [BrkState; MAX_ENVS],
    /// The loudness of a program without `env`: the synth's ADSR.
    amp: Env,
    noise: Noise,
    /// Notes started, and the seed of this voice's random numbers.
    presses: u32,
    seed: u32,
}

const NO_TIMES: EnvTimes = EnvTimes {
    attack: 0.0,
    decay: 0.0,
    sustain: 0.0,
    release: 0.0,
};

impl GraphVoice {
    pub fn new(seed: u32) -> GraphVoice {
        GraphVoice {
            note: 0.0,
            velocity: 0.0,
            gate: false,
            retrigger: false,
            fresh: true,
            trim: 0.0,
            cutoff_trim: 0.0,
            set: VoiceSet::default(),
            slot: 0,
            envs_used: 0,
            shapes: [Shape::Adsr; MAX_ENVS],
            envs: [Env::default(); MAX_ENVS],
            brks: [BrkState::default(); MAX_ENVS],
            amp: Env::default(),
            noise: Noise::new(seed | 1),
            presses: 0,
            seed,
        }
    }

    pub fn active(&self) -> bool {
        let used = usize::from(self.envs_used);
        self.retrigger
            || if used > 0 {
                self.shapes
                    .iter()
                    .zip(self.envs.iter().zip(&self.brks))
                    .take(used)
                    .any(|(shape, (e, b))| match shape {
                        Shape::Brk(_) => !b.done || b.holding,
                        _ => sounding(e),
                    })
            } else {
                self.amp.stage != Stage::Idle
            }
    }

    pub fn gated(&self) -> bool {
        self.gate
    }

    /// Start a note with the synth's program; it is copied into the voice's
    /// state when the note's first block renders.
    pub fn press(
        &mut self,
        note: u8,
        velocity: f32,
        prog: &Program,
        _sample_rate: f32,
        slot: usize,
    ) {
        self.fresh = !self.active();
        self.slot = slot;
        self.envs_used = prog.counts.envs;
        self.shapes = prog.envs;
        self.presses = self.presses.wrapping_add(1);
        self.note = f32::from(note);
        self.velocity = velocity.clamp(0.0, 1.0);
        self.gate = true;
        self.retrigger = true;
    }

    pub fn release_all(&mut self) {
        self.gate = false;
    }

    /// The note's first block: the program into the state, which starts
    /// afresh on a silent voice, and the note's random numbers drawn.
    fn start(&mut self, ctx: &MonoCtx, st: &mut VoiceState) {
        st.prog = ctx.params.graph;
        st.sort();
        st.notes = st.notes.wrapping_add(1);
        if self.fresh {
            st.oscs.iter_mut().for_each(|o| *o = Osc::default());
            st.phases.iter_mut().for_each(|p| *p = 0.0);
            st.holds.iter_mut().for_each(|h| *h = [0.0; 4]);
            st.rings.iter_mut().for_each(|r| *r = RING_REST);
            st.chips.iter_mut().for_each(|c| *c = ChipPart::default());
            st.filters.iter_mut().for_each(|f| *f = Svf::new());
            st.ladders.iter_mut().for_each(|l| *l = Ladder::new());
            st.poles.iter_mut().for_each(|p| *p = OnePole::default());
            st.cutoffs.iter_mut().for_each(|c| *c = (f32::NAN, 0.0));
            if st.prog.counts.delays > 0 {
                st.lines.iter_mut().for_each(|x| *x = 0.0);
            }
            for v in st.verbs.iter_mut().take(usize::from(st.prog.counts.verbs)) {
                v.clear();
            }
        }
        let mut k = 0u32;
        for i in 0..usize::from(st.prog.len) {
            match st.prog.nodes.get(i).copied() {
                Some(Ugen::Osc { wave, slot, .. }) => {
                    if let Some(o) = st.oscs.get_mut(usize::from(slot)) {
                        o.wave = wave;
                    }
                }
                // Every note's first sample is an impulse's first click.
                Some(Ugen::Impulse { slot, .. }) => {
                    if let Some(h) = st.holds.get_mut(usize::from(slot)) {
                        h[0] = 1.0;
                    }
                }
                Some(Ugen::Rand { lo, hi, exp, slot }) => {
                    let note_seed =
                        self.seed ^ st.notes.wrapping_mul(0x9E37_79B9) ^ (self.slot as u32);
                    let h = crate::algo::mix(note_seed, k);
                    k += 1;
                    let u = h as f32 / (u32::MAX as f32 + 1.0);
                    let (l, hh) = (st.fixed(lo, ctx), st.fixed(hi, ctx));
                    let v = if exp && l * hh > 0.0 {
                        l * fast_exp2(fast_log2(hh / l) * u)
                    } else {
                        l + (hh - l) * u
                    };
                    if let Some(r) = st.rands.get_mut(usize::from(slot)) {
                        *r = v;
                    }
                }
                _ => {}
            }
        }
    }

    /// Add this voice into `out`, advancing its state in `st`.
    pub fn render(
        &mut self,
        ctx: &MonoCtx,
        st: &mut VoiceState,
        out: &mut [f32],
        mut right: Option<&mut [f32]>,
    ) {
        let p = ctx.params;
        let sr = p.sample_rate();
        let inv = 1.0 / sr.max(1.0);
        // The amplifier's ADSR: the note's own times where held (ADR-0038).
        let adsr = self.set.env(&p.adsr, sr);
        let (retrigger, gate) = (self.retrigger, self.gate);
        self.retrigger = false;
        if retrigger {
            self.start(ctx, st);
        }
        let used = usize::from(self.envs_used);
        for k in 0..used {
            let shape = self.shapes.get(k).copied().unwrap_or(Shape::Adsr);
            if let Shape::Brk(b) = shape {
                if let Some(state) = self.brks.get_mut(k) {
                    brk_gate(state, &b, st, ctx, sr, retrigger, gate);
                }
                continue;
            }
            let t = match shape {
                Shape::Nodes([a, d, s, r]) => EnvTimes {
                    attack: st.fixed(a, ctx).max(0.0) * sr,
                    decay: st.fixed(d, ctx).max(0.0) * sr,
                    sustain: st.fixed(s, ctx).clamp(0.0, 1.0),
                    release: st.fixed(r, ctx).max(0.0) * sr,
                },
                _ => adsr,
            };
            if let Some(env) = self.envs.get_mut(k) {
                gate_env(env, &t, retrigger, gate);
                if matches!(shape, Shape::Nodes(_)) {
                    env.set_sustain(t.sustain);
                }
            }
        }
        if used == 0 {
            gate_env(&mut self.amp, &adsr, retrigger, gate);
            self.amp.set_sustain(adsr.sustain);
        }
        let hz = ctx.pitch.at(self.note + self.trim + p.bend) * sr;
        let len = usize::from(st.prog.len);
        let _ = NO_TIMES;
        // Each envelope's row of the sub-block, stepped before the graph runs.
        let mut envs = [[0.0_f32; SUB]; MAX_ENVS];
        // What holds over the block, once and for a whole row (#318).
        for k in 0..st.steady.len() {
            let i = st.steady.get(k).map_or(0, |i| usize::from(*i));
            self.eval_row(st, i, 0, SUB, hz, inv, gate, ctx, &envs);
        }
        // A SynthDef with its own `amp` plays at its own level.
        let gain = if st.prog.own_amp {
            1.0
        } else {
            OUT_GAIN * self.velocity
        };
        let (left, right_row) = (len.saturating_sub(1), usize::from(st.prog.right));
        let mut done = 0;
        while done < out.len() {
            let n = (out.len() - done).min(SUB);
            let mut amps = [1.0_f32; SUB];
            // The voice stops at the frame it falls silent, its envelopes
            // stepped up to it, as when it ran a sample at a time.
            let mut live = n;
            for f in 0..n {
                for k in 0..used {
                    let v = match self.shapes.get(k) {
                        Some(Shape::Brk(b)) => match self.brks.get_mut(k) {
                            Some(state) => brk_step(state, b, st, ctx, sr),
                            None => 0.0,
                        },
                        _ => self.envs.get_mut(k).map_or(0.0, Env::step),
                    };
                    if let Some(x) = envs.get_mut(k).and_then(|e| e.get_mut(f)) {
                        *x = v;
                    }
                }
                let amp = if used > 0 { 1.0 } else { self.amp.step() };
                if let Some(a) = amps.get_mut(f) {
                    *a = amp;
                }
                if !self.active() {
                    live = f;
                    break;
                }
            }
            // Every moving node over the sub-block, one after another
            // (#476); a run of filters a frame at a time across the run, so
            // their feedback loops overlap as they did a sample at a time.
            let mut k = 0;
            while let Some(&m) = st.moving.get(k) {
                if m & FILTER == 0 {
                    self.eval_row(st, usize::from(m), 0, live, hz, inv, gate, ctx, &envs);
                    k += 1;
                    continue;
                }
                let mut end = k;
                while st.moving.get(end).is_some_and(|m| m & FILTER != 0) {
                    end += 1;
                }
                for f in 0..live {
                    for j in k..end {
                        let i = st.moving.get(j).map_or(0, |m| usize::from(m & !FILTER));
                        self.eval_row(st, i, f, 1, hz, inv, gate, ctx, &envs);
                    }
                }
                k = end;
            }
            let ys = row(&st.vals, left as u16, 0, live);
            let rs = row(&st.vals, right_row as u16, 0, live);
            let outs = out.get_mut(done..done + live).unwrap_or_default();
            for (f, ((sample, y), a)) in outs.iter_mut().zip(ys).zip(amps).enumerate() {
                let y = y * a;
                if y.is_finite() {
                    *sample += y.clamp(-4.0, 4.0) * gain;
                }
                if let Some(r) = right.as_deref_mut().and_then(|r| r.get_mut(done + f)) {
                    // A stereo program's right side; a mono one in a stereo bus sounds on both.
                    let yr = if st.prog.is_stereo() {
                        at(rs, f) * a
                    } else {
                        y
                    };
                    if yr.is_finite() {
                        *r += yr.clamp(-4.0, 4.0) * gain;
                    }
                }
            }
            if live < n {
                return;
            }
            done += n;
        }
    }

    /// Node `i` over `n` frames of a sub-block from frame `from`, its
    /// inputs already evaluated there (#476): dispatched once for them all.
    // Inlined into both of `render`'s loops: as a call it costs more in V8
    // than the nodes it saves (#318).
    #[inline(always)]
    #[allow(clippy::too_many_arguments)]
    fn eval_row(
        &mut self,
        st: &mut VoiceState,
        i: usize,
        from: usize,
        n: usize,
        hz: f32,
        inv: f32,
        gate: bool,
        ctx: &MonoCtx,
        envs: &[[f32; SUB]; MAX_ENVS],
    ) {
        let Some(node) = st.prog.nodes.get(i).copied() else {
            return;
        };
        let VoiceState {
            prog,
            vals,
            oscs,
            phases,
            filters,
            ladders,
            poles,
            cutoffs,
            lines,
            writes,
            rands,
            notes,
            holds,
            rings,
            verbs,
            verb_r,
            chips,
            ..
        } = st;
        let at_i = (i * SUB).min(vals.len());
        let (ins, rest) = vals.split_at_mut(at_i);
        let Some(out) = rest.get_mut(from..from + n) else {
            return;
        };
        let ins: &[f32] = ins;
        let row = |a: u16| row(ins, a, from, n);
        let trim = self.cutoff_trim;
        match node {
            Ugen::Num(v) => out.fill(v),
            Ugen::Freq => out.fill(hz),
            Ugen::Gate => out.fill(f32::from(u8::from(gate))),
            Ugen::Vel => out.fill(self.velocity),
            Ugen::Wheel => out.fill(ctx.params.mod_wheel),
            Ugen::Noise => out.iter_mut().for_each(|y| *y = self.noise.white()),
            Ugen::Osc {
                freq, width, slot, ..
            } => {
                let Some(o) = oscs.get_mut(usize::from(slot)) else {
                    out.fill(0.0);
                    return;
                };
                if width == NONE {
                    for (y, f) in out.iter_mut().zip(row(freq)) {
                        o.set_increment(f * inv);
                        *y = o.step(ctx.blep, ctx.sine, 0.5, None).0;
                    }
                } else {
                    for ((y, f), w) in out.iter_mut().zip(row(freq)).zip(row(width)) {
                        o.set_increment(f * inv);
                        *y = o.step(ctx.blep, ctx.sine, w.clamp(0.05, 0.95), None).0;
                    }
                }
            }
            Ugen::Sin { freq, slot } => {
                let Some(ph) = phases.get_mut(usize::from(slot)) else {
                    out.fill(0.0);
                    return;
                };
                for (y, f) in out.iter_mut().zip(row(freq)) {
                    *ph += f * inv;
                    *ph -= ph.floor();
                    *y = lookup(ctx.sine, *ph);
                }
            }
            Ugen::Wave {
                pos,
                freq,
                slot,
                first,
            } => {
                let Some(ph) = phases.get_mut(usize::from(slot)) else {
                    out.fill(0.0);
                    return;
                };
                for ((y, f), p) in out.iter_mut().zip(row(freq)).zip(row(pos)) {
                    let p = if p.is_finite() { p.max(0.0) } else { 0.0 };
                    let table = p as usize;
                    let at = if first { 0.0 } else { p - table as f32 };
                    *y = if table < USER_TABLES {
                        ctx.tables.at(TABLES + table, at, *ph)
                    } else {
                        0.0
                    };
                    *ph += f * inv;
                    *ph -= ph.floor();
                }
            }
            Ugen::Ring {
                input,
                freq,
                decay,
                slot,
            } => {
                let Some(r) = rings.get_mut(usize::from(slot)) else {
                    out.fill(0.0);
                    return;
                };
                let [y1, y2, b1, b2, f0, d0] = r;
                let rows = row(input).iter().zip(row(freq)).zip(row(decay));
                for (y, ((x, f), d)) in out.iter_mut().zip(rows) {
                    // As SuperCollider's Ringz, the coefficients worked out
                    // again only when the frequency or decay moves.
                    if f != f0 || d != d0 {
                        (*f0, *d0) = (*f, *d);
                        let w = if f.is_finite() {
                            (f * inv).clamp(0.0, 0.49)
                        } else {
                            0.0
                        };
                        let r = if d.is_finite() && *d > 0.0 {
                            fast_exp2(LOG2_MILLI * inv / d)
                        } else {
                            0.0
                        };
                        let cos = lookup(ctx.sine, w + 0.25);
                        *b1 = 2.0 * r * (2.0 * r * cos / (1.0 + r * r));
                        *b2 = -r * r;
                    }
                    let y0 = x + *b1 * *y1 + *b2 * *y2;
                    *y = 0.5 * (y0 - *y2);
                    *y2 = *y1;
                    *y1 = if y0.is_finite() { y0 } else { 0.0 };
                }
            }
            Ugen::SidOsc {
                freq,
                wave,
                width,
                chip,
                sync,
                ring,
                slot,
            } => {
                let Some(c) = chips.get_mut(usize::from(slot)) else {
                    out.fill(0.0);
                    return;
                };
                let sr = ctx.params.sample_rate();
                let (fs, ws, ps, cs, ss, rs) = (
                    row(freq),
                    row(wave),
                    row(width),
                    row(chip),
                    row(sync),
                    row(ring),
                );
                for (f, y) in out.iter_mut().enumerate() {
                    let per = c.cycles(sr).per_sample();
                    let model = sid::Chip::from_value(at(cs, f));
                    c.osc.set_freq(sid::freq_register(at(fs, f), sid::PAL), per);
                    c.osc.wave = reg(at(ws, f), 15.0) as u8;
                    c.osc.pw = reg(at(ps, f), 4095.0) as u16;
                    c.osc.ring = true;
                    let src = if at(rs, f) > 0.0 { 0x80_0000 } else { 0 };
                    let s = at(ss, f);
                    // A rising edge resets the accumulator at the sample's end.
                    let reset = (c.last <= 0.0 && s > 0.0).then_some(0.0);
                    c.last = s;
                    let zero = sid::wave_dac(model, 0x800);
                    let v =
                        sid::render_osc(&mut c.osc, &mut c.ring, ctx.blep, model, src, reset, true);
                    *y = 2.0 * (v - zero);
                }
            }
            Ugen::SidEnv {
                gate,
                attack,
                decay,
                sustain,
                release,
                chip,
                slot,
            } => {
                let Some(c) = chips.get_mut(usize::from(slot)) else {
                    out.fill(0.0);
                    return;
                };
                let sr = ctx.params.sample_rate();
                let (gs, a, d, su, r, cs) = (
                    row(gate),
                    row(attack),
                    row(decay),
                    row(sustain),
                    row(release),
                    row(chip),
                );
                for (f, y) in out.iter_mut().enumerate() {
                    let n = c.cycles(sr).take();
                    c.env.attack = reg(at(a, f), 15.0) as u8;
                    c.env.decay = reg(at(d, f), 15.0) as u8;
                    c.env.sustain = reg(at(su, f), 15.0) as u8;
                    c.env.release = reg(at(r, f), 15.0) as u8;
                    c.env.gate(at(gs, f) > 0.5);
                    c.env.clock(n);
                    *y = sid::env_dac(sid::Chip::from_value(at(cs, f)), c.env.level());
                }
            }
            Ugen::SidFilter {
                input,
                cutoff,
                res,
                mode,
                chip,
                bias,
                slot,
            } => {
                let Some(c) = chips.get_mut(usize::from(slot)) else {
                    out.fill(0.0);
                    return;
                };
                let sr = ctx.params.sample_rate();
                let (xs, fc, q, m, cs, b) = (
                    row(input),
                    row(cutoff),
                    row(res),
                    row(mode),
                    row(chip),
                    row(bias),
                );
                for (f, y) in out.iter_mut().enumerate() {
                    let model = sid::Chip::from_value(at(cs, f));
                    let fc = (reg(at(fc, f), 2047.0) + trim * 8.0).clamp(0.0, 2047.0) as u16;
                    let bias = at(b, f).clamp(-1.0, 1.0);
                    c.filter.set(model, fc, reg(at(q, f), 15.0) as u8, bias, sr);
                    *y = c.filter.process(model, at(xs, f), reg(at(m, f), 7.0) as u8);
                }
            }
            Ugen::NesPulse {
                freq,
                duty,
                volume,
                slot,
            } => {
                let Some(c) = chips.get_mut(usize::from(slot)) else {
                    out.fill(0.0);
                    return;
                };
                let per = c.nes_per(ctx.params.sample_rate());
                let (fs, ds, vs) = (row(freq), row(duty), row(volume));
                let mut ev = nes::Events::default();
                for (f, y) in out.iter_mut().enumerate() {
                    c.pulse.on = true;
                    c.pulse.period = nes::pulse_timer(at(fs, f), nes::Region::Ntsc);
                    c.pulse.duty = reg(at(ds, f), 3.0) as u8;
                    // As drivers set it, so low notes are not muted (`NesVoice::frame`).
                    c.pulse.negate = true;
                    c.pulse.env.constant = true;
                    c.pulse.env.volume = reg(at(vs, f), 15.0) as u8;
                    let from = c.pulse.level();
                    ev.clear();
                    c.pulse.run(per, 0, &mut ev);
                    let mid = f32::from(c.pulse.env.volume) / 2.0;
                    *y = c.nes_out(ctx.blep, from, &ev, mid, 15.0);
                }
            }
            Ugen::NesTri { freq, slot } => {
                let Some(c) = chips.get_mut(usize::from(slot)) else {
                    out.fill(0.0);
                    return;
                };
                let per = c.nes_per(ctx.params.sample_rate());
                let fs = row(freq);
                let mut ev = nes::Events::default();
                for (f, y) in out.iter_mut().enumerate() {
                    c.tri.running = true;
                    c.tri.period = nes::triangle_timer(at(fs, f), nes::Region::Ntsc);
                    let from = c.tri.level();
                    ev.clear();
                    c.tri.run(per, 0, &mut ev);
                    *y = c.nes_out(ctx.blep, from, &ev, 7.5, 15.0);
                }
            }
            Ugen::NesNoise {
                period,
                short,
                volume,
                slot,
            } => {
                let Some(c) = chips.get_mut(usize::from(slot)) else {
                    out.fill(0.0);
                    return;
                };
                let per = c.nes_per(ctx.params.sample_rate());
                let (ps, ss, vs) = (row(period), row(short), row(volume));
                let mut ev = nes::Events::default();
                for (f, y) in out.iter_mut().enumerate() {
                    c.noise.on = true;
                    c.noise.period = reg(at(ps, f), 15.0) as u8;
                    c.noise.short = at(ss, f) > 0.5;
                    c.noise.env.constant = true;
                    c.noise.env.volume = reg(at(vs, f), 15.0) as u8;
                    let from = c.noise.level();
                    ev.clear();
                    c.noise.run(per, nes::Region::Ntsc, 0, &mut ev);
                    let mid = f32::from(c.noise.env.volume) / 2.0;
                    *y = c.nes_out(ctx.blep, from, &ev, mid, 15.0);
                }
            }
            Ugen::NesDmc {
                input,
                rate,
                direct,
                slot,
            } => {
                let Some(c) = chips.get_mut(usize::from(slot)) else {
                    out.fill(0.0);
                    return;
                };
                let per = c.nes_per(ctx.params.sample_rate());
                let (xs, rs, ds) = (row(input), row(rate), row(direct));
                let mut ev = nes::Events::default();
                for (f, y) in out.iter_mut().enumerate() {
                    c.dmc.rate = reg(at(rs, f), 15.0) as u8;
                    c.dmc.direct = at(ds, f) > 0.5;
                    let x = at(xs, f);
                    let from = c.dmc.level();
                    ev.clear();
                    c.dmc.run(per, nes::Region::Ntsc, 0, &mut ev, |_| Some(x));
                    *y = c.nes_out(ctx.blep, from, &ev, 63.5, 127.0);
                }
            }
            Ugen::Impulse { freq, slot } => {
                let Some(h) = holds.get_mut(usize::from(slot)) else {
                    out.fill(0.0);
                    return;
                };
                for (y, f) in out.iter_mut().zip(row(freq)) {
                    *y = if h[0] >= 1.0 {
                        h[0] -= h[0].floor();
                        1.0
                    } else {
                        0.0
                    };
                    h[0] += (f * inv).clamp(0.0, 1.0);
                }
            }
            Ugen::Lfo { rate, wave, slot } => {
                let Some(ph) = phases.get_mut(usize::from(slot)) else {
                    out.fill(0.0);
                    return;
                };
                for (y, f) in out.iter_mut().zip(row(rate)) {
                    *ph += f * inv;
                    *ph -= ph.floor();
                    *y = naive(wave, *ph, 0.5, ctx.sine);
                }
            }
            Ugen::Svf {
                input,
                pass,
                cutoff,
                res,
                slot,
                rq,
                ..
            } => {
                let v = match prog.voicings.get(usize::from(slot)) {
                    Some(Filter::Svf(v)) => *v,
                    _ => VOICING,
                };
                let Some(f) = filters.get_mut(usize::from(slot)) else {
                    out.fill(0.0);
                    return;
                };
                let rows = row(input).iter().zip(row(cutoff)).zip(row(res));
                for (y, ((x, c), rr)) in out.iter_mut().zip(rows) {
                    let note = cutoff_note(cutoffs, slot, c.max(1.0), trim);
                    let r = match (res == NONE, rq) {
                        (true, _) => RES,
                        // rq 1 is gentle, 0.05 nearly singing.
                        (false, true) => 1.0 - rr.clamp(0.0, 1.0),
                        (false, false) => *rr,
                    };
                    let o = f.process(ctx.ladder, &v, *x, note, r);
                    *y = match pass {
                        Pass::Low => o.lp,
                        Pass::High => o.hp,
                        Pass::Band => o.bp,
                    };
                }
            }
            Ugen::PoleHp {
                input,
                cutoff,
                slot,
            } => {
                let Some(p) = poles.get_mut(usize::from(slot)) else {
                    out.fill(0.0);
                    return;
                };
                let (x, c) = (row(input), row(cutoff));
                for (k, y) in out.iter_mut().enumerate() {
                    let note = cutoff_note(cutoffs, slot, at(c, k), trim);
                    *y = p.process(ctx.ladder, at(x, k), note);
                }
            }
            Ugen::Env { slot } => match envs.get(usize::from(slot)) {
                Some(e) => out
                    .iter_mut()
                    .zip(e.iter().skip(from))
                    .for_each(|(y, v)| *y = *v),
                None => out.fill(0.0),
            },
            Ugen::Ctl { index, lo, hi } => out.fill(
                ctx.params
                    .ctl
                    .get(usize::from(index))
                    .copied()
                    .unwrap_or(lo)
                    .clamp(lo, hi),
            ),
            Ugen::Rand { slot, .. } => {
                out.fill(rands.get(usize::from(slot)).copied().unwrap_or(0.0));
            }
            Ugen::Latch { input, trig, slot } => {
                let Some(h) = holds.get_mut(usize::from(slot)) else {
                    out.fill(0.0);
                    return;
                };
                for ((y, x), t) in out.iter_mut().zip(row(input)).zip(row(trig)) {
                    if h[1] <= 0.0 && *t > 0.0 {
                        h[0] = *x;
                    }
                    h[1] = *t;
                    *y = h[0];
                }
            }
            Ugen::Decimator {
                input,
                rate,
                bits,
                slot,
            } => {
                let Some(h) = holds.get_mut(usize::from(slot)) else {
                    out.fill(0.0);
                    return;
                };
                let (x, r, b) = (row(input), row(rate), row(bits));
                for (k, y) in out.iter_mut().enumerate() {
                    let step = (at(r, k) * inv).clamp(0.0, 1.0);
                    let bits = at(b, k);
                    if h[1] <= 0.0 {
                        let x = at(x, k);
                        h[0] = if bits >= 24.0 {
                            x
                        } else {
                            // 2^bits levels, the outer two at −1 and 1.
                            let top = fast_exp2(bits.max(1.0)) - 1.0;
                            let u = (x.clamp(-1.0, 1.0) + 1.0) * 0.5;
                            (u * top + 0.5).floor() / top * 2.0 - 1.0
                        };
                        h[1] += 1.0;
                    }
                    h[1] -= step;
                    *y = h[0];
                }
            }
            Ugen::MidiRatio(x) => {
                for (y, x) in out.iter_mut().zip(row(x)) {
                    *y = fast_exp2(x * (1.0 / 12.0));
                }
            }
            Ugen::LfNoise { freq, smooth, slot } => {
                let note_seed = self.seed ^ notes.wrapping_mul(0x9E37_79B9) ^ (self.slot as u32);
                let Some(h) = holds.get_mut(usize::from(slot)) else {
                    out.fill(0.0);
                    return;
                };
                for (y, f) in out.iter_mut().zip(row(freq)) {
                    let step = (f * inv).clamp(0.0, 1.0);
                    // [time left, last value, next value, draws].
                    if h[0] <= 0.0 {
                        let r = crate::algo::mix(
                            crate::algo::mix(note_seed, u32::from(slot)),
                            h[3] as u32,
                        );
                        h[1] = h[2];
                        h[2] = r as f32 / (u32::MAX as f32 + 1.0) * 2.0 - 1.0;
                        h[3] += 1.0;
                        h[0] += 1.0;
                    }
                    *y = if smooth {
                        h[1] + (h[2] - h[1]) * (1.0 - h[0])
                    } else {
                        h[2]
                    };
                    h[0] -= step;
                }
            }
            Ugen::LeakDc { input, coef, slot } => {
                let Some(h) = holds.get_mut(usize::from(slot)) else {
                    out.fill(0.0);
                    return;
                };
                for ((y, x), c) in out.iter_mut().zip(row(input)).zip(row(coef)) {
                    let c = c.clamp(0.0, 0.9999);
                    // h[0] the last input, h[1] the last output.
                    let v = x - h[0] + c * h[1];
                    h[0] = *x;
                    h[1] = if v.is_finite() { v } else { 0.0 };
                    *y = h[1];
                }
            }
            Ugen::Lag { input, time, slot } => {
                let Some(h) = holds.get_mut(usize::from(slot)) else {
                    out.fill(0.0);
                    return;
                };
                for ((y, x), t) in out.iter_mut().zip(row(input)).zip(row(time)) {
                    let (x, t) = (*x, *t);
                    if h[1] == 0.0 || t <= 0.0 {
                        h[1] = 1.0;
                        h[0] = x;
                    } else {
                        // Falls 60 dB (a thousandth) in t: log2(0.001) per t·sr samples.
                        let b = fast_exp2(-9.965_784 * inv / t);
                        h[0] = x + b * (h[0] - x);
                    }
                    *y = h[0];
                }
            }
            Ugen::Pan { input, pos, right } => {
                for ((y, x), p) in out.iter_mut().zip(row(input)).zip(row(pos)) {
                    // Equal power: cos and sin of (pos + 1)·π/4, from the sine table.
                    let phase = (p.clamp(-1.0, 1.0) + 1.0) * 0.125;
                    let g = if right {
                        lookup(ctx.sine, phase)
                    } else {
                        lookup(ctx.sine, phase + 0.25)
                    };
                    *y = x * g;
                }
            }
            Ugen::Verb {
                left,
                right,
                mix,
                room,
                damp,
                slot,
            } => {
                let s = usize::from(slot);
                let Some(v) = verbs.get_mut(s) else {
                    out.fill(0.0);
                    return;
                };
                let mut keep = verb_r.get_mut(s * SUB + from..s * SUB + from + n);
                let (l, r) = (row(left), row(right));
                let (m, rm, d) = (row(mix), row(room), row(damp));
                for (k, y) in out.iter_mut().enumerate() {
                    let (yl, yr) = v.process(at(l, k), at(r, k), at(m, k), at(rm, k), at(d, k));
                    if let Some(w) = keep.as_deref_mut().and_then(|w| w.get_mut(k)) {
                        *w = yr;
                    }
                    *y = yl;
                }
            }
            Ugen::VerbR { slot } => {
                let s = usize::from(slot);
                match verb_r.get(s * SUB + from..s * SUB + from + n) {
                    Some(r) => out.copy_from_slice(r),
                    None => out.fill(0.0),
                }
            }
            Ugen::Ladder {
                input,
                cutoff,
                res,
                slot,
                gain,
                drive,
                ..
            } => {
                let v = match prog.voicings.get(usize::from(slot)) {
                    Some(Filter::Ladder(v)) => *v,
                    _ => MOOG,
                };
                let Some(l) = ladders.get_mut(usize::from(slot)) else {
                    out.fill(0.0);
                    return;
                };
                let rows = row(input)
                    .iter()
                    .zip(row(cutoff))
                    .zip(row(res))
                    .zip(row(drive));
                for (y, (((x, c), rr), dr)) in out.iter_mut().zip(rows) {
                    let note = cutoff_note(cutoffs, slot, *c, trim);
                    let r = if res == NONE { RES } else { *rr };
                    // MoogFF's gain runs 0..4 and whistles at 4, as in
                    // SuperCollider: its range is the knob's (#342).
                    let kk = if gain {
                        r.clamp(0.0, 4.0) / 4.0 * MAX_K
                    } else {
                        r.clamp(0.0, 1.0) * MAX_K
                    };
                    let d = if drive == NONE { DRIVE } else { *dr };
                    *y = l.voiced(ctx.ladder, &v, *x, note, kk, 1.0 + 7.0 * d.clamp(0.0, 1.0));
                }
            }
            Ugen::Fm {
                carrier,
                modulator,
                index,
                slot,
            } => {
                let s = usize::from(slot);
                let (cr, mr, kr) = (row(carrier), row(modulator), row(index));
                for (k, y) in out.iter_mut().enumerate() {
                    let (c, m, kk) = (at(cr, k), at(mr, k), at(kr, k));
                    let mph = phases.get(s + 1).copied().unwrap_or(0.0) + m * inv;
                    let mph = mph - mph.floor();
                    let cph = phases.get(s).copied().unwrap_or(0.0) + c * inv;
                    let cph = cph - cph.floor();
                    if let Some(p) = phases.get_mut(s + 1) {
                        *p = mph;
                    }
                    if let Some(p) = phases.get_mut(s) {
                        *p = cph;
                    }
                    let at = cph + kk * lookup(ctx.sine, mph) * (1.0 / std::f32::consts::TAU);
                    *y = lookup(ctx.sine, at - at.floor());
                }
            }
            Ugen::Delay {
                input,
                time,
                feedback,
                decay,
                slot,
                lines: span,
                wet,
            } => {
                let k = usize::from(slot);
                let base = k * MAX_DELAY;
                // Its lines, one after another (#323), and where it writes,
                // held while the row runs.
                let len = usize::from(span.max(1)) * MAX_DELAY;
                let (Some(mut write), Some(line)) =
                    (writes.get(k).copied(), lines.get_mut(base..base + len))
                else {
                    out.fill(0.0);
                    return;
                };
                let rows = row(input).iter().zip(row(time)).zip(row(feedback));
                for (y, ((x, t), fb)) in out.iter_mut().zip(rows) {
                    let fb = match (feedback == NONE, decay) {
                        (true, _) => 0.0,
                        // A decay time: each pass loses its share of 60 dB.
                        (false, true) => {
                            let t = t.max(1e-4);
                            let dec = *fb;
                            if dec.abs() < 1e-4 {
                                0.0
                            } else {
                                (dec.signum() * fast_exp2(-9.965_784 * t / dec.abs()))
                                    .clamp(-0.999, 0.999)
                            }
                        }
                        (false, false) => fb.clamp(-0.98, 0.98),
                    };
                    let d = (t / inv).clamp(1.0, (len - 2) as f32);
                    let back = write as f32 + len as f32 - d;
                    let (j, frac) = (back as usize, back - back.floor());
                    let a = line.get(j % len).copied().unwrap_or(0.0);
                    let b = line.get((j + 1) % len).copied().unwrap_or(0.0);
                    let delayed = a + (b - a) * frac;
                    let stored = x + fb * delayed;
                    let stored = if stored.is_finite() {
                        stored.clamp(-8.0, 8.0)
                    } else {
                        0.0
                    };
                    if let Some(w) = line.get_mut(write) {
                        *w = stored;
                    }
                    write = (write + 1) % len;
                    *y = if wet { delayed } else { stored };
                }
                if let Some(w) = writes.get_mut(k) {
                    *w = write;
                }
            }
            Ugen::Clip { input, kind } => {
                for (y, x) in out.iter_mut().zip(row(input)) {
                    *y = clip(kind, *x);
                }
            }
            Ugen::Mix { inputs, n: m, mean } => {
                let m = usize::from(m).max(1);
                let rows = inputs.map(row);
                for (k, y) in out.iter_mut().enumerate() {
                    let sum: f32 = rows.iter().take(m).map(|r| at(r, k)).sum();
                    *y = if mean { sum / m as f32 } else { sum };
                }
            }
            Ugen::Select {
                which,
                inputs,
                n: m,
            } => {
                let last = usize::from(m).max(1) - 1;
                let rows = inputs.map(row);
                for ((k, y), w) in out.iter_mut().enumerate().zip(row(which)) {
                    let w = *w;
                    let i = if w.is_nan() || w < 0.0 {
                        0
                    } else {
                        (w as usize).min(last)
                    };
                    *y = rows.get(i).map_or(0.0, |r| at(r, k));
                }
            }
            Ugen::Neg(a) => {
                for (y, x) in out.iter_mut().zip(row(a)) {
                    *y = -x;
                }
            }
            Ugen::Bin(op, a, b) => {
                let xy = out.iter_mut().zip(row(a)).zip(row(b));
                match op {
                    Op::Add => xy.for_each(|((o, x), y)| *o = x + y),
                    Op::Sub => xy.for_each(|((o, x), y)| *o = x - y),
                    Op::Mul => xy.for_each(|((o, x), y)| *o = x * y),
                    Op::Div => xy.for_each(|((o, x), y)| *o = if *y == 0.0 { 0.0 } else { x / y }),
                    Op::Pow => xy.for_each(|((o, x), y)| {
                        let v = x.abs().powf(*y).copysign(*x);
                        *o = if v.is_finite() { v } else { 0.0 };
                    }),
                    Op::Min => xy.for_each(|((o, x), y)| *o = x.min(*y)),
                    Op::Max => xy.for_each(|((o, x), y)| *o = x.max(*y)),
                    Op::Round => xy.for_each(|((o, x), y)| {
                        *o = if *y == 0.0 {
                            *x
                        } else {
                            (x / y + 0.5).floor() * y
                        }
                    }),
                }
            }
            Ugen::Range {
                of,
                lo,
                hi,
                exp,
                uni,
            } => {
                let (o, lr, hr) = (row(of), row(lo), row(hi));
                for (k, y) in out.iter_mut().enumerate() {
                    let u = if uni {
                        at(o, k)
                    } else {
                        (at(o, k) + 1.0) * 0.5
                    };
                    let (l, h) = (at(lr, k), at(hr, k));
                    *y = if !exp {
                        l + (h - l) * u
                    } else if l > 0.0 && h > 0.0 {
                        l * fast_exp2(fast_log2(h / l) * u)
                    } else {
                        l
                    };
                }
            }
        }
    }
}

/// The length of a sub-block (#476): a moving node runs over this many
/// frames at a time, dispatched once for them.
const SUB: usize = 32;
const ZEROS: [f32; SUB] = [0.0; SUB];
/// A moving node's mark in `VoiceState::moving`: a filter (`MAX_NODES` is
/// below it).
const FILTER: u16 = 0x8000;

/// A chip part's state: a SID oscillator with its band-limiting ring, an
/// envelope, a filter, the cycle count they step by, and the last sync
/// input (#112).
#[derive(Clone, Copy, Debug, Default)]
struct ChipPart {
    osc: sid::Osc,
    ring: crate::chip::Ring,
    env: sid::Env,
    filter: sid::Filter,
    cycles: sid::Cycles,
    last: f32,
    pulse: nes::Pulse,
    tri: nes::Triangle,
    noise: nes::Noise,
    dmc: nes::Dmc,
    /// NES CPU cycles per sample in 16.16, set on first use.
    nes_per: u64,
}

impl ChipPart {
    /// Cycles at the PAL clock, set on first use.
    fn cycles(&mut self, sample_rate: f32) -> &mut sid::Cycles {
        if self.cycles.per_sample() == 0 {
            self.cycles = sid::Cycles::new(sid::PAL, sample_rate);
        }
        &mut self.cycles
    }
}

impl ChipPart {
    fn nes_per(&mut self, sample_rate: f32) -> u64 {
        if self.nes_per == 0 {
            self.nes_per = nes::cycles_per_sample(nes::Region::Ntsc, sample_rate);
        }
        self.nes_per
    }

    /// One sample of a NES channel's level, swinging about `mid` (half its
    /// volume, so a silent channel is 0) and scaled by `full`, its top: −1..1
    /// at full volume, band-limited at the steps `ev` holds, which `run`
    /// made from `from`.
    fn nes_out(
        &mut self,
        blep: &crate::mono::osc::Blep,
        from: u8,
        ev: &nes::Events,
        mid: f32,
        full: f32,
    ) -> f32 {
        let norm = |l: u8| 2.0 * (f32::from(l) - mid) / full;
        self.ring.add_now(norm(from));
        let mut prev = from;
        for &(after, _, level) in ev.iter() {
            self.ring.correct(blep, norm(level) - norm(prev), after);
            prev = level;
        }
        self.ring.take()
    }
}

/// A register value from a signal: rounded and held in `0..=max`.
fn reg(x: f32, max: f32) -> f32 {
    if x.is_finite() {
        x.round().clamp(0.0, max)
    } else {
        0.0
    }
}

/// Node `a`'s row in `vals`, `n` frames from `from`, or zeros for none (`NONE`).
fn row(vals: &[f32], a: u16, from: usize, n: usize) -> &[f32] {
    let s = usize::from(a) * SUB + from;
    vals.get(s..s + n)
        .unwrap_or_else(|| ZEROS.get(..n).unwrap_or(&[]))
}

/// Frame `k` of a row.
fn at(r: &[f32], k: usize) -> f32 {
    r.get(k).copied().unwrap_or(0.0)
}

/// Filter `slot`'s cutoff in hertz as a note, converted only when it
/// changes, with the pool's trim.
fn cutoff_note(cutoffs: &mut [(f32, f32)], slot: u8, hz: f32, trim: f32) -> f32 {
    let hz = hz.max(1.0);
    let note = match cutoffs.get_mut(usize::from(slot)) {
        Some((last, note)) if *last == hz => *note,
        Some(cached) => {
            *cached = (hz, 69.0 + 12.0 * fast_log2(hz / 440.0));
            cached.1
        }
        None => 0.0,
    };
    note + trim
}

/// SuperCollider's shapers: 0 `tanh`, 1 `softclip`, 2 `distort`, 3 `atan`,
/// 4 `abs`, 5 `sqrt` (with the sign, as the server's), 6 `squared`, 7 `cubed`,
/// 8 `log2`, 9 `floor`, 10 `ceil`.
fn clip(kind: u8, x: f32) -> f32 {
    match kind {
        // A Padé tanh, exact enough below 3 and 1 above.
        0 => {
            let x = x.clamp(-3.0, 3.0);
            x * (27.0 + x * x) / (27.0 + 9.0 * x * x)
        }
        1 if x.abs() <= 0.5 => x,
        1 => (x.abs() - 0.25) / x,
        2 => x / (1.0 + x.abs()),
        4 => x.abs(),
        5 => x.abs().sqrt().copysign(x),
        6 => x * x,
        7 => x * x * x,
        8 => fast_log2(x),
        9 => x.floor(),
        10 => x.ceil(),
        // atan, within a few thousandths: x / (1 + 0.28 x²) below 1,
        // π/2 − 1/x … above.
        _ => fast_atan(x),
    }
}

/// `atan(x)` within about 0.005 rad, with no transcendental call.
pub fn fast_atan(x: f32) -> f32 {
    const HALF_PI: f32 = std::f32::consts::FRAC_PI_2;
    let a = x.abs();
    let y = if a <= 1.0 {
        a / (1.0 + 0.28 * a * a)
    } else {
        HALF_PI - a / (a * a + 0.28)
    };
    y.copysign(x)
}

/// Open, close or start a breakpoint envelope at the start of a block.
fn brk_gate(
    s: &mut BrkState,
    b: &Brk,
    st: &VoiceState,
    ctx: &MonoCtx,
    sr: f32,
    retrigger: bool,
    gate: bool,
) {
    if retrigger {
        *s = BrkState {
            level: b.levels.first().map_or(0.0, |l| st.fixed(*l, ctx)),
            ..BrkState::default()
        };
        brk_segment(s, b, st, ctx, sr);
        return;
    }
    if !gate && s.holding {
        s.holding = false;
        brk_segment(s, b, st, ctx, sr);
    } else if !gate && b.release != NO_RELEASE && s.seg < b.release && !s.done {
        // Released before the release node: on from there, from where it is.
        s.seg = b.release;
        brk_segment(s, b, st, ctx, sr);
    }
}

/// Begin segment `s.seg` (from `s.level` to its level), or finish.
fn brk_segment(s: &mut BrkState, b: &Brk, st: &VoiceState, ctx: &MonoCtx, sr: f32) {
    let k = usize::from(s.seg);
    if k + 1 >= usize::from(b.n) {
        s.done = true;
        return;
    }
    let target = b.levels.get(k + 1).map_or(0.0, |l| st.fixed(*l, ctx));
    let time = b.times.get(k).map_or(0.0, |t| st.fixed(*t, ctx)).max(0.0);
    let n = (time * sr).max(1.0);
    s.left = n as u32;
    s.target = target;
    let curve = b.curves.get(k).copied().unwrap_or(0.0);
    let kind = b.kinds.get(k).copied().unwrap_or(0);
    s.kind = kind;
    match kind {
        // A curvature: SuperCollider's `a2 - b1, b1 *= grow`, once a segment.
        1 if curve.abs() > 1e-3 => {
            let a1 = (target - s.level) / (1.0 - curve.exp());
            s.a2 = s.level + a1;
            s.b1 = a1;
            s.grow = (curve / n).exp();
        }
        // Exponential, between levels of one sign.
        2 if s.level * target > 0.0 => {
            s.grow = (target / s.level).powf(1.0 / n);
        }
        3 => {
            s.level = target;
            s.inc = 0.0;
            s.kind = 3;
        }
        _ => {
            s.kind = 0;
            s.inc = (target - s.level) / n;
        }
    }
    if kind == 2 && s.level * target <= 0.0 {
        s.kind = 0;
        s.inc = (target - s.level) / n;
    }
    if kind == 1 && curve.abs() <= 1e-3 {
        s.kind = 0;
        s.inc = (target - s.level) / n;
    }
}

/// One sample of a breakpoint envelope.
fn brk_step(s: &mut BrkState, b: &Brk, st: &VoiceState, ctx: &MonoCtx, sr: f32) -> f32 {
    if s.done || s.holding {
        return s.level;
    }
    match s.kind {
        1 => {
            s.b1 *= s.grow;
            s.level = s.a2 - s.b1;
        }
        2 => s.level *= s.grow,
        3 => {}
        _ => s.level += s.inc,
    }
    s.left = s.left.saturating_sub(1);
    if s.left == 0 {
        s.level = s.target;
        s.seg += 1;
        if b.release != NO_RELEASE && s.seg == b.release {
            s.holding = true;
        } else {
            brk_segment(s, b, st, ctx, sr);
        }
    }
    s.level
}

/// Whether an envelope still shapes a sound: not idle, and not settled at
/// a sustain of nothing (`env(perc)` with the key held).
fn sounding(e: &Env) -> bool {
    match e.stage {
        Stage::Idle => false,
        Stage::Sustain => e.level() > 1e-4,
        _ => true,
    }
}

/// Open or close `env` with the gate, as the other voices do.
fn gate_env(env: &mut Env, t: &EnvTimes, retrigger: bool, gate: bool) {
    if retrigger || (gate && !env.gated()) {
        env.gate_on(t);
    } else if !gate && env.gated() {
        env.gate_off(t);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mono::model::Hp;

    /// The program and knobs of a SynthDef of `body`, `freq` its argument.
    fn patch(body: &str) -> sc::Patch {
        let text = format!("SynthDef(\\t, {{ |freq = 440, gate = 1| {body} }}).add;");
        sc::compile(&text).unwrap_or_else(|e| panic!("{text}: {e:?}"))
    }

    #[test]
    fn fast_math_is_close() {
        for x in [0.01_f32, 0.5, 1.0, 3.7, 440.0, 20_000.0] {
            assert!((fast_log2(x) - x.log2()).abs() < 1e-5, "log2 {x}");
        }
        for x in [-10.0_f32, -1.5, 0.0, 0.3, 1.0, 7.9] {
            let want = x.exp2();
            assert!((fast_exp2(x) - want).abs() / want < 2e-5, "exp2 {x}");
        }
    }

    /// `range` reads an envelope or the gate from 0, as SuperCollider's
    /// does, and an oscillator from −1.
    #[test]
    fn range_reads_a_unipolar_source_from_0() {
        let uni = |body: &str| {
            let p = patch(body).program;
            p.nodes
                .iter()
                .take(usize::from(p.len))
                .find_map(|n| match n {
                    Ugen::Range { uni, .. } => Some(*uni),
                    _ => None,
                })
                .unwrap_or_else(|| panic!("{body}"))
        };
        assert!(uni(
            "SinOsc.ar(EnvGen.kr(Env.perc(0.01, 0.3)).range(50, 400))"
        ));
        assert!(!uni("SinOsc.ar(Saw.ar(freq).range(50, 400))"));
    }

    /// #307, #316, #321: a voicing is a synth's lowercase name, `revN` added
    /// for another revision; each word names a filter of its class, an
    /// unknown one is refused with exactly the class's words.
    #[test]
    fn voicing_words_name_the_synths() {
        let refused = |body: &str| {
            let text = format!("SynthDef(\\t, {{ |freq = 440| {body} }}).add;");
            sc::compile(&text).expect_err(body).msg
        };
        for (class, ugen, opening) in [
            (Class::Ladder, "MoogFF", "a MoogFF voicing is"),
            (Class::Lp12, "RLPF", "a filter voicing is"),
            (Class::Hp, "HPF", "an HPF voicing is"),
        ] {
            let words: Vec<String> = VOICINGS
                .iter()
                .filter(|(_, k, ..)| *k == class)
                .map(|(w, ..)| format!("\\{w}"))
                .collect();
            let (last, rest) = words.split_last().expect("a class has words");
            let listed = class.words();
            assert_eq!(listed, format!("{opening} {} or {last}", rest.join(" ")));
            assert_eq!(
                refused(&format!("{ugen}.ar(Saw.ar(freq), 800, voicing: \\nope)")),
                listed
            );
            assert_eq!(
                refused(&format!("{ugen}.ar(Saw.ar(freq), 800, voicing: 3)")),
                listed
            );
        }
        for (word, class, m, setting) in VOICINGS {
            let name = Model::ALL
                .iter()
                .find(|(n, _)| *n == m)
                .map(|(_, name)| name.to_ascii_lowercase())
                .expect(word);
            let rev = format!("{name}rev{}", setting.rev);
            assert!(word == name || word == rev, "{word}");
            let f = m.low_pass(setting);
            match class {
                Class::Ladder => assert!(matches!(f, Filter::Ladder(_)), "{word}"),
                Class::Lp12 => assert!(matches!(f, Filter::Svf(_)), "{word}"),
                Class::Hp => assert_ne!(m.hp(), Hp::None, "{word}"),
            }
        }
    }

    /// #321: every fixed synth's filters have a word: its low-pass, each
    /// setting of its switches and its high-pass. A model added without one
    /// fails here.
    #[test]
    fn every_fixed_filter_has_a_word() {
        let filterless = [
            Model::Dx7,
            Model::Tr808,
            Model::Tr909,
            Model::Sampler,
            Model::GeneralMidi,
            Model::PadSampler,
            Model::Modular,
            // The SID's filter is its own, reached by `SidFilter` (#112).
            Model::Sid,
            Model::Nes,
            // The VL-1's RC filter is fixed (#723).
            Model::VlTone,
        ];
        let named = |class: Class, f: Filter| {
            VOICINGS
                .iter()
                .any(|(_, k, m, s)| *k == class && m.low_pass(*s) == f)
        };
        for (m, name) in Model::ALL {
            if filterless.contains(&m) {
                continue;
            }
            for s in std::iter::once(Setting::OWN).chain(Setting::SWITCHED) {
                let f = m.low_pass(s);
                let class = match f {
                    Filter::Ladder(_) => Class::Ladder,
                    Filter::Svf(_) => Class::Lp12,
                };
                assert!(named(class, f), "{name} at {s:?}");
            }
            if m.hp() != Hp::None {
                let has = VOICINGS
                    .iter()
                    .any(|(_, k, h, _)| *k == Class::Hp && *h == m);
                assert!(has, "{name} high-pass");
            }
        }
    }

    /// A SynthDef rendered node by node with `MonoCtx` at 48 kHz, its knobs
    /// at their numbers.
    struct Bench {
        params: crate::mono::MonoParams,
        sine: Vec<f32>,
        blep: crate::mono::osc::Blep,
        ladder: crate::mono::ladder::LadderTables,
        pitch: crate::mono::voice::PitchTable,
        tables: &'static crate::table::Tables,
    }

    impl Bench {
        fn new() -> Bench {
            Bench {
                params: crate::mono::MonoParams::new(48_000.0),
                sine: crate::voice::sine_table(),
                blep: crate::mono::osc::Blep::new(),
                ladder: crate::mono::ladder::LadderTables::new(48_000.0),
                pitch: crate::mono::voice::PitchTable::new(48_000.0),
                tables: crate::table::Tables::shared(48_000.0),
            }
        }

        /// Each sample's value of the first oscillator (the filter's input)
        /// and of the last node, with the note held at 110 Hz.
        fn nodes(&mut self, body: &str, n: usize) -> Vec<(f32, f32)> {
            self.play(body, n, |_| 110.0)
        }

        /// As `nodes`, the note's pitch `hz(i)` at sample `i`: a new pitch is
        /// a new key pressed legato on the same voice.
        fn play(&mut self, body: &str, n: usize, hz: impl Fn(usize) -> f32) -> Vec<(f32, f32)> {
            let patch = patch(body);
            for k in &patch.knobs {
                if let Some(c) = self.params.ctl.get_mut(k.ctl) {
                    *c = k.default;
                }
            }
            let ctx = MonoCtx {
                params: &self.params,
                sine: &self.sine,
                blep: &self.blep,
                ladder: &self.ladder,
                pitch: &self.pitch,
                shared: None,
                tables: self.tables.into(),
            };
            let p = patch.program;
            let input = p
                .nodes
                .iter()
                .position(|n| matches!(n, Ugen::Osc { .. } | Ugen::Sin { .. }))
                .expect("an oscillator");
            let mut v = GraphVoice::new(1);
            v.press(45, 1.0, &p, 48_000.0, 0);
            let mut st = VoiceState::for_program(&p);
            st.prog = p;
            let len = usize::from(p.len);
            let envs = [[0.0; SUB]; MAX_ENVS];
            (0..n)
                .map(|t| {
                    let f = hz(t);
                    if t > 0 && f != hz(t - 1) {
                        v.press(57, 1.0, &p, 48_000.0, 0);
                    }
                    for i in 0..len {
                        v.eval_row(&mut st, i, 0, 1, f, 1.0 / 48_000.0, true, &ctx, &envs);
                    }
                    (st.vals[input * SUB], st.vals[(len - 1) * SUB])
                })
                .collect()
        }
    }

    /// #307, #316, #321: a voiced filter is the fixed synth's filter: the
    /// same samples out for the same samples in, for every word. Without a
    /// voicing `MoogFF` is the Moog's ladder at unity drive, per-stage
    /// saturation and all (#306).
    #[test]
    fn a_voiced_filter_renders_as_the_synths() {
        let mut b = Bench::new();
        let note = 69.0 + 12.0 * fast_log2(800.0 / 440.0);
        for (word, class, m, setting) in VOICINGS {
            let body = match class {
                Class::Ladder => {
                    format!("MoogFF.ar(Saw.ar(freq), 800, 3, voicing: \\{word}, drive: 0.5)")
                }
                Class::Lp12 => format!("RLPF.ar(Saw.ar(freq), 800, 0.1, voicing: \\{word})"),
                Class::Hp => format!("HPF.ar(Saw.ar(freq), 800, voicing: \\{word})"),
            };
            let (mut l, mut f, mut p) = (Ladder::new(), Svf::new(), OnePole::default());
            for (i, (x, y)) in b.nodes(&body, 4_800).into_iter().enumerate() {
                let want = match (class, m.low_pass(setting), m.hp()) {
                    (Class::Ladder, Filter::Ladder(v), _) => {
                        // MoogFF's gain 3 is three quarters of the knob (#342).
                        l.voiced(&b.ladder, &v, x, note, 0.75 * MAX_K, 4.5)
                    }
                    (Class::Lp12, Filter::Svf(v), _) => {
                        f.process(&b.ladder, &v, x, note, 1.0 - 0.1).lp
                    }
                    (Class::Hp, _, Hp::OnePole) => p.process(&b.ladder, x, note),
                    (Class::Hp, Filter::Svf(v), Hp::Svf) => {
                        f.process(&b.ladder, &v, x, note, 0.0).hp
                    }
                    other => panic!("{word}: {other:?}"),
                };
                assert_eq!(y, want, "{word} at {i}");
            }
        }
        let mut l = Ladder::new();
        for (x, y) in b.nodes("MoogFF.ar(Saw.ar(freq), 800, 3)", 4_800) {
            assert_eq!(y, l.voiced(&b.ladder, &MOOG, x, note, 0.75 * MAX_K, 1.0));
        }
        // RHPF takes the 12 dB filter's high output.
        for (word, class, m, setting) in VOICINGS {
            let Filter::Svf(v) = m.low_pass(setting) else {
                continue;
            };
            if class != Class::Lp12 {
                continue;
            }
            let body = format!("RHPF.ar(Saw.ar(freq), 800, 0.1, voicing: \\{word})");
            let mut f = Svf::new();
            for (x, y) in b.nodes(&body, 4_800) {
                assert_eq!(y, f.process(&b.ladder, &v, x, note, 1.0 - 0.1).hp, "{word}");
            }
        }
    }

    /// The samples where `y` changes, each checked to take `x` there.
    fn changes(xy: &[(f32, f32)]) -> Vec<usize> {
        let mut at = Vec::new();
        for (i, w) in xy.windows(2).enumerate() {
            let ((_, a), (x, b)) = (w[0], w[1]);
            if a != b {
                assert_eq!(b, x, "takes its input at {}", i + 1);
                at.push(i + 1);
            }
        }
        at
    }

    /// #471: a `Latch` holds its input from one rising edge of its trigger
    /// to the next; a high trigger held is not another edge.
    #[test]
    fn a_latch_holds_between_rising_edges() {
        let mut b = Bench::new();
        let xy = b.nodes("Latch.ar(SinOsc.ar(freq), LFPulse.kr(100))", 4_800);
        assert_eq!(xy[0].1, xy[0].0, "the trigger starts high");
        let at = changes(&xy);
        assert_eq!(at.len(), 10, "{at:?}");
        assert!(at.windows(2).all(|w| w[1] - w[0] >= 479), "{at:?}");
        let held = b.nodes("Latch.ar(SinOsc.ar(freq), 1)", 480);
        assert!(held.iter().all(|(_, y)| *y == held[0].1));
    }

    /// #471: a `Decimator` at a quarter of the rate takes every fourth sample,
    /// and at 1 bit has two levels, −1 and 1.
    #[test]
    fn a_decimator_holds_and_crushes() {
        let mut b = Bench::new();
        let xy = b.nodes("Decimator.ar(SinOsc.ar(freq), 12000)", 4_800);
        assert_eq!(xy[0].1, xy[0].0);
        let at = changes(&xy);
        assert!(at.len() > 1000 && at.iter().all(|i| i % 4 == 0), "{at:?}");
        let crushed = b.nodes("Decimator.ar(SinOsc.ar(freq), 48000, 1)", 4_800);
        assert!(crushed.iter().all(|(_, y)| y.abs() == 1.0));
        assert!(crushed.iter().any(|(_, y)| *y < 0.0) && crushed.iter().any(|(_, y)| *y > 0.0));
        let four = b.nodes("Decimator.ar(SinOsc.ar(freq), 48000, 2)", 4_800);
        let mut levels: Vec<f32> = four.iter().map(|(_, y)| *y).collect();
        levels.sort_by(f32::total_cmp);
        levels.dedup();
        assert_eq!(levels.len(), 4, "{levels:?}");
    }

    /// #471: `round` on a signal steps it; on a number it still folds, as
    /// SuperCollider's, halves up.
    #[test]
    fn round_steps_a_signal_and_folds_a_number() {
        let mut b = Bench::new();
        for (x, y) in b.nodes("SinOsc.ar(freq).round(0.5)", 4_800) {
            assert!((y * 2.0).fract() == 0.0 && (y - x).abs() <= 0.25, "{x} {y}");
        }
        let p = patch("SinOsc.ar(2.3.round(0.5) * 100 + (-0.5).round)");
        assert!(
            p.program
                .nodes
                .iter()
                .all(|n| !matches!(n, Ugen::Bin(Op::Round, ..)))
        );
        assert!(p.program.nodes.contains(&Ugen::Num(250.0)));
        let ones = b.nodes("SinOsc.ar(freq) * 3.round", 480);
        assert!(ones.iter().any(|(_, y)| y.abs() > 2.0));
    }

    /// #472: `LFNoise0` steps to a new value in −1..1 `freq` times a second;
    /// `LFNoise1` runs in straight lines between such points.
    #[test]
    fn lfnoise_steps_and_wanders() {
        let mut b = Bench::new();
        let y: Vec<f32> = b
            .nodes("LFNoise0.kr(8) + (SinOsc.ar(freq) * 0)", 24_000)
            .into_iter()
            .map(|(_, y)| y)
            .collect();
        assert!(y.iter().all(|v| (-1.0..=1.0).contains(v)));
        let at: Vec<usize> = (1..y.len()).filter(|&i| y[i] != y[i - 1]).collect();
        assert_eq!(at.len(), 3, "eight a second: {at:?}");
        assert!(
            at.iter()
                .zip([6000, 12000, 18000])
                .all(|(a, b)| a.abs_diff(b) <= 1),
            "{at:?}"
        );
        let y: Vec<f32> = b
            .nodes("LFNoise1.kr(8) + (SinOsc.ar(freq) * 0)", 24_000)
            .into_iter()
            .map(|(_, y)| y)
            .collect();
        assert!(y.iter().all(|v| (-1.0..=1.0).contains(v)));
        assert!(y.windows(2).all(|w| (w[1] - w[0]).abs() < 1e-3), "no steps");
        let bends = y
            .windows(3)
            .filter(|w| (w[2] - 2.0 * w[1] + w[0]).abs() > 1e-5)
            .count();
        assert!(bends <= 8, "straight lines between corners: {bends}");
    }

    /// #472: `lag` takes a step to its new value smoothly, within a
    /// thousandth by its time, from its first value; `lag(0)` passes.
    /// #323: `\freq.kr(440, lag)` glides from one legato note to the next.
    #[test]
    fn a_control_lag_glides_between_legato_notes() {
        let mut b = Bench::new();
        let hz = |t: usize| if t < 2_400 { 110.0 } else { 220.0 };
        let y: Vec<f32> = b
            .play("\\freq.kr(440, 0.05) + (SinOsc.ar(freq) * 0)", 7_200, hz)
            .into_iter()
            .map(|(_, y)| y)
            .collect();
        assert_eq!(y[2_399], 110.0, "settled on the first note");
        assert!(y[2_400] < 112.0, "no jump at the second: {}", y[2_400]);
        assert!(
            y[2_400 + 600] > 150.0 && y[2_400 + 600] < 219.0,
            "on its way: {}",
            y[3_000]
        );
        assert!(
            (y[2_400 + 2_400] - 220.0).abs() < 0.3,
            "there in 50 ms: {}",
            y[4_800]
        );
        let plain = b.play("\\freq.kr(440) + (SinOsc.ar(freq) * 0)", 4_800, hz);
        assert_eq!(plain[2_400].1, 220.0, "without a lag it jumps");
    }

    /// #323: `LeakDC` takes an offset away and keeps the wave.
    #[test]
    fn leak_dc_blocks_an_offset() {
        let mut b = Bench::new();
        let y: Vec<f32> = b
            .nodes("LeakDC.ar(SinOsc.ar(freq) + 0.5)", 48_000)
            .into_iter()
            .map(|(_, y)| y)
            .collect();
        let tail = &y[24_000..];
        let mean = tail.iter().sum::<f32>() / tail.len() as f32;
        let peak = tail.iter().fold(0.0_f32, |m, v| m.max(v.abs()));
        assert!(mean.abs() < 0.01, "no offset left: {mean}");
        assert!(peak > 0.9 && peak < 1.1, "the wave kept: {peak}");
    }

    /// #323: signal math as on numbers: `**` and `sqrt` keep the sign,
    /// `abs`, `squared`, `cubed`, `min`, `max` and `clip`.
    #[test]
    fn signal_math_works_as_on_numbers() {
        let mut b = Bench::new();
        let check = |b: &mut Bench, body: &str, f: fn(f32) -> f32| {
            for (x, y) in b.nodes(body, 960) {
                assert!(
                    (y - f(x)).abs() < 1e-5,
                    "{body}: {x} gives {y}, not {}",
                    f(x)
                );
            }
        };
        check(&mut b, "SinOsc.ar(freq) ** 2", |x| {
            x.abs().powi(2).copysign(x)
        });
        check(&mut b, "SinOsc.ar(freq).pow(3)", |x| {
            x.abs().powi(3).copysign(x)
        });
        check(&mut b, "SinOsc.ar(freq).sqrt", |x| {
            x.abs().sqrt().copysign(x)
        });
        check(&mut b, "SinOsc.ar(freq).abs", f32::abs);
        check(&mut b, "SinOsc.ar(freq).squared", |x| x * x);
        check(&mut b, "SinOsc.ar(freq).cubed", |x| x * x * x);
        check(&mut b, "SinOsc.ar(freq).min(0.2)", |x| x.min(0.2));
        check(&mut b, "SinOsc.ar(freq).max(-0.2)", |x| x.max(-0.2));
        check(&mut b, "SinOsc.ar(freq).clip(-0.5, 0.25)", |x| {
            x.clamp(-0.5, 0.25)
        });
        // A number still folds, and a fractional power of a negative stays finite.
        let p = patch("SinOsc.ar(freq * 0.5.clip(0, 0.25) * 2.max(3) * (2 ** 2))");
        assert!(p.program.nodes.contains(&Ugen::Num(3.0)));
        for (_, y) in b.nodes("SinOsc.ar(freq) ** 0.5", 960) {
            assert!(y.is_finite());
        }
    }

    /// #731: the conversions that worked on numbers work on a signal, as
    /// SuperDirt's SynthDefs use them (`freq.cpsmidi`).
    #[test]
    fn number_conversions_work_on_a_signal() {
        let mut b = Bench::new();
        let check = |b: &mut Bench, body: &str, f: &dyn Fn(f32) -> f32| {
            for (x, y) in b.nodes(body, 960) {
                let want = f(x);
                assert!(
                    (y - want).abs() <= 1e-4 * want.abs().max(1.0),
                    "{body}: {x} gives {y}, not {want}"
                );
            }
        };
        // x from 100 to 900: Hz, ratios and amplitudes all positive.
        let hz = |x: f32| x * 400.0 + 500.0;
        check(&mut b, "(SinOsc.ar(freq) * 400 + 500).cpsmidi", &|x| {
            69.0 + 12.0 * (hz(x) / 440.0).log2()
        });
        check(&mut b, "(SinOsc.ar(freq) * 400 + 500).ratiomidi", &|x| {
            12.0 * hz(x).log2()
        });
        check(&mut b, "(SinOsc.ar(freq) * 400 + 500).ampdb", &|x| {
            20.0 * hz(x).log10()
        });
        check(&mut b, "(SinOsc.ar(freq) * 20).dbamp", &|x| 10f32.powf(x));
        check(&mut b, "(SinOsc.ar(freq) * 400 + 500).reciprocal", &|x| {
            1.0 / hz(x)
        });
        check(&mut b, "(SinOsc.ar(freq) * 3).floor", &|x| {
            (x * 3.0).floor()
        });
        check(&mut b, "(SinOsc.ar(freq) * 3).ceil", &|x| (x * 3.0).ceil());
        // Each comes back through its inverse.
        let same = |x: f32| hz(x);
        check(
            &mut b,
            "(SinOsc.ar(freq) * 400 + 500).cpsmidi.midicps",
            &same,
        );
        check(
            &mut b,
            "(SinOsc.ar(freq) * 400 + 500).ratiomidi.midiratio",
            &same,
        );
        check(&mut b, "(SinOsc.ar(freq) * 400 + 500).ampdb.dbamp", &same);
        // A logarithm of 0 or below stays finite.
        for body in [
            "SinOsc.ar(freq).cpsmidi",
            "(SinOsc.ar(freq) - 1).ampdb",
            "SinOsc.ar(freq).ratiomidi",
        ] {
            for (_, y) in b.nodes(body, 960) {
                assert!(y.is_finite(), "{body}: {y}");
            }
        }
    }

    /// #323: a delay longer than one line spans several, up to the voice's
    /// 32, and comes out its time late.
    #[test]
    fn a_long_delay_spans_lines_and_is_on_time() {
        let mut b = Bench::new();
        let xy = b.nodes("DelayN.ar(SinOsc.ar(freq), 0.4, 0.3)", 24_000);
        let late = 14_400;
        assert!(xy[..late].iter().all(|(_, y)| *y == 0.0), "silent first");
        for i in late..xy.len() {
            assert!((xy[i].1 - xy[i - late].0).abs() < 1e-4, "at {i}");
        }
        let p = patch(
            "DelayN.ar(SinOsc.ar(freq), 0.4, 0.3) + CombL.ar(SinOsc.ar(freq), 0.01, 0.01, 1)",
        );
        let spans: Vec<(u8, u8)> = p
            .program
            .nodes
            .iter()
            .filter_map(|n| match n {
                Ugen::Delay { slot, lines, .. } => Some((*slot, *lines)),
                _ => None,
            })
            .collect();
        assert_eq!(spans, vec![(0, 19), (19, 1)], "one after another");
    }

    #[test]
    fn lag_smooths_a_step() {
        let mut b = Bench::new();
        let y: Vec<f32> = b
            .nodes("LFPulse.kr(10).lag(0.01) + (SinOsc.ar(freq) * 0)", 4_800)
            .into_iter()
            .map(|(_, y)| y)
            .collect();
        assert_eq!(y[0], 1.0, "starts where its input does");
        assert!(y[2400] > 0.9, "no jump at the step: {}", y[2400]);
        assert!(
            y[2400 + 480] < 0.0011,
            "settled in 10 ms: {}",
            y[2400 + 480]
        );
        assert!(y[2400 + 240] > 0.01, "not at once: {}", y[2400 + 240]);
        for (x, y) in b.nodes("SinOsc.ar(freq).lag(0)", 480) {
            assert_eq!(x, y);
        }
        let p = patch("SinOsc.ar(freq * 3.lag(0.2))");
        assert!(
            p.program
                .nodes
                .iter()
                .all(|n| !matches!(n, Ugen::Lag { .. }))
        );
    }

    /// #471, #472: a voice holds at most 64 latches, decimators, noises and lags.
    #[test]
    fn holds_are_limited() {
        let text = |n: usize| {
            format!(
                "SynthDef(\\t, {{ |freq = 440| var s = 0; {n}.do({{ s = s + Latch.ar(WhiteNoise.ar, 1) }}); s }}).add;"
            )
        };
        assert!(sc::compile(&text(64)).is_ok());
        assert_eq!(
            sc::compile(&text(65)).expect_err("65").msg,
            "a voice has at most 64 latches, decimators, noises and lags"
        );
    }

    /// A `MoogFF`'s drive pushes the signal into the ladder's knee.
    #[test]
    fn drive_shapes_the_sound() {
        let mut b = Bench::new();
        let mut rms = |body: &str| {
            let y: Vec<f32> = b.nodes(body, 24_000).into_iter().map(|(_, y)| y).collect();
            assert!(y.iter().all(|s| s.is_finite() && s.abs() <= 2.0), "{body}");
            let tail = &y[4_800..];
            (tail.iter().map(|s| s * s).sum::<f32>() / tail.len() as f32).sqrt()
        };
        let soft = rms("MoogFF.ar(SinOsc.ar(freq) * 0.1, 5000, 0, voicing: \\minimoog, drive: 0)");
        let hot = rms("MoogFF.ar(SinOsc.ar(freq) * 0.1, 5000, 0, voicing: \\minimoog, drive: 1)");
        assert!(
            hot > 4.0 * soft,
            "drive raises the level into the knee: {soft} -> {hot}"
        );
    }

    #[test]
    fn the_default_program_is_a_saw() {
        let p = Program::default();
        assert_eq!(p.len, 2);
        assert!(matches!(
            p.node(1),
            Some(Ugen::Osc {
                wave: Waveform::Saw,
                freq: 0,
                ..
            })
        ));
        assert_eq!(p.node(0), Some(Ugen::Freq));
    }

    /// #318: what is steady over a block is evaluated once a block, so a
    /// voice renders the same samples in one-frame blocks as in 128-frame ones.
    #[test]
    fn steady_nodes_once_a_block_render_the_same() {
        let mut b = Bench::new();
        for text in [
            sc::hoover::HOOVER,
            sc::hoover::MONO_HOOVER,
            KITCHEN,
            // #323's DC blocker, long delay and signal math, and its
            // control lag.
            "SynthDef(\\m, { |freq = 220| var x = LeakDC.ar(Saw.ar(\\freq.kr(220, 0.05)) + 0.3); (DelayN.ar(x, 0.4, 0.3) + (x.abs ** 1.5).min(0.6).max(-0.6) + x.sqrt.squared.cubed * 0.1) * 0.3 }).add;",
            // #472's noises and lag, which hold state across a row (#476).
            "SynthDef(\\n, { |freq = 220| RLPF.ar(Saw.ar(freq * (1 + (LFNoise1.kr(7) * 0.02))), LFNoise0.kr(5).range(400, 3000).lag(0.05), 0.3) * 0.3 }).add;",
        ] {
            let patch = sc::compile(text).expect("builds");
            for k in &patch.knobs {
                if let Some(c) = b.params.ctl.get_mut(k.ctl) {
                    *c = k.default;
                }
            }
            let p = patch.program;
            b.params.graph = p;
            let ctx = MonoCtx {
                params: &b.params,
                sine: &b.sine,
                blep: &b.blep,
                ladder: &b.ladder,
                pitch: &b.pitch,
                shared: None,
                tables: b.tables.into(),
            };
            let render = |block: usize| {
                let mut v = GraphVoice::new(7);
                let mut st = VoiceState::for_program(&p);
                v.press(45, 0.8, &p, 48_000.0, 0);
                let (mut l, mut r) = (vec![0.0_f32; 9_600], vec![0.0_f32; 9_600]);
                for (l, r) in l.chunks_mut(block).zip(r.chunks_mut(block)) {
                    v.render(&ctx, &mut st, l, Some(r));
                }
                (l, r)
            };
            let (one, block) = (render(1), render(128));
            assert!(one.0.iter().any(|x| x.abs() > 1e-3), "it sounds");
            assert_eq!(one, block);
        }
    }

    /// #547's recursive modulator: `f` composed with itself `2^depth` times
    /// drives a ring-modulated pair of saws through four band-passes.
    fn composed(depth: usize) -> String {
        format!(
            r"(
  var f, g;
  f = {{ | saw |
    var freq, u, amp, rate;
    rate = ExpRand(0.1, 2);
    freq = if (0.6.coin) {{
      LFNoise1.kr(rate.dup).exprange(0.01, 10)
    }} {{
      LFNoise1.kr(rate.dup).exprange(10, 50)
    }};
    u = LFSaw.kr(LinExp.kr(saw, -1, 1, freq, freq * LFNoise1.kr(rate.dup).exprange(2, 10)));
    u = if (0.5.coin) {{
      u * [1 - saw, saw.reverse].choose
    }} {{
      u * LFSaw.kr(freq * 0.1, 0, 0.1, 1)
    }};
    u.clip2(1.0)
  }};
  g = {{ | func, n = 5 |
    n.do {{ func = func <> func }};
    func
  }};
  {{
    var freq;
    freq = g.(f, {depth}).value(LFSaw.kr(0.2 * [1, 1.1])).exprange(6, 11000);
    BPF.ar(Saw.ar(freq).product, [70, 800, 9000, 5242], 0.2).sum.dup * 0.3
  }}.play
)"
        )
    }

    /// #547: the recursive modulator plays as pasted (depth 4, sixteen
    /// copies of `f`), finite and bounded; at depth 5 it is past the
    /// voice's noises and says so.
    #[test]
    fn the_composed_modulator_plays() {
        let b = Bench::new();
        let patch = sc::compile(&composed(4)).unwrap_or_else(|e| panic!("{e:?}"));
        let mut params = crate::mono::MonoParams::new(48_000.0);
        for k in &patch.knobs {
            if let Some(c) = params.ctl.get_mut(k.ctl) {
                *c = k.default;
            }
        }
        let p = patch.program;
        params.graph = p;
        let ctx = MonoCtx {
            params: &params,
            sine: &b.sine,
            blep: &b.blep,
            ladder: &b.ladder,
            pitch: &b.pitch,
            shared: None,
            tables: b.tables.into(),
        };
        let mut v = GraphVoice::new(7);
        let mut st = VoiceState::for_program(&p);
        v.press(45, 0.8, &p, 48_000.0, 0);
        let (mut l, mut r) = (vec![0.0_f32; 48_000], vec![0.0_f32; 48_000]);
        for (l, r) in l.chunks_mut(128).zip(r.chunks_mut(128)) {
            v.render(&ctx, &mut st, l, Some(r));
        }
        assert!(l.iter().chain(&r).all(|x| x.is_finite() && x.abs() < 4.0));
        assert!(l.iter().any(|x| x.abs() > 1e-3), "it sounds");
        let e = sc::compile(&composed(5)).expect_err("too big");
        assert!(e.msg.starts_with("a voice has at most"), "{}", e.msg);
    }

    /// #547: `BPF` passes its centre and takes away what is far from it; at
    /// a low level, under the state's saturation.
    #[test]
    fn a_band_pass_passes_its_centre() {
        let mut b = Bench::new();
        let rms = |hz: f32, b: &mut Bench| {
            let out = b.nodes(
                &format!("BPF.ar(SinOsc.ar({hz}, 0, 0.05), 1000, 0.2)"),
                24_000,
            );
            let tail = &out[12_000..];
            (tail.iter().map(|(_, y)| y * y).sum::<f32>() / tail.len() as f32).sqrt()
        };
        let centre = rms(1000.0, &mut b);
        let level = 0.05 * 0.5_f32.sqrt();
        assert!((0.6..1.1).contains(&(centre / level)), "centre {centre}");
        for far in [100.0, 10_000.0] {
            let off = rms(far, &mut b);
            assert!(off < centre * 0.1, "{far} Hz: {off} against {centre}");
        }
    }

    /// Every unit but `Noise` in one voice (#476): its render is held to
    /// the per-sample interpreter's, bit for bit.
    const KITCHEN: &str = r"SynthDef(\kitchen, { |freq = 220, gate = 1, amp = 0.3, cut = 1200, modwheel = 0|
    var env = EnvGen.kr(Env.adsr(0.01, 0.2, 0.6, 0.3), gate);
    var bend = Env([0, 3, 0], [0.05, 0.3], [\lin, -4]).kr.midiratio;
    var lfo = LFSaw.kr(3).range(0.2, 0.8);
    var a = Mix([Saw.ar(freq * bend * ExpRand(0.99, 1.01)), Pulse.ar(freq * 1.01, lfo), LFTri.ar(freq * 0.5)]);
    var b = PMOsc.ar(freq, freq * 2, SinOsc.kr(0.5).range(0, 3)) * Rand(0.2, 0.4);
    var f = MoogFF.ar(a, cut * (1 + modwheel) * env.range(0.5, 2), 2.5) + RLPF.ar(b, cut, 0.3) + HPF.ar(a, 300) + HPF.ar(b, 500, voicing: \odyssey);
    var d = CombL.ar(f, 0.02, 0.013, 0.4) + DelayN.ar(f.neg, 0.01, 0.004);
    var g = Latch.ar(d, LFPulse.kr(40)) * 0.3 + Decimator.ar(d.softclip, 8000, 6) * 0.3 + d.distort.round(0.01);
    var s = Pan2.ar(Select.kr(LFPulse.kr(30), [g, g.neg * 0.5]).tanh * env * amp, SinOsc.kr(0.2));
    FreeVerb2.ar(s[0], s[1], 0.3, 0.7, 0.4)
}).add;";

    /// Each sample's bits of `text` rendered in 128-frame blocks, folded (FNV-1a).
    fn fingerprint(b: &mut Bench, text: &str) -> u64 {
        let patch = sc::compile(text).unwrap_or_else(|e| panic!("{e:?}"));
        for k in &patch.knobs {
            if let Some(c) = b.params.ctl.get_mut(k.ctl) {
                *c = k.default;
            }
        }
        let p = patch.program;
        b.params.graph = p;
        let ctx = MonoCtx {
            params: &b.params,
            sine: &b.sine,
            blep: &b.blep,
            ladder: &b.ladder,
            pitch: &b.pitch,
            shared: None,
            tables: b.tables.into(),
        };
        let mut v = GraphVoice::new(7);
        let mut st = VoiceState::for_program(&p);
        v.press(45, 0.8, &p, 48_000.0, 0);
        let mut h = 0xcbf2_9ce4_8422_2325_u64;
        let mut loud = 0.0_f32;
        for n in 0..150 {
            if n == 100 {
                v.release_all();
            }
            let (mut l, mut r) = ([0.0_f32; 128], [0.0_f32; 128]);
            v.render(&ctx, &mut st, &mut l, Some(&mut r));
            for x in l.iter().chain(&r) {
                loud = loud.max(x.abs());
                h = (h ^ u64::from(x.to_bits())).wrapping_mul(0x100_0000_01b3);
            }
        }
        assert!(loud > 1e-3, "it sounds");
        h
    }

    /// `text` played at `note` for `n` samples through `render`, its knobs at
    /// their numbers, reading `user`'s tables.
    fn hear(
        b: &mut Bench,
        text: &str,
        user: &crate::table::UserTables,
        note: u8,
        n: usize,
    ) -> Vec<f32> {
        let patch = sc::compile(text).unwrap_or_else(|e| panic!("{e:?}"));
        for k in &patch.knobs {
            if let Some(c) = b.params.ctl.get_mut(k.ctl) {
                *c = k.default;
            }
        }
        let p = patch.program;
        b.params.graph = p;
        let ctx = MonoCtx {
            params: &b.params,
            sine: &b.sine,
            blep: &b.blep,
            ladder: &b.ladder,
            pitch: &b.pitch,
            shared: None,
            tables: crate::table::TableSet {
                builtin: b.tables,
                user,
            },
        };
        let mut v = GraphVoice::new(7);
        let mut st = VoiceState::for_program(&p);
        v.press(note, 1.0, &p, 48_000.0, 0);
        let mut out = vec![0.0_f32; n];
        for block in out.chunks_mut(128) {
            v.render(&ctx, &mut st, block, None);
        }
        out
    }

    /// The level of `hz` in `x` at 48 kHz (a single DFT bin).
    fn level(x: &[f32], hz: f64) -> f64 {
        let w = std::f64::consts::TAU * hz / 48_000.0;
        let (mut re, mut im) = (0.0, 0.0);
        for (k, v) in x.iter().enumerate() {
            re += f64::from(*v) * (w * k as f64).cos();
            im -= f64::from(*v) * (w * k as f64).sin();
        }
        2.0 * re.hypot(im) / x.len() as f64
    }

    fn db(a: f64, b: f64) -> f64 {
        20.0 * (a / b).log10()
    }

    /// Spec 010 Req 11: a `Klang` holds its sines at their levels.
    #[test]
    fn klang_is_a_bank_of_sines() {
        let mut b = Bench::new();
        let text = "{ |amp = 1, gate = 1| Klang.ar(`[[220, 440, 660], [0.3, 0.2, 0.1], nil]) \
                    * amp * EnvGen.kr(Env.asr(0.001, 1, 0.1), gate) }";
        let x = hear(&mut b, text, &crate::table::NO_USER_TABLES, 45, 9_600);
        // A tenth of a second after the attack: whole cycles of each.
        let tail = &x[4_800..];
        for (hz, want) in [(220.0, 0.3), (440.0, 0.2), (660.0, 0.1)] {
            let got = level(tail, hz);
            assert!(db(got, want).abs() < 0.5, "{hz} Hz at {got}, not {want}");
        }
        assert!(level(tail, 330.0) < 0.003, "nothing between");
    }

    /// Spec 010 Req 11: a `DynKlank` struck by an `Impulse` at the note's
    /// start rings at its frequencies, falling 60 dB in its ring time.
    #[test]
    fn dynklank_rings() {
        let mut b = Bench::new();
        let text = "{ |freq, amp = 1, gate = 1| DynKlank.ar(`[[500, 1200], [1, 0.5], [0.5, 0.2]], \
                    Impulse.ar(0)) * amp * EnvGen.kr(Env.asr(0, 1, 0.1), gate) }";
        let x = hear(&mut b, text, &crate::table::NO_USER_TABLES, 45, 24_000);
        assert!(x.iter().all(|v| v.is_finite() && v.abs() < 2.0));
        let early = &x[..2_400];
        let late = &x[12_000..14_400];
        // Struck at its amplitude, a resonator's mean level over the first
        // 50 ms is that of a sine falling 60 dB in its ring time.
        let mean = |amp: f64, ring: f64| {
            let tau = ring / 1000.0_f64.ln();
            amp * tau / 0.05 * (1.0 - (-0.05 / tau).exp())
        };
        assert!(db(level(early, 500.0), mean(1.0, 0.5)).abs() < 0.5);
        assert!(db(level(early, 1_200.0), mean(0.5, 0.2)).abs() < 0.5);
        // 0.25 s on, a 0.5 s ring time is 30 dB down.
        let fell = db(level(late, 500.0), level(early, 500.0));
        assert!((fell + 30.0).abs() < 3.0, "fell {fell} dB");
        assert!(level(late, 1_200.0) < 0.001, "the short one has died");
        // Ringz is one resonator; an Impulse clicks once per cycle.
        let ring = hear(
            &mut b,
            "{ |amp = 1| Ringz.ar(Impulse.ar(100), 2000, 0.05) * amp }",
            &crate::table::NO_USER_TABLES,
            45,
            48_000,
        );
        assert!(level(&ring[24_000..], 2_000.0) > 0.05);
        let clicks = hear(
            &mut b,
            "{ |amp = 1, gate = 1| Impulse.ar(100) * amp * EnvGen.kr(Env.asr(0, 1, 0.1), gate) }",
            &crate::table::NO_USER_TABLES,
            45,
            48_000,
        );
        let n = clicks.iter().filter(|v| **v > 0.5).count();
        assert!((99..=101).contains(&n), "{n} clicks");
    }

    /// Spec 010 Req 11: `VOsc` crossfades across a user table's waves by its
    /// position's fraction; `Osc` reads the first; an empty slot is silent.
    #[test]
    fn vosc_crossfades_tables() {
        use crate::table::{UserTables, WAVE_LEN};
        let mut user = UserTables::empty();
        let sine = |h: f32| {
            (0..WAVE_LEN)
                .map(move |k| (std::f32::consts::TAU * h * k as f32 / WAVE_LEN as f32).sin())
        };
        let waves: Vec<f32> = sine(1.0).chain(sine(3.0)).collect();
        user.load_table(1, &waves).expect("a table");
        let mut b = Bench::new();
        let play = |b: &mut Bench, osc: &str| {
            let text = format!(
                "{{ |amp = 1, gate = 1| {osc} * amp * EnvGen.kr(Env.asr(0, 1, 0.1), gate) }}"
            );
            let x = hear(b, &text, &user, 45, 9_600);
            (level(&x[4_800..], 100.0), level(&x[4_800..], 300.0))
        };
        let (f, t) = play(&mut b, "VOsc.ar(1, 100)");
        assert!(f > 0.95 && t < 0.02, "the first wave: {f} {t}");
        let (f, t) = play(&mut b, "VOsc.ar(1.999, 100)");
        assert!(f < 0.02 && t > 0.95, "the last wave: {f} {t}");
        let (f, t) = play(&mut b, "VOsc.ar(1.5, 100)");
        assert!(
            (f - 0.5).abs() < 0.05 && (t - 0.5).abs() < 0.05,
            "halfway: {f} {t}"
        );
        let (f, t) = play(&mut b, "Osc.ar(1, 100)");
        assert!(f > 0.95 && t < 0.02, "Osc reads the first wave");
        for empty in ["VOsc.ar(0.5, 100)", "VOsc.ar(9, 100)"] {
            let (f, t) = play(&mut b, empty);
            assert!(f < 1e-6 && t < 1e-6, "{empty} is silent");
        }
        // The spec's patch: an analysed table through a Moog ladder, its
        // position and cutoff knobs, finite and bounded.
        let text = "{ |freq, amp = 1, gate = 1| MoogFF.ar(VOsc.ar(\\pos.kr(1.3), freq), \\cutoff.kr(2000)) \
                    * amp * EnvGen.kr(Env.asr(0.01, 1, 0.1), gate) }";
        let patch = sc::compile(text).expect("builds");
        let names: Vec<&str> = patch.knobs.iter().map(|k| k.name.as_str()).collect();
        assert!(
            names.contains(&"pos") && names.contains(&"cutoff"),
            "{names:?}"
        );
        let x = hear(&mut b, text, &user, 45, 9_600);
        assert!(x.iter().all(|v| v.is_finite() && v.abs() < 4.0));
        assert!(x.iter().any(|v| v.abs() > 0.05), "it sounds");
    }

    /// #476: the voice renders bit for bit what the per-sample interpreter
    /// of #318 rendered: the hoovers, and every unit but `Noise`.
    #[test]
    fn the_interpreter_renders_as_it_did() {
        let mut b = Bench::new();
        for (text, want) in [
            (sc::hoover::HOOVER, 0x772a_e6cb_e164_51d4_u64),
            (sc::hoover::MONO_HOOVER, 0xc387_7eee_9807_13a5),
            // Its sine and filter tables are built with the platform's
            // libm (`sin`, `tan`, `exp`), which differ in the last bit
            // between macOS and glibc: one print per platform, both taken
            // from the interpreter before #476.
            (
                KITCHEN,
                if cfg!(target_os = "linux") {
                    0x4c2d_d496_24b1_9622
                } else {
                    0xd095_f665_2ba0_135b
                },
            ),
        ] {
            assert_eq!(fingerprint(&mut b, text), want, "{}", &text[..20]);
        }
    }

    /// #318 spike: the interpreter's per-node overhead against the
    /// hoover's whole cost. `cargo test --release -p algo-dsp dispatch_share -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn dispatch_share() {
        use std::hint::black_box;
        use std::time::Instant;
        let mut b = Bench::new();
        // Through `render`, 128-frame blocks, as the engine plays it.
        let mut time = |p: &Program, n: usize| {
            b.params.graph = *p;
            let ctx = MonoCtx {
                params: &b.params,
                sine: &b.sine,
                blep: &b.blep,
                ladder: &b.ladder,
                pitch: &b.pitch,
                shared: None,
                tables: b.tables.into(),
            };
            let mut v = GraphVoice::new(1);
            let mut st = VoiceState::for_program(p);
            let mut out = [0.0_f32; 128];
            let mut best = f64::MAX;
            for _ in 0..5 {
                v.press(45, 1.0, p, 48_000.0, 0);
                let t = Instant::now();
                for _ in 0..n / 128 {
                    v.render(&ctx, &mut st, &mut out, None);
                }
                black_box(out[0]);
                best = best.min(t.elapsed().as_secs_f64());
            }
            best / n as f64
        };
        let n = 48_000;
        // `make bench`'s largest: eight oscillators, three ladders, a filter and a comb.
        let max = "SynthDef(\\big, { |freq = 440|
      var sig = Mix([Saw.ar(freq), Saw.ar(freq), Pulse.ar(freq), LFTri.ar(freq), Saw.ar(freq), Pulse.ar(freq), Saw.ar(freq), LFTri.ar(freq)]);
      CombN.ar(RLPF.ar(MoogFF.ar(MoogFF.ar(MoogFF.ar(sig, 3000), 2000), 1500), 1000), 0.01, 0.003, 0.5)
  }).add;";
        for (name, text) in [
            ("hoover", sc::hoover::HOOVER),
            ("mono hoover", sc::hoover::MONO_HOOVER),
            ("modular max", max),
        ] {
            let p = sc::compile(text).expect("builds").program;
            let len = usize::from(p.len);
            let mut kinds = std::collections::BTreeMap::new();
            for u in &p.nodes[..len] {
                let k = format!("{u:?}");
                let k = k.split([' ', '(', '{']).next().unwrap_or("").to_string();
                *kinds.entry(k).or_insert(0) += 1;
            }
            let t = time(&p, n);
            // The same number of nodes, each a trivial add: independent of
            // each other (dispatch throughput), and as one serial chain.
            let mut trivial = |chain: bool| {
                let mut q = Program::default();
                q.nodes[0] = Ugen::Freq;
                for (i, node) in q.nodes.iter_mut().enumerate().take(len).skip(1) {
                    let a = if chain { (i - 1) as u16 } else { 0 };
                    *node = Ugen::Bin(Op::Add, a, 0);
                }
                q.len = len as u16;
                q.counts = Counts::default();
                time(&q, n)
            };
            let free = trivial(false);
            let chain = trivial(true);
            // Its oscillators alone, each off `freq`: the unit work they do.
            let oscs = usize::from(p.counts.oscs);
            let mut o = Program::default();
            o.nodes[0] = Ugen::Freq;
            for k in 0..oscs {
                o.nodes[k + 1] = Ugen::Osc {
                    wave: Waveform::Saw,
                    freq: 0,
                    width: NONE,
                    slot: k as u8,
                };
            }
            o.len = (oscs + 1) as u16;
            o.counts = Counts {
                oscs: oscs as u8,
                ..Counts::default()
            };
            let to = time(&o, n);
            let ns = |x: f64| x * 1e9;
            println!(
                "{name}: {len} nodes {kinds:?}\n  voice {:.0} ns/sample = {:.2}% of a core at 48 kHz ({:.2} ns/node)\n  independent trivial nodes {:.2} ns/node: {:.0} ns, {:.0}% of the voice\n  chained trivial nodes {:.2} ns/node: {:.0} ns, {:.0}% of the voice\n  {oscs} saws alone {:.0} ns ({:.1} ns each), {:.0}% of the voice",
                ns(t),
                t * 48_000.0 * 100.0,
                ns(t) / len as f64,
                ns(free) / len as f64,
                ns(free),
                free / t * 100.0,
                ns(chain) / len as f64,
                ns(chain),
                chain / t * 100.0,
                ns(to),
                ns(to) / oscs as f64,
                to / t * 100.0,
            );
        }
    }
}
