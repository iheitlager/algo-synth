//! The C ABI the worklet shim calls (ADR-0001).
//!
//! No wasm-bindgen: its glue needs `TextDecoder` and friends, which the
//! AudioWorklet scope doesn't have. Each wasm instance holds one engine in a
//! thread-local (wasm32 without atomics has one thread), so the exports take
//! no pointers and nothing here dereferences raw memory. The only `unsafe` is
//! the `no_mangle` attribute itself, which is why this is the one module
//! allowed to use it.
#![allow(unsafe_code)]

use std::cell::RefCell;

use crate::deck::DeckField;
use crate::engine::{BLOCK, Engine, METERS, SYNTHS};
use crate::launch::{Quantize, Target as LaunchTarget};
use crate::mixer::STRIPS;
use crate::mono::preset::Preset;
use crate::padsampler::{PADS, PadField};
use crate::params::Param;
use crate::sample;
use crate::sampler::{ZONES, ZoneField};
use crate::song::{Kind, Lane};

thread_local! {
    static ENGINE: RefCell<Option<Engine>> = const { RefCell::new(None) };
}

/// Run `f` on the engine and return its result, or `default` before `init`
/// or on re-entry.
fn query<R>(default: R, f: impl FnOnce(&mut Engine) -> R) -> R {
    ENGINE.with(|cell| match cell.try_borrow_mut() {
        Ok(mut guard) => guard.as_mut().map_or(default, f),
        Err(_) => default,
    })
}

/// Run `f` on the engine; a no-op before `init` or on re-entry.
fn with_engine(f: impl FnOnce(&mut Engine)) {
    query((), f);
}

/// Create (or recreate) the engine. Call once from the worklet constructor.
#[unsafe(no_mangle)]
pub extern "C" fn init(sample_rate: f32) {
    ENGINE.with(|cell| {
        if let Ok(mut guard) = cell.try_borrow_mut() {
            *guard = Some(Engine::new(sample_rate));
        }
    });
}

/// Frames per `process` call and the length of each output channel.
#[unsafe(no_mangle)]
pub extern "C" fn block_len() -> u32 {
    BLOCK as u32
}

/// Address of the planar stereo output buffer (left, then right).
#[unsafe(no_mangle)]
pub extern "C" fn out_ptr() -> *const f32 {
    ENGINE.with(|cell| match cell.try_borrow() {
        Ok(guard) => guard
            .as_ref()
            .map_or(std::ptr::null(), |e| e.output().as_ptr()),
        Err(_) => std::ptr::null(),
    })
}

/// How many meters `meters_ptr` points at.
#[unsafe(no_mangle)]
pub extern "C" fn meters_len() -> u32 {
    METERS as u32
}

/// Address of the peak meters: one per synth strip, master left and right,
/// then each processor's return, as the highest linear level since the last
/// `meters_clear`.
#[unsafe(no_mangle)]
pub extern "C" fn meters_ptr() -> *const f32 {
    ENGINE.with(|cell| match cell.try_borrow() {
        Ok(guard) => guard
            .as_ref()
            .map_or(std::ptr::null(), |e| e.meters().as_ptr()),
        Err(_) => std::ptr::null(),
    })
}

/// Start the meters over, once the view has read them.
#[unsafe(no_mangle)]
pub extern "C" fn meters_clear() {
    with_engine(Engine::clear_meters);
}

// --- Decks (ADR-0029) ----------------------------------------------------

/// Where deck `deck` (1–3, B–D) writes its next block: `2 * block_len()`
/// values, left then right; null for another deck or before `init`.
#[unsafe(no_mangle)]
pub extern "C" fn deck_in_ptr(deck: u32) -> *mut f32 {
    query(std::ptr::null_mut(), |e| {
        e.deck()
            .input_mut(deck as usize)
            .map_or(std::ptr::null_mut(), |b| b.as_mut_ptr())
    })
}

/// Deck `deck` (1–3) wrote its block: it plays in the next `process`. An
/// unfed deck is silent for that block.
#[unsafe(no_mangle)]
pub extern "C" fn deck_fed(deck: u32) {
    with_engine(|e| e.deck().fed(deck as usize));
}

/// Set a deck's `DeckField` (0–3 for A–D); unknown ids are ignored.
#[unsafe(no_mangle)]
pub extern "C" fn deck_set(deck: u32, field: u32, value: f32) {
    if let Some(f) = DeckField::from_id(field) {
        with_engine(|e| e.deck().set(deck as usize, f, value));
    }
}

/// The crossfader, 0 (left) to 1 (right).
#[unsafe(no_mangle)]
pub extern "C" fn deck_crossfade(x: f32) {
    with_engine(|e| e.deck().set_crossfade(x));
}

/// Frames from now to the master's next multiple of `every` steps (16 a
/// bar, 128 an 8-bar phrase) at least `at_least` frames away; −1 while the
/// song is stopped. Where a deck is cued to.
#[unsafe(no_mangle)]
pub extern "C" fn cue_frames(every: u32, at_least: u32) -> i32 {
    query(-1, |e| {
        e.cue_frames(u64::from(every), u64::from(at_least))
            .and_then(|f| i32::try_from(f).ok())
            .unwrap_or(-1)
    })
}

/// Frames past the master's bar line `at_least` frames from now; −1 while
/// the song is stopped. How far into its bar a deck started then begins.
#[unsafe(no_mangle)]
pub extern "C" fn cue_into(at_least: u32) -> i32 {
    query(-1, |e| {
        e.cue_into(u64::from(at_least))
            .and_then(|f| i32::try_from(f).ok())
            .unwrap_or(-1)
    })
}

/// Start the song `frames` from now, on that exact sample (a cued deck).
#[unsafe(no_mangle)]
pub extern "C" fn song_play_in(frames: u32) {
    with_engine(|e| e.song_play_in(frames as usize));
}

/// The same, `into` frames into its first bar: in phase with the master's.
#[unsafe(no_mangle)]
pub extern "C" fn song_play_in_bar(frames: u32, into: u32) {
    with_engine(|e| e.song_play_in_bar(frames as usize, u64::from(into)));
}

/// The arrangement entry bar `bar` (from 0) of the clock falls in, through
/// the loop; −1 without an arrangement or past its end.
#[unsafe(no_mangle)]
pub extern "C" fn song_bar_entry(bar: u32) -> i32 {
    query(-1, |e| {
        e.bar_entry(u64::from(bar))
            .map_or(-1, |i| i32::try_from(i).unwrap_or(-1))
    })
}

/// In `frames` frames the master is on a bar line: pull this song's nearest
/// bar line onto it if it is off (sync lock).
#[unsafe(no_mangle)]
pub extern "C" fn song_sync_bar_in(frames: u32) {
    with_engine(|e| e.sync_bar_in(frames as usize));
}

/// How far the last sync found the song off the master's bar, in frames
/// (positive: it was ahead).
#[unsafe(no_mangle)]
pub extern "C" fn sync_error() -> i32 {
    query(0, |e| i32::try_from(e.sync_error()).unwrap_or(i32::MAX))
}

/// Deck `deck`'s (0–3) peak after its gain since the last call, linear.
#[unsafe(no_mangle)]
pub extern "C" fn deck_peak(deck: u32) -> f32 {
    query(0.0, |e| e.deck().take_peak(deck as usize))
}

/// Render the next block into the output buffer.
#[unsafe(no_mangle)]
pub extern "C" fn process(frames: u32) {
    with_engine(|e| e.render(frames as usize));
}

/// Set parameter `id` (see `params.rs`) of `synth`; unknown ids and synths
/// are ignored. `MasterGain` is global.
#[unsafe(no_mangle)]
pub extern "C" fn set_param(synth: u32, id: u32, value: f32) {
    if let Some(p) = Param::from_id(id) {
        // From the view: a hand, folded into the song (ADR-0027).
        with_engine(|e| e.edit_param(synth as usize, p, value));
    }
}

/// Strips the mixer holds: the synths, then the group buses.
#[unsafe(no_mangle)]
pub extern "C" fn strip_count() -> u32 {
    STRIPS as u32
}

/// Models the engine knows (`Model::ALL`). The view compares it with its own list to catch
/// a `dsp.wasm` older than the JavaScript (a model it does not know silently stays a Mono).
#[unsafe(no_mangle)]
pub extern "C" fn model_count() -> u32 {
    crate::mono::model::Model::ALL.len() as u32
}

/// The workspace version as `major * 10000 + minor * 100 + patch`, so the view can show which
/// build of the engine it got (#197) without a string crossing the ABI.
#[unsafe(no_mangle)]
pub extern "C" fn version_code() -> u32 {
    VERSION_CODE
}

/// The git commit this wasm was built from, its first eight hex digits as a number; 0 when the
/// build did not say (`ALGO_BUILD_SHA` unset, #197).
#[unsafe(no_mangle)]
pub extern "C" fn build_id() -> u32 {
    BUILD_ID
}

const VERSION_CODE: u32 = parse(env!("CARGO_PKG_VERSION_MAJOR"), 10) * 10_000
    + parse(env!("CARGO_PKG_VERSION_MINOR"), 10) * 100
    + parse(env!("CARGO_PKG_VERSION_PATCH"), 10);
const BUILD_ID: u32 = match option_env!("ALGO_BUILD_SHA") {
    Some(sha) => parse(sha, 16),
    None => 0,
};

/// The leading digits of `s` in `radix` (at most eight for hex); 0 if a character is not one.
const fn parse(s: &str, radix: u32) -> u32 {
    let mut rest = s.as_bytes();
    let mut v = 0u32;
    let mut taken = 0;
    while let [c, tail @ ..] = rest {
        if radix == 16 && taken == 8 {
            break;
        }
        let d = match *c {
            c @ b'0'..=b'9' => c - b'0',
            c @ b'a'..=b'f' if radix == 16 => c - b'a' + 10,
            c @ b'A'..=b'F' if radix == 16 => c - b'A' + 10,
            _ => return 0,
        };
        v = v * radix + d as u32;
        rest = tail;
        taken += 1;
    }
    v
}

/// Number of Mono synths; ids run from 0.
#[unsafe(no_mangle)]
pub extern "C" fn synth_count() -> u32 {
    SYNTHS as u32
}

/// Put `synth` back to the default patch.
#[unsafe(no_mangle)]
pub extern "C" fn synth_reset(synth: u32) {
    with_engine(|e| e.reset(synth as usize));
}

/// Put `synth`'s sound back to the defaults, its strip unchanged (ADR-0014).
#[unsafe(no_mangle)]
pub extern "C" fn synth_defaults(synth: u32) {
    with_engine(|e| {
        e.synth_defaults(synth as usize);
        e.mark_synth(synth as usize);
    });
}

/// Number of parameter ids; they run from 0 without gaps.
#[unsafe(no_mangle)]
pub extern "C" fn param_count() -> u32 {
    Param::ALL.len() as u32
}

/// The value parameter `id` of `synth` was last set to, after clamping; 0
/// if unknown.
#[unsafe(no_mangle)]
pub extern "C" fn param_value(synth: u32, id: u32) -> f32 {
    Param::from_id(id).map_or(0.0, |p| query(0.0, |e| e.param_value(synth as usize, p)))
}

/// Load Mono preset `id` (see `mono/preset.rs`) on `synth`; unknown ids are
/// ignored.
#[unsafe(no_mangle)]
pub extern "C" fn mono_preset(synth: u32, id: u32) {
    if let Some(p) = Preset::from_id(id) {
        with_engine(|e| e.edit_preset(synth as usize, p));
    }
}

/// Start `note` (MIDI 0..=127) on `synth`'s live voice.
#[unsafe(no_mangle)]
pub extern "C" fn note_on(synth: u32, note: u32, velocity: f32) {
    let note = u8::try_from(note.min(127)).unwrap_or(127);
    with_engine(|e| e.note_on(synth as usize, note, velocity));
}

/// One MIDI message from a controller, as Web MIDI delivered it (#10);
/// the engine reads it (`Engine::midi_in_from`); `source` is the input's
/// place in the list of names given to `midi_names_buf` (#792).
#[unsafe(no_mangle)]
pub extern "C" fn midi_in(source: u32, status: u32, d1: u32, d2: u32) {
    let byte = |b: u32| u8::try_from(b).unwrap_or(0xFF);
    with_engine(|e| e.midi_in_from(byte(source), byte(status), byte(d1), byte(d2)));
}

/// Size the buffer for the connected MIDI inputs' names (ASCII, joined) and
/// return its address; null if too long (#792).
#[unsafe(no_mangle)]
pub extern "C" fn midi_names_buf(len: u32) -> *mut u8 {
    query(std::ptr::null_mut(), |e| {
        e.midi_names_buffer(len as usize)
            .map_or(std::ptr::null_mut(), |b| b.as_mut_ptr())
    })
}

/// Read the names written: a Push's CC 71–78 are relative encoders.
#[unsafe(no_mangle)]
pub extern "C" fn midi_names_set() {
    with_engine(Engine::midi_names_set);
}

/// Who masters the transport and tempo: −2 the input that looks like Live's,
/// −1 none, else that input's place in the names (#795).
#[unsafe(no_mangle)]
pub extern "C" fn midi_clock_source(code: i32) {
    with_engine(|e| e.set_midi_clock(code));
}

/// The synth MIDI input plays: the one selected in the view (#10).
#[unsafe(no_mangle)]
pub extern "C" fn midi_target(synth: u32) {
    with_engine(|e| e.set_midi_target(synth as usize));
}

/// Release `note` on `synth`'s live voice.
#[unsafe(no_mangle)]
pub extern "C" fn note_off(synth: u32, note: u32) {
    if let Ok(n) = u8::try_from(note) {
        with_engine(|e| e.note_off(synth as usize, n));
    }
}

/// Start over (#325): see `Engine::clear`.
#[unsafe(no_mangle)]
pub extern "C" fn engine_clear() {
    with_engine(Engine::clear);
}

/// A track for synth `s` on factory preset `preset` (ADR-0027): its index,
/// or −1 when refused.
#[unsafe(no_mangle)]
pub extern "C" fn track_add(s: u32, preset: u32) -> i32 {
    query(-1, |e| {
        Preset::from_id(preset)
            .and_then(|p| e.track_add(s as usize, p))
            .map_or(-1, |t| t as i32)
    })
}

/// Synth `s` taken off the screen (ADR-0027): 1 its track removed, 0 muted
/// (it has music), −1 it had none.
#[unsafe(no_mangle)]
pub extern "C" fn track_remove(s: u32) -> i32 {
    query(-1, |e| e.track_remove(s as usize))
}

/// What of synth `s`'s sound the song cannot hold yet (#361): bits of
/// `LIVE_ZONES` 1, `LIVE_PADS` 2, `LIVE_FULL` 4.
#[unsafe(no_mangle)]
pub extern "C" fn live_only(s: u32) -> u32 {
    query(0, |e| e.live_only(s as usize))
}

/// Fold what the hands changed into the song (ADR-0027): 1 when its text
/// changed and should be sent to the view, 0 when not.
#[unsafe(no_mangle)]
pub extern "C" fn song_fold() -> u32 {
    query(0, |e| u32::from(e.fold()))
}

/// Release every voice.
#[unsafe(no_mangle)]
pub extern "C" fn all_off() {
    with_engine(Engine::all_off);
}

/// Voices still sounding (gated or releasing), for the view's counter.
#[unsafe(no_mangle)]
pub extern "C" fn active_voices() -> u32 {
    query(0, |e| e.active_voices() as u32)
}

/// The master compressor's gain reduction in dB, for the view's meter.
#[unsafe(no_mangle)]
pub extern "C" fn gain_reduction_db() -> f32 {
    query(0.0, |e| e.gain_reduction_db())
}

// --- MIDI files (imported, spec 002 Req 8, ADR-0022) -------------------------
//
// Loading: JavaScript calls `midi_buf(len)`, writes the file's bytes at the
// returned address, then calls `midi_import()`. The engine owns the buffer, so
// Rust never dereferences a pointer it was handed.

/// Size the engine's MIDI buffer and return its address; null if too large.
#[unsafe(no_mangle)]
pub extern "C" fn midi_buf(len: u32) -> *mut u8 {
    query(std::ptr::null_mut(), |e| {
        e.midi_buffer(len as usize)
            .map_or(std::ptr::null_mut(), |b| b.as_mut_ptr())
    })
}

// --- DX7 SysEx (spec 006, Req 14) ----------------------------------------------
//
// Same shape as the MIDI file: `sysex_buf(len)`, write the bytes, `sysex_load()`.
// Voice names are read as bytes (`sysex_name_ptr`/`sysex_name_len`); `sysex_apply`
// sets the DX7 parameters of a synth from one voice.

/// Size the engine's SysEx buffer and return its address; null if too large.
#[unsafe(no_mangle)]
pub extern "C" fn sysex_buf(len: u32) -> *mut u8 {
    query(std::ptr::null_mut(), |e| {
        e.sysex_buffer(len as usize)
            .map_or(std::ptr::null_mut(), |b| b.as_mut_ptr())
    })
}

/// Parse the buffer: the number of voices, or a negative `sysex::Error` code
/// (−5 before `init`).
#[unsafe(no_mangle)]
pub extern "C" fn sysex_load() -> i32 {
    query(-5, |e| match e.load_sysex() {
        Ok(n) => i32::try_from(n).unwrap_or(i32::MAX),
        Err(err) => err.code(),
    })
}

/// Address of voice `i`'s name (ASCII); valid until the next `sysex_load`.
#[unsafe(no_mangle)]
pub extern "C" fn sysex_name_ptr(i: u32) -> *const u8 {
    query(std::ptr::null(), |e| e.sysex_name(i as usize).as_ptr())
}

#[unsafe(no_mangle)]
pub extern "C" fn sysex_name_len(i: u32) -> u32 {
    query(0, |e| e.sysex_name(i as usize).len() as u32)
}

/// Set synth `synth`'s DX7 parameters from voice `i`; false if there is no such voice.
#[unsafe(no_mangle)]
pub extern "C" fn sysex_apply(synth: u32, i: u32) -> bool {
    query(false, |e| {
        e.mark_synth(synth as usize);
        e.apply_sysex(synth as usize, i as usize)
    })
}

/// Size the WAV buffer for `len` bytes and return its address for writing;
/// null if `len` is over the cap or before `init`.
#[unsafe(no_mangle)]
pub extern "C" fn sample_buf(len: u32) -> *mut u8 {
    query(std::ptr::null_mut(), |e| {
        e.sample_buffer(len as usize)
            .map_or(std::ptr::null_mut(), |b| b.as_mut_ptr())
    })
}

/// Parse the buffer into `slot`: the frame count at the engine's rate, or a
/// negative `sample::Error` code (−5 before `init`).
#[unsafe(no_mangle)]
pub extern "C" fn sample_load(slot: u32) -> i32 {
    query(-5, |e| match e.load_sample(slot as usize) {
        Ok(frames) => i32::try_from(frames).unwrap_or(i32::MAX),
        Err(err) => err.code(),
    })
}

/// Free `slot`.
#[unsafe(no_mangle)]
pub extern "C" fn sample_clear(slot: u32) {
    with_engine(|e| e.clear_sample(slot as usize));
}

/// Slots in the sample store.
#[unsafe(no_mangle)]
pub extern "C" fn sample_slots() -> u32 {
    sample::SLOTS as u32
}

/// Frames in `slot`, 0 if empty.
#[unsafe(no_mangle)]
pub extern "C" fn sample_frames(slot: u32) -> u32 {
    query(0, |e| {
        e.samples()
            .get(slot as usize)
            .map_or(0, |s| s.frames() as u32)
    })
}

/// The sample's MIDI root note, 255 if the slot is empty.
#[unsafe(no_mangle)]
pub extern "C" fn sample_root(slot: u32) -> u32 {
    query(255, |e| {
        e.samples()
            .get(slot as usize)
            .map_or(255, |s| u32::from(s.root))
    })
}

/// Loop start and end in frames: `which` 0 is the start, 1 the end; both 0
/// when the sample has no loop.
#[unsafe(no_mangle)]
pub extern "C" fn sample_loop(slot: u32, which: u32) -> u32 {
    query(0, |e| {
        let r = e.samples().get(slot as usize).and_then(|s| s.loop_range);
        r.map_or(0, |(a, b)| if which == 0 { a as u32 } else { b as u32 })
    })
}

/// `f32` values the store holds, against `sample_cap`.
#[unsafe(no_mangle)]
pub extern "C" fn sample_used() -> u32 {
    query(0, |e| e.samples().values() as u32)
}

/// The store's cap in `f32` values.
#[unsafe(no_mangle)]
pub extern "C" fn sample_cap() -> u32 {
    sample::MAX_VALUES as u32
}

/// Set field `field` (see `sampler::ZoneField`) of zone `zone` of `synth`;
/// unknown synths, zones and fields are ignored.
#[unsafe(no_mangle)]
pub extern "C" fn zone_set(synth: u32, zone: u32, field: u32, value: f32) {
    if let Some(f) = ZoneField::from_id(field) {
        with_engine(|e| e.set_zone(synth as usize, zone as usize, f, value));
    }
}

/// A field of a zone, as `zone_set` takes it (−1 for an empty sample slot or an
/// unset root); 0 for an unknown synth, zone or field.
#[unsafe(no_mangle)]
pub extern "C" fn zone_get(synth: u32, zone: u32, field: u32) -> f32 {
    ZoneField::from_id(field).map_or(0.0, |f| {
        query(0.0, |e| e.zone_value(synth as usize, zone as usize, f))
    })
}

/// Work out `bins` (min, max) pairs for the waveform of `slot`; the number of
/// values written (twice the bins, 0 for an empty slot). Read them at `peaks_ptr`.
#[unsafe(no_mangle)]
pub extern "C" fn sample_peaks(slot: u32, bins: u32) -> u32 {
    query(0, |e| e.sample_peaks(slot as usize, bins as usize) as u32)
}

/// Sketch every wave of every wavetable, the user's after the generated ones,
/// at `points` samples a cycle, table by table; the number of values written.
/// Read them at `peaks_ptr`.
#[unsafe(no_mangle)]
pub extern "C" fn wavetable_sketch(points: u32) -> u32 {
    query(0, |e| e.wavetable_sketch(points as usize) as u32)
}

/// Address of the peaks `sample_peaks` or `wavetable_sketch` computed.
#[unsafe(no_mangle)]
pub extern "C" fn peaks_ptr() -> *const f32 {
    ENGINE.with(|cell| match cell.try_borrow() {
        Ok(guard) => guard
            .as_ref()
            .map_or(std::ptr::null(), |e| e.peaks().as_ptr()),
        Err(_) => std::ptr::null(),
    })
}

/// Set field `field` (see `padsampler::PadField`) of pad `pad` of `synth`; unknown
/// synths, pads and fields are ignored.
#[unsafe(no_mangle)]
pub extern "C" fn pad_set(synth: u32, pad: u32, field: u32, value: f32) {
    if let Some(f) = PadField::from_id(field) {
        with_engine(|e| e.set_pad(synth as usize, pad as usize, f, value));
    }
}

/// A field of a pad, as `pad_set` takes it (−1 for no sample); 0 for an unknown
/// synth, pad or field.
#[unsafe(no_mangle)]
pub extern "C" fn pad_get(synth: u32, pad: u32, field: u32) -> f32 {
    PadField::from_id(field).map_or(0.0, |f| {
        query(0.0, |e| e.pad_value(synth as usize, pad as usize, f))
    })
}

/// Put every pad of `synth` back to its defaults.
#[unsafe(no_mangle)]
pub extern "C" fn pads_clear(synth: u32) {
    with_engine(|e| e.clear_pads(synth as usize));
}

/// Pads a kit holds, and fields in a pad.
#[unsafe(no_mangle)]
pub extern "C" fn pad_count() -> u32 {
    PADS as u32
}

#[unsafe(no_mangle)]
pub extern "C" fn pad_fields() -> u32 {
    PadField::ALL.len() as u32
}

/// Empty every zone of `synth`.
#[unsafe(no_mangle)]
pub extern "C" fn zones_clear(synth: u32) {
    with_engine(|e| e.clear_zones(synth as usize));
}

/// The zones of `synth` were laid out by the view from a pack or the song
/// (#522), not by a hand: they do not fold into the song.
#[unsafe(no_mangle)]
pub extern "C" fn zones_settle(synth: u32) {
    with_engine(|e| e.settle_zones(synth as usize));
}

/// The sample in `slot` came from the source in `song_buf` (#522): 0, or −1
/// for an empty slot or a source that isn't one.
#[unsafe(no_mangle)]
pub extern "C" fn sample_source_set(slot: u32) -> i32 {
    query(-1, |e| {
        if e.set_sample_source_from_buffer(slot as usize) {
            0
        } else {
            -1
        }
    })
}

// The song's zone lines (#522): the view loads each source and lays the
// zones out on the track's synth, unless the synth plays them already.

/// How many zone lines the song has.
#[unsafe(no_mangle)]
pub extern "C" fn song_zone_count() -> u32 {
    query(0, |e| e.song().zones.len() as u32)
}

/// The synth the track of zone line `i` plays on, or −1.
#[unsafe(no_mangle)]
pub extern "C" fn song_zone_synth(i: u32) -> i32 {
    query(-1, |e| {
        e.song()
            .zones
            .get(i as usize)
            .and_then(|z| e.song_routed(z.track))
            .map_or(-1, |s| s as i32)
    })
}

/// The zone (from 0) zone line `i` sets, or −1.
#[unsafe(no_mangle)]
pub extern "C" fn song_zone_index(i: u32) -> i32 {
    query(-1, |e| {
        e.song().zones.get(i as usize).map_or(-1, |z| z.zone as i32)
    })
}

/// The source of zone line `i`: its length in bytes and where it is.
#[unsafe(no_mangle)]
pub extern "C" fn song_zone_source_len(i: u32) -> u32 {
    query(0, |e| {
        e.song()
            .zones
            .get(i as usize)
            .map_or(0, |z| z.source.len() as u32)
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn song_zone_source_ptr(i: u32) -> *const u8 {
    query(std::ptr::null(), |e| {
        e.song()
            .zones
            .get(i as usize)
            .map_or(std::ptr::null(), |z| z.source.as_ptr())
    })
}

/// Zone line `i`'s fields by `ZoneField` id (its sample −1), `zone_fields` of them.
#[unsafe(no_mangle)]
pub extern "C" fn song_zone_values_ptr(i: u32) -> *const f32 {
    query(std::ptr::null(), |e| {
        e.song_zone_values(i as usize).as_ptr()
    })
}

/// 1 when zone line `i`'s synth plays it already, else 0.
#[unsafe(no_mangle)]
pub extern "C" fn song_zone_held(i: u32) -> u32 {
    query(0, |e| u32::from(e.song_zone_held(i as usize)))
}

/// The pads of `synth` were laid out by the view from a kit or the song
/// (#527), not by a hand: they do not fold into the song.
#[unsafe(no_mangle)]
pub extern "C" fn pads_settle(synth: u32) {
    with_engine(|e| e.settle_pads(synth as usize));
}

// The song's pad lines (#527), as its zone lines.

/// How many pad lines the song has.
#[unsafe(no_mangle)]
pub extern "C" fn song_pad_count() -> u32 {
    query(0, |e| e.song().pads.len() as u32)
}

/// The synth the track of pad line `i` plays on, or −1.
#[unsafe(no_mangle)]
pub extern "C" fn song_pad_synth(i: u32) -> i32 {
    query(-1, |e| {
        e.song()
            .pads
            .get(i as usize)
            .and_then(|p| e.song_routed(p.track))
            .map_or(-1, |s| s as i32)
    })
}

/// The pad (from 0) pad line `i` sets, or −1.
#[unsafe(no_mangle)]
pub extern "C" fn song_pad_index(i: u32) -> i32 {
    query(-1, |e| {
        e.song().pads.get(i as usize).map_or(-1, |p| p.pad as i32)
    })
}

/// The source of pad line `i`: its length in bytes and where it is.
#[unsafe(no_mangle)]
pub extern "C" fn song_pad_source_len(i: u32) -> u32 {
    query(0, |e| {
        e.song()
            .pads
            .get(i as usize)
            .map_or(0, |p| p.source.len() as u32)
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn song_pad_source_ptr(i: u32) -> *const u8 {
    query(std::ptr::null(), |e| {
        e.song()
            .pads
            .get(i as usize)
            .map_or(std::ptr::null(), |p| p.source.as_ptr())
    })
}

/// Pad line `i`'s fields by `PadField` id (its sample −1), `pad_fields` of them.
#[unsafe(no_mangle)]
pub extern "C" fn song_pad_values_ptr(i: u32) -> *const f32 {
    query(std::ptr::null(), |e| e.song_pad_values(i as usize).as_ptr())
}

/// 1 when pad line `i`'s synth plays it already, else 0.
#[unsafe(no_mangle)]
pub extern "C" fn song_pad_held(i: u32) -> u32 {
    query(0, |e| u32::from(e.song_pad_held(i as usize)))
}

/// Fields in a zone: the length of `ZoneField`'s id range.
#[unsafe(no_mangle)]
pub extern "C" fn zone_fields() -> u32 {
    ZoneField::ALL.len() as u32
}

/// Zones each synth holds.
#[unsafe(no_mangle)]
pub extern "C" fn zone_count() -> u32 {
    ZONES as u32
}

// --- The song (spec 002, Req 6, ADR-0012) ----------------------------------
//
// Loading as a MIDI file: `song_buf(len)`, write the text's UTF-8 bytes,
// `song_load()`. The engine parses it and keeps it as typed, or prints it when
// loading changed the song (`song_text_*`, #588); the
// view draws the grid from the queries below and never parses the text.
// (`song_length` and `song_bar` above belong to the MIDI file.)

/// Size the song text buffer and return its address; null if too long.
#[unsafe(no_mangle)]
pub extern "C" fn song_buf(len: u32) -> *mut u8 {
    query(std::ptr::null_mut(), |e| {
        e.song_buffer(len as usize)
            .map_or(std::ptr::null_mut(), |b| b.as_mut_ptr())
    })
}

/// Parse the buffer: 0 when it plays, −1 when it does not parse (see
/// `song_error_*`; the old song plays on), −5 before `init`.
#[unsafe(no_mangle)]
pub extern "C" fn song_load() -> i32 {
    query(-5, |e| if e.load_song().is_ok() { 0 } else { -1 })
}

/// The last failed load's line and column (from 1); 0 when it parsed.
#[unsafe(no_mangle)]
pub extern "C" fn song_error_line() -> u32 {
    query(0, |e| e.song_error().map_or(0, |x| x.line as u32))
}

#[unsafe(no_mangle)]
pub extern "C" fn song_error_col() -> u32 {
    query(0, |e| e.song_error().map_or(0, |x| x.col as u32))
}

/// The last failed load's message, as bytes.
#[unsafe(no_mangle)]
pub extern "C" fn song_error_ptr() -> *const u8 {
    query(std::ptr::null(), |e| {
        e.song_error().map_or(std::ptr::null(), |x| x.msg.as_ptr())
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn song_error_len() -> u32 {
    query(0, |e| e.song_error().map_or(0, |x| x.msg.len() as u32))
}

// The song text as coloured spans for the editor (#203). It needs no engine,
// so the view lexes on its own instance on the main thread, away from the
// audio: `lex_buf(len)`, write the UTF-8 text, `lex()` for the span count,
// then `lex_ptr()` holds (start, len, class) triples of u32, in UTF-16 units.

thread_local! {
    static LEX: RefCell<(Vec<u8>, Vec<u32>)> = const { RefCell::new((Vec::new(), Vec::new())) };
}

/// Size the text buffer to lex and return its address; null if too long.
#[unsafe(no_mangle)]
pub extern "C" fn lex_buf(len: u32) -> *mut u8 {
    LEX.with(|cell| match cell.try_borrow_mut() {
        Ok(mut lex) if len as usize <= crate::song::MAX_TEXT => {
            lex.0.clear();
            lex.0.resize(len as usize, 0);
            lex.0.as_mut_ptr()
        }
        _ => std::ptr::null_mut(),
    })
}

/// Lex the buffer; the number of spans, 0 when the text is not UTF-8.
#[unsafe(no_mangle)]
pub extern "C" fn lex() -> u32 {
    LEX.with(|cell| match cell.try_borrow_mut() {
        Ok(mut lex) => {
            let (text, out) = &mut *lex;
            out.clear();
            for s in std::str::from_utf8(text).map_or(Vec::new(), crate::song::lex::lex) {
                out.extend([s.start, s.len, s.class as u32]);
            }
            (out.len() / 3) as u32
        }
        Err(_) => 0,
    })
}

/// Lex the buffer as SuperCollider code (#329), for the Modular editor; the
/// spans come back as `lex`'s do, read with `lex_ptr`.
#[unsafe(no_mangle)]
pub extern "C" fn sc_lex() -> u32 {
    LEX.with(|cell| match cell.try_borrow_mut() {
        Ok(mut lex) => {
            let (text, out) = &mut *lex;
            out.clear();
            for s in std::str::from_utf8(text).map_or(Vec::new(), crate::modular::lex::lex) {
                out.extend([s.start, s.len, s.class as u32]);
            }
            (out.len() / 3) as u32
        }
        Err(_) => 0,
    })
}

/// The spans of the last `lex`, three u32 each.
#[unsafe(no_mangle)]
pub extern "C" fn lex_ptr() -> *const u32 {
    LEX.with(|cell| match cell.try_borrow() {
        Ok(lex) => lex.1.as_ptr(),
        Err(_) => std::ptr::null(),
    })
}

// The words that fit at the cursor (#595), on the lexer's instance and text
// buffer: `lex_buf(len)`, write the text, `complete(cursor)` for the length
// of the answer, then `complete_ptr()` holds it as UTF-8 lines:
// `from\tto\thelp\tpreview`, the range it replaces in UTF-16 units, the
// usage of the call the cursor is in and what it gives, then
// `class\tword\tdetail` each.

thread_local! {
    static COMPLETE: RefCell<String> = const { RefCell::new(String::new()) };
}

/// Complete the buffer at UTF-16 unit `cursor`; the answer's length in bytes.
#[unsafe(no_mangle)]
pub extern "C" fn complete(cursor: u32) -> u32 {
    answer(cursor, crate::song::complete::complete)
}

/// Complete the buffer as a Modular synth's SuperCollider code (#647), for
/// its code editor; the answer comes back as `complete`'s does.
#[unsafe(no_mangle)]
pub extern "C" fn sc_complete(cursor: u32) -> u32 {
    answer(cursor, crate::modular::complete::complete)
}

/// Complete the buffer with `how` and keep the answer for `complete_ptr`.
fn answer(cursor: u32, how: fn(&str, u32) -> crate::song::complete::Completion) -> u32 {
    let found = LEX.with(|cell| match cell.try_borrow() {
        Ok(lex) => {
            std::str::from_utf8(&lex.0).map_or_else(|_| Default::default(), |t| how(t, cursor))
        }
        Err(_) => Default::default(),
    });
    COMPLETE.with(|cell| match cell.try_borrow_mut() {
        Ok(mut out) => {
            *out = found.to_string();
            out.len() as u32
        }
        Err(_) => 0,
    })
}

/// The answer of the last `complete`.
#[unsafe(no_mangle)]
pub extern "C" fn complete_ptr() -> *const u8 {
    COMPLETE.with(|cell| match cell.try_borrow() {
        Ok(out) => out.as_ptr(),
        Err(_) => std::ptr::null(),
    })
}

/// The song as the engine prints it, after the last load or edit.
#[unsafe(no_mangle)]
pub extern "C" fn song_text_ptr() -> *const u8 {
    query(std::ptr::null(), |e| e.song_text().as_ptr())
}

#[unsafe(no_mangle)]
pub extern "C" fn song_text_len() -> u32 {
    query(0, |e| e.song_text().len() as u32)
}

/// Set step `step` of lane `lane` of clip `clip` to `level` (0 off, 1
/// hit, 2 accent): 0 when done, −1 when there is no such step or level.
#[unsafe(no_mangle)]
pub extern "C" fn set_step(clip: u32, lane: u32, step: u32, level: u32) -> i32 {
    query(-1, |e| {
        if e.set_step(clip as usize, lane as usize, step as usize, level) {
            0
        } else {
            -1
        }
    })
}

/// Ratchet step `step` of lane `lane` of clip `clip` (#242): it plays `r`
/// (1–4) times in its span; only a hit, accent or ghost repeats. 0 when
/// done, −1 otherwise.
#[unsafe(no_mangle)]
pub extern "C" fn set_ratchet(clip: u32, lane: u32, step: u32, r: u32) -> i32 {
    query(-1, |e| {
        if e.set_ratchet(clip as usize, lane as usize, step as usize, r) {
            0
        } else {
            -1
        }
    })
}

fn with_lane<R: Copy>(default: R, f: u32, l: u32, get: impl FnOnce(&Lane) -> R) -> R {
    query(default, |e| {
        e.song()
            .clips
            .get(f as usize)
            .and_then(|fr| fr.lanes.get(l as usize))
            .map_or(default, get)
    })
}

/// The transport (ADR-0022): play from where it paused or stopped, pause
/// where it is, stop back to the top.
#[unsafe(no_mangle)]
pub extern "C" fn song_play() {
    with_engine(Engine::song_play);
}

#[unsafe(no_mangle)]
pub extern "C" fn song_pause() {
    with_engine(Engine::song_pause);
}

#[unsafe(no_mangle)]
pub extern "C" fn song_stop() {
    with_engine(Engine::song_stop);
}

/// Play clip `clip` alone, looping (#375); negative stops it and goes
/// back to the song.
#[unsafe(no_mangle)]
pub extern "C" fn song_cue(clip: i32) {
    with_engine(|e| e.song_cue(usize::try_from(clip).ok()));
}

/// The clip playing alone, −1 when none is cued.
#[unsafe(no_mangle)]
pub extern "C" fn song_cued() -> i32 {
    query(-1, |e| {
        e.song_cued().map_or(-1, |f| i32::try_from(f).unwrap_or(-1))
    })
}

/// Launch scene `scene` live (#487), landing as `when` says (`Quantize`:
/// 0 bar, 1 end of the scene, 2 phrase, 3 now); an unknown `when` is a bar.
#[unsafe(no_mangle)]
pub extern "C" fn song_launch(scene: u32, when: u32) {
    let when = Quantize::from_id(when).unwrap_or(Quantize::Bar);
    with_engine(|e| e.song_launch(scene as usize, when));
}

/// Back to the written arrangement, landing as `when` says (#487).
#[unsafe(no_mangle)]
pub extern "C" fn song_resume_arrangement(when: u32) {
    let when = Quantize::from_id(when).unwrap_or(Quantize::Bar);
    with_engine(|e| e.song_resume_arrangement(when));
}

/// Forget the launch waiting to land (#487).
#[unsafe(no_mangle)]
pub extern "C" fn song_launch_cancel() {
    with_engine(Engine::song_launch_cancel);
}

/// The scene launched in place of the arrangement, −1 when none (#487).
#[unsafe(no_mangle)]
pub extern "C" fn song_launched() -> i32 {
    query(-1, |e| {
        e.song_launched()
            .map_or(-1, |s| i32::try_from(s).unwrap_or(-1))
    })
}

/// The launch waiting to land: its scene, −2 for the arrangement, −1 when
/// nothing waits (#487).
#[unsafe(no_mangle)]
pub extern "C" fn song_queued() -> i32 {
    query(-1, |e| match e.song_queued() {
        Some((LaunchTarget::Scene(s), _)) => i32::try_from(s).unwrap_or(-1),
        Some((LaunchTarget::Arrangement, _)) => -2,
        None => -1,
    })
}

/// When the waiting launch lands (`Quantize`), −1 when nothing waits.
#[unsafe(no_mangle)]
pub extern "C" fn song_queued_when() -> i32 {
    query(-1, |e| e.song_queued().map_or(-1, |(_, w)| w as i32))
}

/// Steps until the waiting launch lands, −1 when nothing waits.
#[unsafe(no_mangle)]
pub extern "C" fn song_launch_in() -> i32 {
    query(-1, |e| {
        e.song_launch_in()
            .map_or(-1, |n| i32::try_from(n).unwrap_or(-1))
    })
}

/// Switch snapshot `snapshot` on, as `when` says (#488); the scene plays on.
#[unsafe(no_mangle)]
pub extern "C" fn song_snapshot(snapshot: u32, when: u32) {
    let when = Quantize::from_id(when).unwrap_or(Quantize::Bar);
    with_engine(|e| e.song_snapshot(snapshot as usize, when));
}

/// The snapshot waiting for its moment, −1 when none (#488).
#[unsafe(no_mangle)]
pub extern "C" fn song_snapshot_queued() -> i32 {
    query(-1, |e| {
        e.song_snapshot_queued()
            .map_or(-1, |(s, _)| i32::try_from(s).unwrap_or(-1))
    })
}

/// Move the song to bar `bar` (from 0) of its arrangement.
#[unsafe(no_mangle)]
pub extern "C" fn song_seek_bar(bar: u32) {
    with_engine(|e| e.song_seek_bar(u64::from(bar)));
}

/// Bars in the song's arrangement; 0 without one.
#[unsafe(no_mangle)]
pub extern "C" fn song_bars() -> u32 {
    query(0, |e| u32::try_from(e.song().bars()).unwrap_or(u32::MAX))
}

/// The arrangement entry the last step fell in, −1 without one.
#[unsafe(no_mangle)]
pub extern "C" fn song_entry() -> i32 {
    query(-1, |e| {
        e.song_place()
            .map_or(-1, |(i, _)| i32::try_from(i).unwrap_or(-1))
    })
}

/// Steps into that entry, −1 without one.
#[unsafe(no_mangle)]
pub extern "C" fn song_local() -> i32 {
    query(-1, |e| {
        e.song_place()
            .map_or(-1, |(_, l)| i32::try_from(l).unwrap_or(-1))
    })
}

/// The strips the song's automation changed since the last call, a bit per
/// strip (globals on bit 0), so the view can ask for their values again.
#[unsafe(no_mangle)]
pub extern "C" fn auto_touched() -> u32 {
    query(0, Engine::take_touched)
}

/// How many (strip, parameter) pairs the song's modulations write now
/// (ADR-0019), for the view to mark their knobs.
#[unsafe(no_mangle)]
pub extern "C" fn mod_count() -> u32 {
    query(0, |e| {
        let n = (0..).take_while(|i| e.modulated(*i).is_some()).count();
        u32::try_from(n).unwrap_or(0)
    })
}

/// The strip of the `i`th modulated pair, or −1 past the last.
#[unsafe(no_mangle)]
pub extern "C" fn mod_strip(i: u32) -> i32 {
    query(-1, |e| {
        e.modulated(i as usize)
            .and_then(|(s, _)| i32::try_from(s).ok())
            .unwrap_or(-1)
    })
}

/// The parameter id of the `i`th modulated pair, or `u32::MAX` past the last.
#[unsafe(no_mangle)]
pub extern "C" fn mod_param(i: u32) -> u32 {
    query(u32::MAX, |e| {
        e.modulated(i as usize).map_or(u32::MAX, |(_, p)| p as u32)
    })
}

/// 1 when a song loaded while playing took over on a bar line since the last
/// call (#208), so the view can ask for the song again.
#[unsafe(no_mangle)]
pub extern "C" fn song_taken() -> u32 {
    query(0, |e| u32::from(e.take_taken()))
}

// --- The arrangement, for the arranger pane (#171) ---------------------------

/// An arranger edit (see `Engine::arrange_edit`): 0 when done, −1 when refused.
#[unsafe(no_mangle)]
pub extern "C" fn arr_edit(op: u32, a: u32, b: u32, c: u32) -> i32 {
    query(-1, |e| if e.arrange_edit(op, a, b, c) { 0 } else { -1 })
}

#[unsafe(no_mangle)]
pub extern "C" fn song_scenes() -> u32 {
    query(0, |e| e.song().scenes.len() as u32)
}

#[unsafe(no_mangle)]
pub extern "C" fn scene_name_ptr(s: u32) -> *const u8 {
    query(std::ptr::null(), |e| {
        e.song()
            .scenes
            .get(s as usize)
            .map_or(std::ptr::null(), |x| x.name.as_ptr())
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn scene_name_len(s: u32) -> u32 {
    query(0, |e| {
        e.song()
            .scenes
            .get(s as usize)
            .map_or(0, |x| x.name.len() as u32)
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn scene_bars(s: u32) -> u32 {
    query(0, |e| e.song().scenes.get(s as usize).map_or(0, |x| x.bars))
}

/// 1 when scene `s` holds clip (`kind` 0), lane (1) or snapshot (2) `item`.
#[unsafe(no_mangle)]
pub extern "C" fn scene_has(s: u32, kind: u32, item: u32) -> u32 {
    query(0, |e| {
        u32::from(e.song().scene_has(s as usize, kind, item as usize))
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn arrange_len() -> u32 {
    query(0, |e| e.song().arrange.len() as u32)
}

/// The scene played at place `i` of the arrangement.
#[unsafe(no_mangle)]
pub extern "C" fn arrange_at(i: u32) -> u32 {
    query(0, |e| {
        e.song().arrange.get(i as usize).map_or(0, |s| *s as u32)
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn song_autos() -> u32 {
    query(0, |e| e.song().autos.len() as u32)
}

#[unsafe(no_mangle)]
pub extern "C" fn auto_name_ptr(a: u32) -> *const u8 {
    query(std::ptr::null(), |e| {
        e.song()
            .autos
            .get(a as usize)
            .map_or(std::ptr::null(), |x| x.name.as_ptr())
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn auto_name_len(a: u32) -> u32 {
    query(0, |e| {
        e.song()
            .autos
            .get(a as usize)
            .map_or(0, |x| x.name.len() as u32)
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn song_snapshots() -> u32 {
    query(0, |e| e.song().snapshots.len() as u32)
}

#[unsafe(no_mangle)]
pub extern "C" fn snapshot_name_ptr(c: u32) -> *const u8 {
    query(std::ptr::null(), |e| {
        e.song()
            .snapshots
            .get(c as usize)
            .map_or(std::ptr::null(), |x| x.name.as_ptr())
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn snapshot_name_len(c: u32) -> u32 {
    query(0, |e| {
        e.song()
            .snapshots
            .get(c as usize)
            .map_or(0, |x| x.name.len() as u32)
    })
}

/// The loop's first and last bar (from 1); 0 without a loop.
#[unsafe(no_mangle)]
pub extern "C" fn loop_from() -> u32 {
    query(0, |e| e.song().loop_bars.map_or(0, |l| l.0))
}

#[unsafe(no_mangle)]
pub extern "C" fn loop_to() -> u32 {
    query(0, |e| e.song().loop_bars.map_or(0, |l| l.1))
}

/// Import the loaded MIDI file as the song (#173): the number of tracks, or a
/// negative code (−1 to −4 the file's, −7 no notes, −8 too big, −9 a bug).
#[unsafe(no_mangle)]
pub extern "C" fn midi_import() -> i32 {
    query(-5, |e| match e.import_midi() {
        Ok(n) => i32::try_from(n).unwrap_or(i32::MAX),
        Err(code) => code,
    })
}

/// 1 while the song plays.
#[unsafe(no_mangle)]
pub extern "C" fn song_playing() -> u32 {
    query(0, |e| u32::from(e.clock().playing()))
}

/// Format (#588): the song's text as the engine prints it, every line.
#[unsafe(no_mangle)]
pub extern "C" fn song_format() {
    with_engine(Engine::format_song);
}

/// Set the song's tempo in BPM; the text and the clock follow.
#[unsafe(no_mangle)]
pub extern "C" fn song_tempo(bpm: f32) {
    with_engine(|e| e.set_song_tempo(bpm));
}

/// Set the song's swing in percent (50 to 75); the text and the clock follow.
#[unsafe(no_mangle)]
pub extern "C" fn song_swing(pct: f32) {
    with_engine(|e| e.set_song_swing(pct));
}

/// The clock's tempo in BPM and swing in percent, as the song set them.
#[unsafe(no_mangle)]
pub extern "C" fn clock_tempo() -> f32 {
    query(120.0, |e| e.clock().tempo())
}

#[unsafe(no_mangle)]
pub extern "C" fn clock_swing() -> f32 {
    query(50.0, |e| e.clock().swing())
}

/// Tracks in the song.
#[unsafe(no_mangle)]
pub extern "C" fn song_tracks() -> u32 {
    query(0, |e| e.song().tracks.len() as u32)
}

// The samples the song's tracks want (#214, `Song::sample_ids`): its
// `samples` lines and the packs of its General MIDI presets (#652). The view
// loads what they name, and a pack or kit picked on a synth's panel is
// written as its id into `song_buf` and set with `samples_set`.

/// How many samples the tracks want.
#[unsafe(no_mangle)]
pub extern "C" fn samples_count() -> u32 {
    query(0, |e| e.song().sample_ids().count() as u32)
}

// The recipes of the user wavetables and attacks (ADR-0033): the view reads
// them after each song and rebuilds their slots in a worker.

/// How many recipe lines the song has.
#[unsafe(no_mangle)]
pub extern "C" fn recipe_count() -> u32 {
    query(0, |e| e.song().recipes.len() as u32)
}

/// Recipe `i`'s kind (0 a table, 1 an attack) times 16 plus its slot (1-8); −1 past the end.
#[unsafe(no_mangle)]
pub extern "C" fn recipe_slot(i: u32) -> i32 {
    query(-1, |e| {
        e.song().recipes.get(i as usize).map_or(-1, |r| {
            let kind = match r.kind {
                crate::song::recipe::Kind::Table => 0,
                crate::song::recipe::Kind::Attack => 1,
            };
            kind * 16 + r.slot as i32
        })
    })
}

/// Recipe `i`'s line as the song prints it, for the view to read its source
/// and to tell whether a slot needs rebuilding.
#[unsafe(no_mangle)]
pub extern "C" fn recipe_text_len(i: u32) -> u32 {
    query(0, |e| e.recipe_text(i as usize).len() as u32)
}

#[unsafe(no_mangle)]
pub extern "C" fn recipe_text_ptr(i: u32) -> *const u8 {
    query(std::ptr::null(), |e| e.recipe_text(i as usize).as_ptr())
}

/// Recipe `i`'s transforms, every one by `analysis::lab` id, then its morph
/// positions and sweep, then its window and hop.
#[unsafe(no_mangle)]
pub extern "C" fn recipe_values_ptr(i: u32) -> *const f32 {
    query(std::ptr::null(), |e| e.recipe_values(i as usize).as_ptr())
}

/// How many values `recipe_values_ptr` points at.
#[unsafe(no_mangle)]
pub extern "C" fn recipe_values_len() -> u32 {
    (crate::analysis::lab::EDITS + crate::analysis::lab::MORPHS + 2) as u32
}

/// The recipe line in the song buffer as its slot's recipe: 0, or −1 when it is not one.
#[unsafe(no_mangle)]
pub extern "C" fn recipe_set() -> i32 {
    query(-1, |e| if e.set_recipe_from_buffer() { 0 } else { -1 })
}

/// The synth the track of wanted samples `i` plays on, or −1.
#[unsafe(no_mangle)]
pub extern "C" fn samples_synth(i: u32) -> i32 {
    query(-1, |e| {
        e.song()
            .sample_ids()
            .nth(i as usize)
            .and_then(|(t, _)| e.song_routed(t))
            .map_or(-1, |s| s as i32)
    })
}

/// The id of wanted samples `i`: its length in bytes and where it is.
#[unsafe(no_mangle)]
pub extern "C" fn samples_id_len(i: u32) -> u32 {
    query(0, |e| {
        e.song()
            .sample_ids()
            .nth(i as usize)
            .map_or(0, |(_, id)| id.len() as u32)
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn samples_id_ptr(i: u32) -> *const u8 {
    query(std::ptr::null(), |e| {
        e.song()
            .sample_ids()
            .nth(i as usize)
            .map_or(std::ptr::null(), |(_, id)| id.as_ptr())
    })
}

/// The Strudel sample maps the song's tracks draw their pads from (#728,
/// `Song::maps`): how many, the synth of map `i`'s track (or −1), and its
/// text, `github:user/repo` or an URL, which the view fetches.
#[unsafe(no_mangle)]
pub extern "C" fn map_count() -> u32 {
    query(0, |e| e.song().maps.len() as u32)
}

#[unsafe(no_mangle)]
pub extern "C" fn map_synth(i: u32) -> i32 {
    query(-1, |e| {
        e.song()
            .maps
            .get(i as usize)
            .and_then(|(t, _)| e.song_routed(*t))
            .map_or(-1, |s| s as i32)
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn map_text_len(i: u32) -> u32 {
    query(0, |e| {
        e.song()
            .maps
            .get(i as usize)
            .map_or(0, |(_, m)| m.len() as u32)
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn map_text_ptr(i: u32) -> *const u8 {
    query(std::ptr::null(), |e| {
        e.song()
            .maps
            .get(i as usize)
            .map_or(std::ptr::null(), |(_, m)| m.as_ptr())
    })
}

/// The track on synth `s` wants the pack or kit whose id is in `song_buf`:
/// 0 when its `samples` line says so, −1 when no sampler or drums track plays
/// on `s` or the id isn't one.
#[unsafe(no_mangle)]
pub extern "C" fn samples_set(s: u32) -> i32 {
    query(-1, |e| {
        if e.set_samples_from_buffer(s as usize) {
            0
        } else {
            -1
        }
    })
}

// Group buses' names in the song (#214): read with the song, set from
// `song_buf` (empty takes the name away).

/// The length of group `g`'s name in the song (0–7), 0 for none.
#[unsafe(no_mangle)]
pub extern "C" fn group_name_len(g: u32) -> u32 {
    query(0, |e| {
        e.group_name(g as usize).map_or(0, |n| n.len() as u32)
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn group_name_ptr(g: u32) -> *const u8 {
    query(std::ptr::null(), |e| {
        e.group_name(g as usize)
            .map_or(std::ptr::null(), str::as_ptr)
    })
}

/// The group buses the song uses, bit g for group g (#568): a `group` line,
/// or an `Out` or a pad's `out` going to it.
#[unsafe(no_mangle)]
pub extern "C" fn song_groups() -> u32 {
    query(0, |e| u32::from(e.song().groups_used()))
}

/// Name group `g` with the name in `song_buf`, or none when it is empty: 0
/// when the song says so, −1 for a name that isn't one.
#[unsafe(no_mangle)]
pub extern "C" fn group_name_set(g: u32) -> i32 {
    query(-1, |e| {
        if e.set_group_name_from_buffer(g as usize) {
            0
        } else {
            -1
        }
    })
}

// A Modular synth's SuperCollider code (ADR-0024): written into `song_buf`,
// set with `code_set`; its text with the knobs' values from `code_text`.

/// Give synth `s` the SynthDef in `song_buf`: 0 when it builds, −1 when it
/// does not (see `code_error_*`), −5 before `init`.
#[unsafe(no_mangle)]
pub extern "C" fn code_set(s: u32) -> i32 {
    query(-5, |e| {
        if e.set_code_from_buffer(s as usize).is_ok() {
            e.mark_synth(s as usize);
            0
        } else {
            -1
        }
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn code_error_line() -> u32 {
    query(0, |e| e.code_error().map_or(0, |x| x.line as u32))
}

#[unsafe(no_mangle)]
pub extern "C" fn code_error_col() -> u32 {
    query(0, |e| e.code_error().map_or(0, |x| x.col as u32))
}

#[unsafe(no_mangle)]
pub extern "C" fn code_error_ptr() -> *const u8 {
    query(std::ptr::null(), |e| {
        e.code_error().map_or(std::ptr::null(), |x| x.msg.as_ptr())
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn code_error_len() -> u32 {
    query(0, |e| e.code_error().map_or(0, |x| x.msg.len() as u32))
}

/// Synth `s`'s code (0 bytes for none); its length, then `code_text_ptr`.
#[unsafe(no_mangle)]
pub extern "C" fn code_text(s: u32) -> u32 {
    query(0, |e| e.code_text(s as usize).len() as u32)
}

#[unsafe(no_mangle)]
pub extern "C" fn code_text_ptr() -> *const u8 {
    query(std::ptr::null(), |e| e.code_text_buf().as_ptr())
}

/// Modular synth `s`'s knob list (#329, `Engine::knob_list`); its length,
/// read from `knob_list_ptr`.
#[unsafe(no_mangle)]
pub extern "C" fn knob_list(s: u32) -> u32 {
    query(0, |e| e.knob_list(s as usize).len() as u32)
}

#[unsafe(no_mangle)]
pub extern "C" fn knob_list_ptr() -> *const u8 {
    query(std::ptr::null(), |e| e.knob_list_buf().as_ptr())
}

/// Address and length of track `t`'s name.
#[unsafe(no_mangle)]
pub extern "C" fn track_name_ptr(t: u32) -> *const u8 {
    query(std::ptr::null(), |e| {
        e.song()
            .tracks
            .get(t as usize)
            .map_or(std::ptr::null(), |x| x.name.as_ptr())
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn track_name_len(t: u32) -> u32 {
    query(0, |e| {
        e.song()
            .tracks
            .get(t as usize)
            .map_or(0, |x| x.name.len() as u32)
    })
}

// Each track's patch and the song's settings (#213), for the composer's picker.

/// Track `t`'s factory preset (its setting's, when it plays one), −1 without.
#[unsafe(no_mangle)]
pub extern "C" fn track_preset(t: u32) -> i32 {
    query(-1, |e| {
        e.song()
            .tracks
            .get(t as usize)
            .and_then(|x| x.preset)
            .map_or(-1, |p| p as i32)
    })
}

/// The song setting track `t` plays, −1 without.
#[unsafe(no_mangle)]
pub extern "C" fn track_setting(t: u32) -> i32 {
    query(-1, |e| {
        e.song()
            .tracks
            .get(t as usize)
            .and_then(|x| x.setting)
            .map_or(-1, |i| i32::try_from(i).unwrap_or(-1))
    })
}

/// 1 when `model` plays a track of `kind` (0 drums, 1 synth, 2 sampler), the
/// rule a track line is checked by; the picker offers only those (#213).
#[unsafe(no_mangle)]
pub extern "C" fn model_fits(kind: u32, model: u32) -> u32 {
    let kind = match kind {
        0 => Kind::Drums,
        1 => Kind::Synth,
        2 => Kind::Sampler,
        _ => return 0,
    };
    u32::from(
        crate::mono::model::Model::from_id(model).is_some_and(|m| crate::song::fits(kind, Some(m))),
    )
}

/// Print the mixer as it is into the song as mixer lines (ADR-0018).
#[unsafe(no_mangle)]
pub extern "C" fn song_write_mixer() {
    with_engine(Engine::write_mixer);
}

/// A track edit (see `Engine::track_edit`): 0 when done, −1 when refused.
#[unsafe(no_mangle)]
pub extern "C" fn track_edit(op: u32, t: u32, a: u32) -> i32 {
    query(-1, |e| if e.track_edit(op, t, a) { 0 } else { -1 })
}

#[unsafe(no_mangle)]
pub extern "C" fn song_settings() -> u32 {
    query(0, |e| e.song().settings.len() as u32)
}

/// Address and length of setting `i`'s name.
#[unsafe(no_mangle)]
pub extern "C" fn setting_name_ptr(i: u32) -> *const u8 {
    query(std::ptr::null(), |e| {
        e.song()
            .settings
            .get(i as usize)
            .map_or(std::ptr::null(), |x| x.name.as_ptr())
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn setting_name_len(i: u32) -> u32 {
    query(0, |e| {
        e.song()
            .settings
            .get(i as usize)
            .map_or(0, |x| x.name.len() as u32)
    })
}

/// The factory preset setting `i` starts from, −1 without.
#[unsafe(no_mangle)]
pub extern "C" fn setting_preset(i: u32) -> i32 {
    query(-1, |e| {
        e.song()
            .settings
            .get(i as usize)
            .map_or(-1, |x| x.preset as i32)
    })
}

/// What track `t`'s clips hold: 0 drum lanes, 1 notes, 2 lanes or notes (a sampler).
#[unsafe(no_mangle)]
pub extern "C" fn track_kind(t: u32) -> u32 {
    query(0, |e| {
        e.song().tracks.get(t as usize).map_or(0, |x| match x.kind {
            Kind::Drums => 0,
            Kind::Synth => 1,
            Kind::Sampler => 2,
        })
    })
}

/// Track `t`'s mute and solo (#355): bit 0 muted, bit 1 soloed.
#[unsafe(no_mangle)]
pub extern "C" fn track_flags(t: u32) -> u32 {
    query(0, |e| {
        e.song()
            .tracks
            .get(t as usize)
            .map_or(0, |x| u32::from(x.mute) | u32::from(x.solo) << 1)
    })
}

/// Mute and solo track `t` (#355), bits as `track_flags`: 0 when done, −1
/// for no such track.
#[unsafe(no_mangle)]
pub extern "C" fn set_track_flags(t: u32, flags: u32) -> i32 {
    query(-1, |e| {
        if e.set_track_flags(t as usize, flags & 1 != 0, flags & 2 != 0) {
            0
        } else {
            -1
        }
    })
}

/// Play song track `t` on `synth`; an unknown synth (e.g. 255) mutes it.
#[unsafe(no_mangle)]
pub extern "C" fn song_route(t: u32, synth: u32) {
    with_engine(|e| e.song_route(t as usize, Some(synth as usize)));
}

/// The synth track `t` plays on, 255 when muted.
#[unsafe(no_mangle)]
pub extern "C" fn song_routed(t: u32) -> u32 {
    query(255, |e| e.song_routed(t as usize).map_or(255, |s| s as u32))
}

/// Clips in the song.
#[unsafe(no_mangle)]
pub extern "C" fn song_clips() -> u32 {
    query(0, |e| e.song().clips.len() as u32)
}

/// Address and length of clip `f`'s name.
#[unsafe(no_mangle)]
pub extern "C" fn clip_name_ptr(f: u32) -> *const u8 {
    query(std::ptr::null(), |e| {
        e.song()
            .clips
            .get(f as usize)
            .map_or(std::ptr::null(), |x| x.name.as_ptr())
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn clip_name_len(f: u32) -> u32 {
    query(0, |e| {
        e.song()
            .clips
            .get(f as usize)
            .map_or(0, |x| x.name.len() as u32)
    })
}

/// The track clip `f` plays on.
#[unsafe(no_mangle)]
pub extern "C" fn clip_track(f: u32) -> u32 {
    query(0, |e| {
        e.song().clips.get(f as usize).map_or(0, |x| x.track as u32)
    })
}

/// Address and length of clip `f`'s line of notes as printed; empty for a
/// drum clip. `clip_bars` is how many bars before it repeats.
#[unsafe(no_mangle)]
pub extern "C" fn clip_notes_ptr(f: u32) -> *const u8 {
    query(std::ptr::null(), |e| {
        e.song()
            .clips
            .get(f as usize)
            .and_then(|x| x.notes.as_ref())
            .map_or(std::ptr::null(), |n| n.text.as_ptr())
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn clip_notes_len(f: u32) -> u32 {
    query(0, |e| {
        e.song()
            .clips
            .get(f as usize)
            .and_then(|x| x.notes.as_ref())
            .map_or(0, |n| n.text.len() as u32)
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn clip_bars(f: u32) -> u32 {
    query(0, |e| {
        e.song()
            .clips
            .get(f as usize)
            .and_then(|x| x.notes.as_ref())
            .map_or(0, |n| n.bars)
    })
}

/// The chords clip `f` plays, named at each change (#634): `1.1 a:m7 i7 |
/// 2.1 d:9`, empty for none; its length, then `clip_chords_ptr`.
#[unsafe(no_mangle)]
pub extern "C" fn clip_chords(f: u32) -> u32 {
    query(0, |e| e.clip_chords(f as usize).len() as u32)
}

#[unsafe(no_mangle)]
pub extern "C" fn clip_chords_ptr() -> *const u8 {
    query(std::ptr::null(), |e| e.clip_chords_buf().as_ptr())
}

/// Notes clip `f` plays, and the start (in ticks, 48 to a bar), length,
/// MIDI note and accent (0 or 1) of note `k`.
#[unsafe(no_mangle)]
pub extern "C" fn clip_events(f: u32) -> u32 {
    query(0, |e| e.clip_events(f as usize).len() as u32)
}

fn with_event(f: u32, k: u32, get: impl FnOnce(&crate::notes::Event) -> u32) -> u32 {
    query(0, |e| {
        e.clip_events(f as usize).get(k as usize).map_or(0, get)
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn event_start(f: u32, k: u32) -> u32 {
    with_event(f, k, |ev| ev.start)
}

#[unsafe(no_mangle)]
pub extern "C" fn event_len(f: u32, k: u32) -> u32 {
    with_event(f, k, |ev| ev.len)
}

#[unsafe(no_mangle)]
pub extern "C" fn event_note(f: u32, k: u32) -> u32 {
    with_event(f, k, |ev| u32::from(ev.note))
}

#[unsafe(no_mangle)]
pub extern "C" fn event_accent(f: u32, k: u32) -> u32 {
    with_event(f, k, |ev| u32::from(ev.accent))
}

/// 1 when clip `f` is a generator call (euclid, arp, walk, markov, mutate)
/// or a signal (#620):
/// its notes cannot be edited until it is frozen.
#[unsafe(no_mangle)]
pub extern "C" fn clip_generated(f: u32) -> u32 {
    query(0, |e| {
        e.song()
            .clips
            .get(f as usize)
            .and_then(|x| x.notes.as_ref())
            .map_or(0, |n| {
                u32::from(matches!(
                    n.seq,
                    crate::notes::Seq::Generated(_)
                        | crate::notes::Seq::Euclid(..)
                        | crate::notes::Seq::Signal(_)
                ))
            })
    })
}

fn edit(f: u32, op: crate::notes::Edit) -> i32 {
    query(-1, |e| if e.edit_note(f as usize, op) { 0 } else { -1 })
}

/// Add a sixteenth note `note` at `tick` of clip `f`, make its length
/// `len` ticks, or remove it: 0 when done, −1 when the song does not take it.
#[unsafe(no_mangle)]
pub extern "C" fn note_add(f: u32, tick: u32, note: u32) -> i32 {
    match u8::try_from(note) {
        Ok(note) => edit(f, crate::notes::Edit::Add { tick, note }),
        Err(_) => -1,
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn note_remove(f: u32, tick: u32, note: u32) -> i32 {
    match u8::try_from(note) {
        Ok(note) => edit(f, crate::notes::Edit::Remove { tick, note }),
        Err(_) => -1,
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn note_len(f: u32, tick: u32, note: u32, len: u32) -> i32 {
    match u8::try_from(note) {
        Ok(note) => edit(f, crate::notes::Edit::Len { tick, note, len }),
        Err(_) => -1,
    }
}

/// Whether clip `f` makes new events every cycle.
#[unsafe(no_mangle)]
pub extern "C" fn clip_live(f: u32) -> u32 {
    query(0, |e| {
        e.song()
            .clips
            .get(f as usize)
            .map_or(0, |x| u32::from(x.live))
    })
}

/// Replace clip `f`'s generator call with the events it is playing, as
/// notes: 0 when done, −1 when it is not a generated clip or the events
/// do not fit the notation. The song is printed again (`song_text_*`).
#[unsafe(no_mangle)]
pub extern "C" fn freeze(f: u32) -> i32 {
    query(-1, |e| if e.freeze(f as usize) { 0 } else { -1 })
}

/// Steps to a bar of drum clip `f` (#353); 16 for an unknown one.
#[unsafe(no_mangle)]
pub extern "C" fn clip_grid(f: u32) -> u32 {
    query(16, |e| {
        e.song().clips.get(f as usize).map_or(16, |x| x.grid)
    })
}

/// Lanes of clip `f`.
#[unsafe(no_mangle)]
pub extern "C" fn clip_lanes(f: u32) -> u32 {
    query(0, |e| {
        e.song()
            .clips
            .get(f as usize)
            .map_or(0, |x| x.lanes.len() as u32)
    })
}

/// The pad lane `l` of clip `f` plays: a `Pad` id, or `PAD_NUMBER` + n for pad n.
#[unsafe(no_mangle)]
pub extern "C" fn lane_pad(f: u32, l: u32) -> u32 {
    with_lane(0, f, l, |lane| lane.pad.id())
}

/// Steps in lane `l` of clip `f`.
#[unsafe(no_mangle)]
pub extern "C" fn lane_steps(f: u32, l: u32) -> u32 {
    with_lane(0, f, l, |lane| lane.steps.len() as u32)
}

/// The words of the song's text playing now (#205); read their (start,
/// length) pairs, in UTF-16 units, from `lit_ptr`. 0 while the song is
/// stopped or a new one waits for its bar.
#[unsafe(no_mangle)]
pub extern "C" fn lit_count() -> u32 {
    query(0, |e| e.lit_count() as u32)
}

/// The spans of the last `lit_count`, two u32 each.
#[unsafe(no_mangle)]
pub extern "C" fn lit_ptr() -> *const u32 {
    query(std::ptr::null(), |e| e.lit_spans().as_ptr())
}

/// How often step `s` of lane `l` of clip `f` plays in its span (#242).
#[unsafe(no_mangle)]
pub extern "C" fn step_ratchet(f: u32, l: u32, s: u32) -> u32 {
    with_lane(1, f, l, |lane| u32::from(lane.ratchet(s as usize)))
}

/// Step `s` of lane `l` of clip `f`: 0 off, 1 hit, 2 accent.
#[unsafe(no_mangle)]
pub extern "C" fn step_level(f: u32, l: u32, s: u32) -> u32 {
    with_lane(0, f, l, |lane| {
        lane.steps.get(s as usize).map_or(0, |st| *st as u32)
    })
}

// --- Clock (spec 002, Req 5) -------------------------------------------------

/// The clock's tempo in BPM, 20..=300.
#[unsafe(no_mangle)]
pub extern "C" fn tempo(bpm: f32) {
    with_engine(|e| e.set_tempo(bpm));
}

/// The clock's swing in percent: 50 is straight, 75 the most.
#[unsafe(no_mangle)]
pub extern "C" fn swing(pct: f32) {
    with_engine(|e| e.set_swing(pct));
}

/// The last sixteenth step the clock fired, −1 before the first.
#[unsafe(no_mangle)]
pub extern "C" fn clock_step() -> i32 {
    query(-1, |e| {
        e.clock()
            .step()
            .map_or(-1, |k| i32::try_from(k).unwrap_or(i32::MAX))
    })
}

// A bounce (#705): the song rendered offline into a stereo WAV, by a worker
// with its own instance. `bounce_start`, then `bounce_step` until
// `bounce_done`, then read `bounce_wav_len` bytes at `bounce_wav_ptr`.

thread_local! {
    static BOUNCE: RefCell<Option<crate::bounce::Bounce>> = const { RefCell::new(None) };
}

/// Stop the song and bounce `bars` of it (0: its own length) at `bits` 16,
/// 24 or 32 (float): the frame its bars end on, a negative `bounce::Error`
/// code, or −5 before `init`. Sizes the whole file now.
#[unsafe(no_mangle)]
pub extern "C" fn bounce_start(bars: u32, bits: u32) -> i32 {
    BOUNCE.with(|cell| {
        let Ok(mut slot) = cell.try_borrow_mut() else {
            return -9;
        };
        // The last file goes before the next is sized.
        *slot = None;
        let Some(format) = crate::bounce::Format::from_bits(bits) else {
            return crate::bounce::Error::Unsupported.code();
        };
        query(-5, |e| {
            match crate::bounce::Bounce::start(e, u64::from(bars), format) {
                Ok(b) => {
                    let end = i32::try_from(b.end()).unwrap_or(i32::MAX);
                    *slot = Some(b);
                    end
                }
                Err(err) => err.code(),
            }
        })
    })
}

/// Render up to `blocks` blocks (at most `bounce::MAX_STEP`): the frames
/// rendered so far, 0 without a bounce.
#[unsafe(no_mangle)]
pub extern "C" fn bounce_step(blocks: u32) -> u32 {
    BOUNCE.with(|cell| {
        let Ok(mut slot) = cell.try_borrow_mut() else {
            return 0;
        };
        let Some(b) = slot.as_mut() else {
            return 0;
        };
        with_engine(|e| b.step(e, blocks as usize));
        u32::try_from(b.frames()).unwrap_or(u32::MAX)
    })
}

/// Run `f` on the bounce, or `default` without one.
fn bounced<R>(default: R, f: impl FnOnce(&crate::bounce::Bounce) -> R) -> R {
    BOUNCE.with(|cell| {
        cell.try_borrow()
            .ok()
            .and_then(|b| b.as_ref().map(f))
            .unwrap_or(default)
    })
}

/// 1 once the tail has rung out.
#[unsafe(no_mangle)]
pub extern "C" fn bounce_done() -> u32 {
    bounced(0, |b| u32::from(b.done()))
}

/// The loudest sample so far, linear.
#[unsafe(no_mangle)]
pub extern "C" fn bounce_peak() -> f32 {
    bounced(0.0, crate::bounce::Bounce::peak)
}

/// The WAV's length in bytes so far; a whole file at any point.
#[unsafe(no_mangle)]
pub extern "C" fn bounce_wav_len() -> u32 {
    bounced(0, |b| b.wav().len() as u32)
}

/// The WAV's bytes; null without a bounce.
#[unsafe(no_mangle)]
pub extern "C" fn bounce_wav_ptr() -> *const u8 {
    bounced(std::ptr::null(), |b| b.wav().as_ptr())
}

// The Spectral Lab (ADR-0017, spec 009 Req 7). It needs no engine either:
// the lab's worker holds its own instance and calls these, `spectral_buf(len)`,
// write the WAV, `spectral_analyse`, then reads the tracks and renders.

thread_local! {
    static LAB: RefCell<crate::analysis::lab::Lab> = RefCell::new(crate::analysis::lab::Lab::default());
}

/// Size the WAV buffer to analyse and return its address; null if too long.
#[unsafe(no_mangle)]
pub extern "C" fn spectral_buf(len: u32) -> *mut u8 {
    LAB.with(|cell| match cell.try_borrow_mut() {
        Ok(mut lab) => lab
            .buffer(len as usize)
            .map_or(std::ptr::null_mut(), |b| b.as_mut_ptr()),
        Err(_) => std::ptr::null_mut(),
    })
}

/// Analyse the buffer at `rate` with a `window` and `hop`, with noise per
/// partial when `noise` is 1 (spec 010 Req 2): the frame count, a negative
/// `sample::Error` code, or an `analysis::Error` code minus 10.
#[unsafe(no_mangle)]
pub extern "C" fn spectral_analyse(rate: f32, window: u32, hop: u32, noise: u32) -> i32 {
    LAB.with(|cell| match cell.try_borrow_mut() {
        Ok(mut lab) => lab.analyse(rate, window as usize, hop as usize, noise == 1),
        Err(_) => -9,
    })
}

/// How many values `spectral_tracks_ptr` points at.
#[unsafe(no_mangle)]
pub extern "C" fn spectral_tracks_len() -> u32 {
    LAB.with(|cell| cell.try_borrow().map_or(0, |lab| lab.tracks().len() as u32))
}

/// The tracks: per track its start frame, length n, n frequencies, n amplitudes.
#[unsafe(no_mangle)]
pub extern "C" fn spectral_tracks_ptr() -> *const f32 {
    LAB.with(|cell| {
        cell.try_borrow()
            .map_or(std::ptr::null(), |lab| lab.tracks().as_ptr())
    })
}

/// Resynthesise the `n` loudest tracks (0 all), shifted by `ratio` and
/// stretched by `stretch`, as a WAV: its length in bytes, 0 without an analysis.
#[unsafe(no_mangle)]
pub extern "C" fn spectral_render(n: u32, ratio: f32, stretch: f32) -> u32 {
    LAB.with(|cell| {
        cell.try_borrow_mut()
            .map_or(0, |mut lab| lab.render(n as usize, ratio, stretch) as u32)
    })
}

/// Resynthesise the `n` loudest tracks (0 all) at `root`, stretched by
/// `stretch`, as a WAV marked with that root (#520): its length in bytes.
#[unsafe(no_mangle)]
pub extern "C" fn spectral_render_at(n: u32, root: u32, stretch: f32) -> u32 {
    let root = u8::try_from(root.min(127)).unwrap_or(60);
    LAB.with(|cell| {
        cell.try_borrow_mut()
            .map_or(0, |mut lab| lab.render_at(n as usize, root, stretch) as u32)
    })
}

/// The last `spectral_render`'s WAV bytes.
#[unsafe(no_mangle)]
pub extern "C" fn spectral_wav_ptr() -> *const u8 {
    LAB.with(|cell| {
        cell.try_borrow()
            .map_or(std::ptr::null(), |lab| lab.rendered().as_ptr())
    })
}

/// The spectrogram of the lab's original (`which` 0) or its last resynthesis
/// (1): `spectral_bands()` bytes a frame, read with `spectral_gram_ptr`.
#[unsafe(no_mangle)]
pub extern "C" fn spectral_gram_len(which: u32) -> u32 {
    LAB.with(|cell| {
        cell.try_borrow()
            .map_or(0, |lab| lab.spectrogram(which as usize).len() as u32)
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn spectral_gram_ptr(which: u32) -> *const u8 {
    LAB.with(|cell| {
        cell.try_borrow().map_or(std::ptr::null(), |lab| {
            lab.spectrogram(which as usize).as_ptr()
        })
    })
}

/// Bands per spectrogram frame.
#[unsafe(no_mangle)]
pub extern "C" fn spectral_bands() -> u32 {
    crate::analysis::spectrogram::BANDS as u32
}

/// The buffer as the lab's B, the sound to morph with (spec 010 Req 7): the
/// frame count or a negative code, as `spectral_analyse`.
#[unsafe(no_mangle)]
pub extern "C" fn spectral_analyse_other(rate: f32, window: u32, hop: u32, noise: u32) -> i32 {
    LAB.with(|cell| match cell.try_borrow_mut() {
        Ok(mut lab) => lab.analyse_other(rate, window as usize, hop as usize, noise == 1),
        Err(_) => -9,
    })
}

/// A sound the engine makes from the source in the text buffer (a preset at
/// a note, or Plaits macros; spec 010 Req 8), as A (`which` 0) or B (1): the
/// frame count, or −1 for a source that is not one of those.
#[unsafe(no_mangle)]
pub extern "C" fn spectral_generate(
    which: u32,
    rate: f32,
    window: u32,
    hop: u32,
    noise: u32,
) -> i32 {
    LAB.with(|cell| match cell.try_borrow_mut() {
        Ok(mut lab) => lab.generate(
            which as usize,
            rate,
            window as usize,
            hop as usize,
            noise == 1,
        ),
        Err(_) => -9,
    })
}

/// Forget the lab's B.
#[unsafe(no_mangle)]
pub extern "C" fn spectral_other_clear() {
    LAB.with(|cell| {
        if let Ok(mut lab) = cell.try_borrow_mut() {
            lab.clear_other();
        }
    });
}

/// Set the lab's morph position `id` (`analysis::lab::MPITCH` …, spec 010 Req 7) to `v`.
#[unsafe(no_mangle)]
pub extern "C" fn spectral_morph(id: u32, v: f32) {
    LAB.with(|cell| {
        if let Ok(mut lab) = cell.try_borrow_mut() {
            lab.set_morph(id as usize, v);
        }
    });
}

/// Set the lab's transform `id` (`analysis::lab::STRETCH` …, spec 010 Req 4)
/// to `v`; the next render, table and spectrogram use it.
#[unsafe(no_mangle)]
pub extern "C" fn spectral_set(id: u32, v: f32) {
    LAB.with(|cell| {
        if let Ok(mut lab) = cell.try_borrow_mut() {
            lab.set(id as usize, v);
        }
    });
}

/// The analysed sound as a PPG wavetable (spec 010 Req 9): the number of
/// values at `spectral_values_ptr`, 0 when nothing is voiced.
#[unsafe(no_mangle)]
pub extern "C" fn spectral_table() -> u32 {
    LAB.with(|cell| {
        cell.try_borrow_mut()
            .map_or(0, |mut lab| lab.table().len() as u32)
    })
}

/// The original's attack as a D-50 PCM sample (spec 010 Req 10): the number of
/// values at `spectral_values_ptr`.
#[unsafe(no_mangle)]
pub extern "C" fn spectral_attack() -> u32 {
    LAB.with(|cell| {
        cell.try_borrow_mut()
            .map_or(0, |mut lab| lab.attack().len() as u32)
    })
}

/// Size the lab's text buffer for `len` bytes and return it: the source a recipe names.
#[unsafe(no_mangle)]
pub extern "C" fn spectral_text_buf(len: u32) -> *mut u8 {
    LAB.with(|cell| match cell.try_borrow_mut() {
        Ok(mut lab) => lab
            .text_buffer(len as usize)
            .map_or(std::ptr::null_mut(), |b| b.as_mut_ptr()),
        Err(_) => std::ptr::null_mut(),
    })
}

/// The recipe line (ADR-0033) of the lab's table (`kind` 0) or attack (1) into
/// user slot `slot`, from the source in the text buffer: its length in bytes at
/// `spectral_recipe_ptr`, 0 for a source or slot that is not one.
#[unsafe(no_mangle)]
pub extern "C" fn spectral_recipe(kind: u32, slot: u32) -> u32 {
    let kind = if kind == 0 {
        crate::song::recipe::Kind::Table
    } else {
        crate::song::recipe::Kind::Attack
    };
    LAB.with(|cell| {
        cell.try_borrow_mut().map_or(0, |mut lab| {
            let line = lab.recipe_from_text(kind, slot as usize);
            lab.set_recipe_line(line).len() as u32
        })
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn spectral_recipe_ptr() -> *const u8 {
    LAB.with(|cell| {
        cell.try_borrow()
            .map_or(std::ptr::null(), |lab| lab.recipe_line().as_ptr())
    })
}

/// The values of the last `spectral_table` or `spectral_attack`.
#[unsafe(no_mangle)]
pub extern "C" fn spectral_values_ptr() -> *const f32 {
    LAB.with(|cell| {
        cell.try_borrow()
            .map_or(std::ptr::null(), |lab| lab.values().as_ptr())
    })
}

/// The original's root note, where its table and attack play at their own pitch.
#[unsafe(no_mangle)]
pub extern "C" fn spectral_root() -> u32 {
    LAB.with(|cell| cell.try_borrow().map_or(60, |lab| u32::from(lab.root())))
}

// User wavetables and attacks on the main engine (spec 010 Req 9-10): size the
// buffer with `user_buf(len)`, write the values, then load them into a slot.

/// Size the buffer for `len` values and return its address; null when too long.
#[unsafe(no_mangle)]
pub extern "C" fn user_buf(len: u32) -> *mut f32 {
    query(std::ptr::null_mut(), |e| {
        e.user_buffer(len as usize)
            .map_or(std::ptr::null_mut(), |b| b.as_mut_ptr())
    })
}

/// Load the buffer as user wavetable `slot` (0-7; the PPG's table 8 + slot):
/// 0, or a negative `table::UserError` code (−5 before `init`).
#[unsafe(no_mangle)]
pub extern "C" fn table_load(slot: u32) -> i32 {
    query(-5, |e| {
        e.load_user_table(slot as usize)
            .map_or_else(|err| err.code(), |()| 0)
    })
}

/// Load the buffer as user attack `slot` (0-7; the D-50's PCM 9 + slot), its
/// own pitch MIDI note `root`: 0, or a negative code as `table_load`.
#[unsafe(no_mangle)]
pub extern "C" fn attack_load(slot: u32, root: u32) -> i32 {
    let root = u8::try_from(root.min(127)).unwrap_or(60);
    query(-5, |e| {
        e.load_user_attack(slot as usize, root)
            .map_or_else(|err| err.code(), |()| 0)
    })
}

/// As `attack_load`, for values made at `rate` (#705): the export's engine
/// may run at another rate than the app's that made them.
#[unsafe(no_mangle)]
pub extern "C" fn attack_load_at(slot: u32, root: u32, rate: f32) -> i32 {
    let root = u8::try_from(root.min(127)).unwrap_or(60);
    query(-5, |e| {
        e.load_user_attack_at(slot as usize, root, rate)
            .map_or_else(|err| err.code(), |()| 0)
    })
}

// A live spectrum of one synth's output for its faceplate (#519): the view
// names the synth, and the worklet reads the bands where it reads the meters.

/// Watch synth `s`'s output, or nothing when `s` is negative or past the synths.
#[unsafe(no_mangle)]
pub extern "C" fn spectrum_watch(s: i32) {
    with_engine(|e| {
        let synth = usize::try_from(s).ok().filter(|s| *s < SYNTHS);
        e.spectrum.watch(synth);
    });
}

/// Transform the watched synth's last samples: the number of bands at
/// `spectrum_ptr`, 0 when nothing is watched.
#[unsafe(no_mangle)]
pub extern "C" fn spectrum_compute() -> u32 {
    query(0, |e| {
        if e.spectrum.watched().is_none() {
            return 0;
        }
        e.spectrum.compute().len() as u32
    })
}

/// The bands of the last `spectrum_compute`, in dB.
#[unsafe(no_mangle)]
pub extern "C" fn spectrum_ptr() -> *const f32 {
    ENGINE.with(|cell| match cell.try_borrow() {
        Ok(guard) => guard
            .as_ref()
            .map_or(std::ptr::null(), |e| e.spectrum.bands().as_ptr()),
        Err(_) => std::ptr::null(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::drums::Pad;

    #[test]
    fn a_synths_spectrum_through_the_abi() {
        init(48_000.0);
        assert_eq!(spectrum_compute(), 0, "nothing watched");
        spectrum_watch(0);
        note_on(0, 69, 1.0);
        for _ in 0..40 {
            query((), |e| e.render(BLOCK));
        }
        let n = spectrum_compute();
        assert_eq!(n as usize, crate::spectrum::BANDS);
        assert!(!spectrum_ptr().is_null());
        let loudest = query(f32::MIN, |e| {
            e.spectrum.bands().iter().copied().fold(f32::MIN, f32::max)
        });
        assert!(loudest > -40.0, "a held note shows: {loudest}");
        spectrum_watch(-1);
        assert_eq!(spectrum_compute(), 0);
    }

    #[test]
    fn completion_through_the_abi() {
        let text = "tempo 1\nsca";
        assert!(!lex_buf(text.len() as u32).is_null());
        LEX.with(|cell| cell.borrow_mut().0.copy_from_slice(text.as_bytes()));
        let n = complete(11);
        let out = COMPLETE.with(|cell| cell.borrow().clone());
        assert_eq!(out.len(), n as usize);
        assert_eq!(out, "8\t11\t\t\n1\tscale\tscale <root> <mode>\n");
        assert!(!complete_ptr().is_null());
        let code = "Sin";
        assert!(!lex_buf(code.len() as u32).is_null());
        LEX.with(|cell| cell.borrow_mut().0.copy_from_slice(code.as_bytes()));
        let n = sc_complete(3);
        let out = COMPLETE.with(|cell| cell.borrow().clone());
        assert_eq!(out.len(), n as usize);
        assert_eq!(out, "0\t3\t\t\n8\tSinOsc\ta sine\n");
        // Not UTF-8: nothing to replace, nothing offered.
        assert!(!lex_buf(1).is_null());
        LEX.with(|cell| cell.borrow_mut().0[0] = 0xff);
        assert_eq!(complete(1), 6);
    }

    #[test]
    fn user_tables_and_attacks_through_the_abi() {
        init(48_000.0);
        let n = crate::table::WAVES * crate::table::WAVE_LEN;
        assert!(user_buf(10_000_000).is_null());
        assert!(!user_buf(n as u32).is_null());
        assert_eq!(table_load(0), 0);
        assert_eq!(table_load(8), crate::table::UserError::NoSlot.code());
        assert!(!user_buf(100).is_null());
        assert_eq!(table_load(1), crate::table::UserError::BadSize.code());
        assert_eq!(attack_load(0, 60), 0);
        assert!(query(false, |e| e.user_tables.has_table(0)));
        assert!(!query(true, |e| e.user_tables.has_table(1)));
    }

    #[test]
    fn analysis_through_the_abi() {
        let x: Vec<f32> = (0..12_000)
            .map(|i| 0.5 * (std::f32::consts::TAU * 440.0 * i as f32 / 48_000.0).sin())
            .collect();
        let wav = sample::test_wav(48_000, &x, None);
        assert!(spectral_buf(sample::MAX_WAV as u32 + 1).is_null());
        assert!(!spectral_buf(wav.len() as u32).is_null());
        LAB.with(|cell| {
            cell.borrow_mut()
                .buffer(wav.len())
                .expect("fits")
                .copy_from_slice(&wav)
        });
        assert_eq!(spectral_analyse(48_000.0, 2048, 256, 0), 12_000 / 256 + 1);
        assert!(spectral_tracks_len() > 2 && !spectral_tracks_ptr().is_null());
        let bytes = spectral_render(0, 1.0, 1.0);
        assert!(bytes as usize >= 44 + 4 * 12_000);
        assert!(!spectral_wav_ptr().is_null());
        assert_eq!(
            spectral_render_at(0, 67, 1.0),
            bytes,
            "a key keeps the length"
        );
        assert_eq!(spectral_analyse(48_000.0, 2048, 0, 0), -13);
        assert_eq!(spectral_render(0, 1.0, 1.0), 0);
    }

    #[test]
    fn samples_load_through_the_abi() {
        init(48_000.0);
        assert!(sample_buf(sample::MAX_WAV as u32 + 1).is_null());
        // Three 16-bit mono frames.
        let mut file = b"RIFF".to_vec();
        let body: Vec<u8> = [
            &b"WAVEfmt "[..],
            &16u32.to_le_bytes(),
            &1u16.to_le_bytes(),
            &1u16.to_le_bytes(),
            &48_000u32.to_le_bytes(),
            &96_000u32.to_le_bytes(),
            &2u16.to_le_bytes(),
            &16u16.to_le_bytes(),
            &b"data"[..],
            &6u32.to_le_bytes(),
            &[0, 0, 0, 64, 0, 192],
        ]
        .concat();
        file.extend((body.len() as u32).to_le_bytes());
        file.extend(body);
        assert!(!sample_buf(file.len() as u32).is_null());
        query((), |e| {
            e.sample_buffer(file.len())
                .expect("fits")
                .copy_from_slice(&file)
        });
        assert_eq!(sample_load(2), 3);
        assert_eq!(sample_frames(2), 3);
        assert_eq!(sample_root(2), 60);
        assert_eq!(sample_used(), 3);
        assert_eq!(sample_load(sample_slots()), -7);
        assert_eq!(sample_peaks(2, 2), 4);
        assert!(!peaks_ptr().is_null());
        assert_eq!(sample_peaks(9, 2), 0, "an empty slot has no peaks");
        assert_eq!(wavetable_sketch(64), 16 * 64 * 64, "the user tables too");
        zone_set(0, 5, 0, 2.0);
        zone_set(0, 5, 1, 40.0);
        assert_eq!(zone_get(0, 5, 0), 2.0);
        assert_eq!(zone_get(0, 5, 1), 40.0);
        assert_eq!(zone_get(0, 6, 0), -1.0, "an untouched zone is empty");
        assert_eq!(zone_get(99, 0, 0), 0.0);
        assert_eq!(zone_get(0, 0, 99), 0.0);
        zones_clear(0);
        assert_eq!(zone_get(0, 5, 0), -1.0);
        assert_eq!((pad_count(), pad_fields()), (16, 10));
        pad_set(1, 3, 0, 2.0);
        pad_set(1, 3, 3, -0.5);
        assert_eq!(pad_get(1, 3, 0), 2.0);
        assert_eq!(pad_get(1, 3, 3), -0.5);
        assert_eq!(pad_get(1, 4, 0), -1.0, "an untouched pad has no sample");
        assert_eq!(pad_get(99, 0, 0), 0.0);
        assert_eq!(pad_get(1, 3, 99), 0.0);
        pads_clear(1);
        assert_eq!(pad_get(1, 3, 0), -1.0);
        sample_clear(2);
        assert_eq!(sample_frames(2), 0);
        assert_eq!(sample_root(2), 255);
        assert_eq!(sample_used(), 0);
    }

    #[test]
    fn exports_are_no_ops_before_init() {
        process(128);
        note_on(0, 60, 1.0);
        set_param(0, 0, 1.0);
        mono_preset(0, 1);
        assert_eq!(param_value(0, Param::Cutoff as u32), 0.0);
        assert_eq!(active_voices(), 0);
        assert!(out_ptr().is_null());
        assert!(meters_ptr().is_null());
        meters_clear();
    }

    #[test]
    fn parameters_and_presets_through_the_abi() {
        init(48_000.0);
        assert_eq!(param_count() as usize, Param::ALL.len());
        let cutoff = Param::Cutoff as u32;
        set_param(0, cutoff, 1.0e9);
        assert_eq!(param_value(0, cutoff), 20_000.0, "clamped");
        set_param(0, cutoff, f32::NAN);
        assert_eq!(param_value(0, cutoff), 20.0, "NaN is the lower bound");
        assert_eq!(param_value(0, u32::MAX), 0.0, "unknown id");
        let all = |synth| {
            Param::ALL
                .iter()
                .map(|(p, _)| param_value(synth, *p as u32))
                .collect::<Vec<_>>()
        };
        let before = all(0);
        mono_preset(0, u32::MAX);
        assert_eq!(all(0), before, "an unknown preset is ignored");
        mono_preset(0, Preset::Lead as u32);
        assert_ne!(all(0), before);
        assert_eq!(active_voices(), 0);
        note_on(0, 60, 1.0);
        note_on(1, 64, 1.0);
        process(128);
        assert_eq!(active_voices(), 2);
    }

    #[test]
    fn a_build_id_is_the_first_eight_hex_digits_or_zero() {
        assert_eq!(parse("abc12345", 16), 0xabc1_2345);
        assert_eq!(parse("ABC12345ffff", 16), 0xabc1_2345);
        assert_eq!(parse("7c6ffe4", 16), 0x07c6_ffe4);
        assert_eq!(parse("dirty", 16), 0);
        assert_eq!(parse("", 16), 0);
        assert_eq!(parse("30", 10), 30);
        assert_eq!(parse("3a", 10), 0);
    }

    #[test]
    fn exports_drive_the_engine() {
        init(48_000.0);
        assert!(!out_ptr().is_null());
        assert!(!meters_ptr().is_null());
        assert_eq!(meters_len() as usize, METERS);
        note_on(0, 69, 1.0);
        note_on(3, 69, 1.0);
        note_on(99, 69, 1.0); // unknown synth: ignored
        process(128);
        assert_eq!(query(0, |e| e.active_voices()), 2);
        assert_eq!(synth_count(), 16);
        assert_eq!(model_count() as usize, crate::mono::model::Model::ALL.len());
        assert_eq!(strip_count(), 24);
        let [major, minor, patch] = env!("CARGO_PKG_VERSION")
            .split('.')
            .map(|n| n.parse::<u32>().unwrap())
            .collect::<Vec<_>>()[..]
        else {
            panic!("a major.minor.patch version")
        };
        assert_eq!(version_code(), major * 10_000 + minor * 100 + patch);
        set_param(3, Param::Cutoff as u32, 300.0);
        assert_eq!(param_value(3, Param::Cutoff as u32), 300.0);
        assert_ne!(param_value(0, Param::Cutoff as u32), 300.0);
        synth_reset(3);
        assert_eq!(
            param_value(3, Param::Cutoff as u32),
            param_value(0, Param::Cutoff as u32)
        );
    }

    #[test]
    fn midi_import_and_the_transport_through_the_abi() {
        init(48_000.0);
        assert_eq!(midi_import(), -1); // empty buffer: not MIDI
        let bytes = include_bytes!("../../../examples/scores/canon.mid");
        let ptr = midi_buf(bytes.len() as u32);
        assert!(!ptr.is_null());
        query((), |e| {
            e.midi_buffer(bytes.len())
                .expect("fits")
                .copy_from_slice(bytes)
        });
        assert_eq!(midi_import(), 4);
        assert_eq!(song_routed(3), 3, "the fourth track plays on synth 3");
        song_play();
        process(128);
        assert_eq!((song_playing(), clock_step()), (1, 0));
        song_pause();
        process(128);
        assert_eq!(
            (song_playing(), clock_step()),
            (0, 0),
            "pause holds the place"
        );
        song_play();
        song_stop();
        assert_eq!(song_playing(), 0);
        assert!(midi_buf(u32::MAX).is_null());
    }

    /// #213: a track's patch and the song's settings through the ABI.
    #[test]
    fn track_patches_through_the_abi() {
        use crate::mono::model::Model;
        init(48_000.0);
        let text = b"track lead synth\n";
        query((), |e| {
            e.song_buffer(text.len())
                .expect("fits")
                .copy_from_slice(text)
        });
        assert_eq!(song_load(), 0);
        assert!(track_preset(0) >= 0, "a picked preset");
        assert_eq!((track_setting(0), song_settings()), (-1, 0));
        assert_eq!(track_edit(0, 0, Preset::MiniBass as u32), 0);
        assert_eq!(track_preset(0), Preset::MiniBass as i32);
        assert_eq!(
            track_edit(0, 0, Preset::Kit808 as u32),
            -1,
            "not on a synth track"
        );
        assert_eq!(track_edit(2, 0, 0), 0, "saved as a setting");
        assert_eq!((song_settings(), track_setting(0)), (1, 0));
        assert_eq!(setting_name_len(0), 4, "lead");
        assert!(!setting_name_ptr(0).is_null());
        assert_eq!(setting_preset(0), Preset::MiniBass as i32);
        assert_eq!(
            (setting_preset(5), track_preset(9), track_setting(9)),
            (-1, -1, -1)
        );
        assert_eq!(model_fits(1, Model::Minimoog as u32), 1);
        assert_eq!(model_fits(0, Model::Minimoog as u32), 0);
        assert_eq!(model_fits(0, Model::Tr909 as u32), 1);
        assert_eq!(model_fits(2, Model::PadSampler as u32), 1);
        assert_eq!((model_fits(3, 0), model_fits(1, 999)), (0, 0));
    }

    #[test]
    fn a_songs_groups_reach_the_view() {
        init(48_000.0);
        let text = b"track kit drums\nstrip kit: Out group2\ngroup 3 band: Level 0.9\n";
        query((), |e| {
            e.song_buffer(text.len())
                .expect("fits")
                .copy_from_slice(text)
        });
        assert_eq!(song_load(), 0);
        assert_eq!(song_groups(), 0b110, "group 2 routed to, group 3 a line");
    }

    #[test]
    fn a_song_bounces_through_the_abi() {
        init(48_000.0);
        let text =
            b"tempo 240\ntrack kit drums\nclip b = kit\n  bd x...\nscene a 1: b\narrange a\n";
        query((), |e| {
            e.song_buffer(text.len())
                .expect("fits")
                .copy_from_slice(text)
        });
        assert_eq!(song_load(), 0);
        assert_eq!(bounce_start(0, 8), crate::bounce::Error::Unsupported.code());
        assert_eq!(bounce_wav_len(), 0, "a failed start leaves no file");
        assert_eq!(bounce_start(0, 24), 16 * 3_000);
        while bounce_done() == 0 {
            assert!(bounce_step(64) > 0);
        }
        assert!(bounce_peak() > 0.0);
        let wav = BOUNCE.with(|b| b.borrow().as_ref().map(|b| b.wav().to_vec()));
        let wav = wav.expect("a bounce");
        assert_eq!(wav.len(), bounce_wav_len() as usize);
        assert!(!bounce_wav_ptr().is_null());
        let s = sample::parse(&wav, 48_000.0).expect("a WAV");
        assert_eq!(s.frames() as u32, bounce_step(1));
        assert_eq!(song_playing(), 0, "paused at the end");
    }

    #[test]
    fn song_round_trip_through_the_abi() {
        init(48_000.0);
        let text = b"track kit drums\nclip b = kit\n  bd x.X.\n";
        assert!(!song_buf(text.len() as u32).is_null());
        query((), |e| {
            e.song_buffer(text.len())
                .expect("fits")
                .copy_from_slice(text)
        });
        assert_eq!(song_load(), 0);
        assert_eq!((song_error_line(), song_error_len()), (0, 0));
        assert_eq!(
            (song_tracks(), song_clips(), clip_lanes(0), clip_track(0)),
            (1, 1, 1, 0)
        );
        assert_eq!(song_groups(), 0, "no group buses");
        assert_eq!((track_name_len(0), clip_name_len(0)), (3, 1));
        assert_eq!(lane_pad(0, 0), Pad::Bd as u32);
        assert_eq!(lane_steps(0, 0), 4);
        assert_eq!(
            (
                step_level(0, 0, 0),
                step_level(0, 0, 2),
                step_level(0, 0, 9)
            ),
            (1, 2, 0)
        );
        assert_eq!((track_kind(0), clip_notes_len(0), clip_bars(0)), (0, 0, 0));
        assert_eq!((clip_events(0), clip_generated(0), clip_live(0)), (0, 0, 0));
        assert_eq!(note_add(0, 0, 60), -1, "a drum clip takes no notes");
        assert_eq!(song_routed(0), 0, "the first synth becomes the kit");
        song_route(0, 2);
        assert_eq!(song_routed(0), 2);
        assert_eq!(set_step(0, 0, 1, 1), 0);
        assert_eq!(set_step(0, 0, 4, 1), -1);
        assert_eq!(step_level(0, 0, 1), 1);
        assert_eq!((set_ratchet(0, 0, 1, 3), step_ratchet(0, 0, 1)), (0, 3));
        assert_eq!(
            (set_ratchet(0, 0, 3, 2), step_ratchet(0, 0, 3)),
            (-1, 1),
            "a rest"
        );
        assert!(song_text_len() > 0 && !song_text_ptr().is_null());
        query((), |e| {
            e.song_buffer(4).expect("fits").copy_from_slice(b"play")
        });
        assert_eq!(song_load(), -1);
        assert_eq!((song_error_line(), song_error_col()), (1, 1));
        assert!(song_error_len() > 0 && !song_error_ptr().is_null());
        assert_eq!(song_clips(), 1, "the old song stays");
        assert_eq!(
            (song_bars(), song_entry(), song_local()),
            (0, -1, -1),
            "no arrangement"
        );
        // The arranger's calls (#171): a scene, an entry, a toggle, a loop.
        assert_eq!(arr_edit(1, 2, 0, 0), 0, "a new scene of two bars");
        assert_eq!(
            (song_scenes(), arrange_len(), arrange_at(0), scene_bars(0)),
            (1, 1, 0, 2)
        );
        assert_eq!(scene_name_len(0), 5, "part1");
        assert_eq!(scene_has(0, 0, 0), 1, "the first scene holds the clip");
        assert_eq!(arr_edit(0, 0, 0, 0), 0, "the clip out of it");
        assert_eq!(scene_has(0, 0, 0), 0);
        assert_eq!(arr_edit(0, 0, 0, 0), 0, "and back");
        assert_eq!(scene_has(0, 0, 0), 1);
        assert_eq!(arr_edit(6, 1, 2, 0), 0);
        assert_eq!((loop_from(), loop_to(), song_bars()), (1, 2, 2));
        assert_eq!(arr_edit(6, 1, 3, 0), -1, "past the end");
        assert_eq!(arr_edit(9, 0, 0, 0), -1, "no such edit");
        assert_eq!((song_autos(), song_snapshots()), (0, 0));
        assert!(song_buf(u32::MAX).is_null());
        assert_eq!(song_playing(), 0);
        song_play();
        assert_eq!(song_playing(), 1);
        song_stop();
        assert_eq!(song_playing(), 0);
        song_tempo(97.0);
        song_swing(99.0);
        assert_eq!((clock_tempo(), clock_swing()), (97.0, 75.0));
    }
    #[test]
    fn notes_are_read_and_edited_through_the_abi() {
        init(48_000.0);
        let text = b"scale c minor\ntrack t synth\nclip a = t\n  c4:4 e4:4\nclip g = t\n  euclid(3,8) c4\n";
        assert!(!song_buf(text.len() as u32).is_null());
        query((), |e| {
            e.song_buffer(text.len())
                .expect("fits")
                .copy_from_slice(text)
        });
        assert_eq!(song_load(), 0);
        assert_eq!(
            (clip_events(0), clip_generated(0), clip_generated(1)),
            (2, 0, 1)
        );
        assert_eq!(
            (
                event_start(0, 1),
                event_len(0, 1),
                event_note(0, 1),
                event_accent(0, 1)
            ),
            (12, 12, 64, 0)
        );
        assert_eq!(note_add(0, 24, 67), 0);
        assert_eq!(clip_events(0), 3);
        assert_eq!(note_len(0, 24, 67, 9), 0);
        assert_eq!(event_len(0, 2), 9);
        assert_eq!(note_remove(0, 0, 60), 0);
        assert_eq!(note_remove(0, 0, 60), -1);
        assert_eq!(note_add(1, 0, 60), -1, "frozen first");
        assert_eq!(freeze(1), 0);
        assert_eq!((clip_generated(1), note_add(1, 3, 60)), (0, 0));
        let text = query(String::new(), |e| e.song_text().to_string());
        assert!(
            text.contains("clip a = t\n  \"~@12 e4@12 g4@9 ~@15\"\n"),
            "{text}"
        );
    }

    /// Values a confused or hostile view could pass: zero, small ids, the
    /// first past each table, the type's extremes and, for floats, the
    /// non-finite.
    trait Hostile: Copy + 'static {
        const VALUES: &'static [Self];
    }
    impl Hostile for u32 {
        const VALUES: &'static [u32] = &[0, 1, 7, 16, 300, u32::MAX];
    }
    impl Hostile for i32 {
        const VALUES: &'static [i32] = &[i32::MIN, -1, 0, 3, i32::MAX];
    }
    impl Hostile for f32 {
        const VALUES: &'static [f32] = &[0.0, -1.0, 0.5, 1.0e9, f32::NAN, f32::INFINITY];
    }

    /// Call `$r` to set the scene, then the export with every combination of
    /// its arguments' `VALUES`.
    macro_rules! sweep {
        ($r:expr, $f:ident()) => {
            $r();
            std::hint::black_box($f());
        };
        ($r:expr, $f:ident(_)) => {
            $r();
            for &a in Hostile::VALUES {
                std::hint::black_box($f(a));
            }
        };
        ($r:expr, $f:ident(_, _)) => {
            $r();
            for &a in Hostile::VALUES {
                for &b in Hostile::VALUES {
                    std::hint::black_box($f(a, b));
                }
            }
        };
        ($r:expr, $f:ident(_, _, _)) => {
            $r();
            for &a in Hostile::VALUES {
                for &b in Hostile::VALUES {
                    for &c in Hostile::VALUES {
                        std::hint::black_box($f(a, b, c));
                    }
                }
            }
        };
        ($r:expr, $f:ident(_, _, _, _)) => {
            $r();
            for &a in Hostile::VALUES {
                for &b in Hostile::VALUES {
                    for &c in Hostile::VALUES {
                        for &d in Hostile::VALUES {
                            std::hint::black_box($f(a, b, c, d));
                        }
                    }
                }
            }
        };
        ($r:expr, $f:ident(_, _, _, _, _)) => {
            $r();
            for &a in Hostile::VALUES {
                for &b in Hostile::VALUES {
                    for &c in Hostile::VALUES {
                        for &d in Hostile::VALUES {
                            for &e in Hostile::VALUES {
                                std::hint::black_box($f(a, b, c, d, e));
                            }
                        }
                    }
                }
            }
        };
    }

    /// Every export (but `init`), with every combination of hostile
    /// arguments: the audio thread never panics (ADR-0002), so no id,
    /// index or value the view sends may (#535).
    fn sweep_every_export(reset: impl Fn()) {
        sweep!(reset, block_len());
        sweep!(reset, out_ptr());
        sweep!(reset, meters_len());
        sweep!(reset, meters_ptr());
        sweep!(reset, meters_clear());
        sweep!(reset, deck_in_ptr(_));
        sweep!(reset, deck_fed(_));
        sweep!(reset, deck_set(_, _, _));
        sweep!(reset, deck_crossfade(_));
        sweep!(reset, cue_frames(_, _));
        sweep!(reset, cue_into(_));
        sweep!(reset, song_play_in(_));
        sweep!(reset, song_play_in_bar(_, _));
        sweep!(reset, song_bar_entry(_));
        sweep!(reset, song_sync_bar_in(_));
        sweep!(reset, sync_error());
        sweep!(reset, deck_peak(_));
        sweep!(reset, process(_));
        sweep!(reset, set_param(_, _, _));
        sweep!(reset, strip_count());
        sweep!(reset, model_count());
        sweep!(reset, version_code());
        sweep!(reset, build_id());
        sweep!(reset, synth_count());
        sweep!(reset, synth_reset(_));
        sweep!(reset, synth_defaults(_));
        sweep!(reset, param_count());
        sweep!(reset, param_value(_, _));
        sweep!(reset, mono_preset(_, _));
        sweep!(reset, note_on(_, _, _));
        sweep!(reset, midi_in(_, _, _, _));
        sweep!(reset, midi_target(_));
        sweep!(reset, note_off(_, _));
        sweep!(reset, engine_clear());
        sweep!(reset, track_add(_, _));
        sweep!(reset, track_remove(_));
        sweep!(reset, live_only(_));
        sweep!(reset, song_fold());
        sweep!(reset, all_off());
        sweep!(reset, active_voices());
        sweep!(reset, gain_reduction_db());
        sweep!(reset, midi_buf(_));
        sweep!(reset, sysex_buf(_));
        sweep!(reset, sysex_load());
        sweep!(reset, sysex_name_ptr(_));
        sweep!(reset, sysex_name_len(_));
        sweep!(reset, sysex_apply(_, _));
        sweep!(reset, sample_buf(_));
        sweep!(reset, sample_load(_));
        sweep!(reset, sample_clear(_));
        sweep!(reset, sample_slots());
        sweep!(reset, sample_frames(_));
        sweep!(reset, sample_root(_));
        sweep!(reset, sample_loop(_, _));
        sweep!(reset, sample_used());
        sweep!(reset, sample_cap());
        sweep!(reset, zone_set(_, _, _, _));
        sweep!(reset, zone_get(_, _, _));
        sweep!(reset, sample_peaks(_, _));
        sweep!(reset, wavetable_sketch(_));
        sweep!(reset, peaks_ptr());
        sweep!(reset, pad_set(_, _, _, _));
        sweep!(reset, pad_get(_, _, _));
        sweep!(reset, pads_clear(_));
        sweep!(reset, pad_count());
        sweep!(reset, pad_fields());
        sweep!(reset, zones_clear(_));
        sweep!(reset, zones_settle(_));
        sweep!(reset, sample_source_set(_));
        sweep!(reset, song_zone_count());
        sweep!(reset, song_zone_synth(_));
        sweep!(reset, song_zone_index(_));
        sweep!(reset, song_zone_source_len(_));
        sweep!(reset, song_zone_source_ptr(_));
        sweep!(reset, song_zone_values_ptr(_));
        sweep!(reset, song_zone_held(_));
        sweep!(reset, pads_settle(_));
        sweep!(reset, song_pad_count());
        sweep!(reset, song_pad_synth(_));
        sweep!(reset, song_pad_index(_));
        sweep!(reset, song_pad_source_len(_));
        sweep!(reset, song_pad_source_ptr(_));
        sweep!(reset, song_pad_values_ptr(_));
        sweep!(reset, song_pad_held(_));
        sweep!(reset, zone_fields());
        sweep!(reset, zone_count());
        sweep!(reset, song_buf(_));
        sweep!(reset, song_load());
        sweep!(reset, song_error_line());
        sweep!(reset, song_error_col());
        sweep!(reset, song_error_ptr());
        sweep!(reset, song_error_len());
        sweep!(reset, lex_buf(_));
        sweep!(reset, lex());
        sweep!(reset, sc_lex());
        sweep!(reset, lex_ptr());
        sweep!(reset, complete(_));
        sweep!(reset, sc_complete(_));
        sweep!(reset, complete_ptr());
        sweep!(reset, song_text_ptr());
        sweep!(reset, song_text_len());
        sweep!(reset, set_step(_, _, _, _));
        sweep!(reset, set_ratchet(_, _, _, _));
        sweep!(reset, song_play());
        sweep!(reset, song_pause());
        sweep!(reset, song_stop());
        sweep!(reset, song_cue(_));
        sweep!(reset, song_cued());
        sweep!(reset, song_launch(_, _));
        sweep!(reset, song_resume_arrangement(_));
        sweep!(reset, song_launch_cancel());
        sweep!(reset, song_launched());
        sweep!(reset, song_queued());
        sweep!(reset, song_queued_when());
        sweep!(reset, song_launch_in());
        sweep!(reset, song_snapshot(_, _));
        sweep!(reset, song_snapshot_queued());
        sweep!(reset, song_seek_bar(_));
        sweep!(reset, song_bars());
        sweep!(reset, song_entry());
        sweep!(reset, song_local());
        sweep!(reset, auto_touched());
        sweep!(reset, mod_count());
        sweep!(reset, mod_strip(_));
        sweep!(reset, mod_param(_));
        sweep!(reset, song_taken());
        sweep!(reset, arr_edit(_, _, _, _));
        sweep!(reset, song_scenes());
        sweep!(reset, scene_name_ptr(_));
        sweep!(reset, scene_name_len(_));
        sweep!(reset, scene_bars(_));
        sweep!(reset, scene_has(_, _, _));
        sweep!(reset, arrange_len());
        sweep!(reset, arrange_at(_));
        sweep!(reset, song_autos());
        sweep!(reset, auto_name_ptr(_));
        sweep!(reset, auto_name_len(_));
        sweep!(reset, song_snapshots());
        sweep!(reset, snapshot_name_ptr(_));
        sweep!(reset, snapshot_name_len(_));
        sweep!(reset, loop_from());
        sweep!(reset, loop_to());
        sweep!(reset, midi_import());
        sweep!(reset, song_playing());
        sweep!(reset, song_tempo(_));
        sweep!(reset, song_format());
        sweep!(reset, song_swing(_));
        sweep!(reset, clock_tempo());
        sweep!(reset, clock_swing());
        sweep!(reset, song_tracks());
        sweep!(reset, samples_count());
        sweep!(reset, recipe_count());
        sweep!(reset, recipe_slot(_));
        sweep!(reset, recipe_text_len(_));
        sweep!(reset, recipe_text_ptr(_));
        sweep!(reset, recipe_values_ptr(_));
        sweep!(reset, recipe_values_len());
        sweep!(reset, recipe_set());
        sweep!(reset, samples_synth(_));
        sweep!(reset, samples_id_len(_));
        sweep!(reset, samples_id_ptr(_));
        sweep!(reset, map_count());
        sweep!(reset, map_synth(_));
        sweep!(reset, map_text_len(_));
        sweep!(reset, map_text_ptr(_));
        sweep!(reset, samples_set(_));
        sweep!(reset, group_name_len(_));
        sweep!(reset, group_name_ptr(_));
        sweep!(reset, group_name_set(_));
        sweep!(reset, song_groups());
        sweep!(reset, code_set(_));
        sweep!(reset, code_error_line());
        sweep!(reset, code_error_col());
        sweep!(reset, code_error_ptr());
        sweep!(reset, code_error_len());
        sweep!(reset, code_text(_));
        sweep!(reset, code_text_ptr());
        sweep!(reset, knob_list(_));
        sweep!(reset, knob_list_ptr());
        sweep!(reset, track_name_ptr(_));
        sweep!(reset, track_name_len(_));
        sweep!(reset, track_preset(_));
        sweep!(reset, track_setting(_));
        sweep!(reset, model_fits(_, _));
        sweep!(reset, song_write_mixer());
        sweep!(reset, track_edit(_, _, _));
        sweep!(reset, song_settings());
        sweep!(reset, setting_name_ptr(_));
        sweep!(reset, setting_name_len(_));
        sweep!(reset, setting_preset(_));
        sweep!(reset, track_kind(_));
        sweep!(reset, track_flags(_));
        sweep!(reset, set_track_flags(_, _));
        sweep!(reset, song_route(_, _));
        sweep!(reset, song_routed(_));
        sweep!(reset, song_clips());
        sweep!(reset, clip_name_ptr(_));
        sweep!(reset, clip_name_len(_));
        sweep!(reset, clip_track(_));
        sweep!(reset, clip_notes_ptr(_));
        sweep!(reset, clip_notes_len(_));
        sweep!(reset, clip_bars(_));
        sweep!(reset, clip_events(_));
        sweep!(reset, clip_chords(_));
        sweep!(reset, clip_chords_ptr());
        sweep!(reset, event_start(_, _));
        sweep!(reset, event_len(_, _));
        sweep!(reset, event_note(_, _));
        sweep!(reset, event_accent(_, _));
        sweep!(reset, clip_generated(_));
        sweep!(reset, note_add(_, _, _));
        sweep!(reset, note_remove(_, _, _));
        sweep!(reset, note_len(_, _, _, _));
        sweep!(reset, clip_live(_));
        sweep!(reset, freeze(_));
        sweep!(reset, clip_grid(_));
        sweep!(reset, clip_lanes(_));
        sweep!(reset, lane_pad(_, _));
        sweep!(reset, lane_steps(_, _));
        sweep!(reset, lit_count());
        sweep!(reset, lit_ptr());
        sweep!(reset, step_ratchet(_, _, _));
        sweep!(reset, step_level(_, _, _));
        sweep!(reset, tempo(_));
        sweep!(reset, swing(_));
        sweep!(reset, clock_step());
        sweep!(reset, bounce_start(_, _));
        sweep!(reset, bounce_step(_));
        sweep!(reset, bounce_done());
        sweep!(reset, bounce_peak());
        sweep!(reset, bounce_wav_len());
        sweep!(reset, bounce_wav_ptr());
        sweep!(reset, spectral_buf(_));
        sweep!(reset, spectral_analyse(_, _, _, _));
        sweep!(reset, spectral_tracks_len());
        sweep!(reset, spectral_tracks_ptr());
        sweep!(reset, spectral_render(_, _, _));
        sweep!(reset, spectral_render_at(_, _, _));
        sweep!(reset, spectral_wav_ptr());
        sweep!(reset, spectral_gram_len(_));
        sweep!(reset, spectral_gram_ptr(_));
        sweep!(reset, spectral_bands());
        sweep!(reset, spectral_analyse_other(_, _, _, _));
        sweep!(reset, spectral_generate(_, _, _, _, _));
        sweep!(reset, spectral_other_clear());
        sweep!(reset, spectral_morph(_, _));
        sweep!(reset, spectral_set(_, _));
        sweep!(reset, spectral_table());
        sweep!(reset, spectral_attack());
        sweep!(reset, spectral_text_buf(_));
        sweep!(reset, spectral_recipe(_, _));
        sweep!(reset, spectral_recipe_ptr());
        sweep!(reset, spectral_values_ptr());
        sweep!(reset, spectral_root());
        sweep!(reset, user_buf(_));
        sweep!(reset, table_load(_));
        sweep!(reset, attack_load(_, _));
        sweep!(reset, attack_load_at(_, _, _));
        sweep!(reset, spectrum_watch(_));
        sweep!(reset, spectrum_compute());
        sweep!(reset, spectrum_ptr());
    }

    #[test]
    fn no_export_panics_before_init() {
        sweep_every_export(|| ());
    }

    #[test]
    fn no_export_panics_on_hostile_arguments() {
        init(48_000.0);
        sweep_every_export(|| ());
    }

    /// The sweep again over a playing song, each export starting from it, so
    /// the calls reach its tracks, clips, scenes and lanes, not only the
    /// early returns of an empty engine.
    #[test]
    fn no_export_panics_over_a_playing_song() {
        for text in [
            include_str!("../../../examples/songs/seed-rave.song"),
            include_str!("../../../examples/songs/patch-bay.song"),
        ] {
            sweep_every_export(|| {
                init(48_000.0);
                query((), |e| {
                    e.song_buffer(text.len())
                        .expect("fits")
                        .copy_from_slice(text.as_bytes())
                });
                assert_eq!(song_load(), 0);
                song_play();
                process(BLOCK as u32);
            });
        }
    }
}
