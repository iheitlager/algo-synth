use super::*;
use crate::mono::model::Model;
use crate::mono::osc::LATENCY;
use crate::poly::VOICE_BUDGET;
use crate::smf::tests::file;

mod songs;

/// Whether `owner`'s voice has a key held.
fn gated(e: &Engine, owner: Owner) -> bool {
    e.voice(owner).is_some_and(MonoVoice::gated)
}

fn peak(e: &Engine) -> f32 {
    e.output().iter().fold(0.0_f32, |m, s| m.max(s.abs()))
}

/// Spec 006 Req 14: a SysEx voice reaches the DX7 parameters, operator 6 first.
#[test]
fn a_sysex_voice_sets_the_dx7_parameters() {
    let mut p = crate::fm::patch::FmPatch::default();
    p.set_op(0, 16, 77.0); // operator 6's output level
    p.set_op(5, 16, 55.0); // operator 1's
    p.set_global(8, 12.0); // algorithm
    let data = sysex::to_voice_bytes(&p, "TESTVOICE");
    let mut file = vec![0xf0, 0x43, 0x00, 0x00, 0x01, 0x1b];
    file.extend_from_slice(&data);
    file.extend_from_slice(&[sysex::checksum(&data), 0xf7]);
    let mut e = Engine::new(48_000.0);
    e.sysex_buffer(file.len())
        .expect("fits")
        .copy_from_slice(&file);
    assert_eq!(e.load_sysex(), Ok(1));
    assert_eq!(e.sysex_name(0), "TESTVOICE");
    assert!(e.apply_sysex(2, 0));
    assert!(!e.apply_sysex(2, 1));
    let get = |e: &Engine, id: u32| e.param_value(2, Param::from_id(id).expect("id"));
    assert_eq!(get(&e, Param::Op6R1 as u32 + 16), 77.0);
    assert_eq!(get(&e, Param::Op1R1 as u32 + 16), 55.0);
    assert_eq!(get(&e, Param::Algorithm as u32), 12.0);
    assert_eq!(e.load_sysex_of(b"junk"), Err(sysex::Error::Unsupported));
    assert!(e.sysex_buffer(MAX_SYSEX + 1).is_none());
}

/// Every note a synth starts in `frames` frames, as (frame, synth, note),
/// rendered `step` frames at a time (so a frame is known to within `step`).
fn note_starts(e: &mut Engine, frames: u64, step: usize) -> Vec<(u64, usize, u8)> {
    let mut held: Vec<Vec<u8>> = vec![Vec::new(); SYNTHS];
    let mut out = Vec::new();
    for f in (0..frames).step_by(step) {
        e.render(step);
        for (s, was) in held.iter_mut().enumerate() {
            let now = e.pools.get(s).map(|p| p.held_notes()).unwrap_or_default();
            for n in &now {
                if !was.contains(n) {
                    out.push((f, s, *n));
                }
            }
            *was = now;
        }
    }
    out
}

/// Every note-on of a one-tempo file before `frames`, as (frame, synth,
/// note): its channels on synths 0, 1, 2… in order, ordered as `note_starts`.
fn file_starts(bytes: &[u8], rate: f64, frames: u64) -> Vec<(u64, usize, u8)> {
    let smf = smf::parse(bytes).expect("parses");
    let events = || smf.tracks.iter().flat_map(|t| t.events.iter());
    let us = events()
        .find_map(|e| match e.kind {
            smf::Kind::Tempo(us) => Some(f64::from(us)),
            _ => None,
        })
        .unwrap_or(500_000.0);
    let per_tick = us / 1.0e6 / f64::from(smf.division) * rate;
    let mut channels: Vec<u8> = events()
        .filter_map(|e| match e.kind {
            smf::Kind::NoteOn { channel, .. } => Some(channel),
            _ => None,
        })
        .collect();
    channels.sort_unstable();
    channels.dedup();
    let mut out: Vec<(u64, usize, u8)> = events()
        .filter_map(|e| match e.kind {
            smf::Kind::NoteOn {
                channel,
                note,
                velocity,
            } if velocity > 0 => {
                let synth = channels.iter().position(|c| *c == channel)?;
                Some(((e.tick as f64 * per_tick).round() as u64, synth, note))
            }
            _ => None,
        })
        .filter(|(f, _, _)| *f < frames)
        .collect();
    out.sort_unstable();
    out
}

/// Import a MIDI file as the song (#173): its tracks, or the error code.
fn import(e: &mut Engine, bytes: &[u8]) -> Result<usize, i32> {
    e.midi_buffer(bytes.len())
        .expect("fits")
        .copy_from_slice(bytes);
    e.import_midi()
}

/// Play song track `t` on synth `s`, as a loaded song routes it.
fn route_track(e: &mut Engine, t: usize, s: Option<usize>) {
    if let Some(r) = e.song_route.get_mut(t) {
        *r = s;
    }
}

/// One note on channel `ch` at tick 480 (0.5 s at 120 BPM), 480 ticks long.
fn one_note(ch: u8) -> Vec<u8> {
    let t = vec![
        0x83,
        0x60,
        0x90 | ch,
        60,
        100,
        0x83,
        0x60,
        0x80 | ch,
        60,
        0,
        0x00,
        0xFF,
        0x2F,
        0,
    ];
    file(0, 480, &[t])
}

#[test]
fn silent_without_notes() {
    let mut e = Engine::new(48_000.0);
    e.render(BLOCK);
    assert_eq!(peak(&e), 0.0);
}

/// Mono's VCA is its ADSR: it sounds, then releases to silence.
#[test]
fn mono_follows_its_adsr() {
    let mut e = Engine::new(48_000.0);
    e.set_param(0, Param::AdsrRelease, 0.01);
    e.note_on(0, 57, 1.0);
    for _ in 0..40 {
        e.render(BLOCK);
    }
    assert!(peak(&e) > 0.01);
    e.note_off(0, 57);
    // 0.01 s is 3.75 blocks.
    for _ in 0..5 {
        e.render(BLOCK);
    }
    assert_eq!(e.active_voices(), 0);
    for _ in 0..2 {
        e.render(BLOCK);
    }
    assert_eq!(peak(&e), 0.0);
}

/// A note on and off before the next block still sounds, then ends.
#[test]
fn a_mono_tap_shorter_than_a_block_sounds() {
    let mut e = Engine::new(48_000.0);
    e.set_param(0, Param::AdsrAttack, 0.001);
    e.set_param(0, Param::AdsrRelease, 0.01);
    e.note_on(0, 69, 1.0);
    e.note_off(0, 69);
    let mut heard = 0.0_f32;
    for _ in 0..10 {
        e.render(BLOCK);
        heard = heard.max(peak(&e));
    }
    assert!(heard > 0.01, "peak {heard}");
    assert_eq!(e.active_voices(), 0);
}

/// Mono's sustain slider moves a held note: half the sustain is half the
/// level through a linear VCA, and on the ARP 2600, whose ADSR drives an
/// exponential VCA over 60 dB, 21 dB down (#341).
#[test]
fn mono_sustain_moves_a_held_note() {
    let level = |model: Model, sustain: f32| {
        let mut e = Engine::new(48_000.0);
        e.set_param(0, Param::Model, model as u32 as f32);
        e.set_param(0, Param::AdsrDecay, 0.01);
        e.note_on(0, 57, 1.0);
        for _ in 0..40 {
            e.render(BLOCK);
        }
        e.set_param(0, Param::AdsrSustain, sustain);
        let mut sum = 0.0;
        for _ in 0..40 {
            e.render(BLOCK);
            sum += e.output().iter().map(|s| s * s).sum::<f32>();
        }
        sum.sqrt()
    };
    let ratio = level(Model::Ms20, 0.35) / level(Model::Ms20, 0.7);
    assert!(
        (ratio - 0.5).abs() < 0.05,
        "half the sustain, half the level: {ratio}"
    );
    let db = 20.0 * (level(Model::Arp2600, 0.35) / level(Model::Arp2600, 0.7)).log10();
    assert!((db + 21.0).abs() < 1.5, "exponential: {db} dB");
}

/// Spec 004 Req 6: live input and each song track have their own Mono
/// voice, and a note off on one leaves the others gated.
#[test]
fn mono_owners_are_independent() {
    let mut e = Engine::new(48_000.0);
    route_track(&mut e, 2, Some(0));
    route_track(&mut e, 3, Some(0));
    e.start_voice(Owner::Track(2), 60, 1.0);
    e.start_voice(Owner::Track(3), 64, 1.0);
    e.note_on(0, 67, 1.0);
    e.render(BLOCK);
    assert_eq!(e.active_voices(), 3);
    e.stop_note(Owner::Track(2), 60);
    assert!(!gated(&e, Owner::Track(2)));
    assert!(gated(&e, Owner::Track(3)) && gated(&e, Owner::Live(0)));
    // Live Mono is monophonic: a second key moves the same voice.
    e.note_on(0, 69, 1.0);
    e.render(BLOCK);
    assert_eq!(e.voice(Owner::Live(0)).map(MonoVoice::note), Some(69));
    assert_eq!(e.active_voices(), 3);
}

/// 16 Mono voices at full resonance, drive and level still stay in ±1.
#[test]
fn loud_patches_are_limited_to_full_scale() {
    let mut e = Engine::new(48_000.0);
    for (p, v) in [
        (Param::MasterGain, 1.0),
        (Param::Vco2Level, 1.0),
        (Param::Vco3Level, 1.0),
        (Param::NoiseLevel, 1.0),
        (Param::Resonance, 1.0),
        (Param::Drive, 1.0),
        (Param::AdsrSustain, 1.0),
    ] {
        e.set_param(0, p, v);
    }
    // 16 Mono voices: one per song track.
    for t in 0..16 {
        route_track(&mut e, usize::from(t), Some(0));
        e.start_voice(Owner::Track(t), 36 + 3 * t, 1.0);
    }
    let mut peak_seen = 0.0_f32;
    for _ in 0..200 {
        e.render(BLOCK);
        assert!(e.output().iter().all(|s| s.is_finite() && s.abs() <= 1.0));
        peak_seen = peak_seen.max(peak(&e));
    }
    assert!(peak_seen > 0.9, "the limiter is reached, peak {peak_seen}");
}

/// The same events give the same output, bit for bit: noise, the LFO and
/// the sample-and-hold are seeded, not random.
#[test]
fn the_same_events_render_bit_identical_output() {
    let play = || {
        let mut e = Engine::new(48_000.0);
        e.preset(0, Preset::Lead);
        e.set_param(0, Param::NoiseLevel, 0.5);
        e.preset(1, Preset::BowedString);
        let mut out = Vec::new();
        for block in 0..400 {
            match block {
                10 => e.note_on(0, 60, 0.9),
                30 => e.note_on(1, 48, 0.7),
                100 => e.set_param(0, Param::Cutoff, 500.0),
                200 => e.note_off(0, 60),
                300 => e.note_off(1, 48),
                _ => {}
            }
            e.render(BLOCK);
            out.extend_from_slice(e.output());
        }
        out
    };
    let (a, b) = (play(), play());
    assert!(a.iter().any(|s| *s != 0.0));
    assert!(a.iter().zip(&b).all(|(x, y)| x.to_bits() == y.to_bits()));
}

/// A Mono voice playing only noise has no DC.
#[test]
fn a_noise_only_voice_has_no_dc() {
    let mut e = Engine::new(48_000.0);
    silence(&mut e, 0);
    for (p, v) in [
        (Param::MasterGain, 1.0),
        (Param::NoiseLevel, 1.0),
        (Param::Cutoff, 20_000.0),
        (Param::AdsrSustain, 1.0),
    ] {
        e.set_param(0, p, v);
    }
    e.note_on(0, 60, 1.0);
    let mut out = Vec::new();
    for _ in 0..(48_000 * 4 / BLOCK) {
        e.render(BLOCK);
        out.extend(e.output().iter().map(|s| f64::from(*s)));
    }
    let mean = out.iter().sum::<f64>() / out.len() as f64;
    let rms = (out.iter().map(|s| s * s).sum::<f64>() / out.len() as f64).sqrt();
    assert!(rms > 0.05, "noise is heard: {rms}");
    assert!(mean.abs() < 0.01 * rms, "DC {mean} at rms {rms}");
}

/// Mute `synth` at its mixer: every VCO and the noise at level 0.
fn silence(e: &mut Engine, synth: usize) {
    for p in [
        Param::Vco1Level,
        Param::Vco2Level,
        Param::Vco3Level,
        Param::NoiseLevel,
    ] {
        e.set_param(synth, p, 0.0);
    }
}

/// Peak over `blocks` blocks.
fn heard(e: &mut Engine, blocks: usize) -> f32 {
    (0..blocks).fold(0.0_f32, |m, _| {
        e.render(BLOCK);
        m.max(peak(e))
    })
}

/// plan.md MVP 5: each synth has its own patch.
#[test]
fn synths_have_their_own_parameters() {
    let mut e = Engine::new(48_000.0);
    silence(&mut e, 1);
    assert_eq!(e.param_value(1, Param::Vco1Level), 0.0);
    assert!(e.param_value(0, Param::Vco1Level) > 0.0);
    e.note_on(1, 57, 1.0);
    // Below −80 dB: the ladder leaves a residue of about −107 dB.
    assert!(heard(&mut e, 20) < 1.0e-4, "synth 1 is silenced");
    e.note_on(0, 57, 1.0);
    assert!(heard(&mut e, 20) > 0.05, "synth 0 still sounds");
    assert_eq!(e.active_voices(), 2);
}

/// Spec 005 Req 1: the model is a parameter of its own synth.
#[test]
fn models_are_per_synth() {
    let mut e = Engine::new(48_000.0);
    e.set_param(1, Param::Model, 1.0);
    e.set_param(1, Param::Model, 99.0);
    assert_eq!(
        e.param_value(1, Param::Model),
        (Model::ALL.len() - 1) as f32,
        "clamped into range"
    );
    e.set_param(1, Param::Model, 1.0);
    assert_eq!(e.param_value(1, Param::Model), 1.0);
    assert_eq!(e.param_value(0, Param::Model), 0.0);
    assert_eq!(e.param_value(2, Param::Model), 0.0);
    for (p, v) in DEFAULTS.iter().filter(|(p, _)| *p != Param::Model) {
        assert_eq!(e.param_value(0, *p), *v, "{p:?} on synth 0");
    }
}

/// Spec 005 Req 1: two synths with the same settings and different
/// models sound different, and one's model leaves the other alone.
#[test]
fn models_sound_different() {
    let render = |model: f32| {
        let mut e = Engine::new(48_000.0);
        for (p, v) in [
            (Param::Model, model),
            (Param::Cutoff, 300.0),
            (Param::EnvCutoff, 0.6),
            (Param::FenvAttack, 0.5),
            (Param::AdsrSustain, 1.0),
        ] {
            e.set_param(1, p, v);
        }
        e.note_on(1, 45, 1.0);
        let mut out = Vec::new();
        for _ in 0..200 {
            e.render(BLOCK);
            out.extend_from_slice(e.output().get(..BLOCK).unwrap_or(&[]));
        }
        out
    };
    let (arp, mini) = (render(0.0), render(1.0));
    let diff: f32 = arp.iter().zip(&mini).map(|(a, b)| (a - b).abs()).sum();
    assert!(diff > 1.0, "the models differ: {diff}");
    assert_eq!(arp, render(0.0), "and each is repeatable");
}

#[test]
fn a_preset_on_one_synth_leaves_the_others() {
    let mut e = Engine::new(48_000.0);
    e.preset(2, Preset::Bass);
    for (p, v) in DEFAULTS {
        assert_eq!(e.param_value(0, p), v, "{p:?} on synth 0");
        assert_eq!(e.param_value(3, p), v, "{p:?} on synth 3");
    }
    e.reset(2);
    for (p, v) in DEFAULTS {
        assert_eq!(e.param_value(2, p), v, "{p:?} after reset");
    }
}

#[test]
fn master_gain_is_global() {
    let mut e = Engine::new(48_000.0);
    e.set_param(5, Param::MasterGain, 0.2);
    assert_eq!(e.param_value(0, Param::MasterGain), 0.2);
    assert_eq!(e.master_gain, 0.2);
}

/// Out-of-range synths are ignored, and a live note never reaches a
/// track's voice.
#[test]
fn unknown_synths_are_ignored() {
    let mut e = Engine::new(48_000.0);
    route_track(&mut e, 4, Some(0));
    e.start_voice(Owner::Track(4), 60, 1.0);
    e.note_on(SYNTHS, 62, 1.0);
    e.note_off(SYNTHS + 4, 60);
    e.set_param(SYNTHS, Param::Cutoff, 300.0);
    e.preset(usize::MAX, Preset::Bass);
    e.reset(SYNTHS);
    assert!(gated(&e, Owner::Track(4)));
    assert_eq!(e.param_value(SYNTHS, Param::Cutoff), 0.0);
    e.render(BLOCK);
    assert_eq!(e.active_voices(), 1);
}

#[test]
fn an_imported_track_plays_on_its_routed_synth() {
    let render = |synth: Option<usize>| {
        let mut e = Engine::new(48_000.0);
        silence(&mut e, 1);
        import(&mut e, &one_note(0)).expect("imports");
        route_track(&mut e, 0, synth);
        e.song_play();
        heard(&mut e, 300)
    };
    assert!(render(Some(0)) > 0.05);
    assert!(render(Some(1)) < 1.0e-4, "synth 1 is silenced");
    assert_eq!(render(None), 0.0, "muted");
    assert_eq!(render(Some(SYNTHS)), 0.0, "an unknown synth mutes");
}

/// Changing a synth's patch reaches the track's voice playing on it.
#[test]
fn a_track_voice_follows_its_synths_parameters() {
    let mut e = Engine::new(48_000.0);
    import(&mut e, &one_note(0)).expect("imports");
    route_track(&mut e, 0, Some(4));
    e.song_play();
    // The note starts at 0.5 s (187.5 blocks).
    assert!(heard(&mut e, 200) > 0.05);
    silence(&mut e, 4);
    heard(&mut e, 2);
    assert!(
        heard(&mut e, 10) < 1.0e-4,
        "silencing synth 4 silences the track"
    );
}

/// Spec 006 Req 1: a polyphonic synth plays a chord from live keys and a song
/// track at once, each releasing only its own notes.
#[test]
fn a_poly_synth_plays_chords_from_live_keys_and_a_track() {
    let mut e = Engine::new(48_000.0);
    e.set_param(0, Param::Polyphony, 8.0);
    // A chord of three on channel 0 at 0.5 s, held for 0.5 s.
    let chord = vec![
        0x83, 0x60, 0x90, 60, 100, 0x00, 0x90, 64, 100, 0x00, 0x90, 67, 100, 0x83, 0x60, 0x80, 60,
        0, 0x00, 0x80, 64, 0, 0x00, 0x80, 67, 0, 0x00, 0xFF, 0x2F, 0,
    ];
    import(&mut e, &file(0, 480, &[chord])).expect("imports");
    route_track(&mut e, 0, Some(0));
    e.note_on(0, 72, 1.0);
    e.song_play();
    let mut most = 0;
    for _ in 0..260 {
        e.render(BLOCK);
        most = most.max(e.active_voices());
        assert!(e.output().iter().all(|s| s.is_finite() && s.abs() <= 1.0));
    }
    assert_eq!(most, 4, "three chord notes and the live key");
    for _ in 0..400 {
        e.render(BLOCK);
    }
    assert!(
        gated_notes(&e, 0) == 1,
        "the live key is still held after the chord ends"
    );
}

/// Spec 006 Req 6: the Prophet-5 has five voices; a sixth note steals the oldest.
#[test]
fn the_prophet_5_has_five_voices_and_the_sixth_steals_one() {
    let mut e = Engine::new(48_000.0);
    e.preset(0, Preset::P5Brass);
    // The model's own count limits a pool set for more.
    e.set_param(0, Param::Polyphony, 16.0);
    for n in [60, 64, 67, 71, 74] {
        e.note_on(0, n, 1.0);
    }
    e.render(BLOCK);
    assert_eq!(e.active_voices(), 5);
    e.note_on(0, 77, 1.0);
    e.render(BLOCK);
    assert_eq!(e.active_voices(), 5, "still five");
    assert_eq!(
        e.pools[0].held_notes(),
        vec![64, 67, 71, 74, 77],
        "the oldest, 60, was stolen"
    );
}

/// The Prophet bass is unison: one key, every voice.
#[test]
fn the_prophet_bass_plays_one_note_on_all_five_voices() {
    let mut e = Engine::new(48_000.0);
    e.preset(0, Preset::P5Bass);
    e.note_on(0, 40, 1.0);
    e.render(BLOCK);
    assert_eq!(e.active_voices(), 5);
    assert_eq!(e.pools[0].held_notes(), vec![40; 5]);
}

/// Spec 006 Req 7: with the chorus off both sides of a Juno-106 are the same;
/// with it on they differ, and the sends and meter still work on the stereo strip.
#[test]
fn the_juno_chorus_makes_the_two_sides_differ() {
    let sides = |mode: f32| {
        let mut e = Engine::new(48_000.0);
        e.set_param(0, Param::MasterGain, 1.0);
        e.preset(0, Preset::JunoPad);
        e.set_param(0, Param::ChorusMode, mode);
        e.set_param(0, Param::AdsrAttack, 0.01);
        for n in [57, 61, 64] {
            e.note_on(0, n, 1.0);
        }
        let (mut l, mut r) = (Vec::new(), Vec::new());
        for _ in 0..150 {
            e.render(BLOCK);
            l.extend_from_slice(&e.output()[..BLOCK]);
            r.extend_from_slice(&e.output()[BLOCK..]);
            assert!(e.output().iter().all(|x| x.is_finite() && x.abs() <= 1.0));
        }
        (l, r)
    };
    let (l, r) = sides(0.0);
    assert!(
        l.iter().any(|x| x.abs() > 0.01) && l == r,
        "mono without the chorus"
    );
    for mode in [1.0, 2.0, 3.0] {
        let (l, r) = sides(mode);
        let diff: f32 = l
            .iter()
            .zip(&r)
            .skip(4_800)
            .map(|(a, b)| (a - b).abs())
            .sum();
        assert!(diff > 1.0, "mode {mode}: {diff}");
    }
}

/// The Juno-106 has six voices.
#[test]
fn the_juno_106_has_six_voices() {
    let mut e = Engine::new(48_000.0);
    e.preset(0, Preset::JunoPoly);
    for n in [48, 52, 55, 59, 62, 65, 69] {
        e.note_on(0, n, 1.0);
    }
    e.render(BLOCK);
    assert_eq!(e.active_voices(), 6);
    assert_eq!(e.pools[0].held_notes(), vec![52, 55, 59, 62, 65, 69]);
}

/// The Jupiter-8 has eight voices.
#[test]
fn the_jupiter_8_has_eight_voices() {
    let mut e = Engine::new(48_000.0);
    e.preset(0, Preset::JupiterBrass);
    for n in [48, 52, 55, 59, 62, 65, 69, 72, 76] {
        e.note_on(0, n, 1.0);
    }
    e.render(BLOCK);
    assert_eq!(e.active_voices(), 8);
    assert_eq!(
        e.pools[0].held_notes(),
        vec![52, 55, 59, 62, 65, 69, 72, 76]
    );
}

/// The Matrix-12 has twelve voices.
#[test]
fn the_matrix_12_has_twelve_voices() {
    let mut e = Engine::new(48_000.0);
    e.preset(0, Preset::MatrixPad);
    let chord: Vec<u8> = (0..13).map(|k| 40 + 3 * k).collect();
    for n in &chord {
        e.note_on(0, *n, 1.0);
    }
    e.render(BLOCK);
    assert_eq!(e.active_voices(), 12);
    assert_eq!(e.pools[0].held_notes(), chord[1..].to_vec());
}

/// The PPG Wave has eight voices.
#[test]
fn the_ppg_wave_has_eight_voices() {
    let mut e = Engine::new(48_000.0);
    e.preset(0, Preset::PpgSweepPad);
    for n in [48, 52, 55, 59, 62, 65, 69, 72, 76] {
        e.note_on(0, n, 1.0);
    }
    e.render(BLOCK);
    assert_eq!(e.active_voices(), 8);
    assert_eq!(
        e.pools[0].held_notes(),
        vec![52, 55, 59, 62, 65, 69, 72, 76]
    );
}

/// A D-50 voice set up with the given parameters, playing note `note`; its left
/// channel for `blocks` blocks.
fn d50_note(settings: &[(Param, f32)], note: u8, blocks: usize) -> Vec<f32> {
    let mut e = Engine::new(48_000.0);
    e.set_param(0, Param::MasterGain, 1.0);
    for (p, v) in [
        (Param::Model, 12.0),
        (Param::Polyphony, 16.0),
        (Param::Cutoff, 20_000.0),
        (Param::P2Cutoff, 20_000.0),
    ]
    .iter()
    .chain(settings)
    {
        e.set_param(0, *p, *v);
    }
    e.note_on(0, note, 1.0);
    let mut out = Vec::new();
    for _ in 0..blocks {
        e.render(BLOCK);
        out.extend_from_slice(&e.output()[..BLOCK]);
    }
    out
}

fn rms(x: &[f32]) -> f64 {
    (x.iter().map(|s| f64::from(*s).powi(2)).sum::<f64>() / x.len().max(1) as f64).sqrt()
}

/// Spec 006 Req 12: a PCM attack sounds in the first tens of milliseconds and the
/// synthesised body carries on after it.
#[test]
fn the_d50_attack_sounds_first_and_the_body_carries_on() {
    let with_attack = d50_note(
        &[
            (Param::Pcm1Sample, 7.0),
            (Param::Vco1Level, 1.0),
            (Param::AdsrAttack, 0.001),
            (Param::AdsrDecay, 0.1),
            (Param::AdsrSustain, 0.0),
            (Param::Vco2Level, 0.15),
            (Param::P2AdsrAttack, 0.001),
            (Param::P2AdsrSustain, 1.0),
        ],
        48,
        300,
    );
    let (early, late) = (rms(&with_attack[..2_000]), rms(&with_attack[24_000..]));
    assert!(
        early > 2.5 * late,
        "the attack stands out over the body: {early} vs {late}"
    );
    assert!(late > 0.005, "and the body carries on: {late}");
    // Without the attack the body is steady from the first moments.
    let body = d50_note(
        &[
            (Param::Vco1Level, 0.0),
            (Param::Vco2Level, 0.15),
            (Param::P2AdsrAttack, 0.001),
            (Param::P2AdsrSustain, 1.0),
        ],
        48,
        300,
    );
    let ratio = rms(&body[2_000..6_000]) / rms(&body[24_000..]);
    assert!((0.7..1.4).contains(&ratio), "steady: {ratio}");
}

/// The pair adds, rings or syncs: ring needs both partials, sync makes partial 2
/// repeat with partial 1.
#[test]
fn the_d50_partials_add_ring_and_sync() {
    let both = [
        (Param::Vco1Level, 0.8),
        (Param::Vco2Level, 0.8),
        (Param::Vco2Coarse, 7.0),
    ];
    let mut add = both.to_vec();
    add.push((Param::Structure, 0.0));
    let mut ring = both.to_vec();
    ring.push((Param::Structure, 2.0));
    let (a, r) = (d50_note(&add, 57, 60), d50_note(&ring, 57, 60));
    assert!(a != r, "ring is not add");
    // Ring with partial 2 silent is silence; add is not.
    let mut quiet = vec![
        (Param::Vco1Level, 0.8),
        (Param::Vco2Level, 0.0),
        (Param::Structure, 2.0),
    ];
    assert!(
        rms(&d50_note(&quiet, 57, 60)[4_800..]) < 1.0e-6,
        "ring of a silent partial"
    );
    quiet[2].1 = 0.0;
    assert!(
        rms(&d50_note(&quiet, 57, 60)[4_800..]) > 0.01,
        "while add keeps partial 1"
    );
    // Synced, the sound repeats with partial 1's period (220 Hz is 218.18
    // samples); added, a partial a fifth up does not.
    let repeats = |structure: f32| {
        let mut settings = both.to_vec();
        settings.push((Param::Structure, structure));
        let out = d50_note(&settings, 57, 80);
        let x = &out[6_000..];
        let norm = x.iter().map(|v| f64::from(*v).powi(2)).sum::<f64>();
        (216..=221)
            .map(|lag| {
                x.iter()
                    .zip(&x[lag..])
                    .map(|(a, b)| f64::from(*a) * f64::from(*b))
                    .sum::<f64>()
                    / norm
            })
            .fold(f64::MIN, f64::max)
    };
    let (synced, added) = (repeats(1.0), repeats(0.0));
    assert!(synced > 0.9, "synced repeats with partial 1: {synced}");
    assert!(added < 0.8, "added does not: {added}");
}

/// The D-50 has sixteen voices.
#[test]
fn the_d50_has_sixteen_voices() {
    let mut e = Engine::new(48_000.0);
    e.preset(0, Preset::LaFantasia);
    let chord: Vec<u8> = (0..17).map(|k| 36 + 3 * k).collect();
    for n in &chord {
        e.note_on(0, *n, 1.0);
    }
    e.render(BLOCK);
    assert_eq!(e.active_voices(), 16);
    assert_eq!(e.pools[0].held_notes(), chord[1..].to_vec());
}

/// Changing a synth from a Mono-voice model to the D-50 plays the D-50 at the next note.
#[test]
fn a_model_change_replaces_the_voices() {
    let mut e = Engine::new(48_000.0);
    e.set_param(0, Param::MasterGain, 1.0);
    e.note_on(0, 57, 1.0);
    e.render(BLOCK);
    e.note_off(0, 57);
    e.preset(0, Preset::LaThumpBass);
    e.note_on(0, 45, 1.0);
    let mut heard = 0.0_f32;
    for _ in 0..40 {
        e.render(BLOCK);
        heard = heard.max(e.output().iter().fold(0.0, |m, s| m.max(s.abs())));
    }
    assert!(heard > 0.05);
    assert!(e.pools[0].held_notes().contains(&45));
}

/// The DX7 has sixteen voices, and its voices are FM voices.
#[test]
fn the_polymoog_has_sixteen_voices() {
    let mut e = Engine::new(48_000.0);
    e.set_param(0, Param::MasterGain, 1.0);
    e.preset(0, Preset::PolyStrings);
    for k in 0..17 {
        e.note_on(0, 36 + 3 * k, 1.0);
    }
    let mut heard = 0.0_f32;
    for _ in 0..200 {
        e.render(BLOCK);
        heard = heard.max(e.output().iter().fold(0.0, |m, s| m.max(s.abs())));
        assert!(e.output().iter().all(|s| s.is_finite() && s.abs() <= 1.0));
    }
    assert!(heard > 0.05);
    assert_eq!(e.active_voices(), 16);
}

/// Spec 006 Req 16: the Vox Humana's resonance peak falls with the filter envelope, so
/// the strongest harmonic of a held note is higher early than late, and stands out
/// from its neighbours like a formant.
#[test]
fn the_vox_humana_resonance_peak_follows_the_filter_envelope() {
    let f0 = 440.0 * 2.0_f64.powf((48.0 - 69.0) / 12.0);
    let mut e = Engine::new(48_000.0);
    e.set_param(0, Param::MasterGain, 1.0);
    e.preset(0, Preset::VoxHumana);
    e.set_param(0, Param::Analog, 0.0);
    e.set_param(0, Param::ChorusMode, 0.0);
    e.set_param(0, Param::Vco2Level, 0.0);
    e.note_on(0, 48, 1.0);
    let mut left = Vec::new();
    for _ in 0..(48_000 * 2 / BLOCK) {
        e.render(BLOCK);
        left.extend_from_slice(&e.output()[..BLOCK]);
    }
    // The level of each harmonic of the note in a window: (the most prominent harmonic and how far it stands out, in dB).
    let peak = |from: usize, to: usize| {
        let out = &left[from..to];
        let levels: Vec<f64> = (1..=30)
            .map(|k| {
                let w = std::f64::consts::TAU * f0 * f64::from(k) / 48_000.0;
                let (mut re, mut im) = (0.0, 0.0);
                for (i, y) in out.iter().enumerate() {
                    re += f64::from(*y) * (w * i as f64).cos();
                    im += f64::from(*y) * (w * i as f64).sin();
                }
                re * re + im * im
            })
            .collect();
        // The harmonic that stands highest above the ones around it, and by how much (dB).
        let db: Vec<f64> = levels.iter().map(|l| 10.0 * l.max(1e-9).log10()).collect();
        let prominence = |k: usize| {
            let near = |j: usize| db.get(j).copied().unwrap_or(f64::MIN);
            db.get(k).copied().unwrap_or(f64::MIN)
                - 0.5 * (near(k.wrapping_sub(2)).max(-99.0) + near(k + 2).max(-99.0))
        };
        let k = (2..20).fold(2, |m, k| if prominence(k) > prominence(m) { k } else { m });
        (k + 1, prominence(k))
    };
    let (early, early_ratio) = peak(4_800, 14_400);
    let (late, _) = peak(57_600, 81_600);
    assert!(early > late, "the peak is at harmonic {early}, then {late}");
    assert!(
        early_ratio > 4.0,
        "the peak stands out by only {early_ratio}"
    );
}

#[test]
fn the_dx7_has_sixteen_voices() {
    let mut e = Engine::new(48_000.0);
    e.set_param(0, Param::MasterGain, 1.0);
    e.preset(0, Preset::FmElectricPiano);
    let chord: Vec<u8> = (0..17).map(|k| 40 + 3 * k).collect();
    for n in &chord {
        e.note_on(0, *n, 1.0);
    }
    let mut heard = 0.0_f32;
    for _ in 0..40 {
        e.render(BLOCK);
        heard = heard.max(e.output().iter().fold(0.0, |m, s| m.max(s.abs())));
        assert!(e.output().iter().all(|s| s.is_finite() && s.abs() <= 1.0));
    }
    assert!(heard > 0.05);
    assert_eq!(e.active_voices(), 16);
    assert_eq!(e.pools[0].held_notes(), chord[1..].to_vec());
}

/// Notes held on a synth: its voices with a key down.
fn gated_notes(e: &Engine, synth: usize) -> usize {
    e.pools[synth].held()
}

/// Spec 006 Req 5: at most the voice budget sounds at once, across synths.
#[test]
fn the_voice_budget_caps_the_voices_across_synths() {
    let mut e = Engine::new(48_000.0);
    e.set_param(0, Param::MasterGain, 1.0);
    for synth in 0..SYNTHS {
        e.set_param(synth, Param::Polyphony, 8.0);
        for k in 0..8 {
            e.note_on(synth, 36 + 3 * k + synth as u8, 1.0);
        }
    }
    for _ in 0..100 {
        e.render(BLOCK);
        assert!(
            e.active_voices() <= VOICE_BUDGET,
            "{} voices",
            e.active_voices()
        );
        assert!(e.output().iter().all(|s| s.is_finite() && s.abs() <= 1.0));
    }
    assert_eq!(e.active_voices(), VOICE_BUDGET, "and the cap is used");
}

/// A note past the budget takes the oldest voice in release first.
#[test]
fn a_note_at_the_budget_takes_a_released_voice_first() {
    let mut e = Engine::new(48_000.0);
    for synth in 0..SYNTHS {
        e.set_param(synth, Param::Polyphony, 4.0);
        e.set_param(synth, Param::AdsrRelease, 5.0);
    }
    // Synth 9 has room for more notes than it plays.
    e.set_param(9, Param::Polyphony, 8.0);
    for synth in 0..SYNTHS {
        for k in 0..4 {
            e.note_on(synth, 40 + 4 * k, 1.0);
        }
    }
    e.render(BLOCK);
    assert_eq!(e.active_voices(), VOICE_BUDGET);
    // Synth 5 lets a note go: it is in release, the oldest of the releasing voices.
    e.note_off(5, 40);
    e.render(BLOCK);
    e.note_on(9, 90, 1.0);
    e.render(BLOCK);
    assert_eq!(e.active_voices(), VOICE_BUDGET);
    assert_eq!(e.pools[5].held(), 3, "synth 5 kept its three held notes");
    assert_eq!(
        e.pools[5].active(),
        3,
        "and its released tail was the voice taken"
    );
    assert_eq!(e.pools[9].held(), 5, "while the new note sounds on synth 9");
}

#[test]
fn sixteen_differently_patched_synths_play_together() {
    let mut e = Engine::new(48_000.0);
    e.set_param(0, Param::MasterGain, 1.0);
    for synth in 0..SYNTHS {
        let (preset, _) = Preset::ALL[synth % Preset::ALL.len()];
        e.preset(synth, preset);
        e.note_on(synth, 36 + 3 * synth as u8, 1.0);
    }
    for _ in 0..200 {
        e.render(BLOCK);
        assert!(e.output().iter().all(|s| s.is_finite() && s.abs() <= 1.0));
    }
    assert_eq!(e.active_voices(), SYNTHS);
}

/// Left and right peaks over `blocks` blocks of one held note.
fn side_peaks(e: &mut Engine, blocks: usize) -> (f32, f32) {
    (0..blocks).fold((0.0_f32, 0.0_f32), |(l, r), _| {
        e.render(BLOCK);
        let out = e.output();
        let side = |s: &[f32]| s.iter().fold(0.0_f32, |m, x| m.max(x.abs()));
        (l.max(side(&out[..BLOCK])), r.max(side(&out[BLOCK..])))
    })
}

#[test]
fn pan_is_equal_power() {
    // A fresh engine per pan, so each hears the same note.
    let at = |pan: f32| {
        let mut e = Engine::new(48_000.0);
        e.set_param(0, Param::Pan, pan);
        e.note_on(0, 57, 1.0);
        side_peaks(&mut e, 40)
    };
    let (cl, cr) = at(0.0);
    assert!(cl > 0.01 && (cl - cr).abs() < 1.0e-6, "centre {cl} {cr}");
    let (l, r) = at(-1.0);
    assert!(l > 0.01 && r == 0.0, "left only: {l} {r}");
    assert!((cl / l - std::f32::consts::FRAC_1_SQRT_2).abs() < 0.02);
    let (l, r) = at(1.0);
    assert!(l == 0.0 && r > 0.01, "right only: {l} {r}");
}

#[test]
fn fader_mute_and_solo() {
    let mut e = Engine::new(48_000.0);
    e.note_on(0, 57, 1.0);
    e.note_on(1, 64, 1.0);
    assert!(heard(&mut e, 40) > 0.01);
    e.set_param(0, Param::Level, 0.0);
    e.set_param(1, Param::Mute, 1.0);
    // A fader closing on a sounding synth ramps down across one block (#271).
    heard(&mut e, 1);
    assert_eq!(heard(&mut e, 10), 0.0, "fader 0 and a mute are silent");
    e.set_param(1, Param::Mute, 0.0);
    assert!(heard(&mut e, 10) > 0.01, "synth 1 unmuted");
    e.set_param(0, Param::Level, 1.0);
    e.set_param(0, Param::Solo, 1.0);
    e.set_param(1, Param::Level, 0.0);
    assert!(
        heard(&mut e, 10) > 0.01,
        "solo silences the others, not itself"
    );
    e.set_param(0, Param::Solo, 0.0);
    e.set_param(1, Param::Level, 1.0);
    e.set_param(1, Param::Solo, 1.0);
    e.set_param(0, Param::Level, 0.0);
    assert!(heard(&mut e, 10) > 0.01, "only the soloed synth sounds");
}

#[test]
fn sends_follow_the_fader_and_leave_the_mix_alone() {
    let mut e = Engine::new(48_000.0);
    e.note_on(0, 57, 1.0);
    e.render(BLOCK);
    let dry: Vec<f32> = e.output().to_vec();
    assert!(
        e.mixer.sends[0]
            .iter()
            .chain(&e.mixer.sends[1])
            .all(|x| *x == 0.0)
    );
    let mut e = Engine::new(48_000.0);
    e.set_param(0, Param::Send1, 0.5);
    e.set_param(0, Param::Send2, 1.0);
    e.set_param(0, Param::Level, 0.5);
    e.note_on(0, 57, 1.0);
    e.render(BLOCK);
    let peak = |b: &[f32]| b.iter().fold(0.0_f32, |m, x| m.max(x.abs()));
    let (echo, reverb) = (peak(&e.mixer.sends[0]), peak(&e.mixer.sends[1]));
    assert!(
        echo > 0.0 && (reverb / echo - 2.0).abs() < 1.0e-4,
        "{echo} {reverb}"
    );
    // Sends are taps: the dry mix only changes with the fader.
    assert!(peak(e.output()) < peak(&dry));
}

/// #144: a send taken before the fader ignores it; one switched off is
/// silent and keeps its level; mute silences both kinds.
#[test]
fn sends_before_the_fader_and_switched_off() {
    let send = |setup: &dyn Fn(&mut Engine)| {
        let mut e = Engine::new(48_000.0);
        e.set_param(0, Param::Send1, 1.0);
        setup(&mut e);
        e.note_on(0, 57, 1.0);
        e.render(BLOCK);
        e.mixer.sends[0].iter().fold(0.0_f32, |m, x| m.max(x.abs()))
    };
    let post_full = send(&|_| {});
    let post_down = send(&|e| e.set_param(0, Param::Level, 0.0));
    let pre_down = send(&|e| {
        e.set_param(0, Param::Send1Pre, 1.0);
        e.set_param(0, Param::Level, 0.0);
    });
    assert!(
        post_full > 0.0 && post_down == 0.0,
        "post follows the fader"
    );
    assert_eq!(pre_down, post_full, "pre ignores it");
    let off = send(&|e| e.set_param(0, Param::Send1On, 0.0));
    assert_eq!(off, 0.0, "off is silent");
    let back = send(&|e| {
        e.set_param(0, Param::Send1On, 0.0);
        e.set_param(0, Param::Send1On, 1.0);
    });
    assert_eq!(back, post_full, "and keeps its level");
    let muted = send(&|e| {
        e.set_param(0, Param::Send1Pre, 1.0);
        e.set_param(0, Param::Mute, 1.0);
    });
    assert_eq!(muted, 0.0, "mute silences a pre send");
}

#[test]
fn each_send_feeds_its_own_processor_bus() {
    for (i, send) in [Param::Send1, Param::Send2, Param::Send3, Param::Send4]
        .into_iter()
        .enumerate()
    {
        let mut e = Engine::new(48_000.0);
        e.set_param(0, send, 1.0);
        e.note_on(0, 57, 1.0);
        e.render(BLOCK);
        for (n, bus) in e.mixer.sends.iter().enumerate() {
            let peak = bus.iter().fold(0.0_f32, |m, x| m.max(x.abs()));
            assert_eq!(peak > 0.0, n == i, "send {} on bus {n}", i + 1);
        }
    }
}

#[test]
fn strip_parameters_never_reach_the_synth() {
    let mut e = Engine::new(48_000.0);
    e.set_param(0, Param::Level, 0.25);
    assert_eq!(e.param_value(0, Param::Level), 0.25);
    // Every strip parameter has a default, and nothing else is one.
    assert_eq!(
        Param::ALL.iter().filter(|(p, _)| p.is_strip()).count(),
        STRIP_DEFAULTS.len()
    );
    assert!(STRIP_DEFAULTS.iter().all(|(p, _)| p.is_strip()));
}

#[test]
fn sixteen_full_synths_stay_bounded_in_stereo() {
    let mut e = Engine::new(48_000.0);
    e.set_param(0, Param::MasterGain, 1.0);
    for synth in 0..SYNTHS {
        e.set_param(synth, Param::Pan, synth as f32 / 7.5 - 1.0);
        e.set_param(synth, Param::Vco2Level, 1.0);
        e.set_param(synth, Param::Vco3Level, 1.0);
        e.note_on(synth, 36 + 3 * synth as u8, 1.0);
    }
    for _ in 0..200 {
        e.render(BLOCK);
        assert!(e.output().iter().all(|s| s.is_finite() && s.abs() <= 1.0));
    }
}

#[test]
fn inserts_are_per_strip_and_in_series() {
    let play = |setup: fn(&mut Engine)| {
        let mut e = Engine::new(48_000.0);
        setup(&mut e);
        e.note_on(0, 57, 1.0);
        e.render(BLOCK);
        e.output().to_vec()
    };
    let dry = play(|_| {});
    // The same slot types in two orders sound different.
    let drive_eq = play(|e| {
        e.set_param(0, Param::I1Type, 2.0);
        e.set_param(0, Param::I1A, 0.9);
        e.set_param(0, Param::I2Type, 4.0);
        e.set_param(0, Param::I2C, 1.0);
    });
    let eq_drive = play(|e| {
        e.set_param(0, Param::I1Type, 4.0);
        e.set_param(0, Param::I1C, 1.0);
        e.set_param(0, Param::I2Type, 2.0);
        e.set_param(0, Param::I2A, 0.9);
    });
    assert!(drive_eq != dry && eq_drive != dry && drive_eq != eq_drive);
    // A neutral EQ slot changes nothing; a slot on synth 1 doesn't touch synth 0.
    assert!(play(|e| e.set_param(0, Param::I3Type, 4.0)) == dry);
    assert!(
        play(|e| {
            e.set_param(1, Param::I1Type, 3.0);
            e.set_param(1, Param::I1A, 1.0);
        }) == dry
    );
}

#[test]
fn insert_parameters_are_the_strips_own() {
    let mut e = Engine::new(48_000.0);
    e.set_param(2, Param::I2Type, 5.0);
    e.set_param(2, Param::I2B, 0.7);
    assert_eq!(e.param_value(2, Param::I2Type), 5.0);
    assert_eq!(e.param_value(0, Param::I2Type), 0.0);
    assert_eq!(e.param_value(2, Param::I2B), 0.7);
    e.reset(2);
    assert_eq!(
        e.param_value(2, Param::I2Type),
        0.0,
        "reset puts the slots back"
    );
    assert_eq!(e.param_value(2, Param::I2E), 0.0);
    assert_eq!(e.param_value(2, Param::I2A), 0.5);
}

#[test]
fn drive_shapes_the_synth_bus_only() {
    let play = |mode: f32| {
        let mut e = Engine::new(48_000.0);
        e.set_param(0, Param::I1Type, mode);
        e.set_param(0, Param::I1A, 1.0);
        e.set_param(1, Param::Level, 0.0);
        e.note_on(0, 57, 1.0);
        e.note_on(1, 57, 1.0);
        e.render(BLOCK);
        e.output().to_vec()
    };
    assert!(play(0.0) != play(2.0), "drive changes the sound");
    assert_eq!(play(0.0), play(0.0));
}

/// The first block of a held note on synth 0, after `setup`.
fn first_block(setup: impl FnOnce(&mut Engine)) -> Vec<f32> {
    let mut e = Engine::new(48_000.0);
    setup(&mut e);
    e.note_on(0, 57, 1.0);
    let mut all = Vec::new();
    for _ in 0..80 {
        e.render(BLOCK);
        all.extend_from_slice(e.output());
    }
    all
}

#[test]
fn the_effects_sound_through_a_send_and_a_return() {
    let dry = first_block(|_| {});
    // Returns at unity by default (#660): a send alone is heard.
    let sent = first_block(|e| {
        e.set_param(0, Param::Send1, 1.0);
        e.set_param(0, Param::P1A, 0.39);
        e.set_param(0, Param::Send2, 1.0);
    });
    assert!(dry != sent, "a send alone is heard");
    // Sends at 0: nothing changes, whatever the returns.
    let no_send = first_block(|e| {
        e.set_param(0, Param::P1Return, 1.0);
        e.set_param(0, Param::P2Return, 1.0);
    });
    assert!(dry == no_send, "a return alone is silent");
    // Returns down: the sends are silent.
    let muted = first_block(|e| {
        e.set_param(0, Param::Send1, 1.0);
        e.set_param(0, Param::Send2, 1.0);
        e.set_param(0, Param::P1Return, 0.0);
        e.set_param(0, Param::P2Return, 0.0);
    });
    assert!(dry == muted, "a return at 0 mutes its effect");
}

#[test]
fn effect_parameters_are_global() {
    let mut e = Engine::new(48_000.0);
    e.set_param(3, Param::P1Return, 0.4);
    e.set_param(5, Param::P2A, 0.9);
    for synth in [0, 3, 15] {
        assert_eq!(e.param_value(synth, Param::P1Return), 0.4);
        assert_eq!(e.param_value(synth, Param::P2A), 0.9);
    }
    e.reset(2);
    assert_eq!(e.param_value(0, Param::P1Return), 0.4, "reset leaves them");
}

#[test]
fn sixteen_synths_through_both_effects_stay_bounded() {
    let mut e = Engine::new(48_000.0);
    e.set_param(0, Param::MasterGain, 1.0);
    e.set_param(0, Param::P1Return, 1.0);
    e.set_param(0, Param::P1B, 1.0);
    e.set_param(0, Param::P1D, 1.0);
    e.set_param(0, Param::P2Return, 1.0);
    e.set_param(0, Param::P2A, 1.0);
    for synth in 0..SYNTHS {
        e.set_param(synth, Param::Send1, 1.0);
        e.set_param(synth, Param::Send2, 1.0);
        e.set_param(synth, Param::I1Type, 3.0);
        e.set_param(synth, Param::I1A, 1.0);
        e.set_param(synth, Param::I2Type, 4.0);
        e.set_param(synth, Param::I2A, 0.9);
        e.set_param(synth, Param::I3Type, 5.0);
        e.set_param(synth, Param::I3A, 0.5);
        e.set_param(synth, Param::I3B, 0.6);
        e.note_on(synth, 36 + 3 * synth as u8, 1.0);
    }
    for _ in 0..600 {
        e.render(BLOCK);
        assert!(e.output().iter().all(|s| s.is_finite() && s.abs() <= 1.0));
    }
}

/// Spec 005 Req 9: 16 synths cycling through the models, each on
/// that model's first preset, play together within ±1.
#[test]
fn sixteen_synths_of_every_model_play_together() {
    let mut e = Engine::new(48_000.0);
    e.set_param(0, Param::MasterGain, 1.0);
    for synth in 0..SYNTHS {
        let (model, _) = Model::ALL[synth % Model::ALL.len()];
        let (preset, _) = Preset::ALL
            .iter()
            .find(|(p, _)| p.model() == model)
            .copied()
            .expect("every model has a preset");
        e.preset(synth, preset);
        assert_eq!(e.param_value(synth, Param::Model), model as u32 as f32);
        e.note_on(synth, 36 + 3 * synth as u8, 1.0);
    }
    for _ in 0..400 {
        e.render(BLOCK);
        assert!(e.output().iter().all(|s| s.is_finite() && s.abs() <= 1.0));
    }
    // Every held note sounds; a drum kit's hit is a one-shot and has rung out.
    let held = (0..SYNTHS)
        .filter(|s| !Model::ALL[s % Model::ALL.len()].0.uses_drums())
        .count();
    assert_eq!(e.active_voices(), held);
}

/// Peak of a held loud note on synth 0 after `setup`.
fn loud_peak(setup: impl FnOnce(&mut Engine)) -> f32 {
    let mut e = Engine::new(48_000.0);
    e.set_param(0, Param::MasterGain, 1.0);
    e.set_param(0, Param::Vco2Level, 1.0);
    e.set_param(0, Param::AdsrSustain, 1.0);
    setup(&mut e);
    e.note_on(0, 57, 1.0);
    let mut peak = 0.0_f32;
    for i in 0..400 {
        e.render(BLOCK);
        if i > 300 {
            peak = peak.max(side_peaks(&mut e, 1).0);
        }
    }
    peak
}

#[test]
fn the_master_compressor_turns_a_loud_mix_down() {
    let plain = loud_peak(|_| {});
    let squeezed = loud_peak(|e| {
        e.set_param(0, Param::CompThreshold, -30.0);
        e.set_param(0, Param::CompRatio, 8.0);
    });
    assert!(squeezed < 0.7 * plain, "{squeezed} vs {plain}");
    let mut e = Engine::new(48_000.0);
    assert_eq!(e.gain_reduction_db(), 0.0);
    e.set_param(0, Param::CompThreshold, -40.0);
    e.set_param(0, Param::CompRatio, 20.0);
    e.note_on(0, 57, 1.0);
    for _ in 0..100 {
        e.render(BLOCK);
    }
    assert!(e.gain_reduction_db() > 3.0);
}

#[test]
fn the_master_eq_shapes_the_mix_and_flat_leaves_it() {
    let flat = first_block(|_| {});
    let same = first_block(|e| e.set_param(0, Param::EqMid1Freq, 800.0));
    assert!(flat == same, "a band at 0 dB changes nothing");
    let boosted = first_block(|e| {
        e.set_param(0, Param::EqMid1Freq, 220.0);
        e.set_param(0, Param::EqMid1Gain, 12.0);
    });
    assert!(flat != boosted);
    let mut e = Engine::new(48_000.0);
    e.set_param(3, Param::EqHighGain, -6.0);
    assert_eq!(e.param_value(0, Param::EqHighGain), -6.0);
}

#[test]
fn meters_read_the_post_fader_peaks_and_start_over() {
    let mut e = Engine::new(48_000.0);
    assert!(e.meters().iter().all(|m| *m == 0.0));
    e.note_on(0, 57, 1.0);
    e.set_param(0, Param::Send1, 1.0);
    e.set_param(0, Param::P1Return, 1.0);
    e.set_param(0, Param::P1A, 0.2);
    for _ in 0..80 {
        e.render(BLOCK);
    }
    let m = *e.meters();
    assert!(m[0] > 0.05 && m[0] <= 1.0, "strip 0: {}", m[0]);
    assert_eq!(m[1], 0.0, "an idle strip reads zero");
    assert!(
        m[STRIPS] > 0.0 && m[STRIPS + 1] > 0.0,
        "master left and right"
    );
    assert!(m[STRIPS + 2] > 0.0, "the echo return has something");
    assert_eq!(m[STRIPS + 3], 0.0, "and the reverb does not");
    // The fader scales the strip's reading.
    e.clear_meters();
    assert!(e.meters().iter().all(|m| *m == 0.0));
    e.set_param(0, Param::Level, 0.25);
    e.render(BLOCK);
    assert!(e.meters()[0] < 0.5 * m[0]);
}

#[test]
fn muted_and_unsoloed_strips_read_zero() {
    let mut e = Engine::new(48_000.0);
    e.note_on(0, 57, 1.0);
    e.note_on(1, 64, 1.0);
    e.set_param(0, Param::Mute, 1.0);
    for _ in 0..40 {
        e.render(BLOCK);
    }
    assert_eq!(e.meters()[0], 0.0);
    assert!(e.meters()[1] > 0.0);
    e.set_param(0, Param::Mute, 0.0);
    e.set_param(0, Param::Solo, 1.0);
    e.clear_meters();
    for _ in 0..40 {
        e.render(BLOCK);
    }
    assert!(e.meters()[0] > 0.0);
    assert_eq!(e.meters()[1], 0.0);
}

/// Render `blocks` blocks and return the output.
fn render_out(e: &mut Engine, blocks: usize) -> Vec<f32> {
    let mut all = Vec::new();
    for _ in 0..blocks {
        e.render(BLOCK);
        all.extend_from_slice(e.output());
    }
    all
}

const GROUPS_N: usize = crate::mixer::GROUPS;
const G1: usize = SYNTHS;
const G2: usize = SYNTHS + 1;

#[test]
fn a_strip_routed_to_a_group_is_heard_through_the_group() {
    let play = |setup: fn(&mut Engine)| {
        let mut e = Engine::new(48_000.0);
        setup(&mut e);
        e.note_on(0, 57, 1.0);
        render_out(&mut e, 40)
    };
    let direct = play(|_| {});
    let via = play(|e| e.set_param(0, Param::Out, 1.0));
    assert!(direct == via, "a group at unity changes nothing");
    let quiet = play(|e| {
        e.set_param(0, Param::Out, 1.0);
        e.set_param(G1, Param::Level, 0.25);
    });
    assert!(
        quiet.iter().fold(0.0_f32, |m, x| m.max(x.abs()))
            < 0.4 * direct.iter().fold(0.0_f32, |m, x| m.max(x.abs()))
    );
    let muted = play(|e| {
        e.set_param(0, Param::Out, 1.0);
        e.set_param(G1, Param::Mute, 1.0);
    });
    assert!(
        muted.iter().all(|x| *x == 0.0),
        "a muted group silences what it carries"
    );
    let mut e = Engine::new(48_000.0);
    e.set_param(0, Param::Out, 1.0);
    e.set_param(G1, Param::Pan, -1.0);
    e.note_on(0, 57, 1.0);
    let out = render_out(&mut e, 40);
    let side = |from: usize| {
        (0..40)
            .flat_map(|b| out[b * 2 * BLOCK + from..b * 2 * BLOCK + from + BLOCK].to_vec())
            .fold(0.0_f32, |m, x| m.max(x.abs()))
    };
    assert!(
        side(0) > 0.01 && side(BLOCK) == 0.0,
        "balance −1 keeps only the left"
    );
}

#[test]
fn routes_cannot_loop() {
    let mut e = Engine::new(48_000.0);
    e.set_param(G1, Param::Out, 1.0);
    assert_eq!(
        e.param_value(G1, Param::Out),
        0.0,
        "a group can't feed itself"
    );
    e.set_param(G2, Param::Out, 1.0);
    assert_eq!(e.param_value(G2, Param::Out), 0.0, "nor a lower group");
    e.set_param(G1, Param::Out, 2.0);
    assert_eq!(e.param_value(G1, Param::Out), 2.0, "but a higher one");
    e.set_param(0, Param::Out, 8.0);
    assert_eq!(e.param_value(0, Param::Out), 8.0, "any group for a synth");
    e.set_param(0, Param::Out, 99.0);
    assert_eq!(
        e.param_value(0, Param::Out),
        9.0,
        "clamped to nowhere (#161), not wrapped"
    );
}

#[test]
fn a_chain_of_groups_reaches_the_master() {
    let mut e = Engine::new(48_000.0);
    e.set_param(0, Param::Out, 1.0);
    e.set_param(G1, Param::Out, 2.0);
    e.set_param(G2, Param::Level, 0.0);
    e.note_on(0, 57, 1.0);
    assert!(
        render_out(&mut e, 40).iter().all(|x| *x == 0.0),
        "the second group's fader closes it"
    );
    e.set_param(G2, Param::Level, 1.0);
    assert!(render_out(&mut e, 40).iter().any(|x| *x != 0.0));
    let m = *e.meters();
    assert!(m[G1] > 0.0 && m[G2] > 0.0, "both groups meter");
}

#[test]
fn solo_keeps_the_groups_in_a_soloed_path_heard() {
    let heard = |solo: usize| {
        let mut e = Engine::new(48_000.0);
        e.set_param(0, Param::Out, 1.0);
        e.note_on(0, 57, 1.0);
        e.note_on(1, 64, 1.0);
        e.set_param(solo, Param::Solo, 1.0);
        for _ in 0..40 {
            e.render(BLOCK);
        }
        let m = *e.meters();
        (m[0] > 0.0, m[1] > 0.0, m[G1] > 0.0)
    };
    assert_eq!(
        heard(0),
        (true, false, true),
        "a soloed strip is heard through its group"
    );
    assert_eq!(
        heard(1),
        (false, true, false),
        "and the group it doesn't pass is not"
    );
    assert_eq!(
        heard(G1),
        (true, false, true),
        "a soloed group is heard with what feeds it"
    );
}

#[test]
fn a_group_has_inserts_for_the_mix_it_carries() {
    let play = |setup: fn(&mut Engine)| {
        let mut e = Engine::new(48_000.0);
        e.set_param(0, Param::Out, 1.0);
        e.set_param(1, Param::Out, 1.0);
        setup(&mut e);
        e.note_on(0, 57, 1.0);
        e.note_on(1, 64, 1.0);
        render_out(&mut e, 60)
    };
    let dry = play(|_| {});
    assert!(
        play(|e| e.set_param(G1, Param::I1Type, 4.0)) == dry,
        "a flat EQ on a group"
    );
    let boosted = play(|e| {
        e.set_param(G1, Param::I1Type, 4.0);
        e.set_param(G1, Param::I1C, 1.0);
        e.set_param(G1, Param::I1B, 0.4);
    });
    assert!(boosted != dry);
    let peak = |x: &[f32]| x.iter().fold(0.0_f32, |m, v| m.max(v.abs()));
    let squeezed = play(|e| {
        e.set_param(G1, Param::I1Type, 5.0);
        e.set_param(G1, Param::I1A, 0.1);
        e.set_param(G1, Param::I1B, 0.9);
    });
    assert!(
        peak(&squeezed) < 0.6 * peak(&dry),
        "{} vs {}",
        peak(&squeezed),
        peak(&dry)
    );
    // The inserts are the group's own: strips going straight to the master keep theirs.
    let strip_only = play(|e| {
        e.set_param(0, Param::I1Type, 3.0);
        e.set_param(0, Param::I1A, 1.0);
    });
    assert!(strip_only != dry);
}

#[test]
fn groups_have_sends_of_their_own() {
    let mut e = Engine::new(48_000.0);
    e.set_param(0, Param::Out, 1.0);
    e.set_param(G1, Param::Send3, 1.0);
    e.note_on(0, 57, 1.0);
    e.render(BLOCK);
    let peak = |b: &[f32]| b.iter().fold(0.0_f32, |m, x| m.max(x.abs()));
    assert!(peak(&e.mixer.sends[2]) > 0.0);
    assert_eq!(peak(&e.mixer.sends[0]), 0.0);
}

#[test]
fn sixteen_strips_through_eight_groups_stay_bounded() {
    let mut e = Engine::new(48_000.0);
    e.set_param(0, Param::MasterGain, 1.0);
    for synth in 0..SYNTHS {
        e.set_param(synth, Param::Out, 1.0 + (synth % GROUPS_N) as f32);
        e.set_param(synth, Param::Vco2Level, 1.0);
        e.note_on(synth, 36 + 3 * synth as u8, 1.0);
    }
    for g in 0..GROUPS_N {
        // Chain the groups: each into the next, the last into the master.
        if g + 1 < GROUPS_N {
            e.set_param(SYNTHS + g, Param::Out, (g + 2) as f32);
        }
    }
    for _ in 0..200 {
        e.render(BLOCK);
        assert!(e.output().iter().all(|s| s.is_finite() && s.abs() <= 1.0));
    }
}

#[test]
fn processors_can_be_chained_through_the_engine() {
    let play = |chained: bool| {
        let mut e = Engine::new(48_000.0);
        // P1 an echo with no return, P2 a reverb fed only by P1; the strip sends to P1 only.
        e.set_param(0, Param::Send1, 1.0);
        e.set_param(0, Param::P1Return, 0.0);
        e.set_param(0, Param::P2Return, 1.0);
        e.set_param(0, Param::P2In, if chained { 1.0 } else { 0.0 });
        // The echo's first repeat comes after 300 ms.
        e.note_on(0, 57, 1.0);
        render_out(&mut e, 400)
    };
    let alone = play(false);
    let chained = play(true);
    assert!(alone != chained, "the chain changes the mix");
    assert_eq!(Engine::new(48_000.0).param_value(0, Param::P2In), 0.0);
}

#[test]
fn chain_parameters_are_global_and_p1_has_none() {
    let mut e = Engine::new(48_000.0);
    e.set_param(3, Param::P3In, 1.0);
    assert_eq!(e.param_value(0, Param::P3In), 1.0);
    e.reset(2);
    assert_eq!(e.param_value(0, Param::P3In), 1.0, "reset leaves it");
    e.set_param(0, Param::P4In, 7.0);
    assert_eq!(e.param_value(0, Param::P4In), 1.0, "clamped");
    assert!(!Param::ALL.iter().any(|(_, n)| *n == "P1In"));
}

#[test]
fn four_chained_processors_stay_bounded() {
    let mut e = Engine::new(48_000.0);
    e.set_param(0, Param::MasterGain, 1.0);
    for (i, ty) in [(0, 4.0), (1, 3.0), (2, 1.0), (3, 2.0)] {
        let p = [Param::P1Type, Param::P2Type, Param::P3Type, Param::P4Type][i];
        let r = [
            Param::P1Return,
            Param::P2Return,
            Param::P3Return,
            Param::P4Return,
        ][i];
        e.set_param(0, p, ty);
        e.set_param(0, r, 1.0);
    }
    for p in [Param::P2In, Param::P3In, Param::P4In] {
        e.set_param(0, p, 1.0);
    }
    for synth in 0..SYNTHS {
        e.set_param(synth, Param::Send1, 1.0);
        e.note_on(synth, 36 + 3 * synth as u8, 1.0);
    }
    for _ in 0..400 {
        e.render(BLOCK);
        assert!(e.output().iter().all(|s| s.is_finite() && s.abs() <= 1.0));
    }
}

#[test]
fn compressor_parameters_are_global() {
    let mut e = Engine::new(48_000.0);
    e.set_param(4, Param::CompRatio, 6.0);
    assert_eq!(e.param_value(0, Param::CompRatio), 6.0);
    e.reset(1);
    assert_eq!(e.param_value(0, Param::CompRatio), 6.0);
}

#[test]
fn short_blocks_leave_the_tail_silent() {
    let mut e = Engine::new(48_000.0);
    e.note_on(0, 69, 1.0);
    e.render(BLOCK);
    e.render(64);
    assert!(
        e.output()
            .iter()
            .skip(64)
            .take(BLOCK - 64)
            .all(|s| *s == 0.0)
    );
}

#[test]
fn bad_sample_rate_falls_back() {
    let e = Engine::new(f32::NAN);
    assert_eq!(e.sample_rate, 48_000.0);
}

#[test]
fn an_imported_note_starts_on_its_exact_sample() {
    let mut e = Engine::new(48_000.0);
    assert_eq!(import(&mut e, &one_note(0)), Ok(1));
    e.song_play();
    // 24_000 = 187 blocks + 64 frames; Mono's VCOs lag by LATENCY.
    for _ in 0..187 {
        e.render(BLOCK);
        assert_eq!(peak(&e), 0.0);
    }
    e.render(BLOCK);
    let left = &e.output()[..BLOCK];
    assert!(left[..64].iter().all(|s| *s == 0.0));
    assert!(
        left[64..64 + LATENCY + 2].iter().any(|s| *s != 0.0),
        "the note should start at frame 64"
    );
}

#[test]
fn clock_steps_land_on_their_samples_through_render() {
    let mut e = Engine::new(48_000.0);
    e.song_play();
    let mut onsets = Vec::new();
    let mut last = None;
    // One frame at a time, so the step a frame fires is visible.
    for s in 0..48_000u64 {
        e.render(1);
        if e.clock().step() != last {
            last = e.clock().step();
            onsets.push(s);
        }
    }
    let want: Vec<u64> = (0..8).map(|k| k * 6000).collect();
    assert_eq!(onsets, want);
}

/// #295: an imported note held past the last start sounds until its end, on
/// through the empty scenes after it.
#[test]
fn an_imported_held_note_rings_to_its_end() {
    // At 120 BPM a bar is 2 s: a note from 0.5 s held 12 bars.
    let held = vec![
        0x83, 0x60, 0x90, 60, 100, 0x81, 0xB4, 0x00, 0x80, 60, 0, 0x00, 0xFF, 0x2F, 0,
    ];
    let mut e = Engine::new(48_000.0);
    import(&mut e, &file(0, 480, &[held])).expect("imports");
    e.song_play();
    // Ten bars in: 20 s.
    for _ in 0..(48_000 * 20 / BLOCK) {
        e.render(BLOCK);
    }
    assert!(e.clock().playing(), "the song is still playing");
    assert!(gated(&e, Owner::Track(0)), "the note still sounds");
}

/// ADR-0022: one transport. Pause holds the place and play goes on from it;
/// stop goes back to the top.
#[test]
fn pause_holds_the_place_and_stop_goes_to_the_top() {
    let mut e = Engine::new(48_000.0);
    e.set_tempo(60.0);
    e.song_play();
    for _ in 0..100 {
        e.render(BLOCK);
    }
    // 12_800 samples at 12_000 per step: steps 0 and 1 have fired.
    assert_eq!(e.clock().step(), Some(1));
    e.song_pause();
    let at = e.clock().position();
    e.render(BLOCK);
    assert!(!e.clock().playing());
    assert_eq!((e.clock().position(), e.clock().step()), (at, Some(1)));
    e.song_play();
    for _ in 0..90 {
        e.render(BLOCK);
    }
    assert_eq!(e.clock().step(), Some(2), "on from where it paused");
    e.song_stop();
    assert_eq!((e.clock().position(), e.clock().step()), (0, None));
    e.song_play();
    e.render(BLOCK);
    assert_eq!(e.clock().step(), Some(0), "from the top again");
}

/// Pausing lets the song's notes go and leaves the keyboard's held.
#[test]
fn pause_releases_song_voices_but_not_live_ones() {
    let mut e = Engine::new(48_000.0);
    import(&mut e, &one_note(0)).expect("imports");
    e.note_on(0, 72, 1.0);
    e.song_play();
    for _ in 0..200 {
        e.render(BLOCK);
    }
    assert!(gated(&e, Owner::Track(0)), "the song's note sounds");
    e.song_pause();
    assert!(
        gated(&e, Owner::Live(0)),
        "the live Mono voice is still held"
    );
    assert!(
        !gated(&e, Owner::Track(0)),
        "the song's Mono voice is released"
    );
}

#[test]
fn bad_files_are_rejected_and_keep_the_old_song() {
    let mut e = Engine::new(48_000.0);
    import(&mut e, &one_note(0)).expect("imports");
    assert_eq!(import(&mut e, b"not midi"), Err(smf::Error::NotMidi.code()));
    assert_eq!(e.song().tracks.len(), 1);
    assert!(e.midi_buffer(MAX_MIDI + 1).is_none());
}

/// The shipped demo (tools/make_demo_mid.py) imports as four tracks, one per
/// channel, on synths 0–3.
#[test]
fn demo_file_imports() {
    let mut e = Engine::new(48_000.0);
    let tracks = import(
        &mut e,
        include_bytes!("../../../../examples/scores/canon.mid"),
    );
    assert_eq!(tracks, Ok(4));
    let synths: Vec<Option<usize>> = (0..4).map(|t| e.song_routed(t)).collect();
    assert_eq!(
        synths,
        vec![Some(0), Some(1), Some(2), Some(3)],
        "one synth per track"
    );
}

/// A kit on synth `s`, master at full, and the peak of `blocks` rendered.
fn kit(s: usize) -> Engine {
    let mut e = Engine::new(48_000.0);
    e.set_param(0, Param::MasterGain, 1.0);
    e.preset(s, Preset::Kit808);
    e
}

fn run(e: &mut Engine, blocks: usize) -> f32 {
    let mut heard = 0.0_f32;
    for _ in 0..blocks {
        e.render(BLOCK);
        assert!(e.output().iter().all(|s| s.is_finite() && s.abs() <= 1.0));
        heard = heard.max(peak(e));
    }
    heard
}

/// #114: a synth slot holding the TR-808 plays its pads, one voice each,
/// and they ring out.
#[test]
fn a_kit_slot_plays_its_pads() {
    let mut e = kit(0);
    for note in [36, 38, 42] {
        e.note_on(0, note, 0.8);
    }
    assert_eq!(e.active_voices(), 3);
    assert!(run(&mut e, 20) > 0.05);
    // One-shots: a note-off changes nothing.
    e.note_off(0, 36);
    assert_eq!(e.active_voices(), 3);
    run(&mut e, 48_000 * 3 / BLOCK);
    assert_eq!(e.active_voices(), 0, "every pad has rung out");
}

#[test]
fn a_pad_hit_again_retriggers_its_own_voice() {
    let mut e = kit(0);
    for _ in 0..10 {
        e.note_on(0, 42, 0.8);
        run(&mut e, 2);
        assert_eq!(e.active_voices(), 1);
    }
    // Any other key with the closed hat's place plays it too.
    e.note_on(0, 44, 0.8);
    assert_eq!(e.active_voices(), 1);
}

#[test]
fn the_closed_hat_chokes_the_open_hat() {
    let mut e = kit(0);
    e.note_on(0, 46, 0.8);
    run(&mut e, 10);
    e.note_on(0, 42, 0.8);
    run(&mut e, 1);
    assert_eq!(e.active_voices(), 1, "only the closed hat is left");
    run(&mut e, 48_000 / 5 / BLOCK);
    assert_eq!(e.active_voices(), 0);
    // Alone, the open hat is still ringing then.
    let mut open = kit(0);
    open.note_on(0, 46, 0.8);
    run(&mut open, 11 + 48_000 / 5 / BLOCK);
    assert_eq!(open.active_voices(), 1);
}

#[test]
fn a_hard_hit_is_accented_and_the_knobs_reach_the_pads() {
    let hit = |velocity: f32, level: Option<f32>| {
        let mut e = kit(0);
        if let Some(l) = level {
            e.set_param(0, Param::BdLevel, l);
        }
        e.note_on(0, 36, velocity);
        run(&mut e, 40)
    };
    // Accent 0.5 at velocity 1, none at 0.8: 1.5 / 0.8 louder.
    let ratio = hit(1.0, None) / hit(0.8, None);
    assert!((ratio - 1.875).abs() < 1.0e-3, "{ratio}");
    assert_eq!(hit(1.0, Some(0.0)), 0.0, "a pad at level 0 is silent");
}

/// #264: the Heavy kits are their machine with a kick tuned down, driven and
/// louder in its tail.
#[test]
fn the_heavy_kits_have_a_deeper_louder_kick() {
    // The tail's loudness, tune and drive; the engine stays in here, as one
    // is large for a test thread's stack.
    let tail = |preset: Preset| {
        let mut e = Engine::new(48_000.0);
        e.set_param(0, Param::MasterGain, 1.0);
        e.preset(0, preset);
        e.note_on(0, 36, 0.8);
        run(&mut e, 48_000 / 5 / BLOCK);
        let loud = run(&mut e, 48_000 / 5 / BLOCK);
        (
            loud,
            e.param_value(0, Param::BdTune),
            e.param_value(0, Param::BdDrive),
        )
    };
    for (stock, heavy) in [
        (Preset::Kit808, Preset::Heavy808),
        (Preset::Kit909, Preset::Heavy909),
    ] {
        assert_eq!(stock.model(), heavy.model());
        let (quiet, _, _) = tail(stock);
        let (loud, tune, drive) = tail(heavy);
        assert!(loud > 1.5 * quiet, "{heavy:?}: tail {loud} vs {quiet}");
        assert!(tune < 0.0, "{heavy:?} is tuned down");
        assert!(drive > 0.0, "{heavy:?} is driven");
    }
}

/// #114: a MIDI file's channel 10, imported, plays on the slot its track is
/// routed to, when that slot holds the kit.
#[test]
fn channel_ten_plays_on_a_kit_slot() {
    let mut e = kit(2);
    assert_eq!(import(&mut e, &one_note(9)), Ok(1));
    route_track(&mut e, 0, Some(2));
    e.song_play();
    let heard = run(&mut e, 48_000 * 3 / 4 / BLOCK);
    assert!(heard > 0.05, "the kick at 0.5 s");
    assert_eq!(e.pools[0].active(), 0, "nothing on synth 0");
}

fn load_text(e: &mut Engine, text: &str) -> Result<(), SongError> {
    e.song_buffer(text.len())
        .expect("fits")
        .copy_from_slice(text.as_bytes());
    e.load_song()
}

const FOUR: &str = "tempo 120\ntrack kit drums\nclip b = kit /16\n  bd x...x...x...x...\n";

/// #100: `bd x...x...x...x...` at 120 BPM and 48 kHz hits on 0, 24000,
/// 48000 and 72000, rendered a frame at a time.
#[test]
fn a_drum_lane_hits_on_its_exact_samples() {
    let mut e = kit(0);
    assert_eq!(load_text(&mut e, FOUR), Ok(()));
    assert_eq!(e.song_routed(0), Some(0), "the first kit plays the track");
    e.song_play();
    let mut hits = Vec::new();
    let mut count = e.note_count;
    for s in 0..96_000u64 {
        e.render(1);
        if e.note_count != count {
            count = e.note_count;
            hits.push(s);
        }
    }
    assert_eq!(hits, vec![0, 24_000, 48_000, 72_000]);
}

/// The clock steps (at 120 BPM and 48 kHz, 6000 samples each) that start
/// a note within `steps` steps, rendered a frame at a time.
fn hit_steps(e: &mut Engine, steps: u64) -> Vec<u64> {
    let mut hits = Vec::new();
    let mut count = e.note_count;
    for s in 0..steps * 6000 {
        e.render(1);
        if e.note_count != count {
            for _ in count..e.note_count {
                hits.push(s / 6000);
            }
            count = e.note_count;
        }
    }
    hits
}

/// #487: three scenes a hit pattern each (one every 4 steps, two every 2
/// for two bars, three every 8), the arrangement eight bars of one.
const LAUNCH: &str = "tempo 120\ntrack kit drums\nclip a = kit\n  bd x...\nclip b = kit\n  sn x.\n\
                      clip c = kit\n  ch x.......\nsnapshot s: strip1.Send2 0.25\n\
                      scene one 1: a\nscene two 2: b [s]\nscene three 1: c\n\
                      arrange one one one one one one one one\n";

/// The clock steps of the hits in the next `steps` steps, from `at`.
fn hits_at(e: &mut Engine, at: u64, steps: u64) -> Vec<u64> {
    hit_steps(e, steps).into_iter().map(|s| s + at).collect()
}

fn launch_song() -> Engine {
    let mut e = kit(0);
    assert_eq!(load_text(&mut e, LAUNCH), Ok(()));
    e
}

/// #487: the same launches at the same steps render the same samples.
#[test]
fn launches_render_the_same_every_time() {
    let take = || {
        let mut e = launch_song();
        e.song_play();
        let mut out = Vec::new();
        for b in 0..1_500 {
            match b {
                100 => e.song_launch(1, Quantize::Bar),
                600 => e.song_launch(2, Quantize::Now),
                900 => e.song_resume_arrangement(Quantize::End),
                _ => {}
            }
            e.render(BLOCK);
            out.extend_from_slice(e.output());
        }
        out
    };
    let (a, b) = (take(), take());
    assert!(a.iter().any(|s| *s != 0.0));
    assert!(a == b);
}

/// #488: two snapshots on strip 1's send, switched from buttons.
const SNAPS: &str = "tempo 120\ntrack kit drums\nclip a = kit\n  bd x...\n\
                     snapshot dry: strip1.Send2 0.1\nsnapshot wet: strip1.Send2 0.7\n\
                     scene one 1: a\nscene two 1: a [dry]\narrange one one two\n";

/// The first frame from now strip 1's Send2 is `want`, within `frames`.
fn frame_when(e: &mut Engine, want: f32, frames: u64) -> Option<u64> {
    (0..frames).find(|_| {
        e.render(1);
        e.param_value(0, Param::Send2) == want
    })
}

/// #488: a snapshot switched on Bar is set on the next bar line, the scene
/// playing on; on Now and while stopped at once.
#[test]
fn a_snapshot_switched_from_a_button_lands_on_the_bar() {
    let mut e = kit(0);
    assert_eq!(load_text(&mut e, SNAPS), Ok(()));
    e.song_snapshot(1, Quantize::Now);
    assert_eq!(e.param_value(0, Param::Send2), 0.7, "stopped: at once");
    e.song_snapshot(0, Quantize::Bar);
    assert_eq!(
        e.param_value(0, Param::Send2),
        0.1,
        "stopped, any moment is now"
    );
    e.song_play();
    hit_steps(&mut e, 5);
    e.song_snapshot(1, Quantize::Bar);
    assert_eq!(e.song_snapshot_queued(), Some((1, Quantize::Bar)));
    assert_eq!(
        frame_when(&mut e, 0.7, 70_000),
        Some(66_000),
        "on step 16, 11 steps of 6000 on"
    );
    assert_eq!(e.song_snapshot_queued(), None);
    assert_eq!(e.song_place(), Some((1, 0)), "the arrangement plays on");
    e.song_snapshot(0, Quantize::Now);
    assert_eq!(e.param_value(0, Param::Send2), 0.1, "now: at once");
}

/// #488: a modulation on the parameter still writes over a switched snapshot.
#[test]
fn a_modulation_writes_over_a_switched_snapshot() {
    let mut e = kit(0);
    let text = format!("{SNAPS}mod strip1.send2 = 0.3\n");
    assert_eq!(load_text(&mut e, &text), Ok(()));
    e.song_play();
    run(&mut e, 10);
    e.song_snapshot(1, Quantize::Now);
    run(&mut e, 2);
    assert_eq!(e.param_value(0, Param::Send2), 0.3);
}

/// #449: the entry each bar falls in, through the loop, for the deck lane.
#[test]
fn bar_entries_follow_the_arrangement_through_the_loop() {
    let mut e = kit(0);
    assert_eq!(e.bar_entry(0), None, "no arrangement");
    let text = "track kit drums\nclip a = kit\n  bd x...............\nclip b = kit\n  sn x...............\n\
                scene one 2: a\nscene two 1: b\narrange one two one\nloop 3 3\n";
    assert_eq!(load_text(&mut e, text), Ok(()));
    let bars: Vec<_> = (0..6).map(|b| e.bar_entry(b)).collect();
    assert_eq!(bars, [Some(0), Some(0), Some(1), Some(1), Some(1), Some(1)]);
    let text =
        "track kit drums\nclip a = kit\n  bd x...............\nscene one 1: a\narrange one one\n";
    assert_eq!(load_text(&mut e, text), Ok(()));
    let bars: Vec<_> = (0..3).map(|b| e.bar_entry(b)).collect();
    assert_eq!(bars, [Some(0), Some(1), None], "past the end");
}

/// ADR-0015: a snapshot sets its values on the first sample of its scene.
#[test]
fn a_snapshot_lands_on_its_scenes_first_sample() {
    let mut e = kit(0);
    let text = "track kit drums\nclip b = kit\n  bd x...\nsnapshot s: strip1.Send2 0.25, master.P2Return 0.6\n\
                scene one 1: b\nscene two 1: b [s]\narrange one two\n";
    assert_eq!(load_text(&mut e, text), Ok(()));
    e.song_play();
    let before = e.param_value(0, Param::Send2);
    let mut changed = None;
    for s in 0..120_000u64 {
        e.render(1);
        if changed.is_none() && e.param_value(0, Param::Send2) != before {
            changed = Some(s);
        }
    }
    assert_eq!(changed, Some(96_000), "bar 2 begins at 16 steps of 6000");
    assert_eq!(e.param_value(0, Param::Send2), 0.25);
    assert_eq!(
        e.param_value(5, Param::P2Return),
        0.6,
        "a global reaches every row"
    );
    assert_eq!(e.take_touched() & 1, 1, "the view is told");
    assert_eq!(e.take_touched(), 0, "once");
}

/// #225: a snapshot's solo still reworks who is heard, now that only a
/// solo or a route does; synth 1's strip falls silent at bar 2.
#[test]
fn a_snapshot_solo_silences_the_other_strips() {
    let mut e = kit(0);
    e.note_on(1, 64, 1.0);
    let text = "track kit drums\nclip b = kit\n  bd x...\nsnapshot s: strip1.Solo 1\n\
                scene one 1: b\nscene two 1: b [s]\narrange one two\n";
    assert_eq!(load_text(&mut e, text), Ok(()));
    assert_eq!(e.song_routed(0), Some(0), "the kit plays the track");
    e.song_play();
    run(&mut e, 90_000 / BLOCK);
    assert!(e.meters()[1] > 0.0, "synth 1 is heard before the snapshot");
    run(&mut e, 10_000 / BLOCK);
    e.clear_meters();
    run(&mut e, 4_000 / BLOCK);
    assert_eq!(e.meters()[1], 0.0, "the snapshot soloed strip 1 only");
}

/// A ramp climbs over its bars and reaches its end value at its end, a
/// block at a time.
#[test]
fn a_ramp_reaches_its_end_value() {
    let mut e = kit(0);
    let text = "track kit drums\nclip b = kit\n  bd x\nauto r = strip1.Send1 ramp 0 1 /1\n";
    assert_eq!(load_text(&mut e, text), Ok(()));
    e.song_play();
    let mut last = -1.0;
    for _ in 0..(96_000 / BLOCK) {
        e.render(BLOCK);
        let v = e.param_value(0, Param::Send1);
        assert!(v >= last, "{v} after {last}");
        last = v;
    }
    assert!(last > 0.99, "{last}");
    e.render(BLOCK);
    assert!(e.param_value(0, Param::Send1) < 0.01, "and loops");
}

/// Automating a mixer level is the same as setting it by hand at that block.
#[test]
fn automation_is_bit_identical_to_a_hand_set_value() {
    let song = |auto: bool| {
        format!(
            "track kit drums\nclip b = kit\n  bd x...\n{}",
            if auto {
                "auto l = strip1.Level 0.3 /1\n"
            } else {
                ""
            }
        )
    };
    let mut a = kit(0);
    let mut b = kit(0);
    assert_eq!(load_text(&mut a, &song(true)), Ok(()));
    assert_eq!(load_text(&mut b, &song(false)), Ok(()));
    b.set_param(0, Param::Level, 0.3);
    a.song_play();
    b.song_play();
    for _ in 0..200 {
        a.render(BLOCK);
        b.render(BLOCK);
        assert_eq!(a.output(), b.output());
    }
    assert!(a.output().iter().any(|s| *s != 0.0) || a.note_count > 0);
}

/// ADR-0019: a modulation writes its signal once per block, at the song's
/// position in bars (a bar is 96000 samples at 120 BPM).
#[test]
fn a_mod_follows_its_signal() {
    let mut e = kit(0);
    let text = "track kit drums\nclip b = kit\n  bd x...\nmod strip1.send1 = saw.range(0, 0.5)\n";
    assert_eq!(load_text(&mut e, text), Ok(()));
    e.render(BLOCK);
    assert_eq!(e.param_value(0, Param::Send1), 0.0, "stopped, nothing runs");
    e.song_play();
    for k in 0..(96_000 / BLOCK) {
        e.render(BLOCK);
        let want = 0.5 * (k * BLOCK) as f32 / 96_000.0;
        let v = e.param_value(0, Param::Send1);
        assert!((v - want).abs() < 1e-4, "block {k}: {v} for {want}");
    }
    assert!(e.take_touched() & 1 == 1, "the view hears of it");
}

/// A constant modulation is the same as setting the value by hand.
#[test]
fn a_constant_mod_is_bit_identical_to_a_hand_set_value() {
    let song = |m: &str| format!("track kit drums\nclip b = kit\n  bd x...\n{m}");
    let mut a = kit(0);
    let mut b = kit(0);
    assert_eq!(load_text(&mut a, &song("mod strip1.level = 0.3\n")), Ok(()));
    assert_eq!(load_text(&mut b, &song("")), Ok(()));
    b.set_param(0, Param::Level, 0.3);
    a.song_play();
    b.song_play();
    for _ in 0..200 {
        a.render(BLOCK);
        b.render(BLOCK);
        assert_eq!(a.output(), b.output());
    }
    assert!(a.output().iter().any(|s| *s != 0.0) || a.note_count > 0);
}

/// ADR-0019: snapshots, then lanes, then modulations; the last write wins, so a
/// modulation holds its parameter against a lane and a snapshot on it.
#[test]
fn a_mod_writes_after_a_lane_and_a_snapshot() {
    let mut e = kit(0);
    let text = "track kit drums\nclip b = kit\n  bd x...\n\
        auto l = strip1.Level 0.9 0.8 /1\nsnapshot s: strip1.Level 1\n\
        mod strip1.level = 0.3\nscene a 1: b l [s]\narrange a a\n";
    assert_eq!(load_text(&mut e, text), Ok(()));
    e.song_play();
    for k in 0..(2 * 96_000 / BLOCK) {
        e.render(BLOCK);
        // A snapshot lands inside a block; the modulation takes over at the next.
        if k % (96_000 / BLOCK) != 0 {
            assert_eq!(e.param_value(0, Param::Level), 0.3, "block {k}");
        }
    }
}

/// #208's acceptance: the SuperCollider example on a fixed synth, a filter
/// swept by an LFO, renders the same twice and stays bounded.
#[test]
fn a_swept_filter_renders_deterministically() {
    let text = "tempo 120\ntrack lead synth Minimoog\nclip r = lead\n  \"c3 eb3 g3 c4\"\n\
        mod lead.cutoff = lfo(1).exprange(100, 2000) + lfo(3).range(0, 300)\n";
    let render = || {
        let mut e = Engine::new(48_000.0);
        e.set_param(0, Param::MasterGain, 1.0);
        assert_eq!(load_text(&mut e, text), Ok(()));
        e.song_play();
        let mut out = Vec::new();
        let mut cutoffs = Vec::new();
        let strip = e.song_routed(0).expect("routed");
        for _ in 0..(96_000 / BLOCK) {
            e.render(BLOCK);
            assert!(e.output().iter().all(|s| s.is_finite() && s.abs() <= 1.0));
            out.extend_from_slice(e.output());
            cutoffs.push(e.param_value(strip, Param::Cutoff));
        }
        (out, cutoffs)
    };
    let (a, cut) = render();
    assert_eq!(a, render().0);
    assert!(a.iter().any(|s| *s != 0.0));
    let (lo, hi) = cut
        .iter()
        .fold((f32::MAX, 0.0_f32), |(l, h), c| (l.min(*c), h.max(*c)));
    assert!(lo < 250.0 && hi > 1900.0, "swept from {lo} to {hi}");
}

/// #208: a song loaded while the song plays takes over at the next bar;
/// until then the old one plays on. Loaded while stopped, it is there at once.
#[test]
fn a_song_loaded_while_playing_takes_over_at_the_next_bar() {
    let mut e = kit(0);
    assert_eq!(load_text(&mut e, FOUR), Ok(()));
    e.song_play();
    // The kick of FOUR on 0 and 24000; then a song with one kick a bar.
    run(&mut e, 30_000 / BLOCK);
    assert_eq!(e.note_count, 2);
    let one = FOUR.replace("x...x...x...x...", "x...............");
    assert_eq!(load_text(&mut e, &one), Ok(()));
    assert!(
        e.song_text().contains("x..............."),
        "the text is the new one"
    );
    // FOUR plays on to the bar line (48000, 72000), then the new song (96000).
    run(&mut e, (96_000 - 30_000) / BLOCK);
    assert_eq!(e.note_count, 4, "the old song to the bar");
    assert!(!e.take_taken());
    run(&mut e, 30_000 / BLOCK);
    assert_eq!(e.note_count, 5, "the new song from the bar");
    assert!(e.take_taken(), "the view hears of it");
    assert!(!e.take_taken());
    e.song_stop();
    assert_eq!(load_text(&mut e, FOUR), Ok(()));
    assert_eq!(
        e.song().clips[0].lanes[0].steps[4],
        Step::Hit,
        "stopped: at once"
    );
}

/// An edit while a song waits for the bar line edits the waiting song.
#[test]
fn an_edit_before_the_bar_line_edits_the_new_song() {
    let mut e = kit(0);
    assert_eq!(load_text(&mut e, FOUR), Ok(()));
    e.song_play();
    run(&mut e, 4);
    let two = FOUR.replace("clip b", "clip c");
    assert_eq!(load_text(&mut e, &two), Ok(()));
    assert!(e.set_step(0, 0, 1, 1));
    assert_eq!(e.song().clips[0].name, "c");
    assert!(
        e.song_text()
            .contains("clip c = kit /16\n  bd xx..x...x...x..."),
        "{}",
        e.song_text()
    );
}

/// #204: a clip's method writes while the clip plays, and the value
/// it found comes back when the clip stops (ADR-0019).
#[test]
fn a_clip_method_writes_while_its_clip_plays() {
    let mut e = kit(0);
    let text = "track kit drums\nclip b = kit /16 .send1(0.5)\n  bd x...\n\
        clip q = kit\n  sn x...\nscene one 1: b\nscene two 1: q\narrange one two one\n";
    assert_eq!(load_text(&mut e, text), Ok(()));
    e.song_play();
    let bar = 96_000 / BLOCK;
    run(&mut e, bar - 1);
    assert_eq!(e.param_value(0, Param::Send1), 0.5, "in its scene");
    run(&mut e, 2);
    assert_eq!(e.param_value(0, Param::Send1), 0.0, "the value it found");
    run(&mut e, bar);
    assert_eq!(e.param_value(0, Param::Send1), 0.5, "and again");
}

/// #745: Strudel's effect names on a clip turn the track's insert's knob,
/// from Strudel's units: `.crush(4)` the bits of its Bitcrush, `.vowel` its
/// Vowel's vowel, one a bar.
#[test]
fn strudels_effect_names_turn_the_tracks_inserts() {
    let mut e = Engine::new(48_000.0);
    let text = "tempo 120\ntrack lead synth\nclip a = lead .crush(4) .vowel(\"<a u>\") .ring(300)\n  \"c3\"\nstrip lead: I1Type Bitcrush, I2Type Vowel, I3Type Ring\n";
    assert_eq!(load_text(&mut e, text), Ok(()));
    let strip = e.song_routed(0).expect("routed");
    e.song_play();
    let bar = 96_000 / BLOCK;
    run(&mut e, 2);
    assert!(
        (e.param_value(strip, Param::I1A) - 0.2).abs() < 1e-6,
        "4 bits"
    );
    assert_eq!(e.param_value(strip, Param::I2A), 0.0, "a");
    let ring = e.param_value(strip, Param::I3A);
    assert!(
        (20.0 * 250.0_f32.powf(ring) - 300.0).abs() < 0.5,
        "300 Hz: {ring}"
    );
    run(&mut e, bar);
    assert_eq!(e.param_value(strip, Param::I2A), 1.0, "u in bar 2");
}

/// #143: a pad whose Comp is keyed from the kit ducks on each kick, the kit
/// itself muted so only the pad is heard; without the key it holds steady.
#[test]
fn a_pad_keyed_from_a_kick_ducks_on_each_hit() {
    let duck = |key: &str| {
        let mut e = Engine::new(48_000.0);
        e.set_param(0, Param::MasterGain, 1.0);
        let text = format!(
            "tempo 120\ntrack kit drums\ntrack pad synth Juno106 JunoPad\nclip beat = kit\n  bd x...x...x...x...\nclip hold = pad\n  \"[c3,e3,g3]\"\nstrip kit: Mute 1\nstrip pad: Send1 0, Send2 0, I1Type Comp, I1A 0.5, I1B 1, I1C 0, I1D 0.3{key}\n"
        );
        assert_eq!(load_text(&mut e, &text), Ok(()));
        e.song_play();
        let mut left = Vec::new();
        for _ in 0..2 * 48_000 / BLOCK {
            e.render(BLOCK);
            left.extend_from_slice(e.output().get(..BLOCK).unwrap_or_default());
        }
        let rms = |from: usize, len: usize| {
            let x = left.get(from..from + len).unwrap_or_default();
            (x.iter().map(|v| v * v).sum::<f32>() / len.max(1) as f32).sqrt()
        };
        // After the attack: on the third beat's hit, and between hits.
        (rms(48_000 + 480, 2_400), rms(48_000 + 14_400, 4_800))
    };
    let kit = first_synth();
    let (on, between) = duck(&format!(", Key {kit}"));
    assert!(between > 0.005, "the pad sounds: {between}");
    assert!(
        on < between * 0.5,
        "it ducks on the kick: {on} vs {between}"
    );
    let (on, between) = duck("");
    assert!(
        (on - between).abs() < between * 0.3,
        "no key, no ducking: {on} vs {between}"
    );
}

/// The synth number (1–16) of a song's first track: its strip plus one.
fn first_synth() -> usize {
    let mut e = Engine::new(48_000.0);
    assert_eq!(
        load_text(&mut e, "track kit drums\nclip b = kit\n  bd x...\n"),
        Ok(())
    );
    e.song_routed(0).expect("routed") + 1
}

/// #255: a `~` in a method's sequence is a step with no lock: the knob has
/// its own value there, the locked value only on its step, and its own
/// again when the song stops.
#[test]
fn a_parameter_lock_holds_only_its_step() {
    let mut e = kit(0);
    e.set_param(0, Param::Send1, 0.1);
    let text = "track kit drums\nclip b = kit /16 .send1(\"~ ~ 0.8 ~\")\n  bd x...x...x...x...\n";
    assert_eq!(load_text(&mut e, text), Ok(()));
    e.song_play();
    let block = |sample: usize| sample / BLOCK;
    run(&mut e, block(1_280));
    assert_eq!(
        e.param_value(0, Param::Send1),
        0.1,
        "the first quarter is unlocked"
    );
    run(&mut e, block(52_000) - block(1_280));
    assert_eq!(
        e.param_value(0, Param::Send1),
        0.8,
        "the third quarter is locked"
    );
    run(&mut e, block(80_000) - block(52_000));
    assert_eq!(e.param_value(0, Param::Send1), 0.1, "and lets go after it");
    run(&mut e, block(148_000) - block(80_000));
    assert_eq!(e.param_value(0, Param::Send1), 0.8, "every bar");
    e.song_stop();
    assert_eq!(e.param_value(0, Param::Send1), 0.1);
}

/// A modulation puts back the value it found when the song stops, and one a
/// reload keeps keeps that value through the takeover.
#[test]
fn a_mod_puts_back_the_value_it_found() {
    let mut e = kit(0);
    e.set_param(0, Param::Send1, 0.1);
    let song =
        |v: f32| format!("track kit drums\nclip b = kit\n  bd x...\nmod strip1.send1 = {v}\n");
    assert_eq!(load_text(&mut e, &song(0.4)), Ok(()));
    e.song_play();
    run(&mut e, 10);
    assert_eq!(e.param_value(0, Param::Send1), 0.4);
    assert_eq!(load_text(&mut e, &song(0.3)), Ok(()));
    run(&mut e, 96_000 / BLOCK);
    assert_eq!(e.param_value(0, Param::Send1), 0.3, "the new song's");
    e.song_stop();
    assert_eq!(
        e.param_value(0, Param::Send1),
        0.1,
        "not 0.4: the value first found"
    );
    // A reload that drops the modulation puts the value back on the bar line.
    e.song_play();
    run(&mut e, 10);
    assert_eq!(load_text(&mut e, FOUR), Ok(()));
    run(&mut e, 96_000 / BLOCK);
    assert_eq!(e.param_value(0, Param::Send1), 0.1);
}

/// #215: a clip plays the notes its pattern methods make, not its line.
#[test]
fn a_patterned_clip_plays_its_transformed_notes() {
    let count = |methods: &str| {
        let mut e = Engine::new(48_000.0);
        let text = format!("tempo 120\ntrack lead synth\nclip r = lead{methods}\n  \"c4 ~\"\n");
        assert_eq!(load_text(&mut e, &text), Ok(()));
        e.song_play();
        run(&mut e, 2 * 96_000 / BLOCK);
        e.note_count
    };
    assert_eq!(count(""), 2);
    assert_eq!(count(" .fast(2)"), 4);
    assert_eq!(count(" .ply(3) .off(1/8, add(7))"), 12);
}

/// #208 stage 5: the engine names the parameters its modulations write, a
/// clip's only while it plays, so the view can mark their knobs.
#[test]
fn the_engine_names_what_its_modulations_write() {
    let mut e = kit(0);
    let text = "track kit drums\nclip b = kit /16 .send1(0.5)\n  bd x...\n\
        clip q = kit\n  sn x...\nmod master.p2return = 0.3\n\
        scene one 1: b\nscene two 1: q\narrange one two\n";
    assert_eq!(load_text(&mut e, text), Ok(()));
    assert_eq!(e.modulated(0), None, "nothing while stopped");
    e.song_play();
    run(&mut e, 2);
    let all = |e: &Engine| (0..).map_while(|i| e.modulated(i)).collect::<Vec<_>>();
    assert_eq!(all(&e), vec![(0, Param::Send1), (0, Param::P2Return)]);
    run(&mut e, 96_000 / BLOCK);
    assert_eq!(
        all(&e),
        vec![(0, Param::P2Return)],
        "the clip's scene is over"
    );
    e.song_stop();
    assert_eq!(all(&e), vec![]);
}

#[test]
fn each_lane_loops_on_its_own_length() {
    let mut e = kit(0);
    let text = "track kit drums\nclip p = kit\n  bd x..\n  sn x...\n";
    assert_eq!(load_text(&mut e, text), Ok(()));
    e.song_play();
    // Twelve steps at 6000 samples: the kick on 0, 3, 6, 9; the snare on 0, 4, 8.
    run(&mut e, 72_000 / BLOCK);
    assert_eq!(e.note_count, 7);
}

#[test]
fn a_bad_text_is_reported_and_the_song_plays_on() {
    let mut e = kit(0);
    assert_eq!(load_text(&mut e, FOUR), Ok(()));
    let good = e.song().clone();
    let bad = "tempo 120\ntrack kit drums\nclip b = kit\n  bd x..z\n";
    let err = load_text(&mut e, bad).expect_err("z is not a step");
    assert_eq!((err.line, err.col), (4, 9));
    assert_eq!(e.song_error(), Some(&err));
    assert_eq!(e.song(), &good);
    e.song_play();
    assert!(run(&mut e, 40) > 0.05, "the old beat still plays");
    // Not UTF-8: reported where the bad byte is.
    e.song_buffer(4).expect("fits").copy_from_slice(b"\n\nab");
    e.song_buf[3] = 0xff;
    let err = e.load_song().expect_err("not UTF-8");
    assert_eq!((err.line, err.col), (3, 2));
    assert_eq!(load_text(&mut e, FOUR), Ok(()));
    assert_eq!(e.song_error(), None);
}

/// #210: each track gets a synth of its own with its patch on it; a
/// reload leaves the synth alone until the text changes the patch.
/// A drum track whose kit was picked plays the kit in the rack, a 909 or a
/// pad sampler, and does not turn the lead on synth 0 into an 808.
#[test]
fn a_picked_drum_track_plays_the_kit_in_the_rack() {
    for (kit, name) in [
        (Preset::Kit909, "Tr909"),
        (Preset::PadsLoud, "PadSampler"),
        (Preset::Kit808, "Tr808"),
    ] {
        let mut e = Engine::new(48_000.0);
        e.preset(1, kit);
        let lead = e.param_value(0, Param::Model);
        assert_eq!(load_text(&mut e, FOUR), Ok(()));
        assert_eq!(e.song_routed(0), Some(1), "{kit:?}");
        assert_eq!(
            e.param_value(0, Param::Model),
            lead,
            "{kit:?}: synth 0 is untouched"
        );
        assert_eq!(e.param_value(1, Param::Model), kit.model() as u32 as f32);
        // A kit other than the one the text picks is written in; the 808 the
        // text picks already plays as typed (#588).
        let text = e.song_text();
        if kit == Preset::Kit808 {
            assert_eq!(text, FOUR);
        } else {
            assert!(text.contains(&format!("track kit drums {name} ")), "{text}");
        }
    }
    // A kit written in the text is made, as before.
    let mut e = Engine::new(48_000.0);
    e.preset(1, Preset::Kit909);
    let text = FOUR.replace("track kit drums", "track kit drums Tr808 Kit808");
    assert_eq!(load_text(&mut e, &text), Ok(()));
    assert_eq!(e.song_routed(0), Some(0));
    assert_eq!(e.param_value(0, Param::Model), Model::Tr808 as u32 as f32);
}

/// #680: a picked kit plays a rack kit only if that takes what the song
/// names on the track; a preset picked in the view only if the tracks the
/// synth plays take its model.
#[test]
fn a_kit_or_preset_that_would_not_parse_back_is_refused() {
    let mut e = Engine::new(48_000.0);
    e.preset(1, Preset::PadsLoud);
    let text = format!("{FOUR}mod kit.bdtune = sine\n");
    assert_eq!(load_text(&mut e, &text), Ok(()));
    assert_ne!(e.song_routed(0), Some(1), "the Pad Sampler has no bdtune");
    assert_eq!(Song::parse(e.song_text()).map(|_| ()), Ok(()));
    let mut e = Engine::new(48_000.0);
    let text = "tempo 120\ntrack b synth Juno106 JunoPad\nclip a = b .lforate(4)\n  \"c3\"\n";
    assert_eq!(load_text(&mut e, text), Ok(()));
    let s = e.song_routed(0).expect("routed");
    e.edit_preset(s, Preset::MiniLead);
    assert_eq!(
        e.param_value(s, Param::Model),
        Model::Juno106 as u32 as f32,
        "refused"
    );
    assert!(!e.track_edit(0, 0, Preset::MiniLead as u32));
    assert!(e.track_edit(0, 0, Preset::JunoPad as u32));
    e.edit_preset(s, Preset::JunoBrass);
    assert_eq!(e.song().tracks[0].preset, Some(Preset::JunoBrass));
}

#[test]
fn each_track_gets_its_own_synth_and_patch() {
    let mut e = Engine::new(48_000.0);
    let text = "setting nile = Minimoog MiniLead: Cutoff 1200\n\
                track kit drums\ntrack lead synth nile\ntrack bass synth\n";
    assert_eq!(load_text(&mut e, text), Ok(()));
    let routes: Vec<_> = (0..3).map(|t| e.song_routed(t)).collect();
    assert_eq!(routes, vec![Some(0), Some(1), Some(2)]);
    let model = |e: &Engine, s| e.param_value(s, Param::Model);
    assert_eq!(model(&e, 0), Model::Tr808 as u32 as f32);
    assert_eq!(model(&e, 1), Model::Minimoog as u32 as f32);
    assert_eq!(model(&e, 2), Model::Minimoog as u32 as f32, "MiniBass");
    assert_eq!(
        e.param_value(1, Param::Cutoff),
        1200.0,
        "the setting's change"
    );
    e.set_param(1, Param::Cutoff, 500.0);
    assert_eq!(load_text(&mut e, text), Ok(()));
    assert_eq!(
        e.param_value(1, Param::Cutoff),
        500.0,
        "an unchanged patch keeps the knob"
    );
    let changed = text.replace("Cutoff 1200", "Cutoff 2000");
    assert_eq!(load_text(&mut e, &changed), Ok(()));
    assert_eq!(
        e.param_value(1, Param::Cutoff),
        2000.0,
        "a changed patch is set again"
    );
    let swapped = changed.replace("track bass synth", "track bass synth Sh101 AcidBass");
    assert_eq!(load_text(&mut e, &swapped), Ok(()));
    assert_eq!(e.song_routed(2), Some(2), "the track keeps its synth");
    assert_eq!(model(&e, 2), Model::Sh101 as u32 as f32);
}

#[test]
fn the_song_sets_the_clock_and_tracks_find_a_kit() {
    let mut e = Engine::new(48_000.0);
    assert_eq!(
        load_text(&mut e, "tempo 90\nswing 60\ntrack kit drums\n"),
        Ok(())
    );
    assert_eq!((e.clock().tempo(), e.clock().swing()), (90.0, 60.0));
    assert_eq!(
        e.song_routed(0),
        Some(0),
        "no kit, so the first synth becomes one"
    );
    assert_eq!(e.param_value(0, Param::Model), Model::Tr808 as u32 as f32);
    e.preset(3, Preset::Kit808);
    e.preset(0, Preset::Lead);
    e.song_route(0, None);
    assert_eq!(load_text(&mut e, FOUR), Ok(()));
    assert_eq!(
        e.song_routed(0),
        Some(3),
        "a synth on the kit's model takes it"
    );
    e.song_route(0, Some(5));
    assert_eq!(load_text(&mut e, FOUR), Ok(()));
    assert_eq!(e.song_routed(0), Some(5), "a reload keeps the route");
    e.song_route(0, Some(99));
    assert_eq!(e.song_routed(0), None, "an unknown synth mutes");
}

#[test]
fn set_step_edits_the_playing_song_and_its_text() {
    let mut e = kit(0);
    assert_eq!(load_text(&mut e, FOUR), Ok(()));
    assert!(e.set_step(0, 0, 2, 2));
    assert!(e.song_text().contains("  bd x.X.x...x...x...\n"));
    assert!(!e.set_step(0, 0, 2, 9), "no level 9");
    assert!(!e.set_step(0, 1, 0, 1), "no second lane");
    e.song_play();
    run(&mut e, 12_001 / BLOCK + 1);
    assert_eq!(e.note_count, 2, "the new step at 12000 plays");
}

/// #199: the text the view gets back after a load, a grid click and a tempo change still has its comments.
#[test]
fn the_song_text_keeps_its_comments_through_edits() {
    let mut e = kit(0);
    let text = "# my beat\ntempo 120 # steady\ntrack kit drums\nclip b = kit /16\n  # the kick\n  bd x...x...x...x...\n";
    assert_eq!(load_text(&mut e, text), Ok(()));
    assert!(e.song_text().starts_with("# my beat\ntempo 120 # steady\n"));
    assert!(e.set_step(0, 0, 2, 2));
    e.set_song_tempo(90.0);
    let out = e.song_text();
    assert!(out.starts_with("# my beat\ntempo 90 # steady\n"), "{out}");
    assert!(
        out.contains("  # the kick\n  bd x.X.x...x...x...\n"),
        "{out}"
    );
}

#[test]
fn tempo_and_swing_change_the_song_and_the_clock() {
    let mut e = kit(0);
    assert_eq!(load_text(&mut e, FOUR), Ok(()));
    e.set_song_tempo(90.5);
    e.set_song_swing(400.0);
    assert_eq!((e.clock().tempo(), e.clock().swing()), (90.5, 75.0));
    assert!(e.song_text().starts_with("tempo 90.5\nswing 75\n"));
    e.set_song_tempo(f32::NAN);
    assert_eq!(e.song().tempo, 90.5, "NaN is ignored");
}

/// A poly synth on slot 0 with the song loaded, playing; the sample at
/// which the held notes change, with what they are, over `frames`.
fn held_changes(text: &str, frames: u64) -> Vec<(u64, Vec<u8>)> {
    let mut e = Engine::new(48_000.0);
    e.set_param(0, Param::MasterGain, 1.0);
    assert_eq!(load_text(&mut e, text), Ok(()));
    assert_eq!(e.song_routed(0), Some(0), "a synth track finds a synth");
    // After the load: the track's preset sets the synth's polyphony.
    e.set_param(0, Param::Polyphony, 8.0);
    e.song_play();
    let mut now: Vec<u8> = Vec::new();
    let mut out = Vec::new();
    for s in 0..frames {
        e.render(1);
        let held = e.pools[0].held_notes();
        if held != now {
            out.push((s, held.clone()));
            now = held;
        }
    }
    out
}

/// #241: a slid note overlaps the next, so a legato glide patch slides to it
/// on one gate; without the `&` the pitch jumps.
#[test]
fn a_slide_glides_into_the_next_note() {
    let run = |line: &str| {
        let mut e = Engine::new(48_000.0);
        let text = format!("tempo 120\ntrack b synth Sh101 AcidBass\nclip r = b\n  {line}\n");
        assert_eq!(load_text(&mut e, &text), Ok(()));
        e.song_play();
        let (mut rises, mut gate, mut between) = (0, false, false);
        for _ in 0..30_000 {
            e.render(1);
            let v = e.voice(Owner::Track(0));
            let g = v.is_some_and(|v| v.gated());
            rises += usize::from(g && !gate);
            gate = g;
            // E1 is 28, G1 is 31: a pitch between them is a glide.
            between |= v.is_some_and(|v| (28.5..30.5).contains(&v.pitch()));
        }
        (rises, between)
    };
    assert_eq!(
        run("e1:8& g1:8 r:4 r:2"),
        (1, true),
        "slid: one gate, a glide"
    );
    assert!(!run("e1:8 g1:8 r:4 r:2").1, "plain: the pitch jumps");
}

/// #536: on the TB-303 a slid note glides into the next on one gate, and a
/// plain one jumps; a slide into the same pitch holds
/// the gate through both notes instead of closing a tick after the first.
#[test]
fn the_tb303_slides_where_the_song_says() {
    // Gate rises, whether the pitch passed between E1 and G1, and the
    // samples the gate was open.
    let run = |line: &str| {
        let mut e = Engine::new(48_000.0);
        let text = format!("tempo 120\ntrack b synth Tb303 Tb303Acid\nclip r = b\n  {line}\n");
        assert_eq!(load_text(&mut e, &text), Ok(()));
        e.song_play();
        let (mut rises, mut gate, mut between, mut open) = (0, false, false, 0);
        for _ in 0..40_000 {
            e.render(1);
            let v = e.voice(Owner::Track(0));
            let g = v.is_some_and(|v| v.gated());
            rises += usize::from(g && !gate);
            open += usize::from(g);
            gate = g;
            between |= v.is_some_and(|v| (28.5..30.5).contains(&v.pitch()));
        }
        (rises, between, open)
    };
    let (rises, between, _) = run("e1:8& g1:8 r:4 r:2");
    assert_eq!((rises, between), (1, true), "slid: one gate, a glide");
    assert!(!run("e1:8 g1:8 r:4 r:2").1, "plain: the pitch jumps");
    // Two eighths at 120 BPM are 24 000 samples.
    let (rises, _, open) = run("c2:8& c2:8 r:4 r:2");
    assert_eq!(rises, 1, "one gate");
    assert!(open > 23_000, "held through both notes: {open} samples");
}

#[test]
fn a_note_lasts_its_written_length() {
    // a quarter note, then a rest: held 0 to 24000.
    let got = held_changes(
        "tempo 120\ntrack lead synth\nclip r = lead\n  c4:4 r:4 r:2\n",
        60_000,
    );
    assert_eq!(got, vec![(0, vec![60]), (24_000, vec![])]);
}

#[test]
fn a_triplet_lands_between_the_sixteenths() {
    // three notes in a bar: ticks 0, 16 and 32, at 2000 samples a tick.
    let got = held_changes(
        "tempo 120\ntrack lead synth\nclip r = lead\n  \"c4 d4 e4\"\n",
        96_000,
    );
    let starts: Vec<u64> = got.iter().map(|(s, _)| *s).collect();
    assert_eq!(starts, vec![0, 32_000, 64_000]);
}

#[test]
fn a_chord_uses_the_voice_pool() {
    let got = held_changes(
        "tempo 120\ntrack lead synth\nclip r = lead\n  \"[c4,e4,g4] ~\"\n",
        60_000,
    );
    assert!(got.iter().any(|(s, n)| *s == 0 && n == &vec![60, 64, 67]));
    assert_eq!(
        got.last().map(|(s, n)| (*s, n.clone())),
        Some((48_000, vec![]))
    );
}

#[test]
fn stopping_the_song_ends_its_notes() {
    let mut e = Engine::new(48_000.0);
    e.set_param(0, Param::Polyphony, 8.0);
    let text = "track lead synth\nclip r = lead\n  c4:1\n";
    assert_eq!(load_text(&mut e, text), Ok(()));
    e.song_play();
    for _ in 0..4 {
        e.render(BLOCK);
    }
    assert_eq!(e.pools[0].held(), 1);
    e.song_stop();
    assert_eq!(e.pools[0].held(), 0);
}

#[test]
fn a_song_load_with_a_bad_note_keeps_the_old_one_playing() {
    let mut e = Engine::new(48_000.0);
    let good = "track lead synth\nclip r = lead\n  c4:4\n";
    assert_eq!(load_text(&mut e, good), Ok(()));
    let bad = "track lead synth\nclip r = lead\n  c4:4 x4:4\n";
    let err = load_text(&mut e, bad).unwrap_err();
    assert_eq!((err.line, err.col), (3, 8));
    assert_eq!(e.song_text(), good);
}

/// #124: a song's drum track finds a pad sampler as it finds the 808, and its lanes
/// hit the pads their General MIDI notes name on the clock's steps (bd is note 36).
#[test]
fn a_song_track_plays_a_pad_sampler_on_the_clock() {
    let mut e = Engine::new(48_000.0);
    e.set_param(0, Param::MasterGain, 1.0);
    e.preset(2, Preset::PadsLoud);
    let tone: Vec<f32> = (0..24_000)
        .map(|i| (i as f32 / 100.0 * std::f32::consts::TAU).sin() * 0.9)
        .collect();
    let wav = crate::sample::test_wav(48_000, &tone, None);
    e.sample_buffer(wav.len())
        .expect("fits")
        .copy_from_slice(&wav);
    e.load_sample(0).expect("loads");
    e.set_pad(2, 0, crate::padsampler::PadField::Sample, 0.0);
    let text = FOUR.replace("track kit drums", "track kit drums PadSampler PadsLoud");
    assert_eq!(load_text(&mut e, &text), Ok(()));
    assert_eq!(e.song_routed(0), Some(2), "the pad sampler takes the track");
    e.song_play();
    let heard = run(&mut e, 48_000 / 2 / BLOCK);
    assert!(heard > 0.05, "the kick lane hits pad 1");
    assert_eq!(e.pools[0].active(), 0, "nothing on synth 0");
}

/// #164: a `sampler` track with lanes goes to the pad sampler and hits its pad.
#[test]
fn a_sampler_track_with_lanes_plays_the_pad_sampler() {
    let mut e = Engine::new(48_000.0);
    e.set_param(0, Param::MasterGain, 1.0);
    e.preset(2, Preset::PadsLoud);
    let tone: Vec<f32> = (0..24_000)
        .map(|i| (i as f32 / 100.0 * std::f32::consts::TAU).sin() * 0.9)
        .collect();
    let wav = crate::sample::test_wav(48_000, &tone, None);
    e.sample_buffer(wav.len())
        .expect("fits")
        .copy_from_slice(&wav);
    e.load_sample(0).expect("loads");
    e.set_pad(2, 0, crate::padsampler::PadField::Sample, 0.0);
    let text = FOUR.replace("track kit drums", "track kit sampler");
    assert_eq!(load_text(&mut e, &text), Ok(()));
    assert_eq!(e.song_routed(0), Some(2));
    e.song_play();
    assert!(
        run(&mut e, 48_000 / 2 / BLOCK) > 0.05,
        "the kick lane hits pad 1"
    );
}

/// #662: a percussion lane and a lane by number hit the pad they name, and
/// only that one.
#[test]
fn lanes_reach_the_pads_past_general_midis() {
    for (lane, pad, other) in [("cb", 8, 0), ("ma", 5, 8), ("p7", 7, 8), ("p12", 12, 4)] {
        for (sampled, sounds) in [(pad, true), (other, false)] {
            let mut e = Engine::new(48_000.0);
            e.set_param(0, Param::MasterGain, 1.0);
            e.preset(2, Preset::PadsLoud);
            let tone: Vec<f32> = (0..24_000)
                .map(|i| (i as f32 / 100.0 * std::f32::consts::TAU).sin() * 0.9)
                .collect();
            let wav = crate::sample::test_wav(48_000, &tone, None);
            e.sample_buffer(wav.len())
                .expect("fits")
                .copy_from_slice(&wav);
            e.load_sample(0).expect("loads");
            e.set_pad(2, sampled, crate::padsampler::PadField::Sample, 0.0);
            let text =
                format!("track kit drums PadSampler PadsLoud\nclip a = kit\n  {lane} x...\n");
            assert_eq!(load_text(&mut e, &text), Ok(()));
            e.song_play();
            let heard = run(&mut e, 48_000 / 2 / BLOCK);
            assert_eq!(
                heard > 0.05,
                sounds,
                "{lane} with pad {sampled} sampled: {heard}"
            );
        }
    }
}

/// #164: a `sampler` track with notes goes to the multisampler, at pitch.
#[test]
fn a_sampler_track_with_notes_plays_the_multisampler_at_pitch() {
    let mut e = Engine::new(48_000.0);
    e.preset(3, Preset::SamplerKeys);
    let text = "track keys sampler\nclip r = keys\n  c4:1\n";
    assert_eq!(load_text(&mut e, text), Ok(()));
    assert_eq!(e.song_routed(0), Some(3));
    e.song_play();
    e.render(1);
    assert_eq!(e.pools[3].held_notes(), vec![60]);
}

/// #165: `bd euclid(3,8)` hits on steps 0, 3 and 6 of each eight, so at 120
/// BPM and 48 kHz on samples 0, 18000, 36000, then again from 48000.
#[test]
fn a_euclid_lane_plays_like_a_written_one() {
    let mut e = kit(0);
    let text = "tempo 120\ntrack kit drums\nclip b = kit\n  bd euclid(3,8)\n";
    assert_eq!(load_text(&mut e, text), Ok(()));
    e.song_play();
    let mut hits = Vec::new();
    let mut count = e.note_count;
    for s in 0..60_000u64 {
        e.render(1);
        if e.note_count != count {
            count = e.note_count;
            hits.push(s);
        }
    }
    assert_eq!(hits, vec![0, 18_000, 36_000, 48_000]);
}

const LIVE: &str =
    "tempo 120\nscale c minor\ntrack lead synth\nclip w = lead live\n  walk(c4,8,1)\n";

/// The notes the song starts, in order, over `frames`: each new entry of
/// the note-off table is one start (a repeated note ends at another tick).
fn started(e: &mut Engine, frames: u64) -> Vec<u8> {
    let mut out = Vec::new();
    let mut seen: Vec<(u64, u8, u8)> = e.note_offs.iter().flatten().copied().collect();
    for _ in 0..frames {
        e.render(1);
        for entry in e.note_offs.iter().flatten() {
            if !seen.contains(entry) {
                seen.push(*entry);
                out.push(entry.2);
            }
        }
        seen.retain(|s| e.note_offs.iter().flatten().any(|x| x == s));
    }
    out
}

fn poly() -> Engine {
    let mut e = Engine::new(48_000.0);
    e.set_param(0, Param::Polyphony, 8.0);
    e
}

/// #167: nothing grows in `render`: the buffers keep the room reserved at load.
#[test]
fn a_live_clip_does_not_grow_its_buffers() {
    let mut e = poly();
    assert_eq!(load_text(&mut e, LIVE), Ok(()));
    let room = (e.live[0].cur.capacity(), e.live[0].nxt.capacity());
    assert!(room.0 >= 8 && room.1 >= 8);
    e.song_play();
    for _ in 0..(96_000 * 6 / BLOCK) {
        e.render(BLOCK);
    }
    assert_eq!((e.live[0].cur.capacity(), e.live[0].nxt.capacity()), room);
    assert_eq!(e.live[0].cycle, Some(5));
}

/// #593: a live clip's pitch methods follow its harmony clip every bar,
/// in `render`, without growing its buffers.
#[test]
fn a_live_clip_follows_its_harmony_clip_each_bar() {
    let mut e = poly();
    let text = "tempo 120\nscale c minor\ntrack pad synth\ntrack lead synth\n\
                clip harm = pad\n  \"<[a2,c3,e3] [d3,f3,a3]>\"\n\
                clip w = lead live .chord(harm)\n  walk(c4,8,1)\n";
    assert_eq!(load_text(&mut e, text), Ok(()));
    let room = (e.live[1].cur.capacity(), e.live[1].nxt.capacity());
    e.song_play();
    let chords: [[u8; 3]; 2] = [[9, 0, 4], [2, 5, 9]];
    let bar = 96_000 / BLOCK;
    for k in 0..4u64 {
        // Halfway into bar k: its live notes are on bar k's chord.
        for _ in 0..bar / 2 {
            e.render(BLOCK);
        }
        assert_eq!(e.live[1].cycle, Some(k));
        let chord = chords[(k % 2) as usize];
        assert!(!e.live[1].cur.is_empty());
        assert!(
            e.live[1].cur.iter().all(|n| chord.contains(&(n.note % 12))),
            "bar {k}: {:?}",
            e.live[1].cur.iter().map(|n| n.note).collect::<Vec<_>>()
        );
        for _ in 0..bar - bar / 2 {
            e.render(BLOCK);
        }
    }
    assert_eq!((e.live[1].cur.capacity(), e.live[1].nxt.capacity()), room);
}

/// #124: channel 10 plays on a drum/pad sampler slot too: pad 2 answers note 38.
#[test]
fn channel_ten_plays_on_a_pad_sampler_slot() {
    let mut e = Engine::new(48_000.0);
    e.set_param(0, Param::MasterGain, 1.0);
    e.preset(2, Preset::PadsLoud);
    let tone: Vec<f32> = (0..24_000)
        .map(|i| (i as f32 / 100.0 * std::f32::consts::TAU).sin() * 0.9)
        .collect();
    let wav = crate::sample::test_wav(48_000, &tone, None);
    e.sample_buffer(wav.len())
        .expect("fits")
        .copy_from_slice(&wav);
    e.load_sample(0).expect("loads");
    e.set_pad(2, 2, crate::padsampler::PadField::Sample, 0.0);
    let mut file_bytes = one_note(9);
    // The note in the file is 60; make it the snare's 38.
    let at = file_bytes
        .windows(3)
        .position(|w| w == [0x99, 60, 100])
        .expect("note on");
    file_bytes[at + 1] = 38;
    let off = file_bytes
        .windows(3)
        .position(|w| w == [0x89, 60, 0])
        .expect("note off");
    file_bytes[off + 1] = 38;
    assert_eq!(import(&mut e, &file_bytes), Ok(1));
    route_track(&mut e, 0, Some(2));
    e.song_play();
    let heard = run(&mut e, 48_000 * 3 / 4 / BLOCK);
    assert!(heard > 0.05, "the snare pad at 0.5 s");
    assert_eq!(e.pools[0].active(), 0, "nothing on synth 0");
}

/// One clap on a kit at synth 0, the meters read after `blocks`.
fn clap_meters(setup: &dyn Fn(&mut Engine)) -> (Vec<f32>, Vec<f32>) {
    let mut e = kit(0);
    setup(&mut e);
    e.clear_meters();
    e.note_on(0, 39, 0.8);
    let mut out = Vec::new();
    for _ in 0..20 {
        e.render(BLOCK);
        out.extend_from_slice(e.output());
    }
    (e.meters().to_vec(), out)
}

const GROUP_3: usize = SYNTHS + 2;

/// #162: a pad on a group is heard only through that group, and its
/// controls apply; a pad on Main sounds exactly as before.
#[test]
fn a_pad_on_a_group_goes_only_through_that_group() {
    let (main_meters, main_out) = clap_meters(&|_| {});
    assert!(main_meters[0] > 0.0 && main_meters[GROUP_3] == 0.0);
    let (meters, out) = clap_meters(&|e| e.set_param(0, Param::CpOut, 3.0));
    assert_eq!(meters[0], 0.0, "not on the kit's strip");
    assert!(meters[GROUP_3] > 0.0, "on group 3");
    assert!(out.iter().any(|x| *x != 0.0) && out.iter().all(|x| x.is_finite() && x.abs() <= 1.0));
    // The group's fader and mute apply; the kit's own mute does not.
    let (_, down) = clap_meters(&|e| {
        e.set_param(0, Param::CpOut, 3.0);
        e.set_param(GROUP_3, Param::Level, 0.0);
    });
    assert!(down.iter().all(|x| *x == 0.0));
    let (_, kit_muted) = clap_meters(&|e| {
        e.set_param(0, Param::CpOut, 3.0);
        e.set_param(0, Param::Mute, 1.0);
    });
    assert_eq!(kit_muted, out, "an individual out bypasses the kit's strip");
    // Back on Main, bit for bit as a fresh kit.
    let (_, back) = clap_meters(&|e| {
        e.set_param(0, Param::CpOut, 3.0);
        e.set_param(0, Param::CpOut, 0.0);
    });
    assert_eq!(back, main_out);
}

#[test]
fn a_pad_is_panned_into_its_group() {
    let (_, hard_left) = clap_meters(&|e| {
        e.set_param(0, Param::CpOut, 3.0);
        e.set_param(0, Param::CpPan, -1.0);
    });
    let right: Vec<f32> = hard_left
        .chunks(BLOCK)
        .skip(1)
        .step_by(2)
        .flatten()
        .copied()
        .collect();
    let left: Vec<f32> = hard_left
        .chunks(BLOCK)
        .step_by(2)
        .flatten()
        .copied()
        .collect();
    assert!(left.iter().any(|x| *x != 0.0));
    assert!(
        right.iter().all(|x| x.abs() < 1.0e-6),
        "nothing on the right"
    );
}

/// #364: a pad on the kit's own strip is panned there too: the kit is
/// stereo, hard left is heard only on the left, hard right only on the
/// right, and at the centre both sides are the same.
#[test]
fn a_pad_is_panned_on_the_kits_own_strip() {
    let sides = |pan: f32| {
        let (_, out) = clap_meters(&|e| e.set_param(0, Param::CpPan, pan));
        let side = |skip: usize| -> Vec<f32> {
            out.chunks(BLOCK)
                .skip(skip)
                .step_by(2)
                .flatten()
                .copied()
                .collect()
        };
        (side(0), side(1))
    };
    let (l, r) = sides(-1.0);
    assert!(l.iter().any(|x| *x != 0.0), "heard on the left");
    assert!(r.iter().all(|x| x.abs() < 1.0e-6), "nothing on the right");
    let (l, r) = sides(1.0);
    assert!(r.iter().any(|x| *x != 0.0), "heard on the right");
    assert!(l.iter().all(|x| x.abs() < 1.0e-6), "nothing on the left");
    let (l, r) = sides(0.0);
    assert!(l.iter().any(|x| *x != 0.0));
    assert_eq!(l, r, "centred");
}

/// #220: the groups a pad sampler's pads go to are what the solos follow; clearing the pads clears them.
#[test]
fn a_pad_samplers_outs_are_reported_for_the_solos() {
    let mut e = Engine::new(48_000.0);
    e.preset(0, crate::mono::preset::Preset::PadsLoud);
    e.set_pad(0, 0, PadField::Out, 3.0);
    e.set_pad(0, 4, PadField::Out, 1.0);
    assert_eq!(e.synths[0].pad_groups(), 0b101);
    e.clear_pads(0);
    assert_eq!(e.synths[0].pad_groups(), 0);
}

#[test]
fn solos_follow_a_kits_individual_outs() {
    let heard = |setup: &dyn Fn(&mut Engine)| clap_meters(setup).1.iter().any(|x| *x != 0.0);
    assert!(
        heard(&|e| {
            e.set_param(0, Param::CpOut, 3.0);
            e.set_param(0, Param::Solo, 1.0);
        }),
        "soloing the kit keeps the group its clap goes to"
    );
    assert!(
        !heard(&|e| {
            e.set_param(0, Param::CpOut, 3.0);
            e.set_param(1, Param::Solo, 1.0);
        }),
        "soloing another synth silences it"
    );
    assert!(
        heard(&|e| {
            e.set_param(0, Param::CpOut, 3.0);
            e.set_param(GROUP_3, Param::Solo, 1.0);
        }),
        "soloing the group plays it"
    );
}

/// A carrier on synth 0 with a vocoder keyed to synth 1, both playing.
fn vocoded(setup: &dyn Fn(&mut Engine)) -> Vec<f32> {
    let mut e = Engine::new(48_000.0);
    e.set_param(0, Param::MasterGain, 1.0);
    e.set_param(0, Param::I1Type, 6.0);
    e.set_param(0, Param::Key, 2.0);
    setup(&mut e);
    e.note_on(0, 48, 1.0);
    e.note_on(1, 60, 1.0);
    let mut out = Vec::new();
    for _ in 0..40 {
        e.render(BLOCK);
        assert!(e.output().iter().all(|x| x.is_finite()));
        out.extend_from_slice(e.output());
    }
    out
}

fn loud(x: &[f32]) -> f32 {
    x.iter().fold(0.0_f32, |m, v| m.max(v.abs()))
}

/// #161: the vocoder follows its key's raw signal, which a muted or
/// unrouted key strip still gives; without a key, or keyed to itself, it is silent.
#[test]
fn a_vocoder_follows_its_key_even_muted_or_routed_nowhere() {
    let both = vocoded(&|_| {});
    assert!(loud(&both) > 0.01);
    let muted_key = vocoded(&|e| e.set_param(1, Param::Mute, 1.0));
    assert!(loud(&muted_key) > 0.01, "the key is read before its mute");
    let hidden_key = vocoded(&|e| e.set_param(1, Param::Out, 9.0));
    assert!(loud(&hidden_key) > 0.01, "and before its Out");
    // With the key muted only the vocoded carrier is heard.
    let silent_key = vocoded(&|e| {
        e.set_param(1, Param::Mute, 1.0);
        e.set_param(0, Param::Key, 0.0);
    });
    assert!(silent_key.iter().all(|x| *x == 0.0), "no key, no sound");
    let own = vocoded(&|e| {
        e.set_param(1, Param::Mute, 1.0);
        e.set_param(0, Param::Key, 1.0);
    });
    assert!(own.iter().all(|x| *x == 0.0), "a strip cannot key itself");
}

/// #161: Out None takes a strip out of the mix, but not out of its sends.
#[test]
fn a_strip_routed_nowhere_leaves_no_trace_but_feeds_its_sends() {
    let render = |setup: &dyn Fn(&mut Engine)| {
        let mut e = Engine::new(48_000.0);
        setup(&mut e);
        e.note_on(0, 57, 1.0);
        let mut out = Vec::new();
        let mut sent = 0.0_f32;
        for _ in 0..20 {
            e.render(BLOCK);
            out.extend_from_slice(e.output());
            sent = sent.max(loud(&e.mixer.sends[0]));
        }
        (out, sent, e.meters()[0])
    };
    let (silent, _, _) = render(&|_| {});
    let (out, sent, meter) = render(&|e| {
        e.set_param(0, Param::Out, 9.0);
        e.set_param(0, Param::Send1, 1.0);
        e.set_param(0, Param::P1Type, 0.0);
    });
    assert!(loud(&silent) > 0.0);
    assert!(out.iter().all(|x| *x == 0.0), "nothing reaches the master");
    assert!(sent > 0.0, "but the send is fed");
    assert!(meter > 0.0, "and the strip's meter shows it");
}

/// #148: a beat written for the 808, pads the 909 lacks included, plays on a
/// TR-909 slot; every hit is heard and nothing passes full scale.
#[test]
fn an_808_beat_plays_on_a_909() {
    let mut e = Engine::new(48_000.0);
    e.set_param(0, Param::MasterGain, 1.0);
    e.preset(0, Preset::Kit909);
    let beat = "tempo 120\ntrack kit drums\nclip b = kit /16\n  bd x...\n  sn .x..\n  cl ..x.\n  cb ...x\n  ma x...\n  lc .x..\n  cy ..x.\n  cr ...X\n";
    assert_eq!(load_text(&mut e, beat), Ok(()));
    assert_eq!(
        e.song_routed(0),
        Some(0),
        "the first kit, a 909, plays the track"
    );
    e.song_play();
    let heard = run(&mut e, 48_000 / BLOCK);
    assert!(heard > 0.05);
    // One second at 120 BPM is eight sixteenths: each four-step lane twice.
    assert_eq!(e.note_count, 8 * 2, "eight lanes, one hit each per pass");
}

/// Press C-E-G on synth 0 with its arp on, then render one frame at a
/// time and return (sample, note) for every gate rising and (sample) for
/// every fall.
fn arp_run(e: &mut Engine, frames: u64) -> (Vec<(u64, u8)>, Vec<u64>) {
    let (mut ons, mut offs) = (Vec::new(), Vec::new());
    let mut gate = false;
    for s in 0..frames {
        e.render(1);
        let v = e.voice(Owner::Live(0));
        let g = v.is_some_and(|v| v.gated());
        if g && !gate {
            ons.push((s, v.map_or(0, |v| v.note())));
        }
        if !g && gate {
            offs.push(s);
        }
        gate = g;
    }
    (ons, offs)
}

fn arp_on(e: &mut Engine) {
    e.set_param(0, Param::ArpOn, 1.0);
    for n in [60, 64, 67] {
        e.note_on(0, n, 1.0);
    }
}

#[test]
fn the_arp_steps_on_the_clock_from_the_next_step() {
    let mut e = Engine::new(48_000.0);
    e.song_play();
    e.render(1); // step 0 has fired; the next is at 6000
    arp_on(&mut e);
    let (ons, _) = arp_run(&mut e, 29_000);
    let at: Vec<u64> = ons.iter().map(|(s, _)| s + 1).collect();
    assert_eq!(at, [6000, 12_000, 18_000, 24_000]);
    let notes: Vec<u8> = ons.iter().map(|(_, n)| *n).collect();
    assert_eq!(notes, [60, 64, 67, 60]);
}

#[test]
fn the_gate_is_a_fraction_of_the_step() {
    let mut e = Engine::new(48_000.0);
    e.set_param(0, Param::ArpRate, 0.0); // 1/8: 12000 samples
    e.set_param(0, Param::ArpGate, 0.5);
    e.song_play();
    e.render(1);
    arp_on(&mut e);
    let (ons, offs) = arp_run(&mut e, 14_000);
    assert_eq!(ons.first().map(|(s, _)| s + 1), Some(12_000));
    assert_eq!(offs.len(), 0, "the first note is still on at 14000");
    let mut e = Engine::new(48_000.0);
    e.set_param(0, Param::ArpRate, 0.0);
    e.set_param(0, Param::ArpGate, 0.5);
    e.song_play();
    e.render(1);
    arp_on(&mut e);
    let (_, offs) = arp_run(&mut e, 24_000);
    // On at 12000 for half a step: the gate ends 6000 samples later (the
    // voice's release shows as the gate dropping).
    assert_eq!(offs.first().map(|s| s + 1), Some(18_000));
}

#[test]
fn latch_keeps_playing_after_the_keys_go() {
    let mut e = Engine::new(48_000.0);
    e.set_param(0, Param::ArpLatch, 1.0);
    e.song_play();
    e.render(1);
    arp_on(&mut e);
    for n in [60, 64, 67] {
        e.note_off(0, n);
    }
    let (ons, _) = arp_run(&mut e, 20_000);
    assert_eq!(ons.len(), 3, "{ons:?}");
    // A new chord replaces it.
    e.note_on(0, 72, 1.0);
    let (ons, _) = arp_run(&mut e, 20_000);
    // The first entry is the old chord's note still gated when the run begins.
    assert!(ons.iter().skip(1).all(|(_, n)| *n == 72), "{ons:?}");
}

#[test]
fn a_stopped_clock_silences_the_arp_unless_it_runs_free() {
    let mut e = Engine::new(48_000.0);
    arp_on(&mut e);
    let (ons, _) = arp_run(&mut e, 30_000);
    assert!(ons.is_empty());
    e.set_param(0, Param::ArpFree, 1.0);
    let (ons, _) = arp_run(&mut e, 30_000);
    let gaps: Vec<u64> = ons.windows(2).map(|w| w[1].0 - w[0].0).collect();
    assert!(ons.len() >= 4);
    assert!(gaps.iter().all(|g| *g == 6000), "{gaps:?}");
}

#[test]
fn turning_the_arp_off_lets_go_and_live_input_plays_again() {
    let mut e = Engine::new(48_000.0);
    e.song_play();
    arp_on(&mut e);
    for _ in 0..200 {
        e.render(BLOCK);
    }
    e.set_param(0, Param::ArpOn, 0.0);
    e.render(BLOCK);
    assert!(!e.voice(Owner::Live(0)).is_some_and(|v| v.gated()));
    e.note_on(0, 60, 1.0);
    e.render(BLOCK);
    assert!(e.voice(Owner::Live(0)).is_some_and(|v| v.gated()));
}

#[test]
fn the_arp_does_not_grow_its_buffers() {
    let mut e = Engine::new(48_000.0);
    e.song_play();
    arp_on(&mut e);
    let before = e.arps.len();
    for _ in 0..500 {
        e.render(BLOCK);
    }
    assert_eq!(e.arps.len(), before);
}

#[test]
fn every_arp_step_retriggers_even_with_legato_and_a_full_gate() {
    let mut e = Engine::new(48_000.0);
    e.set_param(0, Param::Legato, 1.0);
    e.set_param(0, Param::AdsrAttack, 0.001);
    e.set_param(0, Param::AdsrDecay, 0.01);
    e.set_param(0, Param::AdsrSustain, 0.0);
    e.set_param(0, Param::ArpGate, 1.0);
    e.song_play();
    e.render(1);
    arp_on(&mut e);
    // The envelope has died away just before each onset and is back just after.
    let mut at = 1usize;
    for onset in [6000usize, 12_000, 18_000] {
        let mut before = 0.0_f32;
        let mut after = 0.0_f32;
        while at < onset + 200 {
            e.render(1);
            at += 1;
            let l = peak(&e);
            if at == onset - 1 {
                before = l;
            }
            after = after.max(if at > onset { l } else { 0.0 });
        }
        assert!(before < 0.001, "onset {onset}: still sounding ({before})");
        assert!(after > 0.01, "onset {onset}: not retriggered ({after})");
    }
}

/// #213: the composer picks a track's preset; the synth takes it at once and
/// the text names it.
#[test]
fn a_track_takes_a_preset_from_the_composer() {
    let mut e = Engine::new(48_000.0);
    assert_eq!(load_text(&mut e, "track lead synth\n"), Ok(()));
    let s = e.song_routed(0).expect("routed");
    assert!(e.track_edit(0, 0, Preset::MiniBass as u32));
    assert_eq!(
        e.param_value(s, Param::Model),
        Model::Minimoog as u32 as f32
    );
    assert!(
        e.song_text().contains("track lead synth Minimoog MiniBass"),
        "{}",
        e.song_text()
    );
    assert!(
        !e.track_edit(0, 0, Preset::Kit808 as u32),
        "an 808 does not play a synth track"
    );
    assert!(
        !e.track_edit(0, 3, Preset::MiniBass as u32),
        "no such track"
    );
    assert!(!e.track_edit(9, 0, 0), "no such edit");
    // The text loads back as the same song, and keeps the synth as it is.
    let text = e.song_text().to_string();
    e.set_param(s, Param::Cutoff, 777.0);
    assert_eq!(load_text(&mut e, &text), Ok(()));
    assert_eq!(e.param_value(s, Param::Cutoff), 777.0);
}

/// #213: Save as setting writes the synth's changes into the song, and a
/// track can then play that setting.
#[test]
fn a_tracks_sound_saves_as_a_setting() {
    let mut e = Engine::new(48_000.0);
    assert_eq!(
        load_text(
            &mut e,
            "track bass synth Minimoog MiniBass\ntrack lead synth\n"
        ),
        Ok(())
    );
    let s = e.song_routed(0).expect("routed");
    e.set_param(s, Param::Cutoff, 1234.0);
    e.set_param(s, Param::Level, 0.3); // a strip parameter stays out of the setting
    assert!(e.track_edit(2, 0, 0));
    let st = &e.song().settings[0];
    assert_eq!((st.name.as_str(), st.preset), ("bass", Preset::MiniBass));
    assert_eq!(st.sets, vec![(Param::Cutoff, 1234.0)]);
    assert!(
        e.song_text()
            .contains("setting bass = Minimoog MiniBass: Cutoff 1234")
    );
    assert!(e.song_text().contains("track bass synth bass"));
    // Written into the text as typed (#588): the rest of it stays.
    assert_eq!(
        e.song_text(),
        "setting bass = Minimoog MiniBass: Cutoff 1234\ntrack bass synth bass\ntrack lead synth\n"
    );
    assert_eq!(Song::parse(e.song_text()).as_ref(), Ok(e.song()));
    // Saved again: a second setting, named apart.
    assert!(e.track_edit(2, 0, 0));
    assert_eq!(e.song().settings[1].name, "bass2");
    // The lead plays the first setting: a Minimoog with that cutoff.
    let lead = e.song_routed(1).expect("routed");
    assert!(e.track_edit(1, 1, 0));
    assert_eq!(
        e.param_value(lead, Param::Model),
        Model::Minimoog as u32 as f32
    );
    assert_eq!(e.param_value(lead, Param::Cutoff), 1234.0);
    assert!(e.song_text().contains("track lead synth bass"));
    assert!(!e.track_edit(1, 1, 7), "no such setting");
}

/// A setting holds at most 32 changes; a synth changed further does not save.
#[test]
fn a_setting_past_its_room_is_refused() {
    let mut e = Engine::new(48_000.0);
    assert_eq!(
        load_text(&mut e, "track lead synth Minimoog MiniLead\n"),
        Ok(())
    );
    let s = e.song_routed(0).expect("routed");
    let sound: Vec<Param> = DEFAULTS
        .iter()
        .map(|(p, _)| *p)
        .filter(|p| *p != Param::Model && !p.is_strip() && !p.is_global())
        .collect();
    let mut moved = 0;
    for p in sound {
        let before = e.param_value(s, p);
        e.set_param(s, p, before + 0.37);
        if e.param_value(s, p) != before {
            moved += 1;
        }
        if moved > crate::song::MAX_SETS {
            break;
        }
    }
    assert!(moved > crate::song::MAX_SETS);
    assert!(!e.track_edit(2, 0, 0));
    assert!(e.song().settings.is_empty());
}

/// ADR-0018: mixer lines set the strips, groups and master on load; a value
/// the text keeps holds a hand-moved fader, a changed one is set again.
#[test]
fn mixer_lines_set_the_mix_and_hold_a_hand() {
    let mut e = Engine::new(48_000.0);
    let text = "track bass synth\n\
                strip bass: Level 0.8, I1Type Overdrive, Out group1\n\
                group 1 drums: Level 0.7\n\
                master: MasterGain 0.6, P3Type Chorus\n";
    assert_eq!(load_text(&mut e, text), Ok(()));
    let s = e.song_routed(0).expect("routed");
    assert_eq!(e.param_value(s, Param::Level), 0.8);
    assert_eq!(e.param_value(s, Param::I1Type), 1.0);
    assert_eq!(e.param_value(s, Param::Out), 1.0);
    assert_eq!(e.param_value(SYNTHS, Param::Level), 0.7, "group 1");
    assert_eq!(e.param_value(0, Param::MasterGain), 0.6);
    assert_eq!(e.param_value(0, Param::P3Type), 3.0);
    // A fader moved by hand holds through an Apply that keeps its value...
    e.set_param(s, Param::Level, 0.3);
    assert_eq!(
        load_text(&mut e, &text.replace("MasterGain 0.6", "MasterGain 0.5")),
        Ok(())
    );
    assert_eq!(e.param_value(s, Param::Level), 0.3);
    assert_eq!(
        e.param_value(0, Param::MasterGain),
        0.5,
        "the changed value is set"
    );
    // ...and is set again when its own value changes.
    assert_eq!(
        load_text(&mut e, &text.replace("Level 0.8", "Level 0.9")),
        Ok(())
    );
    assert_eq!(e.param_value(s, Param::Level), 0.9);
}

/// Write mixer to song prints the mixer as lines that load back to the same mix.
#[test]
fn the_mixer_writes_itself_into_the_song() {
    let mut e = Engine::new(48_000.0);
    assert_eq!(
        load_text(
            &mut e,
            "track bass synth\ntrack kit drums\ngroup 2 verb: Level 1\n"
        ),
        Ok(())
    );
    let bass = e.song_routed(0).expect("routed");
    e.set_param(bass, Param::Pan, -0.25);
    e.set_param(bass, Param::I2Type, 5.0);
    e.set_param(9, Param::Mute, 1.0);
    e.set_param(SYNTHS + 1, Param::Out, 3.0);
    e.set_param(0, Param::P2Return, 0.4);
    e.write_mixer();
    let text = e.song_text().to_string();
    for line in [
        "strip bass: Pan -0.25, I2Type Comp",
        "strip strip10: Mute 1",
        "group 2 verb: Out group3",
        "master: P2Return 0.4",
    ] {
        assert!(text.contains(line), "{line}\n{text}");
    }
    assert!(
        !text.contains("strip kit"),
        "an untouched strip has no line"
    );
    // A fresh engine loads it to the same mix.
    let mut f = Engine::new(48_000.0);
    assert_eq!(load_text(&mut f, &text), Ok(()));
    let fb = f.song_routed(0).expect("routed");
    assert_eq!(f.param_value(fb, Param::Pan), -0.25);
    assert_eq!(f.param_value(fb, Param::I2Type), 5.0);
    assert_eq!(f.param_value(9, Param::Mute), 1.0);
    assert_eq!(f.param_value(SYNTHS + 1, Param::Out), 3.0);
    assert_eq!(f.param_value(0, Param::P2Return), 0.4);
}

/// #660: a knob written in real units on the master line is written back
/// so; one moved by hand prints its new value in those units.
#[test]
fn the_mixer_keeps_the_effects_units() {
    let mut e = Engine::new(48_000.0);
    let text = "master: EchoTime 0.25, ReverbSize 2\ntrack kit drums\n";
    assert_eq!(load_text(&mut e, text), Ok(()));
    let size = crate::fx::processor::reverb_size_knob(4.0);
    e.set_param(0, Param::P2A, size);
    e.write_mixer();
    assert!(
        e.song_text()
            .contains("master: EchoTime 0.25, ReverbSize 4\n"),
        "{}",
        e.song_text()
    );
}

/// ADR-0020: every Modular preset sounds, stays bounded, renders the same
/// twice, and ends after its key is let go.
#[test]
fn a_modular_voice_sounds_bounded_deterministic_and_ends() {
    use crate::mono::preset::Preset;
    for preset in [Preset::ModularBasic, Preset::ModularHoover] {
        let play = || {
            let mut e = Engine::new(48_000.0);
            e.preset(0, preset);
            e.note_on(0, 57, 1.0);
            e.note_on(0, 64, 0.8);
            let out = render_out(&mut e, 200);
            e.note_off(0, 57);
            e.note_off(0, 64);
            render_out(&mut e, 400);
            (out, e.active_voices())
        };
        let (out, left) = play();
        assert!(
            out.iter().all(|s| s.is_finite() && s.abs() <= 1.0),
            "{preset:?}"
        );
        let peak = out.iter().fold(0.0_f32, |m, s| m.max(s.abs()));
        assert!(peak > 0.05, "{preset:?} is heard: {peak}");
        assert_eq!(out, play().0, "{preset:?} renders the same");
        assert_eq!(left, 0, "{preset:?} ends");
    }
}

/// `SinOsc.ar(freq)` plays the note's pitch: note 69 crosses zero upward
/// 440 times a second.
#[test]
fn a_modular_sine_plays_its_pitch() {
    let mut e = Engine::new(48_000.0);
    e.preset(0, crate::mono::preset::Preset::ModularBasic);
    assert_eq!(e.set_code(0, &synthdef("SinOsc.ar(freq)")), Ok(()));
    e.note_on(0, 69, 1.0);
    render_out(&mut e, 40);
    let mut left = Vec::new();
    for _ in 0..(48_000 / BLOCK) {
        e.render(BLOCK);
        left.extend_from_slice(&e.output()[..BLOCK]);
    }
    let ups = left
        .windows(2)
        .filter(|w| w[0] < 0.0 && w[1] >= 0.0)
        .count();
    let want = 440.0 * left.len() as f32 / 48_000.0;
    assert!(
        (ups as f32 - want).abs() <= 2.0,
        "{ups} crossings for {want}"
    );
}

/// A SynthDef with its own envelope ends by it, a held key or not.
#[test]
fn a_modular_voice_with_a_percussive_env_ends_while_held() {
    let mut e = Engine::new(48_000.0);
    e.preset(0, crate::mono::preset::Preset::ModularBasic);
    assert_eq!(
        e.set_code(
            0,
            &synthdef("LFTri.ar(freq) * EnvGen.kr(Env.perc(0.002, 0.3))")
        ),
        Ok(())
    );
    e.note_on(0, 60, 1.0);
    let early = render_out(&mut e, 20);
    assert!(early.iter().any(|s| s.abs() > 0.01));
    render_out(&mut e, 48_000 / BLOCK);
    assert_eq!(e.active_voices(), 0);
}

/// ADR-0024: a Modular setting's code plays on the synth its track is
/// routed to.
#[test]
fn a_setting_code_plays_on_its_track() {
    let text = "tempo 120\nsetting beep = Modular ModularBasic\n  SynthDef(\\beep, { |freq = 440|\n    SinOsc.ar(freq) * EnvGen.kr(Env.perc(0.01, 0.3))\n  }).add;\n\
        track lead synth beep\nclip r = lead\n  \"a4 ~ ~ ~\"\n";
    let mut e = Engine::new(48_000.0);
    e.set_param(0, Param::MasterGain, 1.0);
    assert_eq!(load_text(&mut e, text), Ok(()));
    let s = e.song_routed(0).expect("routed");
    assert_eq!(e.param_value(s, Param::Model), 19.0);
    assert!(e.code(s).is_some_and(|c| c.contains("SinOsc.ar(freq)")));
    e.song_play();
    let out = render_out(&mut e, 48_000 / BLOCK);
    let left: Vec<f32> = out
        .chunks(2 * BLOCK)
        .flat_map(|b| b[..BLOCK].to_vec())
        .collect();
    let ups = left[..24_000]
        .windows(2)
        .filter(|w| w[0] < 0.0 && w[1] >= 0.0)
        .count();
    // A perc on a4 sounds for a while and dies: crossings near 440 a second
    // while it rings, none at the end.
    assert!(ups > 50, "{ups}");
    assert!(left[44_000..].iter().all(|s| s.abs() < 1e-3));
}

/// ADR-0024: a setting's knobs start at its code's numbers when the code is
/// new or changed, and a hand on a knob holds through an unchanged reload.
#[test]
fn a_setting_knob_starts_and_holds() {
    let song = |v: &str| {
        format!(
            "setting s = Modular ModularBasic\n  SynthDef(\\s, {{ |freq = 440| SinOsc.ar(freq, 0, {v}) }}).add;\ntrack l synth s\nclip r = l\n  \"a4\"\n"
        )
    };
    let mut e = Engine::new(48_000.0);
    assert_eq!(load_text(&mut e, &song("0.5")), Ok(()));
    let s = e.song_routed(0).expect("routed");
    let mul = e
        .patch(s)
        .and_then(|p| p.knobs.iter().find(|k| k.name == "mul"))
        .and_then(|k| Param::ctl_param(k.ctl))
        .expect("a knob for mul");
    assert_eq!(e.param_value(s, mul), 0.5);
    e.set_param(s, mul, 0.2);
    assert_eq!(load_text(&mut e, &song("0.5")), Ok(()));
    assert_eq!(e.param_value(s, mul), 0.2, "a hand holds");
    assert_eq!(load_text(&mut e, &song("0.9")), Ok(()));
    assert_eq!(e.param_value(s, mul), 0.9, "changed code starts again");
}

/// #674: a knob by its argument's name plays as by its number.
#[test]
fn a_modular_knob_by_name_renders_as_by_number() {
    let render = |methods: &str| {
        let text = format!(
            "tempo 120\nsetting vibra = Modular ModularBasic\n  SynthDef(\\vibra, {{ |freq = 220, gate = 1, vib = 4, vibmod = 6|\n    var f = freq * (SinOsc.kr(vib) * vibmod).midiratio;\n    LFTri.ar(f) * EnvGen.kr(Env.adsr(0.01, 0.1, 0.8, 0.1), gate) * 0.4\n  }}).add;\n\
             track lead synth vibra\nclip a = lead{methods}\n  \"a3 e3\"\n"
        );
        let mut e = Engine::new(48_000.0);
        e.set_param(0, Param::MasterGain, 1.0);
        assert_eq!(load_text(&mut e, &text), Ok(()));
        e.song_play();
        render_out(&mut e, 96_000 / BLOCK)
    };
    let named = render(" .vib(7) .vibmod(\"<.25 12>\")");
    assert!(named.iter().all(|s| s.is_finite()) && named.iter().any(|s| *s != 0.0));
    assert_eq!(named, render(" .ctl1(7) .ctl2(\"<.25 12>\")"));
    assert_ne!(named, render(""), "the methods reach the knobs");
}

/// A SynthDef of `body`, with `freq` and `gate` arguments.
fn synthdef(body: &str) -> String {
    format!("SynthDef(\\t, {{ |freq = 440, gate = 1| {body} }}).add;")
}

/// A Modular synth playing a SynthDef of `body`, note `note` held for
/// `secs`: the left channel.
fn graph_out(body: &str, note: u8, secs: f32) -> Vec<f32> {
    let mut e = Engine::new(48_000.0);
    e.preset(0, crate::mono::preset::Preset::ModularBasic);
    assert_eq!(e.set_code(0, &synthdef(body)), Ok(()), "{body}");
    e.note_on(0, note, 1.0);
    left_of(&mut e, secs)
}

/// #433: `Select` plays the choice its index picks, truncated and clipped
/// as SuperCollider's; switching changes the sound at once.
#[test]
fn a_select_switches_between_signals() {
    let mut e = Engine::new(48_000.0);
    e.preset(0, crate::mono::preset::Preset::ModularBasic);
    let body = "Select.ar(dir, [SinOsc.ar(freq), SinOsc.ar(freq * 2)]) * 0.5";
    let code = format!("SynthDef(\\t, {{ |freq = 440, gate = 1, dir = 0| {body} }}).add;");
    assert_eq!(e.set_code(0, &code), Ok(()));
    let dir = e
        .patch(0)
        .and_then(|p| p.knobs.iter().find(|k| k.name == "dir"))
        .and_then(|k| Param::ctl_param(k.ctl))
        .expect("a dir switch");
    e.note_on(0, 57, 1.0);
    for (v, hz) in [
        (0.0, 220.0),
        (1.0, 440.0),
        (0.9, 220.0),
        (5.0, 440.0),
        (-1.0, 220.0),
    ] {
        e.set_param(0, dir, v);
        let left = left_of(&mut e, 0.2);
        let got = pitch_of(&left[2400..]);
        assert!((got - hz).abs() < 0.5, "dir {v}: {got} Hz");
    }
}

fn left_of(e: &mut Engine, secs: f32) -> Vec<f32> {
    let mut left = Vec::new();
    for _ in 0..(secs * 48_000.0 / BLOCK as f32) as usize {
        e.render(BLOCK);
        left.extend_from_slice(&e.output()[..BLOCK]);
    }
    left
}

/// The frequency of `x` in Hz from its first and last rising zero
/// crossings, each placed between samples: precise to a fraction of a cent.
fn pitch_of(x: &[f32]) -> f64 {
    let ups: Vec<f64> = x
        .windows(2)
        .enumerate()
        .filter(|(_, w)| w[0] < 0.0 && w[1] >= 0.0)
        .map(|(i, w)| i as f64 + f64::from(w[0] / (w[0] - w[1])))
        .collect();
    match (ups.first(), ups.last()) {
        (Some(a), Some(b)) if ups.len() > 2 => (ups.len() - 1) as f64 * 48_000.0 / (b - a),
        _ => 0.0,
    }
}

fn ups(x: &[f32]) -> usize {
    x.windows(2).filter(|w| w[0] < 0.0 && w[1] >= 0.0).count()
}

fn level(x: &[f32]) -> f32 {
    (x.iter().map(|v| v * v).sum::<f32>() / x.len().max(1) as f32).sqrt()
}

/// `PMOsc` at index 0 is its carrier; `softclip` squares a driven sine;
/// `MoogFF` darkens a saw; `CombN` combs a pulse and stays bounded.
#[test]
fn the_modular_units_do_what_they_say() {
    let fm = graph_out("PMOsc.ar(freq, freq * 2, 0)", 69, 1.0);
    assert!(
        (ups(&fm[4800..]) as f32 - 396.0).abs() <= 2.0,
        "{}",
        ups(&fm[4800..])
    );
    let wide = graph_out("PMOsc.ar(freq, freq * 2, 3)", 69, 1.0);
    assert!(
        ups(&wide[4800..]) > 420,
        "fm adds partials: {}",
        ups(&wide[4800..])
    );
    let sine = graph_out("SinOsc.ar(freq)", 69, 0.5);
    let driven = graph_out("(SinOsc.ar(freq) * 20).softclip", 69, 0.5);
    let crest = |x: &[f32]| x.iter().fold(0.0_f32, |m, v| m.max(v.abs())) / level(x);
    assert!(crest(&sine[4800..]) > 1.35 && crest(&driven[4800..]) < 1.15);
    let saw = graph_out("Saw.ar(freq)", 69, 0.5);
    let dark = graph_out("MoogFF.ar(Saw.ar(freq), 300, 0)", 69, 0.5);
    assert!(level(&dark[4800..]) < 0.6 * level(&saw[4800..]));
    let pulse = graph_out("Pulse.ar(freq)", 57, 0.5);
    let comb = graph_out(
        "Pulse.ar(freq) + CombN.ar(Pulse.ar(freq), 0.01, 0.002, 0.04)",
        57,
        0.5,
    );
    assert_ne!(pulse, comb);
    assert!(comb.iter().all(|v| v.is_finite() && v.abs() <= 1.0));
}

/// #471: the robot siren of `examples/sounds/siren-system.song`, random semitone
/// steps through a 4-bit crush, sounds bounded and the same twice.
#[test]
fn the_robot_siren_steps_and_crushes() {
    let body = "var steps = Latch.kr(WhiteNoise.kr, LFPulse.kr(8)).range(0, 12).round(1); \
        Decimator.ar(Pulse.ar(freq * steps.midiratio, 0.5), 8000, 4) * 0.2";
    let out = graph_out(body, 67, 1.0);
    assert_eq!(out, graph_out(body, 67, 1.0), "deterministic");
    assert!(out.iter().all(|v| v.is_finite() && v.abs() <= 1.0));
    assert!(
        level(&out[4800..]) > 0.01,
        "it sounds: {}",
        level(&out[4800..])
    );
}

/// #472: the robot siren of `examples/sounds/siren-system.song`, random steps
/// from `LFNoise0` under a `lag`, renders the same twice from its seed,
/// and a new note draws new steps.
#[test]
fn a_noise_siren_is_seeded() {
    let body = "var steps = LFNoise0.kr(8).exprange(0.5, 3).lag(0.01); \
        Decimator.ar(Pulse.ar(freq * steps, 0.5), 8000, 4) * 0.2";
    let notes = || {
        let mut e = Engine::new(48_000.0);
        e.preset(0, crate::mono::preset::Preset::ModularBasic);
        assert_eq!(e.set_code(0, &synthdef(body)), Ok(()));
        (0..2)
            .map(|_| {
                e.note_on(0, 67, 1.0);
                let o = left_of(&mut e, 0.5);
                e.note_off(0, 67);
                left_of(&mut e, 0.5);
                o
            })
            .collect::<Vec<_>>()
    };
    let a = notes();
    assert_eq!(a, notes(), "the same every time");
    assert_ne!(ups(&a[0]), ups(&a[1]), "new steps per note");
    assert!(a.iter().flatten().all(|v| v.is_finite() && v.abs() <= 1.0));
}

/// The dub siren preset's panel leads with its ten controls, in order: mode
/// a six-way switch, amount, rate, depth and sweep knobs, dir an up/down switch,
/// rise and tone knobs, tail and chip switches (#777).
#[test]
fn the_dub_siren_panel_is_its_ten_controls() {
    let code = crate::mono::preset::Preset::ModularDubSiren
        .code()
        .expect("code");
    let p = crate::modular::sc::compile(code).expect("it builds");
    let first: Vec<_> = p
        .knobs
        .iter()
        .take(10)
        .map(|k| (k.name.as_str(), k.step, k.lo, k.hi))
        .collect();
    assert_eq!(
        first,
        [
            ("mode", 1.0, 0.0, 5.0),
            ("amount", 0.0, -24.0, 24.0),
            ("rate", 0.0, 0.0, 12.0),
            ("depth", 0.0, 0.0, 38.0),
            ("sweep", 0.0, 0.0, 2.5),
            ("dir", 1.0, 0.0, 1.0),
            ("rise", 0.0, 0.0, 1.0),
            ("tone", 0.0, 0.0, 7000.0),
            ("tail", 1.0, 0.0, 1.0),
            ("chip", 1.0, 0.0, 1.0),
        ]
    );
    let controls = p
        .knobs
        .iter()
        .filter(|k| {
            p.modules
                .get(k.module)
                .is_some_and(|m| m.name == "Controls")
        })
        .count();
    assert_eq!(controls, 10, "only the ten: the key is the pitch");
}

/// The dub siren sounds in all six modes, plays the key an `amount` away, and
/// let go glides down, or up with `dir`, as it fades.
#[test]
fn the_dub_siren_sweeps_down_or_up() {
    let ctl = |i| Param::ctl_param(i).expect("ctl");
    let play = |mode: f32, depth: f32, dir: f32| {
        let mut e = Engine::new(48_000.0);
        e.preset(0, crate::mono::preset::Preset::ModularDubSiren);
        e.set_param(0, ctl(0), mode);
        e.set_param(0, ctl(3), depth);
        e.set_param(0, ctl(5), dir);
        e.note_on(0, 69, 1.0);
        let held = left_of(&mut e, 0.5);
        e.note_off(0, 69);
        let gone = left_of(&mut e, 1.0);
        (held, gone)
    };
    for mode in 0..6 {
        let (held, gone) = play(mode as f32, 19.0, 0.0);
        assert!(
            held.iter()
                .chain(&gone)
                .all(|v| v.is_finite() && v.abs() <= 1.0),
            "mode {mode} bounded"
        );
        assert!(level(&held[4800..]) > 0.05, "mode {mode} sounds");
    }
    // Depth 0: a steady tone at the key (440 Hz) an octave down, the default amount.
    let (held, down) = play(0.0, 0.0, 0.0);
    let secs = |x: &[f32]| x.len() as f32 / 48_000.0;
    let hz = ups(&held[4800..]) as f32 / secs(&held[4800..]);
    assert!((hz - 220.0).abs() < 6.0, "the base: {hz} Hz");
    let fell = ups(&down[12_000..36_000]) as f32 / 0.5;
    let (_, up) = play(0.0, 0.0, 1.0);
    let rose = ups(&up[12_000..36_000]) as f32 / 0.5;
    assert!(fell < hz * 0.7, "down glides down: {fell} Hz from {hz}");
    assert!(rose > hz * 1.4, "up glides up: {rose} Hz from {hz}");
    assert!(
        level(&down[12_000..]) < level(&held[4800..]),
        "it fades as it glides"
    );
}

/// The punk console's panel is its four controls: width a knob 0..1, track
/// and chip switches, glide; the key is the astable, the mod wheel not a
/// knob (#781).
#[test]
fn the_punk_panel_is_its_four_controls() {
    let code = crate::mono::preset::Preset::ModularPunk
        .code()
        .expect("code");
    let p = crate::modular::sc::compile(code).expect("it builds");
    let controls: Vec<_> = p
        .knobs
        .iter()
        .filter(|k| {
            p.modules
                .get(k.module)
                .is_some_and(|m| m.name == "Controls")
        })
        .map(|k| (k.name.as_str(), k.step, k.lo, k.hi))
        .collect();
    assert_eq!(
        controls,
        [
            ("width", 0.0, 0.0, 1.0),
            ("track", 1.0, 0.0, 1.0),
            ("chip", 1.0, 0.0, 1.0),
            ("glide", 0.0, 0.0, 1.0),
        ]
    );
}

/// Assigned mono, the punk console slides from one held key to the next by
/// its glide; with none it jumps (#781).
#[test]
fn the_punk_console_glides_when_mono() {
    let ctl = |i| Param::ctl_param(i).expect("ctl");
    let early = |glide: f32| {
        let mut e = Engine::new(48_000.0);
        e.preset(0, crate::mono::preset::Preset::ModularPunk);
        e.set_param(0, Param::Assign, 2.0);
        e.set_param(0, ctl(3), glide);
        e.note_on(0, 45, 1.0);
        left_of(&mut e, 0.3);
        e.note_on(0, 69, 1.0);
        let out = left_of(&mut e, 0.05);
        assert!(out.iter().all(|v| v.is_finite() && v.abs() <= 1.0));
        ups(&out) as f32 / 0.05
    };
    let (jump, slide) = (early(0.0), early(0.8));
    assert!(jump > 400.0, "no glide: at 440 Hz at once ({jump})");
    assert!(slide < 250.0, "a glide: still low ({slide})");
}

/// The punk console sounds the key divided by n = floor(w) + 1: tracked, the
/// same step on every key; untracked, a fixed pulse divides a higher key
/// further; the mod wheel turns width on to the end (#781).
#[test]
fn the_punk_console_steps_down_from_the_key() {
    let ctl = |i| Param::ctl_param(i).expect("ctl");
    let hz = |note: u8, width: f32, track: f32, wheel: f32| {
        let mut e = Engine::new(48_000.0);
        e.preset(0, crate::mono::preset::Preset::ModularPunk);
        e.set_param(0, ctl(0), width);
        e.set_param(0, ctl(1), track);
        e.set_param(0, Param::ModWheel, wheel);
        e.note_on(0, note, 1.0);
        let out = left_of(&mut e, 1.0);
        assert!(out.iter().all(|v| v.is_finite() && v.abs() <= 1.0));
        assert!(
            level(&out[4800..]) > 0.02,
            "it sounds: {note} {width} {track} {wheel} {}",
            level(&out[4800..])
        );
        // Crossings of the middle of the swing: a long pulse's ripple
        // crosses zero once the DC is out.
        let tail = &out[24_000..];
        let (lo, hi) = tail
            .iter()
            .fold((0.0_f32, 0.0_f32), |(l, h), v| (l.min(*v), h.max(*v)));
        let mid: Vec<f32> = tail.iter().map(|v| v - (lo + hi) / 2.0).collect();
        ups(&mid) as f32 * 2.0
    };
    let near = |got: f32, want: f32| (got - want).abs() < want * 0.02 + 2.0;
    // w = 8 width³: 0.729 at the default, the key itself; 2.5 at 0.6786.
    let at = |w: f32| (w / 8.0).cbrt();
    assert!(near(hz(69, 0.45, 1.0, 0.0), 440.0), "the key");
    let a = hz(69, at(2.5), 1.0, 0.0);
    let b = hz(81, at(2.5), 1.0, 0.0);
    assert!(near(a, 440.0 / 3.0), "a third: {a}");
    assert!(near(b, 880.0 / 3.0), "a third an octave up: {b}");
    // Untracked, 55 ms x 0.45³ = 5 ms: 2.2 periods of 440 Hz, 4.4 of 880.
    let a = hz(69, 0.45, 0.0, 0.0);
    let b = hz(81, 0.45, 0.0, 0.0);
    assert!(near(a, 440.0 / 3.0), "440 / 3: {a}");
    assert!(near(b, 880.0 / 5.0), "880 / 5: {b}");
    // The wheel full turns the pot to its end, 8 periods: n = 9.
    let w = hz(69, 0.45, 1.0, 1.0);
    assert!(near(w, 440.0 / 9.0), "the wheel steps down: {w}");
}

/// The 556's trigger is held through the astable's low half, so its pulse is
/// half the period at least; the transistors' coupled trigger lets it go thin
/// (#781).
#[test]
fn the_punk_chips_differ_in_how_thin_the_pulse_goes() {
    let ctl = |i| Param::ctl_param(i).expect("ctl");
    let duty = |chip: f32| {
        let mut e = Engine::new(48_000.0);
        e.preset(0, crate::mono::preset::Preset::ModularPunk);
        e.set_param(0, ctl(0), 0.25);
        e.set_param(0, ctl(2), chip);
        e.note_on(0, 57, 1.0);
        let out = left_of(&mut e, 0.5);
        assert!(out.iter().all(|v| v.is_finite() && v.abs() <= 1.0));
        let tail = &out[12_000..];
        tail.iter().filter(|v| **v > 0.0).count() as f32 / tail.len() as f32
    };
    let (ic, transistors) = (duty(0.0), duty(1.0));
    assert!((ic - 0.5).abs() < 0.05, "the 556 at half: {ic}");
    assert!(transistors < 0.25, "the transistors thin: {transistors}");
}

/// #216's acceptance: the gabber kick falls in pitch, is driven square, ends
/// by itself and renders the same twice.
#[test]
fn the_gabber_kick_sounds_right() {
    let play = || {
        let mut e = Engine::new(48_000.0);
        e.preset(0, crate::mono::preset::Preset::ModularKick);
        e.note_on(0, 36, 1.0);
        let out = left_of(&mut e, 0.8);
        (out, e.active_voices())
    };
    let (out, left) = play();
    assert_eq!(out, play().0, "deterministic");
    assert_eq!(left, 0, "it ends with its key held");
    let early = ups(&out[..1200]) as f32 / 1200.0;
    let late = ups(&out[4800..9600]) as f32 / 4800.0;
    assert!(early > 3.0 * late, "the pitch falls: {early} then {late}");
    let body = &out[1440..2880];
    let peak = body.iter().fold(0.0_f32, |m, v| m.max(v.abs()));
    assert!(
        peak > 0.1 && peak / level(body) < 1.25,
        "driven: {peak} {} {}",
        level(body),
        peak / level(body)
    );
    assert!(out.iter().all(|v| v.is_finite() && v.abs() <= 1.0));
}

/// #216's acceptance: the hoover's detuned pulses beat under a held chord,
/// bounded and the same twice.
#[test]
fn the_hoover_sounds_right() {
    let play = || {
        let mut e = Engine::new(48_000.0);
        e.preset(0, crate::mono::preset::Preset::ModularHoover);
        for n in [48, 55, 60] {
            e.note_on(0, n, 1.0);
        }
        left_of(&mut e, 1.0)
    };
    let out = play();
    assert_eq!(out, play(), "deterministic");
    assert!(out.iter().all(|v| v.is_finite() && v.abs() <= 1.0));
    let windows: Vec<f32> = out[9600..].chunks(480).map(level).collect();
    let mean = windows.iter().sum::<f32>() / windows.len() as f32;
    let var = windows.iter().map(|w| (w - mean).powi(2)).sum::<f32>() / windows.len() as f32;
    assert!(mean > 0.02, "heard: {mean}");
    assert!(var.sqrt() / mean > 0.05, "it beats: {}", var.sqrt() / mean);
}

/// ADR-0024: saving a Modular track's sound as a setting keeps its code,
/// the knobs' values in it, and the song plays the same code back.
#[test]
fn a_saved_setting_keeps_the_code() {
    let mut e = Engine::new(48_000.0);
    let song = "track l synth Modular ModularBasic\nclip r = l\n  \"c3\"\n";
    assert_eq!(load_text(&mut e, song), Ok(()));
    let s = e.song_routed(0).expect("routed");
    let code = "SynthDef(\\b, { |freq = 440| RLPF.ar(Saw.ar(freq), 900, 0.5) }).add;";
    assert_eq!(e.set_code(s, code), Ok(()));
    let cutoff = e
        .patch(s)
        .and_then(|p| p.knobs.iter().find(|k| k.default == 900.0))
        .and_then(|k| Param::ctl_param(k.ctl))
        .expect("a knob for the cutoff");
    e.set_param(s, cutoff, 1500.0);
    assert!(e.track_edit(2, 0, 0));
    let text = e.song_text().to_string();
    assert!(
        text.contains("setting l = Modular ModularBasic\n  SynthDef(\\b, { |freq = 440| RLPF.ar(Saw.ar(freq), 1500, 0.5) }).add;\n"),
        "{text}"
    );
    assert!(!text.contains("Ctl"), "the code holds the knobs: {text}");
    assert_eq!(load_text(&mut e, &text), Ok(()));
    assert_eq!(e.song_text(), text);
    // Another model has no code to show or save.
    e.set_param(s, Param::Model, Model::Minimoog as u32 as f32);
    assert_eq!((e.code(s), e.patch(s).is_some()), (None, false));
}

/// ADR-0024: a SynthDef set on a synth plays, its numbers are live knobs on
/// a held note, the code shows their values, and a bad edit changes nothing.
#[test]
fn a_synthdef_plays_with_live_knobs() {
    let mut e = Engine::new(48_000.0);
    e.preset(0, crate::mono::preset::Preset::ModularBasic);
    let code = "SynthDef(\\s, { |freq = 440, gate = 1|\n    SinOsc.ar(freq, 0, 0.5)\n}).add;\n";
    assert_eq!(e.set_code(0, code), Ok(()));
    assert_eq!(e.code(0).as_deref(), Some(code));
    let mul = Param::Ctl1;
    assert_eq!(e.param_value(0, mul), 0.5);
    e.note_on(0, 69, 1.0);
    let loud = left_of(&mut e, 0.3);
    e.set_param(0, mul, 0.1);
    let soft = left_of(&mut e, 0.3);
    let peak = |x: &[f32]| x[x.len() / 2..].iter().fold(0.0_f32, |m, v| m.max(v.abs()));
    assert!(
        peak(&soft) < 0.3 * peak(&loud),
        "live on the held note: {} {}",
        peak(&soft),
        peak(&loud)
    );
    assert_eq!(
        e.code(0).as_deref(),
        Some(code.replace("0.5)", "0.1)").as_str())
    );
    let err = e.set_code(0, "{ Saw.ar(440 }").expect_err("bad");
    assert_eq!((err.line, err.col), (1, 14));
    assert!(
        e.code(0).is_some_and(|c| c.contains("0.1)")),
        "the synth plays on as it was"
    );
    // Another model's preset drops the code.
    e.preset(0, crate::mono::preset::Preset::MiniLead);
    assert_eq!(e.code(0), None);
}

/// The cutoffs in hertz the sounding voices of the track's synth hold (ADR-0023).
fn voice_cutoffs(e: &Engine, track: usize) -> Vec<f32> {
    let s = e.song_routed(track).expect("routed");
    (0..MAX_VOICES)
        .filter_map(|i| e.pools[s].voice_value(i, Param::Cutoff))
        .map(|n| 440.0 * ((n - 69.0) / 12.0).exp2())
        .collect()
}

/// #273's acceptance: `env(perc)` on a Poly synth's cutoff restarts with each
/// note, each voice its own, while the synth's own cutoff is left alone.
#[test]
fn an_envelope_on_the_cutoff_restarts_with_each_note_of_a_poly_synth() {
    let text = "tempo 120\ntrack lead synth Juno106 JunoPad\nclip r = lead\n  \"c3 ~ e3 ~\"\n\
        mod lead.cutoff = env(perc).exprange(200, 4000)\n";
    let mut e = Engine::new(48_000.0);
    assert_eq!(load_text(&mut e, text), Ok(()));
    let s = e.song_routed(0).expect("routed");
    let own = e.param_value(s, Param::Cutoff);
    e.song_play();
    // Up to `secs` into the song, then the brightest voice.
    let mut at = 0.0;
    let mut brightest = |e: &mut Engine, secs: f32| {
        while at < secs {
            e.render(BLOCK);
            at += BLOCK as f32 / 48_000.0;
        }
        voice_cutoffs(e, 0).into_iter().fold(0.0_f32, f32::max)
    };
    let first = brightest(&mut e, 0.01);
    assert!(first > 2500.0, "c3 starts bright: {first}");
    let late = brightest(&mut e, 0.9);
    assert!(late < 300.0, "and falls: {late}");
    let second = brightest(&mut e, 1.01);
    assert!(second > 2500.0, "e3 starts bright again: {second}");
    assert_eq!(
        e.param_value(s, Param::Cutoff),
        own,
        "the synth's cutoff is its own"
    );
    e.song_stop();
    assert!(
        voice_cutoffs(&e, 0).is_empty(),
        "stopped, the voices follow the synth"
    );
}

/// #273's acceptance: `lfo([1, 3])` runs each voice of a chord at its own rate.
#[test]
fn a_list_gives_two_held_voices_their_own_values() {
    let text = "tempo 120\ntrack lead synth Juno106 JunoPad\nclip r = lead\n  \"[c3,e3]\"\n\
        mod lead.cutoff = lfo([1, 3]).exprange(200, 4000)\n";
    let mut e = Engine::new(48_000.0);
    assert_eq!(load_text(&mut e, text), Ok(()));
    e.song_play();
    run(&mut e, 48_000 / 5 / BLOCK);
    let cut = voice_cutoffs(&e, 0);
    assert_eq!(cut.len(), 2, "two voices: {cut:?}");
    assert!((cut[0] / cut[1] - 1.0).abs() > 0.1, "each its own: {cut:?}");
}

/// ADR-0024: `Env(levels, times)` through `.midiratio` glides the pitch an
/// octave up, and `Rand` draws its number afresh per note, the same way
/// every time.
#[test]
fn a_breakpoint_envelope_and_a_random_number_per_note() {
    let mut e = Engine::new(48_000.0);
    e.preset(0, crate::mono::preset::Preset::ModularBasic);
    let glide =
        "{ SinOsc.ar(440 * Env([-12, 0], [0.5]).kr.midiratio) * Env.asr(0.001, 1, 0.1).kr }";
    assert_eq!(e.set_code(0, glide), Ok(()));
    e.note_on(0, 69, 1.0);
    let out = left_of(&mut e, 1.0);
    let early = ups(&out[..2400]) as f32 / 0.05;
    let late = ups(&out[33_600..43_200]) as f32 / 0.2;
    assert!(
        (early - 225.0).abs() < 25.0,
        "starts an octave down: {early}"
    );
    assert!((late - 440.0).abs() < 12.0, "ends on the note: {late}");
    let pick = "{ SinOsc.ar(Rand(200, 800)) * Env.perc(0.001, 0.3).kr }";
    let notes = || {
        let mut e = Engine::new(48_000.0);
        e.preset(0, crate::mono::preset::Preset::ModularBasic);
        assert_eq!(e.set_code(0, pick), Ok(()));
        (0..3)
            .map(|_| {
                e.note_on(0, 60, 1.0);
                let o = left_of(&mut e, 0.1);
                e.note_off(0, 60);
                left_of(&mut e, 0.5);
                ups(&o)
            })
            .collect::<Vec<_>>()
    };
    let a = notes();
    assert_eq!(a, notes(), "the same way every time");
    assert!(a[0] != a[1] || a[1] != a[2], "a new number per note: {a:?}");
}

/// #216's target, A2: the SuperCollider hoover (its Splay as a Mix, no
/// reverb yet) plays a held note bounded and the same twice, sounds while
/// held, ends after its four-second release, and is capped to a few voices.
#[test]
fn the_supercollider_hoover_plays_mono() {
    let play = || {
        let mut e = Engine::new(48_000.0);
        e.set_param(0, Param::MasterGain, 1.0);
        e.preset(0, crate::mono::preset::Preset::ModularBasic);
        assert_eq!(
            e.set_code(0, crate::modular::sc::hoover::MONO_HOOVER),
            Ok(())
        );
        e.note_on(0, 57, 1.0);
        let held = left_of(&mut e, 1.0);
        e.note_off(0, 57);
        left_of(&mut e, 5.0);
        (held, e.active_voices())
    };
    let (held, after) = play();
    assert_eq!(held, play().0, "deterministic");
    assert!(held.iter().all(|v| v.is_finite() && v.abs() <= 1.0));
    let level = held[24_000..].iter().map(|v| v * v).sum::<f32>() / 24_000.0;
    assert!(level.sqrt() > 0.005, "heard: {}", level.sqrt());
    assert_eq!(after, 0, "it ends after its release");
    let cap = crate::modular::sc::compile(crate::modular::sc::hoover::MONO_HOOVER)
        .expect("builds")
        .program
        .voice_cap();
    assert!((2..=6).contains(&cap), "a few voices: {cap}");
}

/// #308: A-440 sounds a 440 Hz tone with no key held, and stops when off.
#[test]
fn a440_sounds_with_no_key_held() {
    let mut e = Engine::new(48_000.0);
    e.set_param(0, Param::Model, Model::Minimoog as u32 as f32);
    e.set_param(0, Param::A440, 1.0);
    let mut left: Vec<f32> = Vec::new();
    while left.len() < 48_000 {
        e.render(BLOCK);
        left.extend_from_slice(&e.output()[..BLOCK]);
    }
    let rising = left
        .windows(2)
        .filter(|w| w[0] <= 0.0 && w[1] > 0.0)
        .count();
    assert!((438..=442).contains(&rising), "{rising} cycles in a second");
    e.set_param(0, Param::A440, 0.0);
    for _ in 0..8 {
        e.render(BLOCK);
    }
    assert!(peak(&e) < 1e-4, "off is silent: {}", peak(&e));
}

/// #325: New starts over: an empty stopped song, defaults everywhere, silence,
/// and one Modular synth on synth 0.
#[test]
fn clear_starts_over_with_one_modular_synth() {
    let mut e = Engine::new(48_000.0);
    load_text(&mut e, FOUR).expect("parses");
    e.song_play();
    e.set_param(3, Param::Cutoff, 300.0);
    e.set_param(5, Param::Level, 0.1);
    e.set_param(0, Param::MasterGain, 0.9);
    e.preset(2, crate::mono::preset::Preset::ModularHoover);
    e.note_on(1, 60, 1.0);
    left_of(&mut e, 0.5);
    e.clear();
    assert!(!e.clock().playing(), "stopped");
    // An empty song but for synth 0's track (ADR-0027).
    assert!(e.song().clips.is_empty(), "no music");
    assert_eq!(e.song().tracks.len(), 1);
    assert_eq!(e.song_routed(0), Some(0));
    assert_eq!(e.param_value(0, Param::Model), Model::Modular as u32 as f32);
    assert_eq!(e.param_value(2, Param::Model), Model::Arp2600 as u32 as f32);
    let fresh = Engine::new(48_000.0);
    for (s, p) in [
        (3, Param::Cutoff),
        (5, Param::Level),
        (0, Param::MasterGain),
    ] {
        assert_eq!(e.param_value(s, p), fresh.param_value(s, p), "{p:?} on {s}");
    }
    left_of(&mut e, 1.0);
    assert_eq!(e.active_voices(), 0, "every voice let go");
    left_of(&mut e, 0.1);
    assert!(peak(&e) < 1e-4, "silent: {}", peak(&e));
    e.note_on(0, 60, 1.0);
    assert!(
        left_of(&mut e, 0.3).iter().any(|v| v.abs() > 0.01),
        "synth 0 plays"
    );
}

/// #327: an imported MIDI file's parts play on the synths its text names:
/// the demo's bass on a Minimoog, its violins on Pro-Ones, synths 0 to 3.
#[test]
fn a_midi_import_sets_the_synths_its_text_names() {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../examples/scores/canon.mid"
    );
    let bytes = std::fs::read(path).expect("the demo MIDI file");
    let mut e = Engine::new(48_000.0);
    // Synth 2 already a Minimoog: the bass still goes to synth 0, in channel order.
    e.preset(2, crate::mono::preset::Preset::MiniLead);
    e.midi_buffer(bytes.len())
        .expect("fits")
        .copy_from_slice(&bytes);
    assert_eq!(e.import_midi(), Ok(4));
    let model = |s: usize| e.param_value(s, Param::Model);
    assert_eq!(model(0), Model::Minimoog as u32 as f32);
    for s in 1..4 {
        assert_eq!(model(s), Model::ProOne as u32 as f32, "synth {s}");
    }
    assert_eq!(
        (0..4).map(|t| e.song_routed(t)).collect::<Vec<_>>(),
        [Some(0), Some(1), Some(2), Some(3)]
    );
}

/// #329: a Modular synth hands out a knob per number of its SynthDef, with
/// its UGen, range and control; another model has none.
#[test]
fn a_modular_synth_lists_its_knobs() {
    let mut e = Engine::new(48_000.0);
    e.preset(0, crate::mono::preset::Preset::ModularBasic);
    e.set_code(
        0,
        "SynthDef(\\a, { |freq = 440, gate = 1| RLPF.ar(Saw.ar(freq), 800, 0.3) }).add;",
    )
    .expect("builds");
    let list = e.knob_list(0).to_string();
    let rows: Vec<Vec<&str>> = list.lines().map(|l| l.split('\t').collect()).collect();
    let rlpf: Vec<&Vec<&str>> = rows.iter().filter(|r| r.get(1) == Some(&"RLPF")).collect();
    assert_eq!(rlpf.len(), 2, "{list}");
    assert!(rows.iter().all(|r| r.len() == 9), "{list}");
    assert!(
        rows.iter().all(|r| r.get(8) == Some(&"0")),
        "no switches: {list}"
    );
    let freq = rlpf
        .iter()
        .find(|r| r.get(2) == Some(&"freq"))
        .expect("a cutoff knob");
    assert_eq!(freq.get(7), Some(&"800"));
    assert_eq!(freq.get(6), Some(&"1"), "a frequency turns exponentially");
    e.preset(1, crate::mono::preset::Preset::Bass);
    assert_eq!(e.knob_list(1), "");
}

/// A Prophet-5 on synth 0, from its first preset.
fn prophet() -> Engine {
    let mut e = Engine::new(48_000.0);
    e.preset(0, Preset::P5Brass);
    e
}

/// The Prophet-5's VCO, filter and envelope switches, and its Revision.
fn revision_of(e: &Engine) -> [f32; 4] {
    [
        Param::VcoRev,
        Param::FilterRev,
        Param::EnvRev,
        Param::Revision,
    ]
    .map(|p| e.param_value(0, p))
}

/// #343: a revision sets the parts it had, SSM for Rev 1 and 2, Curtis for
/// Rev 3 and 4, and its drift: Rev 1 the most, the Rev 4 held stable.
#[test]
fn a_revision_sets_its_parts_and_drift() {
    let mut e = prophet();
    assert_eq!(revision_of(&e), [3.0, 3.0, 3.0, 3.0], "a preset is Rev 3");
    let mut drift = Vec::new();
    for (rev, part) in [(1.0, 1.0), (2.0, 1.0), (3.0, 3.0), (4.0, 3.0)] {
        e.set_param(0, Param::Revision, rev);
        assert_eq!(revision_of(&e), [part, part, part, rev], "Rev {rev}");
        drift.push(e.param_value(0, Param::Analog));
    }
    assert!(drift.windows(2).all(|d| d[1] < d[0]), "{drift:?}");
    assert_eq!(
        e.take_touched() & 1,
        1,
        "the view fetches the parts it moved"
    );
}

/// #343: turning a part away from its revision makes the Revision Custom;
/// the Vintage knob does not.
#[test]
fn a_part_turned_away_makes_it_custom() {
    let mut e = prophet();
    e.set_param(0, Param::Revision, 2.0);
    e.set_param(0, Param::Analog, 0.2);
    assert_eq!(e.param_value(0, Param::Revision), 2.0, "Vintage is free");
    e.set_param(0, Param::FilterRev, 2.0);
    assert_eq!(
        e.param_value(0, Param::Revision),
        2.0,
        "1 and 2 are one chip"
    );
    e.set_param(0, Param::VcoRev, 3.0);
    assert_eq!(revision_of(&e), [3.0, 2.0, 1.0, 0.0], "Custom");
    e.set_param(0, Param::Revision, 0.0);
    assert_eq!(revision_of(&e), [3.0, 2.0, 1.0, 0.0], "Custom sets nothing");
}

/// #343: a setup's values load the same in any order, and an old setup
/// that only has `FilterRev` keeps its sound: SSM filter, Curtis VCOs and
/// envelopes, now shown as Custom.
#[test]
fn revisions_load_in_any_order_and_old_setups_keep_their_sound() {
    let saved = [
        (Param::Revision, 0.0),
        (Param::VcoRev, 1.0),
        (Param::FilterRev, 3.0),
        (Param::EnvRev, 1.0),
    ];
    for order in [[0, 1, 2, 3], [3, 2, 1, 0], [1, 0, 3, 2]] {
        let mut e = prophet();
        for i in order {
            let (p, v) = saved[i];
            e.set_param(0, p, v);
        }
        assert_eq!(revision_of(&e), [1.0, 3.0, 1.0, 0.0], "{order:?}");
    }
    let mut e = prophet();
    e.set_param(0, Param::FilterRev, 1.0);
    assert_eq!(revision_of(&e), [3.0, 1.0, 3.0, 0.0]);
}

/// #343: on a model without the Revision switch nothing is linked: the
/// Odyssey's filter switch leaves the Revision, the Revision its drift.
#[test]
fn only_a_model_with_revisions_links_them() {
    let mut e = Engine::new(48_000.0);
    e.preset(0, Preset::CurrieLead);
    let analog = e.param_value(0, Param::Analog);
    e.set_param(0, Param::FilterRev, 1.0);
    e.set_param(0, Param::Revision, 1.0);
    assert_eq!(e.param_value(0, Param::FilterRev), 1.0);
    assert_eq!(e.param_value(0, Param::Analog), analog);
}

/// #343: the SSM2050's attack is almost straight, the CEM3310's an RC
/// curve: a quarter into a long attack the Curtis envelope is further up.
#[test]
fn the_prophets_ssm_attack_is_straighter_than_its_curtis_one() {
    let quarter = |env: f32| {
        let mut e = prophet();
        e.set_param(0, Param::MasterGain, 1.0);
        e.set_param(0, Param::EnvRev, env);
        e.set_param(0, Param::AdsrAttack, 0.4);
        e.set_param(0, Param::AdsrSustain, 1.0);
        e.set_param(0, Param::Polyphony, 1.0);
        e.note_on(0, 57, 1.0);
        let out = left_of(&mut e, 0.4);
        let rms = |x: &[f32]| (x.iter().map(|s| s * s).sum::<f32>() / x.len() as f32).sqrt();
        let n = out.len();
        rms(&out[n / 4 - 960..n / 4 + 960]) / rms(&out[n - 1920..])
    };
    let (ssm, cem) = (quarter(1.0), quarter(3.0));
    assert!(cem > ssm + 0.05, "a quarter in: SSM {ssm}, CEM {cem}");
}

/// The loudest sample of a one-bar `sn` lane on the kit, a step at a time.
fn snare_peak(lane: &str) -> f32 {
    let mut e = kit(0);
    e.set_param(0, Param::MasterGain, 1.0);
    let text = format!("tempo 120\ntrack kit drums\n\nclip a = kit /16\n  sn {lane}\n");
    assert_eq!(load_text(&mut e, &text), Ok(()));
    e.song_play();
    let mut peak = 0.0_f32;
    for _ in 0..(12_000 / BLOCK) {
        e.render(BLOCK);
        peak = e.output().iter().fold(peak, |m, s| m.max(s.abs()));
    }
    peak
}

/// #353: a ghost note `o` plays well under a hit, as its velocity has it.
#[test]
fn a_ghost_note_is_softer_than_a_hit() {
    let (ghost, hit) = (
        snare_peak("o..............."),
        snare_peak("x..............."),
    );
    assert!(ghost > 0.0 && ghost < 0.7 * hit, "ghost {ghost}, hit {hit}");
}

/// The samples a song's notes start on within `frames`, a frame at a time.
fn starts_within(e: &mut Engine, frames: u64) -> Vec<u64> {
    let mut hits = Vec::new();
    let mut count = e.note_count;
    for s in 0..frames {
        e.render(1);
        for _ in count..e.note_count {
            hits.push(s);
        }
        count = e.note_count;
    }
    hits
}

/// #353: lanes on different grids keep time together, and with a note clip:
/// a triplet lane meets the 16ths on every beat, and swing moves a hit
/// between steps with its step.
#[test]
fn mixed_grids_keep_time_and_follow_swing() {
    let mut e = kit(0);
    let text = "tempo 120\ntrack kit drums\nclip a = kit /16\n  bd x...x...x...x...\nclip b = kit /12\n  ch x..x..x..x..\n";
    assert_eq!(load_text(&mut e, text), Ok(()));
    e.song_play();
    let starts = starts_within(&mut e, 96_000);
    assert_eq!(
        starts,
        vec![0, 0, 24_000, 24_000, 48_000, 48_000, 72_000, 72_000]
    );
    // At swing 66 the second 16th lands 2/3 of the way to the third: a
    // /32 hit halfway into the first 16th sits halfway to the swung one.
    let mut e = kit(0);
    let text = "tempo 120\nswing 66\ntrack kit drums\nclip a = kit /32\n  bd .x.x\n";
    assert_eq!(load_text(&mut e, text), Ok(()));
    e.song_play();
    let swung = e.clock.step_sample(1);
    assert_eq!(
        starts_within(&mut e, 12_000),
        vec![swung / 2, swung + (12_000 - swung) / 2]
    );
}

/// #353: a grid prints back as written; anything else says where.
#[test]
fn a_grid_prints_back_and_a_bad_one_is_refused() {
    for grid in [12, 16, 24, 32, 48] {
        let text = format!("tempo 120\ntrack kit drums\n\nclip a = kit /{grid}\n  bd x..x\n");
        let song = Song::parse(&text).expect("parses");
        assert_eq!(song.clips[0].grid, grid);
        assert!(song.print().contains(&format!("clip a = kit /{grid}\n")));
    }
    let err = Song::parse("track kit drums\nclip a = kit /20\n  bd x\n").expect_err("/20");
    assert_eq!((err.line, err.col), (2, 14));
}

/// The note starts of a one-lane drum song at `tempo` within `frames`.
fn lane_starts(tempo: u32, grid: u32, lane: &str, frames: u64) -> Vec<u64> {
    let mut e = kit(0);
    let text = format!("tempo {tempo}\ntrack kit drums\nclip a = kit /{grid}\n  sn {lane}\n");
    assert_eq!(load_text(&mut e, &text), Ok(()));
    e.song_play();
    starts_within(&mut e, frames)
}

/// #353: a flam's grace stroke falls 20 ms (960 samples at 48 kHz) before
/// its hit, which stays on its step; a drag's two fall 30 and 15 ms before.
#[test]
fn flams_and_drags_put_their_graces_before_the_hit() {
    let lane = "....f.......d...";
    assert_eq!(
        lane_starts(120, 16, lane, 96_000),
        vec![23_040, 24_000, 72_000 - 1_440, 72_000 - 720, 72_000]
    );
}

/// #242: a ratchet plays its hit 2–4 times, evenly across its step's span:
/// on /16 a step is 6000 samples at 120 BPM, on /12 8000, and a /12 step
/// that runs past a clock step still splits its own span.
#[test]
fn a_ratchet_splits_its_step_evenly() {
    assert_eq!(
        lane_starts(120, 16, "x3..X2..........", 48_000),
        vec![0, 2_000, 4_000, 18_000, 21_000]
    );
    assert_eq!(
        lane_starts(120, 12, ".x4..........", 24_000),
        vec![8_000, 10_000, 12_000, 14_000]
    );
}

/// #242: the grid ratchets a step through the engine, and the text follows;
/// a rest or a flam can't repeat, and a step made a rest loses its ratchet.
#[test]
fn set_ratchet_edits_the_song_and_its_text() {
    let mut e = kit(0);
    assert_eq!(load_text(&mut e, FOUR), Ok(()));
    assert!(e.set_ratchet(0, 0, 4, 3));
    assert!(
        e.song_text().contains("  bd x...x3...x...x...\n"),
        "{}",
        e.song_text()
    );
    assert!(!e.set_ratchet(0, 0, 1, 2), "a rest can't repeat");
    assert!(!e.set_ratchet(0, 0, 4, 5), "at most 4");
    assert!(e.set_step(0, 0, 4, 0));
    assert!(
        e.song_text().contains("  bd x.......x...x...\n"),
        "{}",
        e.song_text()
    );
    assert!(e.song().clips[0].lanes[0].ratchets.is_empty());
}

/// #353: at a fast tempo on a fine grid the graces shrink to fit: every
/// grace still falls after the hit before it and before its own.
#[test]
fn graces_fit_between_close_hits() {
    let lane = "d".repeat(48);
    let starts = lane_starts(240, 48, &lane, 48_000);
    // 48 drags a bar at 240 BPM: a hit every 1000 samples.
    let hits: Vec<u64> = (0..48).map(|n| n * 1000).collect();
    for (i, h) in hits.iter().enumerate().skip(1) {
        let graces: Vec<u64> = starts
            .iter()
            .copied()
            .filter(|s| *s > hits[i - 1] && s < h)
            .collect();
        assert_eq!(
            graces.len(),
            2,
            "two graces before the hit at {h}: {starts:?}"
        );
    }
    assert!(starts.windows(2).all(|w| w[0] <= w[1]), "in order");
}

/// #353: a grace stroke is softer than the hit it leads into: on the
/// second bar, the 20 ms before the flam's hit are quieter than the hit.
#[test]
fn a_grace_is_softer_than_its_hit() {
    let mut e = kit(0);
    e.set_param(0, Param::MasterGain, 1.0);
    let text = "tempo 120\ntrack kit drums\nclip a = kit /16\n  sn f...............\n";
    assert_eq!(load_text(&mut e, text), Ok(()));
    e.song_play();
    let mut out = Vec::new();
    for _ in 0..(100_000 / BLOCK) {
        e.render(BLOCK);
        out.extend_from_slice(&e.output()[..BLOCK]);
    }
    let peak = |x: &[f32]| x.iter().fold(0.0_f32, |m, s| m.max(s.abs()));
    let (grace, hit) = (peak(&out[95_040..96_000]), peak(&out[96_000..97_000]));
    assert!(grace > 0.0 && grace < 0.8 * hit, "grace {grace}, hit {hit}");
}

/// Two drum tracks, `a` and `b`, both on kit synth 0, each a hit every beat.
fn two_tracks(flags: &str) -> Engine {
    let mut e = kit(0);
    let text = format!(
        "tempo 120\ntrack a drums{flags}\ntrack b drums\nclip fa = a /16\n  bd x...x...x...x...\nclip fb = b /16\n  sn ..x...x...x...x.\n"
    );
    assert_eq!(load_text(&mut e, &text), Ok(()));
    e.song_route(0, Some(0));
    e.song_route(1, Some(0));
    e
}

/// #355: a muted track's clips are silent, while its synth still plays a
/// live key, and the other track on the same synth plays on.
#[test]
fn a_muted_track_is_silent_and_its_synth_plays_on() {
    let mut e = two_tracks(" mute");
    e.song_play();
    // Only track b's four snares sound.
    assert_eq!(hit_steps(&mut e, 16), vec![2, 6, 10, 14]);
    let before = e.note_count;
    e.note_on(0, 36, 1.0);
    assert_eq!(e.note_count, before + 1, "the synth takes a live key");
}

/// #355: muting a track mid-note lets its notes go; the text says so.
#[test]
fn muting_a_track_lets_its_notes_go_and_writes_the_text() {
    let mut e = Engine::new(48_000.0);
    let text = "tempo 120\ntrack lead synth\nclip l = lead\n  c3:1\n";
    assert_eq!(load_text(&mut e, text), Ok(()));
    e.song_play();
    e.render(BLOCK);
    assert!(gated(&e, Owner::Track(0)), "the long note sounds");
    assert!(e.set_track_flags(0, true, false));
    assert!(!gated(&e, Owner::Track(0)), "muted, it lets go");
    assert!(e.song_text().contains("track lead synth ") && e.song_text().contains(" mute\n"));
    assert!(!e.set_track_flags(9, true, false), "no such track");
}

/// ADR-0027: a hand on a knob is folded into the track's own setting, which
/// is updated in place, and the printed song loads back to the same sound.
#[test]
fn a_hand_folds_into_the_tracks_setting() {
    let mut e = Engine::new(48_000.0);
    assert_eq!(
        load_text(&mut e, "track lead synth Minimoog MiniBass\n"),
        Ok(())
    );
    let s = e.song_routed(0).expect("routed");
    assert!(!e.fold(), "nothing to fold");
    e.edit_param(s, Param::Cutoff, 1_234.0);
    assert!(e.fold(), "the text changed");
    e.edit_param(s, Param::Resonance, 0.4);
    assert!(e.fold());
    assert_eq!(e.song().settings.len(), 1, "one setting, updated in place");
    let text = e.song_text().to_string();
    assert!(text.contains("setting lead = Minimoog MiniBass:"), "{text}");
    let mut f = Engine::new(48_000.0);
    assert_eq!(load_text(&mut f, &text), Ok(()));
    let t = f.song_routed(0).expect("routed");
    assert_eq!(
        f.param_value(t, Param::Cutoff),
        e.param_value(s, Param::Cutoff)
    );
    assert_eq!(
        f.param_value(t, Param::Resonance),
        e.param_value(s, Param::Resonance)
    );
}

/// #228: the arpeggiator folds into the track's setting like a knob, loads
/// back on, and a setting without it leaves it off; the song holds it all.
#[test]
fn the_arpeggiator_folds_into_the_tracks_setting() {
    let mut e = Engine::new(48_000.0);
    assert_eq!(
        load_text(&mut e, "track lead synth Minimoog MiniBass\n"),
        Ok(())
    );
    let s = e.song_routed(0).expect("routed");
    e.edit_param(s, Param::ArpOn, 1.0);
    e.edit_param(s, Param::ArpMode, 2.0);
    assert!(e.fold(), "the text changed");
    assert_eq!(e.live_only(s), 0, "the song holds the arp");
    let text = e.song_text().to_string();
    assert!(text.contains("ArpOn"), "{text}");
    let mut f = Engine::new(48_000.0);
    assert_eq!(load_text(&mut f, &text), Ok(()));
    let t = f.song_routed(0).expect("routed");
    assert_eq!(f.param_value(t, Param::ArpOn), 1.0);
    assert_eq!(f.param_value(t, Param::ArpMode), 2.0);
    assert_eq!(
        load_text(
            &mut f,
            "setting lead = Minimoog MiniBass: Cutoff 900\ntrack lead synth lead\n"
        ),
        Ok(())
    );
    assert_eq!(
        f.param_value(t, Param::ArpOn),
        0.0,
        "no arp in the setting, none playing"
    );
}

/// ADR-0027: a fader is folded into the track's strip line, a preset picked
/// on the synth becomes the track's preset, and what the engine sets itself
/// (`set_param`, as automation does) is not folded.
#[test]
fn faders_and_presets_fold_and_the_engine_does_not() {
    let mut e = Engine::new(48_000.0);
    assert_eq!(
        load_text(&mut e, "track lead synth Minimoog MiniBass\n"),
        Ok(())
    );
    let s = e.song_routed(0).expect("routed");
    e.set_param(s, Param::Level, 0.2);
    assert!(!e.fold(), "the engine's own write is not a hand");
    e.edit_param(s, Param::Level, 0.4);
    assert!(e.fold());
    assert!(
        e.song_text().contains("strip lead: Level 0.4"),
        "{}",
        e.song_text()
    );
    e.edit_preset(s, crate::mono::preset::Preset::MiniLead);
    assert!(e.fold());
    assert!(
        e.song_text().contains("track lead synth Minimoog MiniLead"),
        "{}",
        e.song_text()
    );
}

/// ADR-0027: a value a modulation drives keeps what the text says when the
/// rest of the sound is folded, so a moving value never freezes into a number.
#[test]
fn a_driven_value_is_not_folded() {
    let mut e = Engine::new(48_000.0);
    let text = "tempo 120\ntrack lead synth Minimoog MiniBass\nmod lead.cutoff = lfo(1).range(300, 2000)\n";
    assert_eq!(load_text(&mut e, text), Ok(()));
    e.song_play();
    left_of(&mut e, 0.3);
    let s = e.song_routed(0).expect("routed");
    e.edit_param(s, Param::Resonance, 0.5);
    assert!(e.fold());
    let setting = e.song().settings.first().expect("a setting");
    assert!(setting.sets.iter().any(|(p, _)| *p == Param::Resonance));
    assert!(
        setting.sets.iter().all(|(p, _)| *p != Param::Cutoff),
        "the modulated cutoff stays out: {:?}",
        setting.sets
    );
}

/// ADR-0027: a mixer line taken out of the text puts its values back to
/// their defaults, so the text is the mix.
#[test]
fn a_mixer_line_taken_out_resets_its_values() {
    let mut e = Engine::new(48_000.0);
    let fresh = Engine::new(48_000.0);
    let text = "track bass synth\nstrip bass: Level 0.3\nmaster: MasterGain 0.6\n";
    assert_eq!(load_text(&mut e, text), Ok(()));
    let s = e.song_routed(0).expect("routed");
    assert_eq!(load_text(&mut e, "track bass synth\n"), Ok(()));
    assert_eq!(
        e.param_value(s, Param::Level),
        fresh.param_value(s, Param::Level)
    );
    assert_eq!(
        e.param_value(0, Param::MasterGain),
        fresh.param_value(0, Param::MasterGain)
    );
}

/// ADR-0027: every synth on screen is a track. Adding one names it after the
/// synth and keeps its sound; removing it takes the track out when it has
/// no music, the later tracks keeping their synths, and mutes it otherwise.
#[test]
fn a_synth_on_screen_is_a_track() {
    let mut e = Engine::new(48_000.0);
    assert_eq!(
        load_text(&mut e, "track kit drums\nclip beat = kit /16\n  bd x...\n"),
        Ok(())
    );
    let kit = e.song_routed(0).expect("the kit");
    e.edit_param(3, Param::Cutoff, 700.0);
    assert_eq!(
        e.track_add(3, crate::mono::preset::Preset::MiniBass),
        Some(1)
    );
    assert_eq!(e.track_add(5, crate::mono::preset::Preset::Bass), Some(2));
    assert!(e.fold());
    let text = e.song_text().to_string();
    assert!(text.contains("track synth_4 synth"), "{text}");
    assert!(
        text.contains("Cutoff 700"),
        "the synth's sound is folded in: {text}"
    );
    // Without music it goes; the next track keeps its synth.
    assert_eq!(e.track_remove(3), 1);
    assert_eq!(e.song().tracks.len(), 2);
    assert_eq!(e.song_routed(1), Some(5));
    // With music it is muted, its music kept.
    assert_eq!(e.track_remove(kit), 0);
    assert_eq!(e.song_routed(0), None);
    assert_eq!(e.song().clips.len(), 1);
    assert_eq!(e.track_remove(9), -1, "no track");
}

/// #361: what of a synth's sound the song can't hold yet is reported, and a
/// synth the song holds entirely reports nothing.
#[test]
fn what_the_song_cannot_hold_is_reported() {
    let mut e = Engine::new(48_000.0);
    assert_eq!(
        load_text(&mut e, "track lead synth Minimoog MiniBass\n"),
        Ok(())
    );
    let s = e.song_routed(0).expect("routed");
    e.edit_param(s, Param::Cutoff, 900.0);
    assert_eq!(e.live_only(s), 0, "a knob is in the song");
}

/// #375: a kit and a bass on their own synths, in a two-bar arrangement
/// whose automation closes the bass's filter.
const CUE: &str = "tempo 120\ntrack kit drums Tr909 Kit909\ntrack bass synth Sh101 Sh101Bass\n\
clip beat = kit /16\n  bd x...x...x...x...\nclip low = bass\n  \"a1 a1 a1 a1\"\n\
auto shut = bass.Cutoff 100 /1\nscene a 2: beat low shut\narrange a\n";

/// The peak of each track's strip over `blocks` blocks.
fn track_peaks(e: &mut Engine, blocks: usize) -> [f32; 2] {
    e.clear_meters();
    for _ in 0..blocks {
        e.render(BLOCK);
    }
    let m = *e.meters();
    [0, 1].map(|t| {
        e.song_routed(t)
            .and_then(|s| m.get(s).copied())
            .unwrap_or(0.0)
    })
}

/// #375: a cued clip plays alone, looping past the end of the
/// arrangement, without its lanes; stop ends it and the song plays as before.
#[test]
fn a_cued_clip_plays_alone() {
    let mut e = Engine::new(48_000.0);
    assert_eq!(load_text(&mut e, CUE), Ok(()));
    let bass = e.song_routed(1).expect("routed");
    let open = e.param_value(bass, Param::Cutoff);
    e.song_cue(Some(1));
    assert_eq!(e.song_cued(), Some(1));
    // Three bars at 120 BPM: past the arrangement's two.
    let [kit, low] = track_peaks(&mut e, 3 * 96_000 / BLOCK);
    assert_eq!(kit, 0.0, "the kit is silent");
    assert!(low > 0.01, "the bass plays: {low}");
    assert!(e.clock().playing(), "it loops past the arrangement's end");
    assert_eq!(
        e.param_value(bass, Param::Cutoff),
        open,
        "no automation lane"
    );

    e.song_cue(Some(0));
    // The bass's last note releases over 0.15 s; after it, the beat alone.
    track_peaks(&mut e, 14_400 / BLOCK);
    let [kit, low] = track_peaks(&mut e, 96_000 / BLOCK);
    assert!(kit > 0.01 && low < 1.0e-4, "the beat alone: {kit} {low}");

    e.song_stop();
    assert_eq!(e.song_cued(), None, "stop ends the cue");
    e.song_play();
    let [kit, low] = track_peaks(&mut e, 96_000 / BLOCK);
    assert!(kit > 0.01 && low > 0.01, "the song again: {kit} {low}");
}

/// #375: the cue follows its clip by name through a new song text, and
/// stops when the clip is gone; a clip the song lacks cues nothing.
#[test]
fn a_cue_follows_its_clip_through_an_edit() {
    let mut e = Engine::new(48_000.0);
    assert_eq!(load_text(&mut e, CUE), Ok(()));
    e.song_cue(Some(1));
    track_peaks(&mut e, 10);
    // A clip before it moves it to index 2; the new text takes over at the bar.
    let edited = CUE.replace(
        "clip beat",
        "clip hat = kit /16\n  ch x.x.x.x.x.x.x.x.\nclip beat",
    );
    assert_eq!(load_text(&mut e, &edited), Ok(()));
    let [kit, low] = track_peaks(&mut e, 2 * 96_000 / BLOCK);
    assert_eq!(e.song_cued(), Some(2), "found again by its name");
    assert!(kit == 0.0 && low > 0.01, "still alone: {kit} {low}");

    let gone = edited
        .replace("clip low = bass\n  \"a1 a1 a1 a1\"\n", "")
        .replace(" low shut", " shut");
    assert_eq!(load_text(&mut e, &gone), Ok(()));
    track_peaks(&mut e, 2 * 96_000 / BLOCK);
    assert_eq!(e.song_cued(), None, "gone with its clip");
    assert!(!e.clock().playing(), "and the song stopped");

    e.song_cue(Some(99));
    assert_eq!(e.song_cued(), None);
    assert!(!e.clock().playing());
}

// ADR-0029: a deck's fed block joins the engine's output after its master;
// unfed, the deck is silent and deck A plays alone.
#[test]
fn a_fed_deck_joins_the_output() {
    let mut e = Engine::new(48_000.0);
    e.render(128);
    assert_eq!(peak(&e), 0.0, "silent without notes");
    let input = e.deck().input_mut(2).expect("deck C has an input");
    input[..BLOCK].fill(0.25);
    input[BLOCK..].fill(-0.25);
    e.deck().fed(2);
    e.render(128);
    let (l, r) = e.output().split_at(BLOCK);
    assert!(l.iter().all(|x| (*x - 0.25).abs() < 1e-6), "left");
    assert!(r.iter().all(|x| (*x + 0.25).abs() < 1e-6), "right");
    e.render(128);
    assert_eq!(peak(&e), 0.0, "not fed again: silent again");
}

// ADR-0029: a deck cued to the master's next bar starts on that sample, even
// in the middle of a block, and keeps its steps on the master's.
#[test]
fn a_cued_deck_starts_on_the_masters_bar() {
    let mut master = Engine::new(48_000.0);
    let mut deck = Engine::new(48_000.0);
    // At 130 BPM a bar is not a whole number of blocks.
    master.set_tempo(130.0);
    deck.set_tempo(130.0);
    master.song_play();
    for _ in 0..300 {
        master.render(BLOCK);
    }
    assert_eq!(
        deck.cue_frames(16, 0),
        None,
        "a stopped song has no bar to cue to"
    );
    let f = master.cue_frames(16, 0).expect("the master plays");
    assert!(
        f > 0 && f % BLOCK as u64 != 0,
        "the bar falls inside a block: {f}"
    );
    let bar = master.clock().position() + f;
    deck.song_play_in(f as usize);
    for _ in 0..1000 {
        master.render(BLOCK);
        deck.render(BLOCK);
    }
    assert!(deck.clock().playing());
    assert_eq!(
        deck.clock().position(),
        master.clock().position() - bar,
        "started on the bar's sample"
    );
    let (m, d) = (
        master.clock().step().expect("stepped"),
        deck.clock().step().expect("stepped"),
    );
    assert_eq!(
        (m - d) % 16,
        0,
        "on the same step of the bar: master {m}, deck {d}"
    );
}

#[test]
fn stop_cancels_a_cued_start() {
    let mut e = Engine::new(48_000.0);
    e.song_play_in(500);
    e.song_stop();
    for _ in 0..10 {
        e.render(BLOCK);
    }
    assert!(!e.clock().playing());
}

// #450: a deck started mid-bar, as far into its first bar as the master is
// into its own, is on the master's bar from its first sample.
#[test]
fn a_deck_started_mid_bar_is_in_phase_at_once() {
    let mut master = Engine::new(48_000.0);
    let mut deck = Engine::new(48_000.0);
    master.set_tempo(130.0);
    deck.set_tempo(130.0);
    assert_eq!(master.cue_into(0), None, "a stopped song has no bar");
    master.song_play();
    for _ in 0..300 {
        master.render(BLOCK);
    }
    let into = master.cue_into(700).expect("the master plays");
    assert!(into > 0, "mid-bar: {into}");
    deck.song_play_in_bar(700, into);
    for _ in 0..6 {
        master.render(BLOCK);
        deck.render(BLOCK);
    }
    let off = (master.clock().step_position() - deck.clock().step_position()).rem_euclid(16.0);
    assert!(
        off.min(16.0 - off) < 1e-3,
        "in phase from the start: {off} steps off"
    );
    assert_eq!(deck.clock().position(), 6 * BLOCK as u64 - 700 + into);
    // The bar-line lock then finds nothing to pull.
    let f = master.cue_frames(16, 0).expect("the master plays") as usize;
    deck.sync_bar_in(f);
    for _ in 0..2000 {
        master.render(BLOCK);
        deck.render(BLOCK);
    }
    assert!(
        deck.sync_error().abs() <= 2,
        "on the bar already: {}",
        deck.sync_error()
    );
}

// ADR-0029: sync lock pulls a deck that is off the master's bar back onto it
// at the master's next bar line, and leaves one that is on it alone.

/// #10: a MIDI key plays the target synth; its release reaches that synth
/// after the target has moved on.
#[test]
fn midi_keys_play_the_target_and_release_where_they_started() {
    let mut e = Engine::new(48_000.0);
    e.set_midi_target(1);
    e.midi_in(0x90, 60, 100);
    e.render(BLOCK);
    assert!(gated(&e, Owner::Live(1)), "synth 1 plays");
    assert!(!gated(&e, Owner::Live(0)), "synth 0 does not");
    e.set_midi_target(0);
    // The MPK releases with a real note-off; velocity 0 does the same.
    e.midi_in(0x80, 60, 0);
    e.render(BLOCK);
    assert!(!gated(&e, Owner::Live(1)), "released on synth 1");
    e.midi_in(0x90, 62, 90);
    e.midi_in(0x90, 62, 0);
    e.render(BLOCK);
    assert!(!gated(&e, Owner::Live(0)), "velocity 0 releases");
    // A target past the synths is ignored.
    e.set_midi_target(SYNTHS);
    e.midi_in(0x90, 64, 90);
    e.render(BLOCK);
    assert!(gated(&e, Owner::Live(0)), "still synth 0");
}

/// #10: the pitch wheel bends by `BendRange` semitones at full travel, and
/// the mod wheel is `ModWheel`.
#[test]
fn midi_wheels_bend_the_pitch_and_move_the_mod_wheel() {
    let hz = |bend: (u8, u8), range: f32| {
        let mut e = Engine::new(48_000.0);
        e.set_param(0, Param::MasterGain, 1.0);
        e.set_param(0, Param::Model, Model::Minimoog as u32 as f32);
        e.set_param(0, Param::Analog, 0.0);
        e.set_param(0, Param::Cutoff, 400.0);
        e.set_param(0, Param::BendRange, range);
        e.midi_in(0xE0, bend.0, bend.1);
        e.midi_in(0x90, 57, 100);
        pitch_of(&left_of(&mut e, 0.25)[2400..])
    };
    let cents = |h: f64| 1200.0 * (h / 220.0).log2();
    assert!(cents(hz((0x00, 0x40), 2.0)).abs() < 1.0, "at rest");
    assert!((cents(hz((0x7F, 0x7F), 2.0)) - 200.0).abs() < 1.0, "up two");
    assert!(
        (cents(hz((0x00, 0x00), 12.0)) + 1200.0).abs() < 1.0,
        "down an octave"
    );

    let mut e = Engine::new(48_000.0);
    e.midi_in(0xB0, 1, 127);
    assert_eq!(e.param_value(0, Param::ModWheel), 1.0);
    // Clock is not read yet.
    let wheel = e.param_value(0, Param::ModWheel);
    e.midi_in(0xF8, 0, 0);
    assert_eq!(e.param_value(0, Param::ModWheel), wheel);
}

/// #437: the pitch wheel bends every pitched voice, not only the mono ones.
#[test]
fn the_pitch_wheel_bends_every_pitched_model() {
    for model in [Model::D50, Model::Dx7, Model::Modular] {
        let hz = |bend: (u8, u8)| {
            let mut e = Engine::new(48_000.0);
            e.set_param(0, Param::MasterGain, 1.0);
            e.set_param(0, Param::Model, model as u32 as f32);
            if model == Model::Modular {
                assert_eq!(e.set_code(0, &synthdef("SinOsc.ar(freq, 0, 0.5)")), Ok(()));
            }
            e.set_param(0, Param::Analog, 0.0);
            e.set_param(0, Param::Cutoff, 400.0);
            e.midi_in(0xE0, bend.0, bend.1);
            e.midi_in(0x90, 57, 100);
            pitch_of(&left_of(&mut e, 0.25)[2400..])
        };
        let cents = 1200.0 * (hz((0x7F, 0x7F)) / hz((0x00, 0x40))).log2();
        assert!((cents - 200.0).abs() < 1.0, "{model:?} bends {cents} cents");
    }
}

/// #439: a Modular voice reads the mod wheel as `modwheel`, 0..1.
#[test]
fn a_modular_voice_reads_the_mod_wheel() {
    let loud = |wheel: u8| {
        let mut e = Engine::new(48_000.0);
        e.set_param(0, Param::MasterGain, 1.0);
        e.set_param(0, Param::Model, Model::Modular as u32 as f32);
        let code = "SynthDef(\\w, { |freq = 440, gate = 1| SinOsc.ar(freq, 0, 0.5 * \\modwheel.kr(0)) }).add;";
        assert_eq!(e.set_code(0, code), Ok(()));
        e.midi_in(0xB0, 1, wheel);
        e.midi_in(0x90, 57, 100);
        let x = left_of(&mut e, 0.1);
        x.iter().fold(0.0_f32, |m, v| m.max(v.abs()))
    };
    assert!(loud(0) < 1.0e-6, "wheel down, silent: {}", loud(0));
    assert!(loud(127) > 0.05, "wheel up, heard: {}", loud(127));
}

/// #422: the MPK's knobs (CC 70–77) turn eight parameters of the target,
/// knob 5 its cutoff; a knob away from the value takes it only once it gets
/// there, and the view is told.
#[test]
fn midi_knobs_take_over_softly_and_turn_the_target() {
    let mut e = Engine::new(48_000.0);
    e.preset(1, Preset::MiniBass);
    e.set_midi_target(1);
    e.set_param(1, Param::Cutoff, 632.46);
    e.take_touched();
    // Far below the cutoff (the middle of its knob): nothing jumps.
    e.midi_in(0xB0, 74, 10);
    assert!((e.param_value(1, Param::Cutoff) - 632.46).abs() < 0.01);
    assert_eq!(e.take_touched(), 0);
    // Turned up through it, the knob takes over and the cutoff follows.
    for v in 11..=127 {
        e.midi_in(0xB0, 74, v);
    }
    assert!((e.param_value(1, Param::Cutoff) - 20_000.0).abs() < 0.5);
    assert_eq!(e.take_touched(), 1 << 1, "the view fetches synth 1");
    e.midi_in(0xB0, 74, 0);
    assert!(
        (e.param_value(1, Param::Cutoff) - 20.0).abs() < 0.01,
        "held, it follows"
    );
    // Knob 2 is resonance; another synth selected starts the knobs afresh.
    e.set_param(1, Param::Resonance, 0.5);
    e.midi_in(0xB0, 71, 64);
    assert!((e.param_value(1, Param::Resonance) - 64.0 / 127.0).abs() < 1.0e-6);
    e.set_midi_target(2);
    e.set_midi_target(1);
    e.midi_in(0xB0, 71, 127);
    assert!((e.param_value(1, Param::Resonance) - 64.0 / 127.0).abs() < 1.0e-6);
}

/// #422: on a Modular synth the knobs are its code's, in their ranges.
#[test]
fn midi_knobs_turn_a_modular_synths_own_knobs() {
    let mut e = Engine::new(48_000.0);
    e.set_param(0, Param::Model, Model::Modular as u32 as f32);
    assert_eq!(e.set_code(0, &synthdef("SinOsc.ar(freq, 0, 0.5)")), Ok(()));
    let k = e
        .patch(0)
        .and_then(|p| p.knobs.first())
        .cloned()
        .expect("a knob");
    let ctl = Param::ctl_param(k.ctl).expect("a Ctl");
    for v in (0..=127).chain((0..=127).rev()) {
        e.midi_in(0xB0, 70, v);
    }
    assert!((e.param_value(0, ctl) - k.lo).abs() < 1.0e-3 * (k.hi - k.lo).abs().max(1.0));
    e.midi_in(0xB0, 70, 127);
    assert!((e.param_value(0, ctl) - k.hi).abs() < 1.0e-3 * (k.hi - k.lo).abs().max(1.0));

    // #433: a switch snaps: its knob flips it at half-turn.
    let code = "SynthDef(\\t, { |freq = 440, gate = 1, dir = 0| Select.ar(dir, [Saw.ar(freq), SinOsc.ar(freq)]) }).add;";
    assert_eq!(e.set_code(0, code), Ok(()));
    let dir = Param::ctl_param(0).expect("dir is the first knob");
    for (v, want) in [(0, 0.0), (60, 0.0), (66, 1.0), (127, 1.0), (63, 0.0)] {
        e.midi_in(0xB0, 70, v);
        assert_eq!(e.param_value(0, dir), want, "knob at {v}");
    }
}

/// #422: the pads (channel 10) hit the song's kit while the keys play the
/// selected synth; a pad and a key on the same note are kept apart.
#[test]
fn midi_pads_play_the_kit_and_keys_the_target() {
    let mut e = Engine::new(48_000.0);
    e.preset(1, Preset::MiniBass);
    e.set_midi_target(1);
    // No kit yet: the pads play the target.
    e.midi_in(0x99, 36, 110);
    e.render(BLOCK);
    assert!(gated(&e, Owner::Live(1)));
    e.midi_in(0x89, 36, 0);
    e.preset(3, Preset::Kit909);
    assert!(e.track_add(3, Preset::Kit909).is_some());
    e.midi_in(0x99, 36, 110);
    e.midi_in(0x90, 36, 100);
    e.render(BLOCK);
    assert!(e.pools[3].active() > 0, "the pad hits the kit");
    assert!(gated(&e, Owner::Live(1)), "the key plays the target");
    e.midi_in(0x80, 36, 0);
    e.render(BLOCK);
    assert!(
        !gated(&e, Owner::Live(1)),
        "the key's release reaches the target"
    );
}

/// #422: Play and Stop drive the song; « and » move it a bar.
#[test]
fn midi_transport_plays_stops_and_seeks_the_song() {
    let mut e = Engine::new(48_000.0);
    let next = |e: &Engine| e.clock().step().map_or(0, |s| s + 1);
    e.midi_in(0xB0, 116, 127);
    assert_eq!(next(&e), 16, "on a bar");
    e.midi_in(0xB0, 116, 127);
    assert_eq!(next(&e), 32);
    e.midi_in(0xB0, 115, 127);
    assert_eq!(next(&e), 16, "back a bar");
    e.midi_in(0xB0, 115, 127);
    e.midi_in(0xB0, 115, 127);
    assert_eq!(next(&e), 0, "not before the first");
    // A release (0) does nothing; Play plays, Stop stops.
    e.midi_in(0xB0, 118, 0);
    assert!(!e.clock().playing());
    e.midi_in(0xB0, 118, 127);
    e.render(BLOCK);
    assert!(e.clock().playing());
    e.midi_in(0xB0, 117, 127);
    assert!(!e.clock().playing());
}

/// The words of the song's text the engine reports lit now (#205).
fn lit_words(e: &mut Engine) -> Vec<String> {
    let n = e.lit_count();
    let units: Vec<u16> = e.song_text().encode_utf16().collect();
    e.lit_spans()
        .chunks(2)
        .take(n)
        .map(|p| {
            String::from_utf16_lossy(
                units
                    .get(p[0] as usize..(p[0] + p[1]) as usize)
                    .unwrap_or(&[]),
            )
        })
        .collect()
}

/// #205: while the song plays, the steps and notes sounding are lit in its
/// text, each for as long as it sounds; nothing while stopped, or while a new
/// song waits for its bar.
#[test]
fn the_words_that_play_are_lit() {
    let mut e = kit(0);
    let text = "tempo 120\ntrack kit drums\ntrack lead synth\nclip a = kit /16\n  bd x3..X...\nclip m = lead\n  \"c4@2 ~ e4\"\n";
    assert_eq!(load_text(&mut e, text), Ok(()));
    assert!(lit_words(&mut e).is_empty(), "stopped");
    e.song_play();
    run(&mut e, 2);
    let mut now = lit_words(&mut e);
    now.sort();
    assert_eq!(now, ["c4", "x3"]);
    // The third sixteenth (12 000 samples): the kick's step is over, c4 sounds.
    run(&mut e, 12_000 / BLOCK - 2);
    assert_eq!(lit_words(&mut e), ["c4"]);
    // The second quarter: X on step 4 (18 000) has gone, c4@2 holds half the bar.
    run(&mut e, 34_000 / BLOCK - 12_000 / BLOCK);
    assert_eq!(lit_words(&mut e), ["c4"]);
    // The third quarter is a rest: nothing lit.
    run(&mut e, 56_000 / BLOCK - 34_000 / BLOCK);
    assert!(lit_words(&mut e).is_empty(), "{:?}", lit_words(&mut e));
    // A song loaded while playing waits for the bar: nothing lit until then.
    assert_eq!(load_text(&mut e, text), Ok(()));
    run(&mut e, 2);
    assert!(lit_words(&mut e).is_empty());
    e.song_stop();
    assert!(lit_words(&mut e).is_empty());
}

/// #675: a parameter method's and a `mod` line's number in force lights in
/// the text as typed, bar by bar and through the bar, only while its clip
/// plays.
#[test]
fn the_numbers_in_force_are_lit() {
    let mut e = kit(0);
    let text = "tempo 120\ntrack lead synth Juno106\nclip m = lead .cutoff( \"<300 800 [1200  2000]>\" )\n  \"c4\"\nmod lead.resonance =  \"0.1 .5\".slow(2)\n";
    assert_eq!(load_text(&mut e, text), Ok(()));
    e.song_play();
    let mut done = 0;
    let mut at = |e: &mut Engine, bars: f64| {
        let to = (bars * 96_000.0) as usize / BLOCK;
        run(e, to - done);
        done = to;
        let mut lit: Vec<String> = lit_words(e).into_iter().filter(|w| w != "c4").collect();
        lit.sort();
        lit
    };
    assert_eq!(at(&mut e, 0.25), ["0.1", "300"]);
    assert_eq!(at(&mut e, 1.25), [".5", "800"]);
    assert_eq!(at(&mut e, 1.75), [".5", "800"]);
    assert_eq!(at(&mut e, 2.25), ["0.1", "1200"]);
    assert_eq!(at(&mut e, 2.75), ["0.1", "2000"]);
    // A clip outside the scene that plays lights none of its numbers.
    let mut e = kit(0);
    let text = "tempo 120\ntrack lead synth Juno106\nclip m = lead .cutoff(\"<300 800>\")\n  \"c4\"\nclip n = lead\n  \"e4\"\nscene a 1: m\nscene b 1: n\narrange a b\n";
    assert_eq!(load_text(&mut e, text), Ok(()));
    e.song_play();
    run(&mut e, 24_000 / BLOCK);
    assert!(lit_words(&mut e).contains(&"300".to_string()));
    run(&mut e, 120_000 / BLOCK - 24_000 / BLOCK);
    assert_eq!(lit_words(&mut e), ["e4"]);
}

/// #677: `.adsr("[.1 0]:.2:[1 0]")` plays as its three methods written out,
/// and its numbers in force light in the `adsr` string.
#[test]
fn adsr_plays_as_its_parts_and_lights_them() {
    let render = |methods: &str| {
        let text = format!(
            "tempo 97\ntrack pad synth Juno106\nclip r = pad {methods}\n  \"c2 [d#3,g3]\"\n"
        );
        let mut e = Engine::new(48_000.0);
        e.set_param(0, Param::MasterGain, 1.0);
        assert_eq!(load_text(&mut e, &text), Ok(()));
        e.song_play();
        render_out(&mut e, 2 * 96_000 / BLOCK)
    };
    let one = render(".adsr(\"[.1 0]:.2:[1 0]\")");
    assert!(one.iter().all(|s| s.is_finite()) && one.iter().any(|s| *s != 0.0));
    assert_eq!(
        one,
        render(".attack(\"0.1 0\") .decay(0.2) .sustain(\"1 0\")")
    );
    let mut e = kit(0);
    let text =
        "tempo 120\ntrack pad synth Juno106\nclip r = pad .adsr(\"[.1 0]:.2:<1 .5>\")\n  \"c2\"\n";
    assert_eq!(load_text(&mut e, text), Ok(()));
    e.song_play();
    let mut done = 0;
    let mut at = |e: &mut Engine, bars: f64| {
        let to = (bars * 96_000.0) as usize / BLOCK;
        run(e, to - done);
        done = to;
        let mut lit: Vec<String> = lit_words(e).into_iter().filter(|w| w != "c2").collect();
        lit.sort();
        lit
    };
    assert_eq!(at(&mut e, 0.25), [".1", ".2", "1"]);
    assert_eq!(at(&mut e, 0.75), [".2", "0", "1"]);
    assert_eq!(at(&mut e, 1.25), [".1", ".2", ".5"]);
}

/// #676: a pattern method's value for each bar, and each part of a split
/// bar, lights while its clip plays; one inside `every` lights nothing.
#[test]
fn a_pattern_methods_value_in_force_is_lit() {
    let mut e = kit(0);
    let text = "tempo 120\ntrack lead synth Juno106\nclip m = lead .fast(\"<1 2>\") .add( \"<0 <1 -1> [3 5]>\" )\n  \"c4\"\nclip n = lead .every(2, add(\"<0 12>\"))\n  \"e4\"\n";
    assert_eq!(load_text(&mut e, text), Ok(()));
    e.song_play();
    let mut done = 0;
    let mut at = |e: &mut Engine, bars: f64| {
        let to = (bars * 96_000.0) as usize / BLOCK;
        run(e, to - done);
        done = to;
        let mut lit: Vec<String> = lit_words(e)
            .into_iter()
            .filter(|w| !matches!(w.as_str(), "c4" | "e4"))
            .collect();
        lit.sort();
        lit
    };
    // `fast` takes turns 1, 2; `add` 0, 1, 3|5, 0, -1, 3|5, a bar each. An
    // `add` before the `fast` would not light: `fast` moves its bars.
    assert_eq!(at(&mut e, 0.25), ["0", "1"]);
    assert_eq!(at(&mut e, 1.25), ["1", "2"]);
    assert_eq!(at(&mut e, 2.25), ["1", "3"]);
    assert_eq!(at(&mut e, 2.75), ["1", "5"]);
    assert_eq!(at(&mut e, 4.25), ["-1", "1"]);
}

/// #675: a parameter method's numbers light only as its clip's notes do:
/// not on a muted track, nor while another clip is cued; an auto's value
/// only while its scene plays (#683).
#[test]
fn lit_values_follow_their_clip_and_lane() {
    let numbers = |e: &mut Engine| -> Vec<String> {
        lit_words(e)
            .into_iter()
            .filter(|w| w.parse::<f32>().is_ok())
            .collect()
    };
    // Muted.
    let mut e = kit(0);
    let text = "tempo 120\ntrack lead synth Juno106 mute\nclip m = lead .cutoff(\"<300 800>\")\n  \"c4\"\n";
    assert_eq!(load_text(&mut e, text), Ok(()));
    e.song_play();
    run(&mut e, 24_000 / BLOCK);
    assert!(numbers(&mut e).is_empty(), "{:?}", lit_words(&mut e));
    // Another clip cued.
    let mut e = kit(0);
    let text = "tempo 120\ntrack lead synth Juno106\ntrack pad synth Juno106\nclip m = lead .cutoff(\"<300 800>\")\n  \"c4\"\nclip n = pad\n  \"e4\"\n";
    assert_eq!(load_text(&mut e, text), Ok(()));
    e.song_cue(Some(1));
    run(&mut e, 24_000 / BLOCK);
    assert_eq!(lit_words(&mut e), ["e4"]);
    // An auto lights in its scene and not in the next.
    let mut e = kit(0);
    let text = "tempo 120\ntrack lead synth Juno106\nclip n = lead\n  \"e4\"\nauto x = lead.Resonance 0.1 0.5 /1\nscene a 1: n x\nscene b 1: n\narrange a b\n";
    assert_eq!(load_text(&mut e, text), Ok(()));
    e.song_play();
    run(&mut e, 24_000 / BLOCK);
    assert_eq!(numbers(&mut e), ["0.1"]);
    run(&mut e, 120_000 / BLOCK - 24_000 / BLOCK);
    assert!(numbers(&mut e).is_empty(), "{:?}", lit_words(&mut e));
}

/// #683: a `~` in an auto's sequence holds the lane's last value, never
/// writing a NaN; and the lane's values light again as it comes round.
#[test]
fn an_autos_rest_holds_and_its_lights_come_round() {
    let mut e = kit(0);
    let text = "tempo 120\ntrack lead synth Juno106 JunoPad\nclip m = lead\n  \"c4\"\nauto a = lead.Cutoff \"~ <500 900>\" /2\nauto b = lead.Resonance 0.2 0.4 /2\n";
    assert_eq!(load_text(&mut e, text), Ok(()));
    let s = e.song_routed(0).expect("routed");
    let before = e.param_value(s, Param::Cutoff);
    e.song_play();
    let mut done = 0;
    let mut at = |e: &mut Engine, bars: f64| {
        let to = (bars * 96_000.0) as usize / BLOCK;
        run(e, to - done);
        done = to;
        let cutoff = e.param_value(s, Param::Cutoff);
        let mut lit: Vec<String> = lit_words(e).into_iter().filter(|w| w != "c4").collect();
        lit.sort();
        (cutoff, lit)
    };
    assert_eq!(at(&mut e, 0.25), (before, vec!["0.2".to_string()]));
    assert_eq!(at(&mut e, 0.75), (500.0, vec!["0.2".into(), "500".into()]));
    assert_eq!(
        at(&mut e, 1.25),
        (500.0, vec!["0.4".to_string()]),
        "the ~ holds 500"
    );
    assert_eq!(at(&mut e, 1.75), (900.0, vec!["0.4".into(), "900".into()]));
    assert_eq!(
        at(&mut e, 2.25),
        (900.0, vec!["0.2".to_string()]),
        "round again"
    );
}

/// #676: a pattern method's values light only where its bars are the
/// clip's: not inside `off` or `sometimes`, not before a method other than
/// `add`, `sub`, `oct`, `scale` or `chord`, and not on a `live` clip.
#[test]
fn a_pattern_method_lights_only_where_its_bars_are_the_clips() {
    let mut e = kit(0);
    let text = "tempo 120\ntrack lead synth Juno106\nclip a = lead .off(0.25, add(\"<7 9>\"))\n  \"c4\"\nclip b = lead .sometimes(add(\"<5 6>\"))\n  \"d4\"\nclip c = lead .add(\"<3 4>\") .ply(2)\n  \"e4\"\nclip d = lead live .add(\"<8 11>\")\n  arp([c4,e4,g4],up,8)\n";
    assert_eq!(load_text(&mut e, text), Ok(()));
    e.song_play();
    for k in 1..4 {
        run(&mut e, 24_000 / BLOCK);
        let numbers: Vec<String> = lit_words(&mut e)
            .into_iter()
            .filter(|w| w.parse::<i32>().is_ok())
            .collect();
        assert!(numbers.is_empty(), "quarter {k}: {numbers:?}");
    }
}

/// #683: an auto's value in force lights, plain values each for its share
/// and a sequence's numbers through the bar, as typed.
#[test]
fn an_autos_value_in_force_is_lit() {
    let mut e = kit(0);
    let text = "tempo 120\ntrack lead synth Juno106\nclip m = lead\n  \"c4\"\nauto a = lead.Cutoff 300 0800 /2\nauto b = lead.Resonance  \"<0.1 [0.2 .3]>\" /2\n";
    assert_eq!(load_text(&mut e, text), Ok(()));
    e.song_play();
    let mut done = 0;
    let mut at = |e: &mut Engine, bars: f64| {
        let to = (bars * 96_000.0) as usize / BLOCK;
        run(e, to - done);
        done = to;
        let mut lit: Vec<String> = lit_words(e).into_iter().filter(|w| w != "c4").collect();
        lit.sort();
        lit
    };
    assert_eq!(at(&mut e, 0.5), ["0.1", "300"]);
    assert_eq!(at(&mut e, 1.25), ["0.2", "0800"]);
    assert_eq!(at(&mut e, 1.75), [".3", "0800"]);
}

/// #588: a song's text stays as typed, its own layout, spellings and blank
/// lines kept, and the words that play light up in it.
#[test]
fn a_typed_song_keeps_its_text_and_lights_its_words() {
    let mut e = kit(0);
    let text = "tempo 120\n\ntrack kit drums\ntrack lead synth\n\nclip a = kit /16\n\n    bd x3.. X...   # kick\nclip m = lead\n# a riff\n   \"eb4@2  ~ e4\"\n";
    assert_eq!(load_text(&mut e, text), Ok(()));
    assert_eq!(e.song_text(), text);
    e.song_play();
    run(&mut e, 2);
    let mut now = lit_words(&mut e);
    now.sort();
    assert_eq!(now, ["eb4", "x3"]);
    // The second quarter: X on step 4 (18 000), written after a space.
    run(&mut e, 19_000 / BLOCK - 2);
    let mut now = lit_words(&mut e);
    now.sort();
    assert_eq!(now, ["X", "eb4"]);
    e.song_stop();
}

/// #606, #607, #588: a voicing style and slash chords typed into a song stay
/// as typed, through an edit to another line too.
#[test]
fn a_voicing_and_slash_chords_stay_as_typed() {
    let mut e = kit(0);
    let text = "tempo 120\nscale c major\ntrack lead synth\n\nclip pad = lead   voicing(drop2, c5)\n  \"<ii7 V7/1 c:maj7/e   a:m7/g>\"\n";
    assert_eq!(load_text(&mut e, text), Ok(()));
    assert_eq!(e.song_text(), text);
    e.set_song_tempo(90.0);
    assert_eq!(e.song_text(), text.replace("tempo 120", "tempo 90"));
}

/// #608, #609, #610, #588: a prog's arguments typed in any order stay as typed.
#[test]
fn prog_arguments_stay_as_typed() {
    let mut e = kit(0);
    let text = "tempo 120\nscale c minor\ntrack lead synth\n\nclip pad = lead voicing\n  prog(4,7, jazz, \"4 2  2\",7th)\n";
    assert_eq!(load_text(&mut e, text), Ok(()));
    assert_eq!(e.song_text(), text);
    e.set_song_tempo(90.0);
    assert_eq!(e.song_text(), text.replace("tempo 120", "tempo 90"));
}

/// #620, #588: a signal of notes and its rib typed into a song stay as
/// typed, through an edit to another line too.
#[test]
fn a_signal_line_stays_as_typed() {
    let mut e = kit(0);
    let text = "tempo 120\ntrack bass synth\n\nclip b = bass .scale(c:minor)  .rib(46,1)\n  irand(10).sub(7) .seg(16)\n";
    assert_eq!(load_text(&mut e, text), Ok(()));
    assert_eq!(e.song_text(), text);
    e.set_song_tempo(90.0);
    assert_eq!(e.song_text(), text.replace("tempo 120", "tempo 90"));
}

/// #611, #588: a bass line typed into a song stays as typed.
#[test]
fn a_bass_line_stays_as_typed() {
    let mut e = kit(0);
    let text = "tempo 120\nscale c minor\ntrack lead synth\n\nclip pad = lead\n  prog(4,7)\nclip low = lead\n  bass(pad, walk, 2, 5)\n";
    assert_eq!(load_text(&mut e, text), Ok(()));
    assert_eq!(e.song_text(), text);
}

/// #622, #623, #624, #588: a chord-scale, prog colours and a markov over
/// chords typed into a song stay as typed.
#[test]
fn harmony_calls_stay_as_typed() {
    let mut e = kit(0);
    let text = "tempo 120\nscale c major\ntrack lead synth\n\nclip harm = lead voicing\n  prog(8,7, secondary  borrow)\nclip next = lead voicing\n  markov(1, harm,3)\nclip solo = lead .scale(harm   auto)\n  \"0 2 4 6\"\n";
    assert_eq!(load_text(&mut e, text), Ok(()));
    assert_eq!(e.song_text(), text);
    e.set_song_tempo(90.0);
    assert_eq!(e.song_text(), text.replace("tempo 120", "tempo 90"));
}

/// #634: the chords a clip plays, named for the C ABI.
#[test]
fn a_clips_chords_are_named() {
    let mut e = kit(0);
    let text = "tempo 120\nscale a minor\ntrack lead synth\n\nclip pads = lead\n  \"<a:m7 d:9 g c:maj7>\"\nclip riff = lead\n  \"a4 c5\"\n";
    assert_eq!(load_text(&mut e, text), Ok(()));
    assert_eq!(
        e.clip_chords(0),
        "1.1 a:m7 i7 | 2.1 d:9 | 3.1 g VII | 4.1 c:maj7 IIImaj7"
    );
    assert_eq!(
        e.clip_chords_buf(),
        "1.1 a:m7 i7 | 2.1 d:9 | 3.1 g VII | 4.1 c:maj7 IIImaj7"
    );
    assert_eq!(e.clip_chords(1), "");
    assert_eq!(e.clip_chords(9), "");
}

/// #612, #613, #588: an arp's modes, octaves and bars typed into a song stay
/// as typed.
#[test]
fn arp_modes_and_octaves_stay_as_typed() {
    let mut e = kit(0);
    let text = "tempo 120\ntrack lead synth\n\nclip rise = lead   bars 3\n  arp(c:m7, up&down:2 ,12)\nclip p = lead\n  arp(rise,converge,6)\n";
    assert_eq!(load_text(&mut e, text), Ok(()));
    assert_eq!(e.song_text(), text);
    e.set_song_tempo(90.0);
    assert_eq!(e.song_text(), text.replace("tempo 120", "tempo 90"));
}

/// #588: an edit that leaves the song as its text says keeps the text as
/// typed; one that changes it rewrites only its line; Format prints it all.
#[test]
fn an_edit_that_changes_nothing_keeps_the_typed_text() {
    let mut e = kit(0);
    let text = "tempo 120\n\ntrack kit drums\nclip a = kit /16\n    bd x... x...\n";
    assert_eq!(load_text(&mut e, text), Ok(()));
    e.set_song_tempo(120.0);
    e.fold();
    assert_eq!(e.song_text(), text);
    e.set_song_tempo(90.0);
    assert_eq!(e.song_text(), text.replace("tempo 120", "tempo 90"));
    e.format_song();
    assert_eq!(e.song_text(), e.song().print());
}

/// #588: a hand on a knob folds only its `setting` and `track` lines into a text
/// typed with its own layout; a step click only its lane.
#[test]
fn a_fold_and_a_step_click_write_only_their_lines() {
    let mut e = kit(0);
    let text = "tempo 120\n\n# drums\ntrack kit drums\ntrack lead synth\n\nclip a = kit /16\n\n    bd x... x...   # kick\nclip m = lead\n   \"eb4@2  ~ e4\"\n";
    assert_eq!(load_text(&mut e, text), Ok(()));
    let lead = e.song_routed(1).expect("routed");
    e.edit_param(lead, Param::Cutoff, 1234.0);
    assert!(e.fold());
    let folded = e.song_text().to_string();
    assert_eq!(Song::parse(&folded).as_ref(), Ok(e.song()));
    let setting = folded
        .lines()
        .find(|l| l.starts_with("setting lead = "))
        .expect("a setting");
    assert!(setting.contains("Cutoff 1234"), "{folded}");
    // The fold writes the mixer too: its `master` line comes in after the tracks.
    let kept: Vec<&str> = folded
        .split('\n')
        .filter(|l| !l.starts_with("setting lead = ") && !l.starts_with("master:"))
        .collect();
    assert_eq!(
        kept.join("\n"),
        text.replace("track lead synth\n", "track lead synth lead\n"),
    );
    // A step click rewrites its lane, keeping the indent and comment.
    assert!(e.set_step(0, 0, 2, 2));
    assert!(
        e.song_text().contains("\n    bd x.X.x... # kick\n"),
        "{}",
        e.song_text()
    );
    assert!(e.song_text().contains("\n   \"eb4@2  ~ e4\"\n"));
}

/// #214: a pack picked on a synth's panel becomes its track's `samples`
/// line, through the song buffer; a synth with no sampler track takes none.
#[test]
fn a_pack_picked_on_a_synth_becomes_its_samples_line() {
    let mut e = kit(0);
    assert_eq!(
        load_text(
            &mut e,
            "track kit drums\ntrack keys sampler Sampler SamplerKeys\n"
        ),
        Ok(())
    );
    let keys = e.song_routed(1).expect("routed");
    let id = b"upright-piano-kw";
    e.song_buffer(id.len()).expect("fits").copy_from_slice(id);
    assert!(e.set_samples_from_buffer(keys));
    assert!(
        e.song_text().contains("samples keys upright-piano-kw\n"),
        "{}",
        e.song_text()
    );
    assert!(
        e.set_samples_from_buffer(keys),
        "the same again is no change"
    );
    assert!(!e.set_samples_from_buffer(15), "no track plays synth 16");
}

/// #522: zones a hand sets on a sampler fold into its track's zone lines once
/// their samples have a source, taking the place of its `samples` line; a
/// pack's or the song's layout settles without folding, and a zone line the
/// synth plays already is held.
#[test]
fn hand_set_zones_fold_into_zone_lines() {
    let mut e = kit(0);
    assert_eq!(
        load_text(
            &mut e,
            "track keys sampler Sampler SamplerKeys\nsamples keys upright-piano-kw\n"
        ),
        Ok(())
    );
    let s = e.song_routed(0).expect("routed");
    let tone: Vec<f32> = (0..4_800).map(|i| (i as f32 / 20.0).sin() * 0.5).collect();
    let wav = crate::sample::test_wav(48_000, &tone, None);
    e.sample_buffer(wav.len())
        .expect("fits")
        .copy_from_slice(&wav);
    e.load_sample(5).expect("loads");
    // A pack's layout: no fold, and the samples line stays.
    e.set_zone(s, 0, ZoneField::Sample, 5.0);
    e.settle_zones(s);
    assert!(!e.fold());
    // A hand's zone on a sample with no source yet: live-only, unfolded.
    e.set_zone(s, 2, ZoneField::Sample, 5.0);
    e.set_zone(s, 2, ZoneField::KeyHi, 59.0);
    e.fold();
    assert!(e.song_text().contains("samples keys"), "{}", e.song_text());
    assert_ne!(e.live_only(s) & LIVE_ZONES, 0);
    // Its source said: the zones fold, the samples line goes.
    let hash = b"@0123456789abcdef0123456789abcdef";
    e.song_buffer(hash.len())
        .expect("fits")
        .copy_from_slice(hash);
    assert!(e.set_sample_source_from_buffer(5));
    assert!(e.fold());
    let text = e.song_text().to_string();
    assert!(!text.contains("samples keys"), "{text}");
    assert!(
        text.contains("zone keys 1 = @0123456789abcdef0123456789abcdef\nzone keys 3 = @0123456789abcdef0123456789abcdef : keyhi b3\n"),
        "{text}"
    );
    assert_eq!(e.live_only(s) & LIVE_ZONES, 0);
    assert_eq!(e.song().zones.len(), 2);
    assert!(e.song_zone_held(0) && e.song_zone_held(1));
    assert_eq!(e.song_zone_values(1)[ZoneField::KeyHi as usize], 59.0);
    // A source that isn't one, or an empty slot, is refused.
    let bad = b"synth:LaChoir:c4";
    e.song_buffer(bad.len()).expect("fits").copy_from_slice(bad);
    assert!(!e.set_sample_source_from_buffer(5));
    e.song_buffer(hash.len())
        .expect("fits")
        .copy_from_slice(hash);
    assert!(!e.set_sample_source_from_buffer(6));
    // The slot's sample replaced: its zones are no longer held.
    e.sample_buffer(wav.len())
        .expect("fits")
        .copy_from_slice(&wav);
    e.load_sample(5).expect("loads");
    assert!(!e.song_zone_held(0));
    // Every zone emptied by hand: no zone lines, no samples line.
    e.clear_zones(s);
    assert!(e.fold());
    assert!(!e.song_text().contains("zone keys"), "{}", e.song_text());
}

/// #527: pads a hand sets on a pad sampler fold into pad lines once their
/// samples have a source, in place of the track's `samples` line; a kit's
/// layout settles without folding.
#[test]
fn hand_set_pads_fold_into_pad_lines() {
    let mut e = kit(0);
    assert_eq!(
        load_text(
            &mut e,
            "track kit drums PadSampler\nsamples kit audiophob\n"
        ),
        Ok(())
    );
    let s = e.song_routed(0).expect("routed");
    let tone: Vec<f32> = (0..4_800).map(|i| (i as f32 / 20.0).sin() * 0.5).collect();
    let wav = crate::sample::test_wav(48_000, &tone, None);
    e.sample_buffer(wav.len())
        .expect("fits")
        .copy_from_slice(&wav);
    e.load_sample(7).expect("loads");
    // A kit's layout: no fold.
    e.set_pad(s, 0, PadField::Sample, 7.0);
    e.settle_pads(s);
    assert!(!e.fold());
    // A hand's pad on a sample without a source: live-only, unfolded.
    e.set_pad(s, 4, PadField::Sample, 7.0);
    e.set_pad(s, 4, PadField::Choke, 2.0);
    e.fold();
    assert!(e.song_text().contains("samples kit"), "{}", e.song_text());
    assert_ne!(e.live_only(s) & LIVE_PADS, 0);
    let source = b"audiophob/kick";
    e.song_buffer(source.len())
        .expect("fits")
        .copy_from_slice(source);
    assert!(e.set_sample_source_from_buffer(7));
    assert!(e.fold());
    let text = e.song_text().to_string();
    assert!(!text.contains("samples kit"), "{text}");
    assert!(
        text.contains("pad kit 1 = audiophob/kick\npad kit 5 = audiophob/kick : choke 2\n"),
        "{text}"
    );
    assert_eq!(e.live_only(s) & LIVE_PADS, 0);
    assert!(e.song_pad_held(0) && e.song_pad_held(1));
    assert_eq!(e.song_pad_values(1)[PadField::Choke as usize], 2.0);
    e.clear_pads(s);
    assert!(e.fold());
    assert!(!e.song_text().contains("pad kit"), "{}", e.song_text());
}

/// #214: a group named in the view is named in the song, through the song
/// buffer; an empty buffer takes the name away.
#[test]
fn a_group_named_in_the_view_is_named_in_the_song() {
    let mut e = kit(0);
    assert_eq!(load_text(&mut e, FOUR), Ok(()));
    let name = b"drum_bus";
    e.song_buffer(name.len())
        .expect("fits")
        .copy_from_slice(name);
    assert!(e.set_group_name_from_buffer(2));
    assert_eq!(e.group_name(2), Some("drum_bus"));
    assert!(
        e.song_text().contains("group 3 drum_bus\n"),
        "{}",
        e.song_text()
    );
    e.song_buffer(0).expect("fits");
    assert!(e.set_group_name_from_buffer(2));
    assert_eq!(e.group_name(2), None);
    assert!(!e.song_text().contains("group 3"), "{}", e.song_text());
}

/// #20, MVP 5: a first movement of Vivaldi's Four Seasons (Mutopia,
/// CC BY-SA 3.0, `examples/scores/LICENSE.txt`) imports as five string
/// parts on synths 0–4 and plays start to finish: every part sounds, the
/// output stays finite and bounded, and the song reaches its last bar.
fn plays_start_to_finish(file: &str, bytes: &[u8]) {
    let mut e = Engine::new(48_000.0);
    assert_eq!(import(&mut e, bytes), Ok(5), "{file}: five parts");
    let bars = e.song().bars();
    let frames = (bars as f32 * 4.0 * 60.0 / e.song().tempo * 48_000.0) as u64;
    e.song_play();
    let (mut sounded, mut last) = ([false; 5], 0);
    for _ in (0..frames).step_by(BLOCK) {
        e.render(BLOCK);
        assert!(
            e.output().iter().all(|s| s.is_finite() && s.abs() <= 1.0),
            "{file}: finite and bounded"
        );
        for (s, on) in sounded.iter_mut().enumerate() {
            *on |= e.pools.get(s).is_some_and(|p| !p.held_notes().is_empty());
        }
        last = last.max(e.clock().step().unwrap_or(0));
    }
    assert_eq!(sounded, [true; 5], "{file}: every part sounds");
    assert!(last >= (bars - 1) * 16, "{file}: the last bar of {bars}");
}

/// Amplitude of `hz` in `x` at 48 kHz (a Goertzel bin, scaled to a sine's peak).
fn amplitude_at(x: &[f32], hz: f32) -> f32 {
    let w = std::f32::consts::TAU * hz / 48_000.0;
    let (mut re, mut im) = (0.0, 0.0);
    for (i, y) in x.iter().enumerate() {
        re += y * (w * i as f32).cos();
        im += y * (w * i as f32).sin();
    }
    2.0 * re.hypot(im) / x.len() as f32
}

/// A user wavetable whose waves go from a saw (wave 0) to a square (the last).
fn saw_to_square() -> Vec<f32> {
    use crate::table::{WAVE_LEN, WAVES};
    let mut t = vec![0.0; WAVES * WAVE_LEN];
    for (k, wave) in t.chunks_exact_mut(WAVE_LEN).enumerate() {
        let square = k as f32 / (WAVES - 1) as f32;
        for (i, y) in wave.iter_mut().enumerate() {
            let x = std::f32::consts::TAU * i as f32 / WAVE_LEN as f32;
            *y = (1..=31)
                .map(|n| {
                    let even = n % 2 == 0;
                    let a = if even { 1.0 - square } else { 1.0 };
                    a * (n as f32 * x).sin() / n as f32
                })
                .sum::<f32>()
                * 0.5;
        }
    }
    t
}

/// The PPG playing user table 0 (its table 8) at position `pos`: one second of A3.
fn ppg_user_table(pos: f32, loaded: bool) -> Vec<f32> {
    let mut e = Engine::new(48_000.0);
    e.preset(0, Preset::PpgSweepPad);
    if loaded {
        let t = saw_to_square();
        e.user_buffer(t.len()).expect("fits").copy_from_slice(&t);
        e.load_user_table(0).expect("loads");
    }
    for (p, v) in [
        (Param::MasterGain, 1.0),
        (Param::Wt1Table, 8.0),
        (Param::Wt2Table, 8.0),
        (Param::Wt1Pos, pos),
        (Param::Wt2Pos, pos),
        (Param::EnvWt, 0.0),
        (Param::LfoWt, 0.0),
        // The table alone: one oscillator, no chorus, drift or filter movement.
        (Param::Vco2Level, 0.0),
        (Param::ChorusMode, 0.0),
        (Param::Analog, 0.0),
        (Param::Resonance, 0.0),
        (Param::EnvCutoff, 0.0),
        (Param::Cutoff, 20_000.0),
        (Param::AdsrAttack, 0.0),
        (Param::AdsrSustain, 1.0),
    ] {
        e.set_param(0, p, v);
    }
    e.note_on(0, 57, 1.0);
    let mut out = Vec::new();
    for _ in 0..(48_000 / BLOCK) {
        e.render(BLOCK);
        assert!(e.output().iter().all(|s| s.is_finite()));
        out.extend_from_slice(&e.output()[..BLOCK]);
    }
    out
}

/// Spec 010 Req 9: the PPG plays a user table, and its position morphs
/// through the table's waves: a saw's even harmonics fade as it becomes a square.
#[test]
fn the_ppg_plays_a_user_table_and_its_position_morphs() {
    let tail = |x: Vec<f32>| x[24_000..].to_vec();
    let saw = tail(ppg_user_table(0.0, true));
    let square = tail(ppg_user_table(1.0, true));
    let (h1, h2) = (amplitude_at(&saw, 220.0), amplitude_at(&saw, 440.0));
    assert!(h1 > 0.01, "the table sounds: {h1}");
    let db = 20.0 * (h2 / h1).log10();
    assert!((db + 6.0).abs() < 3.0, "a saw's second harmonic: {db} dB");
    let (s1, s2) = (amplitude_at(&square, 220.0), amplitude_at(&square, 440.0));
    assert!(
        20.0 * (s2 / s1).log10() < -30.0,
        "a square has no second harmonic"
    );
    // An empty user slot is silence, not a generated table.
    let empty = tail(ppg_user_table(0.0, false));
    assert!(empty.iter().all(|s| s.abs() < 1e-6));
}

/// Spec 010 Req 10: the D-50 plays a user attack on partial 1 (its PCM 9).
#[test]
fn the_d50_plays_a_user_attack() {
    let first_blocks = |loaded: bool| {
        let mut e = Engine::new(48_000.0);
        e.set_param(0, Param::MasterGain, 1.0);
        for (p, v) in [
            (Param::Model, 12.0),
            (Param::Cutoff, 20_000.0),
            (Param::P2Cutoff, 20_000.0),
            (Param::Pcm1Sample, 9.0),
        ] {
            e.set_param(0, p, v);
        }
        if loaded {
            let burst: Vec<f32> = (0..2_400)
                .map(|i| 0.5 * (std::f32::consts::TAU * 1_000.0 * i as f32 / 48_000.0).sin())
                .collect();
            e.user_buffer(burst.len())
                .expect("fits")
                .copy_from_slice(&burst);
            e.load_user_attack(0, 60).expect("loads");
        }
        e.note_on(0, 60, 1.0);
        let mut out = Vec::new();
        for _ in 0..15 {
            e.render(BLOCK);
            out.extend_from_slice(&e.output()[..BLOCK]);
        }
        amplitude_at(&out, 1_000.0)
    };
    let (with, without) = (first_blocks(true), first_blocks(false));
    assert!(with > 10.0 * without.max(1e-4), "{with} vs {without}");
}

/// #705: an attack made at 48 kHz, loaded into a 96 kHz engine at its own
/// rate, keeps its pitch; taken as the engine's rate it would be an octave up.
#[test]
fn a_user_attack_made_at_another_rate_keeps_its_pitch() {
    let heard = |at: Option<f32>| {
        let mut e = Engine::new(96_000.0);
        e.set_param(0, Param::MasterGain, 1.0);
        for (p, v) in [
            (Param::Model, 12.0),
            (Param::Cutoff, 20_000.0),
            (Param::P2Cutoff, 20_000.0),
            (Param::Pcm1Sample, 9.0),
        ] {
            e.set_param(0, p, v);
        }
        let burst: Vec<f32> = (0..4_800)
            .map(|i| 0.5 * (std::f32::consts::TAU * 1_000.0 * i as f32 / 48_000.0).sin())
            .collect();
        e.user_buffer(burst.len())
            .expect("fits")
            .copy_from_slice(&burst);
        match at {
            Some(rate) => e.load_user_attack_at(0, 60, rate),
            None => e.load_user_attack(0, 60),
        }
        .expect("loads");
        e.note_on(0, 60, 1.0);
        let mut out = Vec::new();
        for _ in 0..30 {
            e.render(BLOCK);
            out.extend_from_slice(&e.output()[..BLOCK]);
        }
        // `amplitude_at` counts at 48 kHz: its 500 Hz is 1 kHz here.
        (amplitude_at(&out, 500.0), amplitude_at(&out, 1_000.0))
    };
    let (one_k, two_k) = heard(Some(48_000.0));
    assert!(one_k > 4.0 * two_k, "at its rate: {one_k} vs {two_k}");
    let (one_k, two_k) = heard(None);
    assert!(two_k > 4.0 * one_k, "at the engine's: {one_k} vs {two_k}");
}

/// ADR-0033: a recipe from the lab becomes its slot's line in the song, and
/// the view can read it back.
#[test]
fn a_recipe_line_from_the_view_joins_the_song() {
    let mut e = Engine::new(48_000.0);
    let line = b"table 3 = upright-piano-kw/C4vH : smear 0.4";
    e.song_buffer(line.len())
        .expect("fits")
        .copy_from_slice(line);
    assert!(e.set_recipe_from_buffer());
    assert_eq!(e.song().recipes.len(), 1);
    assert_eq!(e.recipe_text(0), &line[..]);
    let values = e.recipe_values(0).to_vec();
    assert_eq!(values[crate::analysis::lab::SMEAR], 0.4);
    assert_eq!(
        values.len(),
        crate::analysis::lab::EDITS + crate::analysis::lab::MORPHS + 2
    );
    assert_eq!(&values[values.len() - 2..], &[4096.0, 256.0]);
    // The same slot again replaces it; anything but one recipe line is refused.
    let again = b"table 3 = upright-piano-kw/C4vH";
    e.song_buffer(again.len())
        .expect("fits")
        .copy_from_slice(again);
    assert!(e.set_recipe_from_buffer());
    assert_eq!(e.song().recipes.len(), 1);
    let bad = b"tempo 120";
    e.song_buffer(bad.len()).expect("fits").copy_from_slice(bad);
    assert!(!e.set_recipe_from_buffer());
}

/// Spec 010 Req 12: `.wt1pos(rand.onNote)` gives each of eight notes on a
/// PPG its own wave position, held by its voice for its length; a parameter
/// no voice holds (`lfowt`) is sampled for the synth and held to the next note.
#[test]
fn a_signal_held_per_note() {
    let text = "tempo 120\ntrack lead synth PpgWave PpgSweepPad\n\
        clip r = lead .wt1pos(rand.onNote) .lfowt(rand.onNote.range(0.2, 0.8))\n  \"c3 e3 g3 b3 c4 e4 g4 b4\"\n";
    let mut e = Engine::new(48_000.0);
    assert_eq!(load_text(&mut e, text), Ok(()));
    let s = e.song_routed(0).expect("routed");
    let own = e.param_value(s, Param::Wt1Pos);
    e.song_play();
    let mut at = 0.0;
    let mut until = |e: &mut Engine, secs: f32| {
        while at < secs {
            e.render(BLOCK);
            at += BLOCK as f32 / 48_000.0;
        }
    };
    // Each note is a quarter of a second: early and late in each, the
    // newest voice's position and the synth's lfowt.
    let newest = |e: &Engine| {
        (0..MAX_VOICES)
            .filter_map(|i| Some((e.pools[s].voice_times(i, 48_000.0)?, i)))
            .filter(|((_, off), _)| off.is_none())
            .min_by(|a, b| a.0.0.total_cmp(&b.0.0))
            .and_then(|(_, i)| e.pools[s].voice_value(i, Param::Wt1Pos))
    };
    let mut held = Vec::new();
    for k in 0..8 {
        let start = k as f32 * 0.25;
        until(&mut e, start + 0.05);
        let (early, lfo) = (newest(&e), e.param_value(s, Param::LfoWt));
        until(&mut e, start + 0.2);
        let (late, lfo_late) = (newest(&e), e.param_value(s, Param::LfoWt));
        assert_eq!(early, late, "note {k} holds its position");
        assert_eq!(lfo, lfo_late, "the synth holds its lfowt through note {k}");
        assert!((0.2..=0.8).contains(&lfo), "{lfo}");
        held.push((early.expect("a position of its own"), lfo));
    }
    let mut positions: Vec<f32> = held.iter().map(|h| h.0).collect();
    positions.sort_by(f32::total_cmp);
    positions.dedup();
    assert_eq!(positions.len(), 8, "eight notes, eight positions: {held:?}");
    assert!(held.windows(2).all(|w| w[0].1 != w[1].1), "{held:?}");
    assert_eq!(
        e.param_value(s, Param::Wt1Pos),
        own,
        "the synth's own is left"
    );
    e.song_stop();
    assert!(
        (0..MAX_VOICES).all(|i| e.pools[s].voice_value(i, Param::Wt1Pos).is_none()),
        "stopped, the voices follow the synth"
    );
}

/// ADR-0038 (#651): `"c2 ~ [d#3,g3] ~"` with `.attack("0.1 0")`: the root
/// swells and the chord starts at once, on a Mono-voice synth and on the
/// sampler. At 97 BPM the chord's tick falls inside a block, where a value
/// taken at the block's start was the step before's.
#[test]
fn each_note_takes_the_attack_of_its_tick() {
    let methods = ".attack(\"0.1 0\") .sustain(1) .release(0.01)";
    // From a note's start, the first 10 ms against 150–250 ms in.
    let ratio = |left: &[f32], at: usize| {
        let early = level(&left[at..at + 480]);
        let late = level(&left[at + 7_200..at + 12_000]);
        early / late.max(1e-9)
    };
    let chord = (2.0 * 60.0 / 97.0 * 48_000.0_f64).round() as usize;
    assert_ne!(chord % BLOCK, 0, "the chord starts inside a block");
    let juno = {
        let text = format!(
            "tempo 97\ntrack pad synth Juno106\nclip r = pad {methods}\n  \"c2 ~ [d#3,g3] ~\"\n"
        );
        let mut e = Engine::new(48_000.0);
        e.set_param(0, Param::MasterGain, 1.0);
        assert_eq!(load_text(&mut e, &text), Ok(()));
        e.song_play();
        left_of(&mut e, 1.6)
    };
    let sampler = {
        let text = format!(
            "tempo 97\ntrack keys sampler Sampler SamplerKeys\nclip r = keys {methods}\n  \"c2 ~ [d#3,g3] ~\"\n"
        );
        let mut e = Engine::new(48_000.0);
        e.set_param(0, Param::MasterGain, 1.0);
        assert_eq!(load_text(&mut e, &text), Ok(()));
        let s = e.song_routed(0).expect("routed");
        let tone: Vec<f32> = (0..96_000).map(|i| (i as f32 / 20.0).sin() * 0.5).collect();
        let wav = crate::sample::test_wav(48_000, &tone, None);
        e.sample_buffer(wav.len())
            .expect("fits")
            .copy_from_slice(&wav);
        e.load_sample(0).expect("loads");
        e.set_zone(s, 0, ZoneField::Sample, 0.0);
        e.song_play();
        left_of(&mut e, 1.6)
    };
    for (name, left) in [("Juno-106", juno), ("sampler", sampler)] {
        assert!(left.iter().all(|v| v.is_finite()), "{name}");
        let (root, stab) = (ratio(&left, 0), ratio(&left, chord));
        assert!(root < 0.3, "{name}: the root swells, {root}");
        assert!(stab > 0.6, "{name}: the chord starts at once, {stab}");
    }
}

/// ADR-0038: a note keeps its own sustain and release while the next note
/// takes its own, and the synth's are left as they were.
#[test]
fn overlapping_notes_keep_their_own_envelope_times() {
    let text = "tempo 120\ntrack pad synth Juno106\n\
        clip r = pad .sus(\"1 0.2\") .rel(\"3 0.05\")\n  \"c3 e3\"\n";
    let mut e = Engine::new(48_000.0);
    assert_eq!(load_text(&mut e, text), Ok(()));
    let s = e.song_routed(0).expect("routed");
    let synth = (
        e.param_value(s, Param::AdsrSustain),
        e.param_value(s, Param::AdsrRelease),
    );
    e.song_play();
    // Into e3, while c3 still releases.
    left_of(&mut e, 1.2);
    let held: Vec<(Option<f32>, Option<f32>)> = (0..MAX_VOICES)
        .filter(|i| e.pools[s].voice_times(*i, 48_000.0).is_some())
        .map(|i| {
            (
                e.pools[s].voice_value(i, Param::AdsrSustain),
                e.pools[s].voice_value(i, Param::AdsrRelease),
            )
        })
        .collect();
    assert!(
        held.contains(&(Some(1.0), Some(3.0))),
        "c3 rings on: {held:?}"
    );
    assert!(held.contains(&(Some(0.2), Some(0.05))), "e3: {held:?}");
    assert_eq!(
        (
            e.param_value(s, Param::AdsrSustain),
            e.param_value(s, Param::AdsrRelease)
        ),
        synth,
        "the synth's own are left"
    );
}

/// ADR-0038: a strummed note and a grace are pressed off their tick, from
/// the hit queue, and take their tick's value on their own voices.
#[test]
fn strummed_and_grace_notes_hold_their_own_attack() {
    for (notes, strum) in [("\"[c3,e3,g3]\"", ".strum(40)"), ("\"c3 e3^u\"", "")] {
        let line = format!("{notes} {strum}");
        let text = format!(
            "tempo 120\ntrack pad synth Juno106\nclip r = pad {strum} .attack(\"0.3 0.02\")\n  {notes}\n"
        );
        let mut e = Engine::new(48_000.0);
        assert_eq!(load_text(&mut e, &text), Ok(()), "{text}");
        let s = e.song_routed(0).expect("routed");
        e.song_play();
        let sounding = |e: &Engine| {
            let mut v: Vec<Option<f32>> = (0..MAX_VOICES)
                .filter(|i| {
                    e.pools[s]
                        .voice_times(*i, 48_000.0)
                        .is_some_and(|(_, off)| off.is_none())
                })
                .map(|i| e.pools[s].voice_value(i, Param::AdsrAttack))
                .collect();
            v.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
            v
        };
        if strum.is_empty() {
            // The grace before e3 and e3 itself, early in the second half.
            left_of(&mut e, 1.1);
            let held = sounding(&e);
            assert!(
                !held.is_empty() && held.iter().all(|v| *v == Some(0.02)),
                "{line}: {held:?}"
            );
        } else {
            left_of(&mut e, 0.2);
            assert_eq!(sounding(&e), [Some(0.3); 3], "{line}");
        }
    }
}

/// #688: a D-50 and a Modular voice hold a note's own sustain, as a Mono
/// voice does: c3, held through the bar, keeps its 1 while e3 plays with
/// 0.2 beside it. Taken by the synth at e3's tick, c3 would fall to 0.2.
#[test]
fn la_and_modular_voices_keep_their_own_sustain() {
    let modular = "setting buzz = Modular ModularBasic\n  SynthDef(\\buzz, { |freq = 220| SinOsc.ar(freq) * 0.3 }).add;\ntrack p synth buzz\n";
    for (name, tracks) in [
        // Partial 2 has an envelope of its own, which no note holds: silent here.
        (
            "D-50",
            "setting d = D50 LaFantasia: P2AdsrSustain 0\ntrack p synth d\n",
        ),
        ("Modular", modular),
    ] {
        let text = format!(
            "tempo 120\n{tracks}clip r = p .attack(0.01) .decay(0.05) .sus(\"1 0.2\")\n  c3@0:48 e3@24:12\n"
        );
        let mut e = Engine::new(48_000.0);
        e.set_param(0, Param::MasterGain, 1.0);
        assert_eq!(load_text(&mut e, &text), Ok(()), "{name}");
        e.song_play();
        let left = left_of(&mut e, 1.95);
        assert!(left.iter().all(|v| v.is_finite()), "{name}");
        // c3 alone before e3 (0.6–0.9 s) and after it (1.6–1.9 s). The
        // D-50's partial darkens over the bar by itself (to about 0.65); at
        // e3's 0.2 it would fall to a fifth of that.
        let (before, after) = (level(&left[28_800..43_200]), level(&left[76_800..91_200]));
        assert!(
            after > 0.4 * before,
            "{name}: c3 holds its sustain, {after} against {before}"
        );
    }
}

/// #688: a note let go as its clip leaves keeps its own release, and the
/// next clip's note on that synth takes the synth's, not the stopped clip's.
#[test]
fn a_note_keeps_its_release_when_its_clip_stops() {
    let render = |methods: &str| {
        let text = format!(
            "tempo 120\nsetting p = Juno106 JunoPad: AdsrRelease 0.05, AdsrSustain 1\ntrack pad synth p\n\
             clip m = pad{methods}\n  \"c3\"\nclip n = pad\n  \"~ ~ ~ e3\"\nscene a 1: m\nscene b 1: n\narrange a b\n"
        );
        let mut e = Engine::new(48_000.0);
        e.set_param(0, Param::MasterGain, 1.0);
        assert_eq!(load_text(&mut e, &text), Ok(()));
        e.song_play();
        let left = left_of(&mut e, 4.6);
        // c3, let go at 2 s as its clip leaves, at 2.4 s; e3 (3.5–4 s) at 4.3 s.
        (
            level(&left[115_200..124_800]),
            level(&left[206_400..216_000]),
        )
    };
    let ((ringing, after), (plain, plain_after)) = (render(" .rel(2)"), render(""));
    assert!(
        ringing > 10.0 * plain.max(1e-6),
        "c3 keeps its 2 s: {ringing} against {plain}"
    );
    assert!(
        after <= 2.0 * plain_after.max(1e-6),
        "e3 takes the synth's release: {after} against {plain_after}"
    );
}
/// Spec 010 Req 12: a lock on a table position holds for its step, and a `~`
/// gives the synth's own back.
#[test]
fn a_locked_table_position() {
    let text = "tempo 120\ntrack lead synth PpgWave PpgSweepPad\n\
        clip r = lead .wt1pos(\"0.9 ~ 0.4 ~\")\n  \"c3 c3 c3 c3\"\n";
    let mut e = Engine::new(48_000.0);
    assert_eq!(load_text(&mut e, text), Ok(()));
    let s = e.song_routed(0).expect("routed");
    let own = e.param_value(s, Param::Wt1Pos);
    e.song_play();
    let mut at = 0.0;
    let mut pos = |e: &mut Engine, secs: f32| {
        while at < secs {
            e.render(BLOCK);
            at += BLOCK as f32 / 48_000.0;
        }
        e.param_value(s, Param::Wt1Pos)
    };
    assert_eq!(pos(&mut e, 0.1), 0.9);
    assert_eq!(pos(&mut e, 0.6), own, "a ~ gives the synth's own back");
    assert_eq!(pos(&mut e, 1.1), 0.4);
}

/// A SID voice (#112) with the given settings over one unfiltered
/// oscillator, playing `note`; its left channel for `blocks` blocks.
fn sid_note(settings: &[(Param, f32)], note: u8, blocks: usize) -> Vec<f32> {
    let mut e = Engine::new(48_000.0);
    e.set_param(0, Param::MasterGain, 1.0);
    e.preset(0, Preset::SidArp);
    for (p, v) in [
        (Param::Polyphony, 1.0),
        (Param::SidArp, 0.0),
        (Param::Sid1PwSweep, 0.0),
        (Param::Sid1Sustain, 15.0),
    ]
    .iter()
    .chain(settings)
    {
        e.set_param(0, *p, *v);
    }
    e.note_on(0, note, 1.0);
    let mut out = Vec::new();
    for _ in 0..blocks {
        e.render(BLOCK);
        out.extend_from_slice(&e.output()[..BLOCK]);
    }
    out
}

fn rising(x: &[f32]) -> usize {
    x.windows(2).filter(|w| w[0] <= 0.0 && w[1] > 0.0).count()
}

/// Rising crossings with hysteresis: below −`h`, then above `h`. A 4-bit
/// staircase rings a little at each band-limited step.
fn rising_past(x: &[f32], h: f32) -> usize {
    let mut low = false;
    let mut n = 0;
    for v in x {
        if *v < -h {
            low = true;
        } else if *v > h && low {
            low = false;
            n += 1;
        }
    }
    n
}

/// The magnitude of `x` at `hz` (Goertzel over a Hann window), per sample.
fn tone(x: &[f32], hz: f64) -> f64 {
    let w = std::f64::consts::TAU * hz / 48_000.0;
    let n = x.len() as f64;
    let (mut s1, mut s2) = (0.0_f64, 0.0_f64);
    for (i, v) in x.iter().enumerate() {
        let hann = 0.5 - 0.5 * (std::f64::consts::TAU * i as f64 / n).cos();
        let s = f64::from(*v) * hann + 2.0 * w.cos() * s1 - s2;
        s2 = s1;
        s1 = s;
    }
    (s1 * s1 + s2 * s2 - 2.0 * w.cos() * s1 * s2).sqrt() / x.len() as f64
}

/// The SID plays the frequency its 16-bit register holds: A4 is 7493 on a
/// PAL chip, 440.03 Hz. On the 8580, whose DAC rises with every code (the
/// 6581's wiggles about zero).
#[test]
fn the_sid_plays_its_frequency_register() {
    let x = sid_note(
        &[(Param::Sid1Wave, 1.0), (Param::SidChip, 1.0)],
        69,
        48_000 / BLOCK + 1,
    );
    let second = &x[x.len() - 48_000..];
    let hz = 7493.0 * crate::chip::sid::PAL / f64::from(1u32 << 24);
    let got = rising(second) as f64;
    assert!((got - hz).abs() <= 2.0, "{got} vs {hz}");
    assert!(second.iter().all(|v| v.is_finite() && v.abs() < 1.0));
}

/// Band-limiting takes off the aliases a raw saw folds back between its
/// harmonics; the harmonics themselves stay.
#[test]
fn the_sid_band_limits_its_edges() {
    let at = |bl: f32| {
        let x = sid_note(
            &[(Param::Sid1Wave, 2.0), (Param::SidBandLimit, bl)],
            96,
            300,
        );
        let x = &x[x.len() - 32_768..];
        let reg = crate::chip::sid::freq_register(2093.0, crate::chip::sid::PAL);
        let f0 = f64::from(reg) * crate::chip::sid::PAL / f64::from(1u32 << 24);
        let between: f64 = (1..8).map(|k| tone(x, (k as f64 + 0.5) * f0)).sum();
        (tone(x, f0), between)
    };
    let (raw_f0, raw_alias) = at(0.0);
    let (bl_f0, bl_alias) = at(1.0);
    assert!((bl_f0 / raw_f0 - 1.0).abs() < 0.1, "{bl_f0} {raw_f0}");
    assert!(bl_alias < 0.3 * raw_alias, "{bl_alias} vs {raw_alias}");
}

/// A closed low-pass takes the filtered oscillator down; an open one passes it.
#[test]
fn the_sid_filter_closes() {
    let at = |fc: f32| {
        let x = sid_note(
            &[
                (Param::Sid1Wave, 2.0),
                (Param::Sid1Filter, 1.0),
                (Param::SidChip, 1.0),
                (Param::SidCutoff, fc),
            ],
            72,
            40,
        );
        rms(&x[x.len() / 2..])
    };
    assert!(at(30.0) < 0.2 * at(2047.0), "{} {}", at(30.0), at(2047.0));
}

/// The player steps the arpeggio once a video frame: an octave arpeggio
/// alternates the pitch every 19.95 ms on a PAL machine.
#[test]
fn the_sid_arpeggio_steps_by_frames() {
    let x = sid_note(
        &[
            (Param::Sid1Wave, 1.0),
            (Param::SidChip, 1.0),
            (Param::SidArp, 3.0),
            (Param::SidArpSpeed, 1.0),
        ],
        81,
        90,
    );
    let frame = 48_000.0 * f64::from(crate::chip::sid::PAL_FRAME) / crate::chip::sid::PAL;
    let counts: Vec<usize> = (2..10)
        .map(|k| {
            let a = (k as f64 * frame) as usize + 150;
            rising(x.get(a..a + 650).unwrap_or_default())
        })
        .collect();
    for w in counts.windows(2) {
        let (lo, hi) = (w[0].min(w[1]) as f64, w[0].max(w[1]) as f64);
        assert!(hi / lo > 1.6, "{counts:?}");
    }
}

/// Modular reaches the chip (#112): a SynthDef of `SidOsc`, `SidFilter` and
/// `SidEnv` builds, sounds and holds the register's pitch.
#[test]
fn a_modular_voice_plays_the_sid_parts() {
    let mut e = Engine::new(48_000.0);
    e.set_param(0, Param::MasterGain, 1.0);
    e.preset(0, Preset::ModularSid);
    e.set_code(
        0,
        "SynthDef(\\t, { |freq = 440, gate = 1|\n    SidOsc.ar(freq, 1, 2048, 1) * SidEnv.kr(gate, 0, 0, 15, 0)\n}).add;\n",
    )
    .expect("builds");
    e.note_on(0, 69, 1.0);
    let mut x = Vec::new();
    for _ in 0..(48_000 / BLOCK + 1) {
        e.render(BLOCK);
        x.extend_from_slice(&e.output()[..BLOCK]);
    }
    let second = &x[x.len() - 48_000..];
    assert!(
        (rising(second) as f64 - 440.03).abs() <= 2.0,
        "{}",
        rising(second)
    );
    // The preset itself sounds.
    let mut e = Engine::new(48_000.0);
    e.preset(0, Preset::ModularSid);
    e.note_on(0, 60, 1.0);
    let mut y = Vec::new();
    for _ in 0..40 {
        e.render(BLOCK);
        y.extend_from_slice(&e.output()[..BLOCK]);
    }
    assert!(rms(&y) > 0.01 && y.iter().all(|v| v.is_finite()));
}

/// A NES voice (#112) of the given preset and settings, playing `note`; its
/// left channel for `blocks` blocks.
fn nes_note(preset: Preset, settings: &[(Param, f32)], note: u8, blocks: usize) -> Vec<f32> {
    let mut e = Engine::new(48_000.0);
    e.set_param(0, Param::MasterGain, 1.0);
    e.preset(0, preset);
    for (p, v) in settings {
        e.set_param(0, *p, *v);
    }
    e.note_on(0, note, 1.0);
    let mut out = Vec::new();
    for _ in 0..blocks {
        e.render(BLOCK);
        out.extend_from_slice(&e.output()[..BLOCK]);
    }
    out
}

/// The NES pulse plays its 11-bit timer: A4 is t = 253 on NTSC, 440.4 Hz;
/// the triangle an octave lower holds t = 253 too.
#[test]
fn the_nes_plays_its_timers() {
    let one = [(Param::NesP2On, 0.0), (Param::NesVibrato, 0.0)];
    let x = nes_note(Preset::NesLead, &one, 69, 48_000 / BLOCK + 1);
    let second = &x[x.len() - 48_000..];
    let hz = crate::chip::nes::NTSC / (16.0 * 254.0);
    assert!(
        (rising(second) as f64 - hz).abs() <= 2.0,
        "{} vs {hz}",
        rising(second)
    );
    let x = nes_note(Preset::NesBass, &[], 57, 48_000 / BLOCK + 1);
    let second = &x[x.len() - 48_000..];
    let hz = crate::chip::nes::NTSC / (32.0 * 254.0);
    let n = rising_past(second, 0.02) as f64;
    assert!((n - hz).abs() <= 2.0, "{n} vs {hz}");
    assert!(second.iter().all(|v| v.is_finite() && v.abs() < 1.0));
}

/// A let-go pulse falls silent; a triangle holds its step and the output
/// filter takes the offset away.
#[test]
fn a_nes_note_ends() {
    let mut e = Engine::new(48_000.0);
    e.preset(0, Preset::NesLead);
    e.note_on(0, 69, 1.0);
    run(&mut e, 20);
    e.note_off(0, 69);
    run(&mut e, 20);
    let tail = run(&mut e, 10);
    assert!(tail < 1e-3, "{tail}");
}

/// With `NesKit` the NES plays a drum track's lanes (#99): a kick of the
/// triangle diving, a hat of noise.
#[test]
fn the_nes_kit_plays_from_lanes() {
    let mut e = Engine::new(48_000.0);
    e.set_param(0, Param::MasterGain, 1.0);
    let text = FOUR.replace("track kit drums", "track kit drums Nes NesKit");
    assert_eq!(load_text(&mut e, &text), Ok(()));
    e.song_play();
    e.song_play();
    let heard = run(&mut e, 48_000 * 3 / 4 / BLOCK);
    assert!(heard > 0.05, "the kick at 0.5 s: {heard}");
    let hit = |note: u8| {
        let x = nes_note(Preset::NesKit, &[], note, 30);
        (rising(&x) as f64 / x.len() as f64, rms(&x))
    };
    let (kick, kick_rms) = hit(36);
    let (hat, hat_rms) = hit(42);
    assert!(kick_rms > 0.01 && hat_rms > 0.005, "{kick_rms} {hat_rms}");
    assert!(hat > 4.0 * kick, "the hat is brighter: {hat} {kick}");
}

/// The DMC plays a pad's sample as 1-bit deltas at its rate: a slow sine
/// comes through, its steps 2 apart.
#[test]
fn the_nes_dmc_plays_a_sample() {
    let mut e = Engine::new(48_000.0);
    e.set_param(0, Param::MasterGain, 1.0);
    let tone: Vec<f32> = (0..24_000)
        .map(|i| (i as f32 / 48_000.0 * 200.0 * std::f32::consts::TAU).sin() * 0.8)
        .collect();
    let wav = crate::sample::test_wav(48_000, &tone, None);
    e.sample_buffer(wav.len())
        .expect("fits")
        .copy_from_slice(&wav);
    e.load_sample(0).expect("loads");
    e.preset(0, Preset::NesBass);
    // Pad 1 of the synth's kit holds it, as a `pad` or `samples` line puts it.
    e.set_pad(0, 0, crate::padsampler::PadField::Sample, 0.0);
    for (p, v) in [
        (Param::NesTriOn, 0.0),
        (Param::NesDmcSample, 1.0),
        (Param::NesDmcRate, 15.0),
        (Param::NesOutput, 2.0),
    ] {
        e.set_param(0, p, v);
    }
    e.note_on(0, 60, 1.0);
    let mut x = Vec::new();
    for _ in 0..100 {
        e.render(BLOCK);
        x.extend_from_slice(&e.output()[..BLOCK]);
    }
    let part = &x[4_800..9_600];
    assert!(rms(part) > 0.02, "{}", rms(part));
    let r = rising(part) as f64 / (part.len() as f64 / 48_000.0);
    assert!((r - 200.0).abs() < 30.0, "{r}");
}

/// Modular reaches the 2A03 (#112): `NesPulse` holds the timer's pitch and
/// `NesDmc` follows a slow sine.
#[test]
fn a_modular_voice_plays_the_nes_channels() {
    let play = |code: &str, note: u8| {
        let mut e = Engine::new(48_000.0);
        e.set_param(0, Param::MasterGain, 1.0);
        e.preset(0, Preset::ModularSid);
        e.set_code(0, code).expect("builds");
        e.note_on(0, note, 1.0);
        let mut x = Vec::new();
        for _ in 0..(48_000 / BLOCK + 1) {
            e.render(BLOCK);
            x.extend_from_slice(&e.output()[..BLOCK]);
        }
        x
    };
    let x = play(
        "SynthDef(\\p, { |freq = 440, gate = 1| NesPulse.ar(freq, 2, 15) }).add;\n",
        69,
    );
    let second = &x[x.len() - 48_000..];
    let hz = crate::chip::nes::NTSC / (16.0 * 254.0);
    assert!(
        (rising(second) as f64 - hz).abs() <= 2.0,
        "{}",
        rising(second)
    );
    let x = play(
        "SynthDef(\\d, { |freq = 440, gate = 1| NesDmc.ar(SinOsc.ar(freq) * 0.8, 15) + NesNoise.ar(15, 1, 0) + NesTri.ar(freq, 0) }).add;\n",
        48,
    );
    let second = &x[x.len() - 48_000..];
    let n = rising_past(second, 0.05) as f64;
    assert!((n - 130.8).abs() < 4.0, "{n}");
}

/// A song lets go of a key and presses the next in the same block: the SID
/// and the NES retrigger every note, low ones included, not only the first
/// (#112).
#[test]
fn chips_play_notes_back_to_back() {
    for preset in [
        Preset::SidBass,
        Preset::SidLead,
        Preset::NesLead,
        Preset::NesBass,
        Preset::VlPiano,
        Preset::VlFlute,
    ] {
        let mut e = Engine::new(48_000.0);
        e.preset(0, preset);
        let mut last = None;
        for n in [33_u8, 45, 33, 45, 33] {
            if let Some(l) = last {
                e.note_off(0, l);
            }
            e.note_on(0, n, 1.0);
            last = Some(n);
            let mut x = Vec::new();
            for _ in 0..20 {
                e.render(BLOCK);
                x.extend_from_slice(&e.output()[..BLOCK]);
            }
            assert!(rms(&x) > 0.005, "{preset:?} note {n}: {}", rms(&x));
        }
    }
}

/// The fundamental of `x` at 48 kHz, 120 to 1200 Hz: the shortest lag whose
/// autocorrelation is near the best, so a strong octave above does not pass
/// for the pitch, nor a period twice as long.
fn period_hz(x: &[f32]) -> f32 {
    let corr = |lag: usize| -> f32 { x.iter().zip(&x[lag..]).map(|(a, b)| a * b).sum() };
    let lags = 40..400;
    let best = lags.clone().map(corr).fold(f32::MIN, f32::max);
    let lag = lags.clone().find(|&l| {
        let c = corr(l);
        c > 0.9 * best && c >= corr(l - 1) && c >= corr(l + 1)
    });
    lag.map_or(0.0, |l| 48_000.0 / l as f32)
}

/// The VL-1 (#723) plays the note's pitch on each of its ten waveforms,
/// finite and bounded, and its octave switch moves it an octave.
#[test]
fn the_vl1_plays_in_tune() {
    let hold = [(Param::VlSustain, 9.0), (Param::VlSustainTime, 9.0)];
    for wave in 0..10 {
        let mut settings = hold.to_vec();
        settings.push((Param::VlWave, wave as f32));
        let x = nes_note(Preset::VlPiano, &settings, 57, 48_000 / BLOCK + 1);
        let second = &x[x.len() - 48_000..];
        let hz = period_hz(&second[..4_800]);
        assert!((hz - 220.0).abs() <= 2.0, "wave {wave}: {hz}");
        assert!(second.iter().all(|v| v.is_finite() && v.abs() < 1.0));
    }
    let mut up = hold.to_vec();
    up.push((Param::VlOctave, 1.0));
    let x = nes_note(Preset::VlPiano, &up, 57, 48_000 / BLOCK + 1);
    let hz = period_hz(&x[x.len() - 4_800..]);
    assert!((hz - 440.0).abs() <= 4.0, "{hz}");
}

/// The Piano decays away while the key is held; the Flute holds until let
/// go, then its release ends it.
#[test]
fn a_vl1_note_ends() {
    let x = nes_note(Preset::VlPiano, &[], 69, 3 * 48_000 / BLOCK);
    assert!(rms(&x[..4_800]) > 0.02, "{}", rms(&x[..4_800]));
    assert!(rms(&x[x.len() - 4_800..]) < 1e-3);
    let mut e = Engine::new(48_000.0);
    e.preset(0, Preset::VlFlute);
    e.note_on(0, 69, 1.0);
    run(&mut e, 20);
    let held = run(&mut e, 200);
    assert!(held > 0.02, "{held}");
    e.note_off(0, 69);
    run(&mut e, 48_000 / BLOCK);
    let tail = run(&mut e, 10);
    assert!(tail < 1e-3, "{tail}");
}

/// With `VlKit` the VL-1 plays a drum track's lanes: Po a low blip of
/// 30 ms, Pi a higher one of 20 ms, Sha a noise of 160 ms.
#[test]
fn the_vl1_kit_plays_from_lanes() {
    let mut e = Engine::new(48_000.0);
    e.set_param(0, Param::MasterGain, 1.0);
    let text = FOUR.replace("track kit drums", "track kit drums VlTone VlKit");
    assert_eq!(load_text(&mut e, &text), Ok(()));
    e.song_play();
    e.song_play();
    let heard = run(&mut e, 48_000 * 3 / 4 / BLOCK);
    assert!(heard > 0.05, "Po at 0.5 s: {heard}");
    let hit = |note: u8| nes_note(Preset::VlKit, &[], note, 300 * 48 / BLOCK);
    let last = |x: &[f32]| {
        x.iter()
            .rposition(|v| v.abs() > 1e-3)
            .map_or(0.0, |i| i as f32 / 48.0)
    };
    let (po, pi, sha) = (hit(36), hit(37), hit(38));
    for (x, ms) in [(&po, 30.0), (&pi, 20.0), (&sha, 160.0)] {
        // The fade is under the threshold a little before the end.
        let end = last(x);
        assert!(end > 0.85 * ms && end < ms + 5.0, "{end} ms, not {ms}");
    }
    let bright = |x: &[f32]| rising(x) as f32 / last(x);
    assert!(bright(&pi) > 3.0 * bright(&po), "Pi is higher than Po");
    assert!(bright(&sha) > bright(&pi), "Sha is noise");
}

/// With `NesKit`, a drum key whose pad holds a sample plays it through the
/// DMC (a sampled kick beside the chip's hats); a key without one plays
/// the chip's drum.
#[test]
fn the_nes_kit_plays_pad_samples_through_the_dmc() {
    let mut e = Engine::new(48_000.0);
    e.set_param(0, Param::MasterGain, 1.0);
    let tone: Vec<f32> = (0..24_000)
        .map(|i| (i as f32 / 48_000.0 * 200.0 * std::f32::consts::TAU).sin() * 0.8)
        .collect();
    let wav = crate::sample::test_wav(48_000, &tone, None);
    e.sample_buffer(wav.len())
        .expect("fits")
        .copy_from_slice(&wav);
    e.load_sample(0).expect("loads");
    e.preset(0, Preset::NesKit);
    e.set_param(0, Param::NesOutput, 2.0);
    e.set_pad(0, 0, crate::padsampler::PadField::Sample, 0.0);
    let hit = |e: &mut Engine, note: u8| {
        e.note_on(0, note, 1.0);
        let mut x = Vec::new();
        for _ in 0..60 {
            e.render(BLOCK);
            x.extend_from_slice(&e.output()[..BLOCK]);
        }
        e.note_off(0, note);
        for _ in 0..200 {
            e.render(BLOCK);
        }
        x
    };
    let kick = hit(&mut e, 36);
    let part = &kick[2_400..7_200];
    let r = rising_past(part, 0.02) as f64 / 0.1;
    assert!((r - 200.0).abs() < 30.0, "the pad's sine: {r}");
    let hat = hit(&mut e, 42);
    assert!(
        rising(&hat) > 4 * rising(&kick[..hat.len()]),
        "the chip's hat"
    );
}

/// A new song's track keeps the strip values its mixer line sets, even on a
/// strip another song's track left: the old values' reset comes first.
#[test]
fn a_new_track_keeps_its_own_strip_values() {
    let mut e = Engine::new(48_000.0);
    let first = "tempo 120\ntrack a synth Sh101\nstrip a: Level 0.9, Send1 0.6, Pan -0.5\n";
    assert_eq!(load_text(&mut e, first), Ok(()));
    let second = "tempo 120\ntrack b synth Sh101\nstrip b: Level 0.3, Send1 0.2, Pan 0.4\n";
    assert_eq!(load_text(&mut e, second), Ok(()));
    let s = e.song_routed(0).expect("routed");
    assert_eq!(e.param_value(s, Param::Level), 0.3);
    assert_eq!(e.param_value(s, Param::Send1), 0.2);
    assert_eq!(e.param_value(s, Param::Pan), 0.4);
}

/// After several songs, a song's mixer is what it is on a fresh engine: a
/// strip new to its track starts from the defaults, not from what an older
/// song left on it.
#[test]
fn songs_loaded_in_turn_leave_no_mix_behind() {
    let read = |name: &str| {
        let path = format!(
            "{}/../../examples/songs/{name}.song",
            env!("CARGO_MANIFEST_DIR")
        );
        std::fs::read_to_string(path).expect("example")
    };
    let song = read("seed-rave");
    let mut fresh = Engine::new(48_000.0);
    assert_eq!(load_text(&mut fresh, &song), Ok(()));
    let mut e = Engine::new(48_000.0);
    for name in [
        "chicago-loop",
        "on-the-run",
        "nes-dynamo",
        "silver-box",
        "patch-bay",
    ] {
        assert_eq!(load_text(&mut e, &read(name)), Ok(()));
    }
    assert_eq!(load_text(&mut e, &song), Ok(()));
    for t in 0..song.lines().filter(|l| l.starts_with("track ")).count() {
        let (a, b) = (fresh.song_routed(t), e.song_routed(t));
        let (Some(a), Some(b)) = (a, b) else {
            panic!("track {t} is routed in both");
        };
        for (p, name) in Param::ALL.iter().filter(|(p, _)| p.is_strip()) {
            assert_eq!(
                fresh.param_value(a, *p),
                e.param_value(b, *p),
                "track {t} {name}"
            );
        }
    }
    for (p, name) in Param::ALL.iter().filter(|(p, _)| p.is_global()) {
        assert_eq!(
            fresh.param_value(0, *p),
            e.param_value(0, *p),
            "master {name}"
        );
    }
}

/// The notes synth 0 starts in each of `bars` bars at 120 BPM, by bar.
fn notes_by_bar(e: &mut Engine, bars: u64) -> Vec<Vec<u8>> {
    let bar = 96_000;
    let mut out = vec![Vec::new(); bars as usize];
    for (f, _, n) in note_starts(e, bars * bar, BLOCK) {
        if let Some(b) = out.get_mut((f / bar) as usize) {
            b.push(n);
        }
    }
    out
}

/// #603: `?first` plays in a scene's first bar, `?last` in its last.
#[test]
fn first_and_last_follow_the_scenes() {
    let mut e = Engine::new(48_000.0);
    let text = "tempo 120\ntrack lead synth\nclip m = lead\n  \"c4?first ~ e4?last ~ g4?notfirst ~ ~ ~\"\n\
                scene a 2: m\nscene b 3: m\narrange a b\n";
    assert_eq!(load_text(&mut e, text), Ok(()));
    e.song_play();
    assert_eq!(
        notes_by_bar(&mut e, 5),
        [vec![60], vec![64, 67], vec![60], vec![67], vec![64, 67]]
    );
}

/// #603: a launched scene's first bar is its first only the first time
/// round; a song taking over on a bar makes that bar a first one.
#[test]
fn first_is_a_launch_once_and_a_new_song() {
    let mut e = Engine::new(48_000.0);
    let text = "tempo 120\ntrack lead synth\nclip m = lead\n  \"c4?first ~ ~ ~\"\n\
                scene a 2: m\narrange a\n";
    assert_eq!(load_text(&mut e, text), Ok(()));
    e.song_launch(0, Quantize::Now);
    assert_eq!(notes_by_bar(&mut e, 4), [vec![60], vec![], vec![], vec![]]);
    let free = "tempo 120\ntrack lead synth\nclip m = lead\n  \"c4?first ~ ~ ~\"\n";
    let mut e = Engine::new(48_000.0);
    assert_eq!(load_text(&mut e, free), Ok(()));
    e.song_play();
    assert_eq!(notes_by_bar(&mut e, 2), [vec![60], vec![]]);
    // Loaded in bar 2, it takes over on bar 3.
    assert_eq!(load_text(&mut e, free), Ok(()));
    assert_eq!(notes_by_bar(&mut e, 2), [vec![60], vec![]]);
}

/// #600-#603 with #588: typed into a playing song, a struct from a clip, an
/// inline euclid, a chance and trig conditions keep their spelling, and play.
#[test]
fn new_mini_notation_keeps_its_typed_text() {
    let mut e = kit(0);
    let text = "tempo 120\ntrack kit drums\ntrack lead synth\n\
                clip beat = kit /16\n  bd x..x..x...x.x...\n\
                clip m = lead   .struct( beat )\n  \"c4?.50  e4?not1:4 [c3,e3](3, 8)?first g4?pre\"\n";
    assert_eq!(load_text(&mut e, "tempo 120\ntrack kit drums\n"), Ok(()));
    e.song_play();
    run(&mut e, 4);
    assert_eq!(load_text(&mut e, text), Ok(()));
    assert_eq!(e.song_text(), text);
    // It takes over on the next bar and plays.
    assert!(run(&mut e, 2 * 96_000 / BLOCK) > 0.0, "it plays");
    assert_eq!(e.song_text(), text);
    let printed = e.song().print();
    assert!(
        printed.contains(
            "clip m = lead .struct(beat)\n  \"c4?0.5 e4?not1:4 [c3,e3](3,8)?first g4?pre\"\n"
        ),
        "{printed}"
    );
}

/// #604: a strummed chord's notes start ms apart after its tick, on the
/// exact sample; a note-off stays on its tick, or comes after a late note.
#[test]
fn a_strum_starts_a_chords_notes_ms_apart() {
    let starts = |method: &str, line: &str, frames: u64| {
        let text = format!("tempo 120\ntrack keys synth\nclip c = keys {method}\n  {line}\n");
        held_changes(&text, frames)
    };
    // 15 ms at 48 kHz is 720 samples.
    let up = starts(".strum(15)", "\"[c4,e4,g4,b4] ~\"", 49_000);
    let on: Vec<(u64, usize)> = up.iter().map(|(s, h)| (*s, h.len())).collect();
    assert_eq!(on, [(0, 1), (720, 2), (1440, 3), (2160, 4), (48_000, 0)]);
    assert_eq!(up[0].1, [60]);
    let down = starts(".strum(-15)", "\"[c4,e4,g4,b4] ~\"", 3_000);
    assert_eq!(down[0], (0, vec![71]));
    assert_eq!(down.len(), 4);
    // A single note stays on its tick.
    assert_eq!(
        starts(".strum(15)", "\"c4 ~\"", 49_000),
        [(0, vec![60]), (48_000, vec![])]
    );
    // Strummed past its own length, a note still ends: nothing hangs.
    let late = starts(".strum(100)", "\"[c4,e4,g4,b4] ~ ~ ~ ~ ~ ~ ~\"", 96_000);
    assert_eq!(late.last().map(|(_, h)| h.len()), Some(0), "{late:?}");
    // The fourth note starts at 300 ms, past the eighth's 250: it still plays.
    assert!(
        late.iter().any(|(s, h)| *s == 14_400 && h.contains(&71)),
        "{late:?}"
    );
}

/// #605: a grace plays its ms before its note, which stays on its tick; one
/// before a bar's first note plays in the bar before, as a lane's flam.
#[test]
fn a_grace_sounds_before_its_note_on_the_beat() {
    // 30 ms at 48 kHz is 1440 samples; the note on beat 2 at 24 000.
    let got = held_changes(
        "tempo 120\ntrack lead synth\nclip m = lead\n  \"~ c4^u ~ ~\"\n",
        49_000,
    );
    assert_eq!(
        got,
        [(22_560, vec![62]), (24_000, vec![60]), (48_000, vec![])]
    );
    // On the first note of each bar: none before the song's first, one
    // in the bar before the second.
    let got = held_changes(
        "tempo 120\ntrack lead synth\nclip m = lead\n  \"c4^l ~ ~ ~\"\n",
        97_000,
    );
    assert_eq!(
        got,
        [
            (0, vec![60]),
            (24_000, vec![]),
            (94_560, vec![58]),
            (96_000, vec![60])
        ]
    );
}

/// #604 and #605 with #588: typed into a playing song, a strum and graces
/// keep their spelling.
#[test]
fn weighted_choices_keep_their_typed_text() {
    // #616 under #588: the song text stays as typed while it plays.
    let mut e = kit(0);
    let text =
        "tempo 120\ntrack lead synth\nclip m = lead\n  \"c4 [e4%3  |  g4] ~ [[c3 a#2]%2 | g2]\"\n";
    assert_eq!(load_text(&mut e, "tempo 120\ntrack lead synth\n"), Ok(()));
    e.song_play();
    run(&mut e, 4);
    assert_eq!(load_text(&mut e, text), Ok(()));
    run(&mut e, 2 * 96_000 / BLOCK);
    assert_eq!(e.song_text(), text);
    assert!(
        e.song()
            .print()
            .contains("\"c4 [e4%3 | g4] ~ [[c3 a#2]%2 | g2]\""),
        "{}",
        e.song().print()
    );
}

#[test]
fn strums_and_graces_keep_their_typed_text() {
    let mut e = kit(0);
    let text = "tempo 120\ntrack lead synth\nclip m = lead  .strum( -15 )\n  \"[c4,e4,g4]  c4^f e4^m ~\"\n";
    assert_eq!(load_text(&mut e, "tempo 120\ntrack lead synth\n"), Ok(()));
    e.song_play();
    run(&mut e, 4);
    assert_eq!(load_text(&mut e, text), Ok(()));
    run(&mut e, 2 * 96_000 / BLOCK);
    assert_eq!(e.song_text(), text);
    assert!(
        e.song()
            .print()
            .contains("clip m = lead .strum(-15)\n  \"[c4,e4,g4] c4^f e4^m ~\"\n"),
        "{}",
        e.song().print()
    );
}

/// The left channel of `text` played for `frames` on a kit.
fn left(text: &str, frames: usize) -> Vec<f32> {
    let mut e = kit(0);
    assert_eq!(load_text(&mut e, text), Ok(()));
    e.song_play();
    let mut out = Vec::new();
    for _ in 0..frames / BLOCK {
        e.render(BLOCK);
        // The block is planar: left, then right.
        out.extend_from_slice(e.output().get(..BLOCK).unwrap_or_default());
    }
    out
}

/// #660: `.room` alone is heard, as in Strudel: with no `master:` line, a
/// tail rings on after the dry kick has died.
#[test]
fn a_room_alone_rings_on() {
    let tail = |method: &str| {
        let text =
            format!("tempo 120\ntrack kit drums\nclip b = kit{method}\n  bd x...............\n");
        let out = left(&text, 76_800);
        // 1 to 1.5 s: the kick at 0 has died, the next is at 2 s.
        out[48_000..72_000].iter().map(|s| s * s).sum::<f32>()
    };
    let (dry, wet) = (tail(""), tail(" .room(0.4)"));
    assert!(dry < 1e-6, "the kick has died: {dry}");
    assert!(wet > 1e-3, "the reverb rings on: {wet}");
}

/// #660: `.delaytime(0.25)` echoes 250 ms after the hit, give or take 1 ms.
#[test]
fn delaytime_sets_the_echo_in_seconds() {
    let song = |method: &str| {
        format!(
            "tempo 120\ntrack kit drums\nclip b = kit .delay(1) .delayfeedback(0){method}\n  bd x...............\n"
        )
    };
    let (echoed, dry) = (
        left(&song(" .delaytime(0.25)"), 120_000),
        left(&song(""), 120_000),
    );
    // The second bar's kick at 2 s, once the echo's time has settled: what
    // differs from the default echo of 300 ms is the new echo.
    let first = (96_000..120_000)
        .find(|&i| (echoed[i] - dry[i]).abs() > 0.01)
        .expect("an echo");
    let at = first as f32 - 96_000.0;
    assert!(
        (at - 12_000.0).abs() <= 48.0,
        "the echo at {} ms",
        at / 48.0
    );
}

/// #709: a Modular voice that mixes stereo pairs plays each on its side:
/// `Mix.fill` of two panned sines puts 440 Hz left and 880 Hz right.
#[test]
fn a_modular_mix_of_panned_voices_keeps_its_sides() {
    let text = "setting duo = Modular ModularBasic\n  SynthDef(\\duo, { |freq = 440, gate = 1|\n      Mix.fill(2, { |k| Pan2.ar(SinOsc.ar(freq * (k + 1)), (k * 2) - 1) }) * 0.2 * EnvGen.kr(Env.asr(0.001, 1, 0.1), gate)\n  }).add;\ntrack d synth duo\nclip a = d\n  \"a4@4\"\n";
    let mut e = Engine::new(48_000.0);
    assert_eq!(load_text(&mut e, text), Ok(()));
    e.song_play();
    let (mut l, mut r) = (Vec::new(), Vec::new());
    for _ in 0..48_000 / 2 / BLOCK {
        e.render(BLOCK);
        let (a, b) = e.output().split_at(BLOCK);
        l.extend_from_slice(a);
        r.extend_from_slice(b);
    }
    // The pitch on each side over the last 0.25 s, by its zero crossings.
    let hz = |x: &[f32]| {
        let tail = x.get(x.len() - 12_000..).unwrap_or_default();
        let crossings = tail
            .windows(2)
            .filter(|w| (w[0] < 0.0) != (w[1] < 0.0))
            .count();
        crossings as f32 * 48_000.0 / (2.0 * tail.len() as f32)
    };
    let (left_hz, right_hz) = (hz(&l), hz(&r));
    assert!((left_hz - 440.0).abs() < 10.0, "left {left_hz} Hz");
    assert!((right_hz - 880.0).abs() < 10.0, "right {right_hz} Hz");
}

/// #699: a fraction of a semitone, and a signal read at each note's start,
/// play between the keys on every pitched model.
#[test]
fn a_fractional_add_plays_between_the_keys() {
    // Models whose patch holds its pitch and crosses zero once a cycle, so
    // `pitch_of` reads it (the SH-101's wobbles, the D-50's crosses more).
    for model in ["Dx7", "Juno106"] {
        let hz = |methods: &str| {
            let mut e = Engine::new(48_000.0);
            let text =
                format!("tempo 120\ntrack lead synth {model}\nclip r = lead{methods}\n  \"a3\"\n");
            assert_eq!(load_text(&mut e, &text), Ok(()), "{text}");
            e.set_param(0, Param::Analog, 0.0);
            e.set_param(0, Param::Cutoff, 400.0);
            e.song_play();
            pitch_of(&left_of(&mut e, 0.5)[4800..])
        };
        let base = hz("");
        let cents = |m: &str| 1200.0 * (hz(m) / base).log2();
        for (m, want) in [
            (" .add(0.5)", 50.0),
            (" .sub(0.25)", -25.0),
            (" .add(1.3)", 130.0),
            (" .add(sine.range(0.2, 0.2))", 20.0),
            (" .sub(perlin.range(0.4, 0.4))", -40.0),
        ] {
            let got = cents(m);
            assert!((got - want).abs() < 1.5, "{model}{m}: {got} cents");
        }
    }
    // A moving signal gives each note its own: a saw over four bars is 0 on
    // the first and a quarter-tone up (0.5 of a semitone) on the third.
    let mut e = Engine::new(48_000.0);
    let text = "tempo 120\ntrack lead synth Dx7\nclip r = lead .add(saw.slow(4))\n  \"a3\"\n";
    assert_eq!(load_text(&mut e, text), Ok(()));
    e.song_play();
    // A bar is 2 s at 120: the first, and the third from 4 s.
    let x = left_of(&mut e, 5.0);
    let (first, third) = (pitch_of(&x[4800..24_000]), pitch_of(&x[196_800..216_000]));
    let cents = 1200.0 * (third / first).log2();
    assert!(
        (cents - 50.0).abs() < 1.5,
        "{cents} cents between bars 1 and 3"
    );
}

/// Seconds of both sides of the master.
fn sides_of(e: &mut Engine, secs: f32) -> (Vec<f32>, Vec<f32>) {
    let (mut l, mut r) = (Vec::new(), Vec::new());
    for _ in 0..(secs * 48_000.0 / BLOCK as f32) as usize {
        e.render(BLOCK);
        l.extend_from_slice(&e.output()[..BLOCK]);
        r.extend_from_slice(&e.output()[BLOCK..]);
        assert!(e.output().iter().all(|x| x.is_finite()));
    }
    (l, r)
}

/// #701: `.jux(m)` plays the line on the left and its copy on the right, on
/// one track; a note on both sides takes a voice on each.
#[test]
fn jux_plays_the_line_left_and_the_copy_right() {
    let play = |model: &str, methods: &str| {
        let mut e = Engine::new(48_000.0);
        let text =
            format!("tempo 120\ntrack lead synth {model}\nclip r = lead{methods}\n  \"a3\"\n");
        assert_eq!(load_text(&mut e, &text), Ok(()), "{text}");
        e.set_param(0, Param::Analog, 0.0);
        e.song_play();
        sides_of(&mut e, 0.5)
    };
    let (l, r) = play("Dx7", " .jux(add(7))");
    let cents = 1200.0 * (pitch_of(&r[4800..]) / pitch_of(&l[4800..])).log2();
    assert!((cents - 700.0).abs() < 2.0, "the right a fifth up: {cents}");
    // The same note both sides: as loud left as right, louder than one side.
    let (l, r) = play("Dx7", " .jux(add(0))");
    let (ll, lr) = (level(&l[4800..]), level(&r[4800..]));
    assert!(ll > 0.01 && (ll - lr).abs() < 0.01 * ll, "{ll} {lr}");
    // An empty copy: the right is silent, the left as loud as the middle.
    let (l, r) = play("Dx7", " .jux(degrade(1))");
    assert!(level(&r[4800..]) < 1.0e-6, "right {}", level(&r[4800..]));
    let (ml, _) = play("Dx7", "");
    let ratio = level(&l[4800..]) / level(&ml[4800..]);
    assert!(
        (ratio - std::f32::consts::SQRT_2).abs() < 0.05,
        "hard left is +3 dB on the left: {ratio}"
    );
    // A Juno keeps its chorus, the left still the louder side.
    let (l, r) = play("Juno106", " .jux(degrade(1))");
    assert!(
        level(&l[4800..]) > 2.0 * level(&r[4800..]),
        "{} {}",
        level(&l[4800..]),
        level(&r[4800..])
    );
    let (dl, dr) = play("Juno106", "");
    assert!(dl != dr, "the Juno's chorus is on");
}

/// #716: a clip's `.slice(n, "…")` plays the parts of its pad's sample it
/// names, through a song: a sample of four tones, `slice(4, "3 0")` plays
/// the fourth tone, then the first.
#[test]
fn a_song_slices_its_pads_sample() {
    let mut e = Engine::new(48_000.0);
    e.set_param(0, Param::MasterGain, 1.0);
    // Four quarters of 0.25 s: 200, 400, 800 and 1600 Hz.
    let tone: Vec<f32> = (0..48_000)
        .map(|i| {
            let hz = 200.0 * f32::from(1u16 << (i / 12_000));
            (i as f32 * hz / 48_000.0 * std::f32::consts::TAU).sin() * 0.9
        })
        .collect();
    let wav = crate::sample::test_wav(48_000, &tone, None);
    e.sample_buffer(wav.len())
        .expect("fits")
        .copy_from_slice(&wav);
    e.load_sample(0).expect("loads");
    let text = "tempo 120\ntrack brk sampler PadSampler PadsLoud\nclip cut = brk .slice(4, \"3 0\")\n  \"c2\"\n";
    assert_eq!(load_text(&mut e, text), Ok(()));
    let synth = e.song_routed(0).expect("routed");
    e.set_pad(synth, 0, crate::padsampler::PadField::Sample, 0.0);
    e.song_play();
    let mut left = Vec::new();
    for _ in 0..96_000 / BLOCK {
        e.render(BLOCK);
        left.extend_from_slice(e.output().get(..BLOCK).unwrap_or_default());
    }
    // The pitch over 0.2 s from `at` seconds, by its zero crossings.
    let hz = |at: f32| {
        let from = (at * 48_000.0) as usize + 480;
        let x = left.get(from..from + 9_600).unwrap_or_default();
        let crossings = x
            .windows(2)
            .filter(|w| (w[0] < 0.0) != (w[1] < 0.0))
            .count();
        crossings as f32 * 48_000.0 / (2.0 * x.len() as f32)
    };
    let (first, second) = (hz(0.0), hz(1.0));
    assert!((first - 1600.0).abs() < 40.0, "slice 3 first: {first} Hz");
    assert!((second - 200.0).abs() < 10.0, "then slice 0: {second} Hz");
    // Each part stops at its end: silence between 0.3 and 0.9 s.
    let quiet = left
        .get(14_400..43_200)
        .unwrap_or_default()
        .iter()
        .fold(0.0f32, |m, x| m.max(x.abs()));
    assert!(quiet < 0.01, "a part stops at its end: {quiet}");
}

/// The pitch over 0.2 s from `at` seconds of `left`, by its zero crossings.
fn hz_at(left: &[f32], at: f32) -> f32 {
    let from = (at * 48_000.0) as usize + 480;
    let x = left.get(from..from + 9_600).unwrap_or_default();
    let crossings = x
        .windows(2)
        .filter(|w| (w[0] < 0.0) != (w[1] < 0.0))
        .count();
    crossings as f32 * 48_000.0 / (2.0 * x.len() as f32)
}

/// A sine of `hz` for `secs` seconds, loaded into sample slot `slot`.
fn load_tone(e: &mut Engine, slot: usize, tone: &[f32]) {
    let wav = crate::sample::test_wav(48_000, tone, None);
    e.sample_buffer(wav.len())
        .expect("fits")
        .copy_from_slice(&wav);
    e.load_sample(slot).expect("loads");
}

/// #730: `.slice(4, irand(4))` plays, at each hit, the part Strudel's
/// `irand(4)` gives at its moment: a new part each hit, each time round.
#[test]
fn a_slice_by_a_signal_picks_a_part_per_hit() {
    let mut e = Engine::new(48_000.0);
    e.set_param(0, Param::MasterGain, 1.0);
    // Four quarters of 0.25 s: 200, 400, 800 and 1600 Hz.
    let tone: Vec<f32> = (0..48_000)
        .map(|i| {
            let hz = 200.0 * f32::from(1u16 << (i / 12_000));
            (i as f32 * hz / 48_000.0 * std::f32::consts::TAU).sin() * 0.9
        })
        .collect();
    load_tone(&mut e, 0, &tone);
    let text = "tempo 120\ntrack brk sampler PadSampler PadsLoud\nclip cut = brk .slice(4, irand(4))\n  \"c2 c2\"\n";
    assert_eq!(load_text(&mut e, text), Ok(()));
    let synth = e.song_routed(0).expect("routed");
    e.set_pad(synth, 0, crate::padsampler::PadField::Sample, 0.0);
    e.song_play();
    let mut left = Vec::new();
    for _ in 0..4 * 48_000 / BLOCK {
        e.render(BLOCK);
        left.extend_from_slice(e.output().get(..BLOCK).unwrap_or_default());
    }
    // A hit each second, half a bar apart over two bars.
    let mut nodes = 0;
    let irand = crate::song::signal::Signal::parse("irand(4)", &mut nodes).expect("parses");
    let mut parts = Vec::new();
    for hit in 0..4u8 {
        let k = irand.sample(f64::from(hit) * 0.5);
        parts.push(k);
        let want = 200.0 * 2f32.powi(k as i32);
        let got = hz_at(&left, f32::from(hit));
        assert!(
            (got - want).abs() < want * 0.03,
            "hit {hit}: part {k}, {got} Hz, not {want}"
        );
    }
    assert!(
        parts.windows(2).any(|w| w[0] != w[1]),
        "the parts change: {parts:?}"
    );
}

/// #621: `.velocity(<signal>)` gives each note the signal's value as it is
/// pressed: `saw.segment(2)` is 0 on the first half bar and 0.5 on the second.
#[test]
fn a_velocity_signal_sets_each_notes_loudness() {
    let mut e = Engine::new(48_000.0);
    e.set_param(0, Param::MasterGain, 1.0);
    let tone: Vec<f32> = (0..24_000)
        .map(|i| (i as f32 * 440.0 / 48_000.0 * std::f32::consts::TAU).sin() * 0.9)
        .collect();
    load_tone(&mut e, 0, &tone);
    let text = "tempo 120\ntrack brk sampler PadSampler PadsLoud\nclip v = brk .velocity(saw.segment(2))\n  \"c2 c2\"\n";
    assert_eq!(load_text(&mut e, text), Ok(()));
    let synth = e.song_routed(0).expect("routed");
    e.set_pad(synth, 0, crate::padsampler::PadField::Sample, 0.0);
    e.song_play();
    let mut left = Vec::new();
    for _ in 0..2 * 48_000 / BLOCK {
        e.render(BLOCK);
        left.extend_from_slice(e.output().get(..BLOCK).unwrap_or_default());
    }
    let peak = |from: usize| {
        left.get(from..from + 12_000)
            .unwrap_or_default()
            .iter()
            .fold(0.0f32, |m, x| m.max(x.abs()))
    };
    let (soft, loud) = (peak(0), peak(48_000));
    assert!(loud > 0.05, "the second hit sounds: {loud}");
    assert!(
        soft < loud * 0.5,
        "the first hit, at the softest, is quieter: {soft} vs {loud}"
    );
}

/// #740: `.clip(<signal>)` sets each note's length as it is pressed:
/// `saw.segment(2)` is 0 (a tick) on the first half bar, 0.5 on the second.
#[test]
fn a_clip_signal_sets_each_notes_length() {
    let mut e = Engine::new(48_000.0);
    e.set_param(0, Param::MasterGain, 1.0);
    let text = "tempo 120\ntrack lead synth Sh101\nstrip lead: Send1 0, Send2 0\nclip v = lead .clip(saw.segment(2))\n  \"c4 c4\"\n";
    assert_eq!(load_text(&mut e, text), Ok(()));
    e.song_play();
    let mut left = Vec::new();
    for _ in 0..2 * 48_000 / BLOCK {
        e.render(BLOCK);
        left.extend_from_slice(e.output().get(..BLOCK).unwrap_or_default());
    }
    // How long each note sounds above a threshold, from its start.
    let sounding = |from: usize| {
        left.get(from..from + 48_000)
            .unwrap_or_default()
            .chunks(480)
            .take_while(|c| c.iter().any(|x| x.abs() > 0.01))
            .count()
    };
    let (short, long) = (sounding(0), sounding(48_000));
    assert!(
        short < long,
        "the first note, a tick long, ends sooner: {short} vs {long} (10 ms each)"
    );
}

/// A Modular sine that sounds while its gate is held and stops within half
/// a millisecond of letting go (#766), playing `line` at `tempo` with
/// `methods` on its clip.
fn gated_sine(tempo: u32, methods: &str, line: &str) -> String {
    format!(
        "tempo {tempo}\nsetting tone = Modular ModularBasic\n  SynthDef(\\tone, {{ |freq = 220, gate = 1|\n      SinOsc.ar(freq) * EnvGen.kr(Env.adsr(0.0005, 0.1, 1, 0.0005), gate) * 0.5\n  }}).add;\ntrack lead synth tone\nstrip lead: Send1 0, Send2 0\nclip a = lead {methods}\n  \"{line}\"\n"
    )
}

/// Seconds from the first sample above the threshold to the last, within
/// the first `within` seconds.
fn sounds_for(left: &[f32], within: f64) -> f64 {
    let end = ((within * 48_000.0) as usize).min(left.len());
    let loud = |x: &f32| x.abs() > 0.01;
    let window = left.get(..end).unwrap_or_default();
    match (window.iter().position(loud), window.iter().rposition(loud)) {
        (Some(a), Some(b)) => (b - a) as f64 / 48_000.0,
        _ => 0.0,
    }
}

/// #766: `.clip(0.1s)` holds a sixteenth 0.1 s to the sample, at 135 BPM
/// (a sixteenth is 0.111 s, a tick 37 ms) and at 70 BPM (0.214 s).
#[test]
fn a_clip_in_seconds_holds_each_note_that_long() {
    let sixteenth = "a4 ~ ~ ~ ~ ~ ~ ~ ~ ~ ~ ~ ~ ~ ~ ~";
    for tempo in [135, 70] {
        for (methods, want) in [(".clip(0.1s)", 0.1), ("", 60.0 / f64::from(tempo) / 4.0)] {
            let mut e = Engine::new(48_000.0);
            e.set_param(0, Param::MasterGain, 1.0);
            assert_eq!(
                load_text(&mut e, &gated_sine(tempo, methods, sixteenth)),
                Ok(())
            );
            e.song_play();
            let mut left = Vec::new();
            for _ in 0..48_000 / BLOCK {
                e.render(BLOCK);
                left.extend_from_slice(e.output().get(..BLOCK).unwrap_or_default());
            }
            let got = sounds_for(&left, 0.5);
            assert!(
                (got - want).abs() < 0.002,
                "{tempo} BPM {methods:?}: held {got:.4} s, want {want:.4} s"
            );
        }
    }
}

/// #766: a note held in seconds lets go when the song stops, not only when
/// the clock reaches its sample, which a stopped clock never does.
#[test]
fn a_note_held_in_seconds_lets_go_on_stop() {
    let mut e = Engine::new(48_000.0);
    e.set_param(0, Param::MasterGain, 1.0);
    assert_eq!(
        load_text(&mut e, &gated_sine(120, ".clip(4s)", "a4")),
        Ok(())
    );
    e.song_play();
    for _ in 0..9_600 / BLOCK {
        e.render(BLOCK);
    }
    assert!(
        e.output().iter().any(|x| x.abs() > 0.01),
        "the note sounds before the stop"
    );
    e.song_stop();
    let mut tail = Vec::new();
    for _ in 0..9_600 / BLOCK {
        e.render(BLOCK);
        tail.extend_from_slice(e.output().get(..BLOCK).unwrap_or_default());
    }
    let last = tail.get(tail.len() - 4_800..).unwrap_or_default();
    assert!(
        last.iter().all(|x| x.abs() < 1e-3),
        "silent 0.1 s after the stop"
    );
}

/// #744: `.penv(12) .pdecay(1)` starts each note an octave up and brings it
/// down to its key over a second, on a Modular sine.
#[test]
fn a_pitch_envelope_bends_each_note_to_its_key() {
    let mut e = Engine::new(48_000.0);
    e.set_param(0, Param::MasterGain, 1.0);
    let text = "tempo 60\nsetting tone = Modular ModularBasic\n  SynthDef(\\tone, { |freq = 220, gate = 1|\n      SinOsc.ar(freq) * EnvGen.kr(Env.adsr(0.001, 0.1, 1, 0.1), gate) * 0.5\n  }).add;\ntrack lead synth tone\nstrip lead: Send1 0, Send2 0\nclip a = lead .penv(12) .pdecay(1)\n  \"a3\"\n";
    assert_eq!(load_text(&mut e, text), Ok(()));
    e.song_play();
    let mut left = Vec::new();
    for _ in 0..2 * 48_000 / BLOCK {
        e.render(BLOCK);
        left.extend_from_slice(e.output().get(..BLOCK).unwrap_or_default());
    }
    let (early, late) = (hz_at(&left, 0.0), hz_at(&left, 1.5));
    assert!(
        (late - 220.0).abs() < 220.0 * 0.03,
        "on its key after the decay: {late}"
    );
    assert!(early > 220.0 * 1.6, "an octave up, coming down: {early}");
}

/// #754: a fast pitch drop follows its line, not a staircase of blocks.
/// `.penv(12) .pdecay(0.05)` on an a6 sine: each cycle's pitch, timed by
/// its zero crossings, stays within 0.2 semitone of the straight drop from
/// an octave up, where a step a block (0.63 semitone) would not.
#[test]
fn a_fast_pitch_drop_has_no_steps() {
    let mut e = Engine::new(48_000.0);
    e.set_param(0, Param::MasterGain, 1.0);
    let text = "tempo 60\nsetting tone = Modular ModularBasic\n  SynthDef(\\tone, { |freq = 220, gate = 1|\n      SinOsc.ar(freq) * EnvGen.kr(Env.adsr(0.0005, 0.1, 1, 0.1), gate) * 0.5\n  }).add;\ntrack lead synth tone\nstrip lead: Send1 0, Send2 0\nclip a = lead .penv(12) .pdecay(0.05)\n  \"a6\"\n";
    assert_eq!(load_text(&mut e, text), Ok(()));
    e.song_play();
    let mut left = Vec::new();
    for _ in 0..4_800 / BLOCK {
        e.render(BLOCK);
        left.extend_from_slice(e.output().get(..BLOCK).unwrap_or_default());
    }
    // Rising zero crossings, to a fraction of a sample.
    let ups: Vec<f64> = left
        .windows(2)
        .enumerate()
        .filter(|(_, w)| w[0] < 0.0 && w[1] >= 0.0)
        .map(|(i, w)| i as f64 + f64::from(w[0] / (w[0] - w[1])))
        .collect();
    let mut worst = 0.0_f64;
    for w in ups.windows(2) {
        let mid = (w[0] + w[1]) / 2.0 / 48_000.0;
        if !(0.002..0.045).contains(&mid) {
            continue;
        }
        let hz = 48_000.0 / (w[1] - w[0]);
        let ideal = 1_760.0 * 2f64.powf(1.0 - mid / 0.05);
        worst = worst.max((12.0 * (hz / ideal).log2()).abs());
    }
    assert!(worst < 0.2, "off the line by {worst:.3} semitone");
}

/// #744: `.lpenv(3)` opens a low cutoff at each note's start and closes it
/// over the decay, the note brighter early than late.
#[test]
fn a_filter_envelope_opens_each_note() {
    let brightness = |method: &str| {
        let mut e = Engine::new(48_000.0);
        e.set_param(0, Param::MasterGain, 1.0);
        let text = format!(
            "tempo 60\ntrack pad synth Juno106 JunoPad\nstrip pad: Send1 0, Send2 0\nclip a = pad .cutoff(300){method}\n  \"a2\"\n"
        );
        assert_eq!(load_text(&mut e, &text), Ok(()));
        e.song_play();
        let mut left = Vec::new();
        for _ in 0..48_000 / BLOCK {
            e.render(BLOCK);
            left.extend_from_slice(e.output().get(..BLOCK).unwrap_or_default());
        }
        // The edge in a window: how much the signal moves sample to sample.
        let edge = |from: usize| -> f32 {
            let x = left.get(from..from + 4_800).unwrap_or_default();
            x.windows(2).map(|w| (w[1] - w[0]).abs()).sum::<f32>()
                / x.iter().map(|v| v.abs()).sum::<f32>().max(1e-9)
        };
        (edge(2_400), edge(36_000))
    };
    let (plain_early, plain_late) = brightness("");
    let (env_early, env_late) = brightness(" .lpenv(3) .lpdecay(0.3)");
    assert!(
        env_early > plain_early * 1.5,
        "opened: {env_early} vs {plain_early}"
    );
    assert!(
        (env_late - plain_late).abs() < plain_late * 0.2,
        "closed again: {env_late} vs {plain_late}"
    );
}

/// #626: a clip's own swing places its off-beats by it, not by the song's:
/// under `swing 75`, `.swing(50)` plays straight, `.swing(67)` in between, and
/// a clip without one swings with the song; the downbeat stays put.
#[test]
fn a_clips_own_swing_places_its_off_beats() {
    let onsets = |method: &str| {
        let mut e = Engine::new(48_000.0);
        e.set_param(0, Param::MasterGain, 1.0);
        let tone: Vec<f32> = (0..600)
            .map(|i| (i as f32 * 1_000.0 / 48_000.0 * std::f32::consts::TAU).sin() * 0.9)
            .collect();
        load_tone(&mut e, 0, &tone);
        let text = format!(
            "tempo 120\nswing 75\ntrack brk sampler PadSampler PadsLoud\nclip a = brk {method}\n  \"c2*4\"\n"
        );
        assert_eq!(load_text(&mut e, &text), Ok(()));
        let synth = e.song_routed(0).expect("routed");
        e.set_pad(synth, 0, crate::padsampler::PadField::Sample, 0.0);
        e.song_play();
        let mut left = Vec::new();
        for _ in 0..48_000 / BLOCK {
            e.render(BLOCK);
            left.extend_from_slice(e.output().get(..BLOCK).unwrap_or_default());
        }
        // Where each hit begins: a loud sample after 1000 quiet ones.
        let mut out = Vec::new();
        let mut quiet = 1_000;
        for (i, x) in left.iter().enumerate() {
            if x.abs() > 0.05 {
                if quiet >= 1_000 {
                    out.push(i);
                }
                quiet = 0;
            } else {
                quiet += 1;
            }
        }
        out
    };
    // "c2*4": quarters, each on an even step, swing moves none of them.
    let near = |got: &[usize], want: &[usize]| {
        got.len() >= want.len() && got.iter().zip(want).all(|(g, w)| g.abs_diff(*w) < 200)
    };
    let song = onsets(".fast(4)");
    assert!(
        near(&song, &[0, 9_000, 12_000, 21_000]),
        "the song's swing: {song:?}"
    );
    let straight = onsets(".fast(4) .swing(50)");
    assert!(
        near(&straight, &[0, 6_000, 12_000, 18_000]),
        "straight: {straight:?}"
    );
    let triplet = onsets(".fast(4) .swing(67)");
    assert!(
        near(&triplet, &[0, 8_040, 12_000, 20_040]),
        "a triplet feel: {triplet:?}"
    );
}

/// #21: `Detune` tunes the whole instrument off by its cents.
#[test]
fn detune_moves_the_whole_instrument() {
    let hz = |cents: f32| {
        let mut e = Engine::new(48_000.0);
        e.set_param(0, Param::MasterGain, 1.0);
        let text = "tempo 60\nsetting tone = Modular ModularBasic\n  SynthDef(\\tone, { |freq = 220, gate = 1|\n      SinOsc.ar(freq) * EnvGen.kr(Env.adsr(0.001, 0.1, 1, 0.1), gate) * 0.5\n  }).add;\ntrack lead synth tone\nstrip lead: Send1 0, Send2 0\nclip a = lead\n  \"a3\"\n";
        assert_eq!(load_text(&mut e, text), Ok(()));
        let synth = e.song_routed(0).expect("routed");
        e.set_param(synth, Param::Detune, cents);
        e.song_play();
        let mut left = Vec::new();
        for _ in 0..48_000 / BLOCK {
            e.render(BLOCK);
            left.extend_from_slice(e.output().get(..BLOCK).unwrap_or_default());
        }
        hz_at(&left, 0.3)
    };
    assert!((hz(0.0) - 220.0).abs() < 2.0, "in tune: {}", hz(0.0));
    let up = hz(50.0);
    assert!(
        (up - 220.0 * 2f32.powf(50.0 / 1200.0)).abs() < 2.0,
        "a quarter tone up: {up}"
    );
}

/// #21: `Humanize` presses each clip note up to its ms late, by the tick and
/// the note: the same every render, 0 on the tick.
#[test]
fn humanize_presses_notes_a_little_late_the_same_every_time() {
    let onsets = |ms: f32| {
        let mut e = Engine::new(48_000.0);
        e.set_param(0, Param::MasterGain, 1.0);
        let tone: Vec<f32> = (0..600)
            .map(|i| (i as f32 * 1_000.0 / 48_000.0 * std::f32::consts::TAU).sin() * 0.9)
            .collect();
        load_tone(&mut e, 0, &tone);
        let text = "tempo 120\ntrack brk sampler PadSampler PadsLoud\nclip a = brk\n  \"c2*8\"\n";
        assert_eq!(load_text(&mut e, text), Ok(()));
        let synth = e.song_routed(0).expect("routed");
        e.set_pad(synth, 0, crate::padsampler::PadField::Sample, 0.0);
        e.set_param(synth, Param::Humanize, ms);
        e.song_play();
        let mut left = Vec::new();
        for _ in 0..96_000 / BLOCK {
            e.render(BLOCK);
            left.extend_from_slice(e.output().get(..BLOCK).unwrap_or_default());
        }
        let mut out = Vec::new();
        let mut quiet = 1_000;
        for (i, x) in left.iter().enumerate() {
            if x.abs() > 0.05 {
                if quiet >= 1_000 {
                    out.push(i);
                }
                quiet = 0;
            } else {
                quiet += 1;
            }
        }
        out
    };
    // Eighths, 12 000 samples apart, over one bar.
    let grid: Vec<usize> = (0..8).map(|k| k * 12_000).collect();
    let on = onsets(0.0);
    assert!(
        on.len() == 8 && on.iter().zip(&grid).all(|(a, b)| a.abs_diff(*b) < 64),
        "on the tick: {on:?}"
    );
    let late = onsets(20.0);
    let offs: Vec<usize> = late
        .iter()
        .zip(&grid)
        .map(|(a, b)| a.saturating_sub(*b))
        .collect();
    assert!(offs.iter().all(|o| *o < 960 + 64), "within 20 ms: {offs:?}");
    assert!(
        late.len() == 8 && offs.iter().filter(|o| **o > 100).count() > 4,
        "most are late: {offs:?}"
    );
    assert!(
        offs.windows(2).any(|w| w[0].abs_diff(w[1]) > 100),
        "and not by one amount: {offs:?}"
    );
    assert_eq!(late, onsets(20.0), "the same every render");
}

/// #730: `.n(irand(2))` on a Pad Sampler's drum clip plays, at each hit, the
/// pad Strudel's `irand(2)` gives at its moment, as Tidal's `n (irand 2)`.
#[test]
fn n_by_a_signal_picks_a_pad_per_hit() {
    let mut e = Engine::new(48_000.0);
    e.set_param(0, Param::MasterGain, 1.0);
    let sine = |hz: f32| -> Vec<f32> {
        (0..14_400)
            .map(|i| (i as f32 * hz / 48_000.0 * std::f32::consts::TAU).sin() * 0.9)
            .collect()
    };
    load_tone(&mut e, 0, &sine(300.0));
    load_tone(&mut e, 1, &sine(1200.0));
    let text = "tempo 120\ntrack kit drums PadSampler PadsLoud\nclip k = kit .n(irand(2))\n  p0 x...x...x...x...\n";
    assert_eq!(load_text(&mut e, text), Ok(()));
    let synth = e.song_routed(0).expect("routed");
    e.set_pad(synth, 0, crate::padsampler::PadField::Sample, 0.0);
    e.set_pad(synth, 1, crate::padsampler::PadField::Sample, 1.0);
    e.song_play();
    let mut left = Vec::new();
    for _ in 0..4 * 48_000 / BLOCK {
        e.render(BLOCK);
        left.extend_from_slice(e.output().get(..BLOCK).unwrap_or_default());
    }
    let mut nodes = 0;
    let irand = crate::song::signal::Signal::parse("irand(2)", &mut nodes).expect("parses");
    let mut pads = Vec::new();
    // A hit each quarter, 0.5 s apart, over four bars' worth of quarters.
    for hit in 0..8u8 {
        let pad = irand.sample(f64::from(hit) / 4.0);
        pads.push(pad);
        let want = if pad == 0.0 { 300.0 } else { 1200.0 };
        let got = hz_at(&left, f32::from(hit) * 0.5);
        assert!(
            (got - want).abs() < want * 0.03,
            "hit {hit}: pad {pad}, {got} Hz, not {want}"
        );
    }
    assert!(
        pads.contains(&0.0) && pads.contains(&1.0),
        "both pads: {pads:?}"
    );
}

/// #717: `.fit()` plays a note's sample over the note's length at the tempo
/// it starts at: half a second of 400 Hz fitted to half a bar lasts 1 s at
/// 120 BPM, an octave down, and 4/3 s after the tempo drops to 90.
#[test]
fn a_fitted_sample_fills_its_note_at_any_tempo() {
    let mut e = Engine::new(48_000.0);
    e.set_param(0, Param::MasterGain, 1.0);
    let tone: Vec<f32> = (0..24_000)
        .map(|i| (i as f32 * 400.0 / 48_000.0 * std::f32::consts::TAU).sin() * 0.9)
        .collect();
    let wav = crate::sample::test_wav(48_000, &tone, None);
    e.sample_buffer(wav.len())
        .expect("fits")
        .copy_from_slice(&wav);
    e.load_sample(0).expect("loads");
    let text =
        "tempo 120\ntrack brk sampler PadSampler PadsLoud\nclip fill = brk .fit()\n  \"c2 ~\"\n";
    assert_eq!(load_text(&mut e, text), Ok(()));
    let synth = e.song_routed(0).expect("routed");
    e.set_pad(synth, 0, crate::padsampler::PadField::Sample, 0.0);
    e.set_pad(synth, 0, crate::padsampler::PadField::OneShot, 1.0);
    e.song_play();
    let mut left = Vec::new();
    let play = |e: &mut Engine, frames: usize, out: &mut Vec<f32>| {
        for _ in 0..frames / BLOCK {
            e.render(BLOCK);
            out.extend_from_slice(e.output().get(..BLOCK).unwrap_or_default());
        }
    };
    // Bar 1 at 120 BPM (2 s), then the tempo drops for bar 2 (8/3 s).
    play(&mut e, 96_000, &mut left);
    e.set_song_tempo(90.0);
    play(&mut e, 128_000, &mut left);
    let last_sound = |from: usize, to: usize| {
        (from..to)
            .rev()
            .find(|&i| left.get(i).is_some_and(|x| x.abs() > 1e-3))
            .unwrap_or(from)
    };
    let first = last_sound(0, 90_000);
    assert!(
        (first as i64 - 48_000).abs() <= 256,
        "ends at {first}, 1 s in"
    );
    // An octave down: 200 Hz over its middle.
    let x = left.get(12_000..36_000).unwrap_or_default();
    let hz = x
        .windows(2)
        .filter(|w| (w[0] < 0.0) != (w[1] < 0.0))
        .count() as f32
        * 48_000.0
        / (2.0 * x.len() as f32);
    assert!((hz - 200.0).abs() < 4.0, "fitted, it plays at {hz} Hz");
    // The next note, at 90 BPM, fills its 4/3 s.
    let second = last_sound(96_000, 220_000) - 96_000;
    assert!(
        (second as i64 - 64_000).abs() <= 512,
        "the refitted note ends at {second}"
    );
}

/// #775: a kit's pads left on a synth let go of their slots when the slots
/// are cleared, so the next song's pack loaded into them is not folded into
/// that song as pad lines.
#[test]
fn a_cleared_slot_leaves_the_pads_that_played_it() {
    let mut e = kit(0);
    let tone: Vec<f32> = (0..4_800).map(|i| (i as f32 / 20.0).sin() * 0.5).collect();
    let wav = crate::sample::test_wav(48_000, &tone, None);
    let load = |e: &mut Engine, source: &[u8]| {
        e.sample_buffer(wav.len())
            .expect("fits")
            .copy_from_slice(&wav);
        e.load_sample(3).expect("loads");
        e.song_buffer(source.len())
            .expect("fits")
            .copy_from_slice(source);
        assert!(e.set_sample_source_from_buffer(3));
    };
    load(&mut e, b"kit/kick");
    // The last song's kit, laid out on synth 0: not a hand's change.
    e.set_pad(0, 0, PadField::Sample, 3.0);
    e.set_pad(0, 0, PadField::Level, 1.5);
    e.settle_pads(0);
    // The next song's synth 0 is a sampler; its pack frees the kit's slot and refills it.
    let text = "track xylo sampler GeneralMidi GmXylophone\n";
    assert_eq!(load_text(&mut e, text), Ok(()));
    e.clear_sample(3);
    assert_eq!(e.pad_value(0, 0, PadField::Sample), -1.0, "the pad let go");
    load(&mut e, b"gm-xylophone/gm-xylophone-01");
    e.fold();
    assert!(!e.song_text().contains("pad "), "{}", e.song_text());
}

/// #728: a pad playing a sample map's sound folds back by its name, the
/// track keeping its map line.
#[test]
fn a_maps_sound_on_a_pad_folds_back_by_name() {
    let mut e = kit(0);
    let text =
        "track brk sampler PadSampler\nsamples brk github:yaxu/clean-breaks\npad brk 1 = amen\n";
    assert_eq!(load_text(&mut e, text), Ok(()));
    let s = e.song_routed(0).expect("routed");
    let tone: Vec<f32> = (0..4_800).map(|i| (i as f32 / 20.0).sin() * 0.5).collect();
    let wav = crate::sample::test_wav(48_000, &tone, None);
    e.sample_buffer(wav.len())
        .expect("fits")
        .copy_from_slice(&wav);
    e.load_sample(3).expect("loads");
    let source = b"amen";
    e.song_buffer(source.len())
        .expect("fits")
        .copy_from_slice(source);
    assert!(
        e.set_sample_source_from_buffer(3),
        "a map's sound is a source"
    );
    e.set_pad(s, 0, PadField::Sample, 3.0);
    e.settle_pads(s);
    assert!(e.song_pad_held(0), "the pad plays its line's sound");
    // Turned by hand: it folds back as amen, the map line kept.
    e.set_pad(s, 0, PadField::Tune, 2.0);
    assert!(e.fold());
    let text = e.song_text().to_string();
    assert!(
        text.contains("samples brk github:yaxu/clean-breaks\npad brk 1 = amen : tune 2\n"),
        "{text}"
    );
}

/// #760: each drum machine's plain kick is as loud as a sample kit's, its
/// loudest 50 ms at −15 dB give or take 1, so the drums stand out.
#[test]
fn drum_machine_kicks_peak_near_minus_18_db() {
    for kit in ["Tr808 Kit808", "Tr909 Kit909"] {
        let text =
            format!("tempo 120\ntrack k drums {kit}\nclip a = k /16\n  bd x...x...x...x...\n");
        // At the app's master gain, not the full scale `left` plays at.
        let mut e = Engine::new(48_000.0);
        assert_eq!(load_text(&mut e, &text), Ok(()));
        e.song_play();
        let mut out = Vec::new();
        for _ in 0..96_000 / BLOCK {
            e.render(BLOCK);
            out.extend_from_slice(e.output().get(..BLOCK).unwrap_or_default());
        }
        let win = 2_400;
        let loudest = out
            .windows(win)
            .step_by(48)
            .map(|w| w.iter().map(|s| s * s).sum::<f32>() / win as f32)
            .fold(0.0, f32::max);
        let db = 10.0 * loudest.log10();
        assert!((db + 18.0).abs() <= 1.0, "{kit}: {db:.1} dB");
    }
}

/// The hi-hat's panel is the box's: amp (the accent), decay, tone and
/// drive, each a knob; the key is TUNE (#783).
#[test]
fn the_hihat_panel_is_its_four_controls() {
    let code = crate::mono::preset::Preset::ModularHihat
        .code()
        .expect("code");
    let p = crate::modular::sc::compile(code).expect("it builds");
    let controls: Vec<_> = p
        .knobs
        .iter()
        .filter(|k| {
            p.modules
                .get(k.module)
                .is_some_and(|m| m.name == "Controls")
        })
        .map(|k| k.name.as_str())
        .collect();
    assert_eq!(controls, ["amp", "decay", "tone", "drive"]);
}

/// One hit of the hi-hat at C4 with its decay, tone and drive: the left
/// channel for 0.6 s, finite and bounded.
fn hihat_hit(decay: f32, tone: f32, drive: f32) -> Vec<f32> {
    let ctl = |i| Param::ctl_param(i).expect("ctl");
    let mut e = Engine::new(48_000.0);
    e.preset(0, crate::mono::preset::Preset::ModularHihat);
    e.set_param(0, ctl(1), decay);
    e.set_param(0, ctl(2), tone);
    e.set_param(0, ctl(3), drive);
    e.note_on(0, 60, 1.0);
    let out = left_of(&mut e, 0.6);
    assert!(out.iter().all(|v| v.is_finite() && v.abs() <= 1.0));
    out
}

/// TONE moves the band-pass down from about 7 kHz to about 4.5 kHz: the
/// hit's zero crossings follow it (#783).
#[test]
fn the_hihat_tone_moves_its_band() {
    let centre = |tone| {
        let out = hihat_hit(0.25, tone, 0.5);
        let early = &out[..4_800];
        early
            .windows(2)
            .filter(|w| (w[0] < 0.0) != (w[1] < 0.0))
            .count() as f32
            / 0.1
            / 2.0
    };
    let (bright, dark) = (centre(0.0), centre(1.0));
    assert!((6_000.0..8_500.0).contains(&bright), "tone 0: {bright} Hz");
    assert!((3_800.0..5_200.0).contains(&dark), "tone 1: {dark} Hz");
}

/// DECAY is the hat's length: closed short, open long, and it is heard
/// (#783).
#[test]
fn the_hihat_decay_is_closed_or_open() {
    let tail = |decay| {
        let out = hihat_hit(decay, 0.5, 0.5);
        let peak = out.iter().fold(0.0_f32, |m, v| m.max(v.abs()));
        assert!(peak > 0.2, "heard: {peak}");
        out.iter()
            .rposition(|v| v.abs() > peak * 0.001)
            .unwrap_or(0) as f32
            / 48_000.0
    };
    let (closed, open) = (tail(0.05), tail(0.8));
    assert!(closed < 0.08, "closed: {closed} s");
    assert!(open > 0.4, "open: {open} s");
}

/// Turned all the way, accent and drive full and the band at its
/// loudest, the hi-hat stays under full scale (#783).
#[test]
fn the_hihat_stays_bounded_turned_up() {
    let ctl = |i| Param::ctl_param(i).expect("ctl");
    let mut e = Engine::new(48_000.0);
    e.preset(0, crate::mono::preset::Preset::ModularHihat);
    e.set_param(0, ctl(0), 1.0);
    e.set_param(0, ctl(2), 1.0);
    e.set_param(0, ctl(3), 1.0);
    e.note_on(0, 60, 1.0);
    let out = left_of(&mut e, 0.3);
    let peak = out.iter().fold(0.0_f32, |m, v| m.max(v.abs()));
    assert!(peak.is_finite() && peak < 1.0, "peak {peak}");
}

/// #792: with a Push connected, CC 71–78 are relative encoders that move a
/// parameter from where it is, a touch plays nothing, and CC 85 plays.
#[test]
fn a_push_turns_relative_encoders_and_its_touch_is_silent() {
    let mut e = Engine::new(48_000.0);
    e.preset(1, Preset::MiniBass);
    e.set_midi_target(1);
    let name = b"Ableton Push User Port";
    e.midi_names_buffer(name.len())
        .unwrap()
        .copy_from_slice(name);
    e.midi_names_set();
    // An MPK listed before it, input 0, and the Push input 1.
    e.midi_names_buffer(b"MPK mini\nAbleton Push".len())
        .unwrap()
        .copy_from_slice(b"MPK mini\nAbleton Push");
    e.midi_names_set();
    // Encoder 5 is the cutoff: clockwise opens it, counter-clockwise closes it.
    e.set_param(1, Param::Cutoff, 632.46);
    e.midi_in_from(1, 0xB0, 75, 3);
    let up = e.param_value(1, Param::Cutoff);
    assert!(up > 632.46, "clockwise opens: {up}");
    e.midi_in_from(1, 0xB0, 75, 127);
    e.midi_in_from(1, 0xB0, 75, 127);
    e.midi_in_from(1, 0xB0, 75, 127);
    assert!(
        e.param_value(1, Param::Cutoff) < 632.46,
        "counter-clockwise closes"
    );
    // Touching an encoder (a note-on of 127, then 0) is ignored, not played.
    e.midi_in_from(1, 0x90, 4, 127);
    e.midi_in_from(1, 0x80, 4, 0);
    // The MPK beside it (input 0), on the same CC, still sends absolute knobs.
    e.set_param(1, Param::Resonance, 0.5);
    e.midi_in_from(0, 0xB0, 71, 64);
    assert!((e.param_value(1, Param::Resonance) - 64.0 / 127.0).abs() < 1.0e-6);
}

/// #795: Live's clock and transport, from its input only. Start plays, a
/// second Start pauses, Stop rewinds; the pulses set the tempo; a Push's
/// pulses on another input do nothing.
#[test]
fn live_masters_the_transport_and_the_tempo() {
    let mut e = Engine::new(48_000.0);
    let names = b"Ableton Push User Port\nIAC Driver Bus 1";
    e.midi_names_buffer(names.len())
        .unwrap()
        .copy_from_slice(names);
    e.midi_names_set();
    // Auto finds the IAC bus, input 1.
    e.midi_in_from(1, 0xFA, 0, 0);
    assert!(e.clock().playing(), "Start plays");
    e.midi_in_from(1, 0xFA, 0, 0);
    assert!(!e.clock().playing(), "a second Start pauses");
    e.midi_in_from(1, 0xFB, 0, 0);
    assert!(e.clock().playing(), "Continue plays on");
    e.render(128);
    e.midi_in_from(1, 0xFC, 0, 0);
    assert!(!e.clock().playing());
    assert_eq!(e.clock().position(), 0, "Stop goes back to the top");
    // Pulses at 100 BPM from input 1 set it; the Push's, doubling them, would not.
    let gap = 48_000.0 * 60.0 / 100.0 / 24.0;
    let mut due = 0.0_f64;
    let mut rendered = 0.0_f64;
    for _ in 0..4000 {
        e.render(128);
        rendered += 128.0;
        while due <= rendered {
            e.midi_in_from(0, 0xF8, 0, 0);
            e.midi_in_from(1, 0xF8, 0, 0);
            due += gap;
        }
    }
    assert!(
        (e.clock().tempo() - 100.0).abs() <= 0.5,
        "{}",
        e.clock().tempo()
    );
    // Off: the master is ignored.
    e.set_midi_clock(-1);
    e.midi_in_from(1, 0xFA, 0, 0);
    assert!(!e.clock().playing());
    // A chosen input that is not the IAC bus: the IAC bus no longer counts.
    e.set_midi_clock(0);
    e.midi_in_from(1, 0xFA, 0, 0);
    assert!(!e.clock().playing());
    e.midi_in_from(0, 0xFA, 0, 0);
    assert!(e.clock().playing());
}
