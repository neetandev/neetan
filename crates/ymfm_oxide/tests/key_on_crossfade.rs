//! Key-on crossfade of the FM chips.

mod common;

use common::harness::*;
use ymfm_oxide::{
    Y8950, Ym2151, Ym2203, Ym2413, Ym2414, Ym2608, Ym2612, Ymf262, Ymf276, YmfmOutput1,
    YmfmOutput2, YmfmOutput4,
};

/// Length of the crossfade in samples.
const FADE: u16 = 55;

/// Samples up to the first key-off. The chip takes the setup over in the first one.
const NOTE: usize = 311;

/// Samples between a key-off and the next key-on.
const GAP: usize = 5;

/// One step of a register stream.
#[derive(Clone)]
enum Step {
    /// Writes a register. Bit 8 of the address selects the high bank.
    Write(u16, u8),
    /// Generates samples.
    Run(usize),
    /// Lets timer A expire.
    TimerA,
}

use Step::{Run, TimerA, Write};

/// FM chip that plays a register stream.
trait StreamChip {
    fn create() -> Self;
    fn write(&mut self, address: u16, data: u8);
    fn run(&mut self, count: usize) -> Vec<Vec<i32>>;
    fn expire_timer_a(&mut self);
    fn set_fade(&mut self, samples: u16);
}

macro_rules! impl_stream_chip {
    ($chip:ty, $output:ident, $create:expr $(, $write_high:ident)?) => {
        impl StreamChip for $chip {
            fn create() -> Self {
                let mut chip = $create;
                chip.reset();
                chip
            }

            fn write(&mut self, address: u16, data: u8) {
                let [register, bank] = address.to_le_bytes();
                $(
                    if bank != 0 {
                        self.$write_high(register);
                        self.write_data(data);
                        return;
                    }
                )?
                assert_eq!(bank, 0);
                self.write_address(register);
                self.write_data(data);
            }

            fn run(&mut self, count: usize) -> Vec<Vec<i32>> {
                let mut output = vec![$output { data: Default::default() }; count];
                self.generate(&mut output);
                output.iter().map(|sample| sample.data.to_vec()).collect()
            }

            fn expire_timer_a(&mut self) {
                self.timer_expired(0);
            }

            fn set_fade(&mut self, samples: u16) {
                self.set_crossfade_samples(samples);
            }
        }
    };
}

impl_stream_chip!(Ym2203, YmfmOutput1, Self::new());
impl_stream_chip!(Ym2608, YmfmOutput2, Self::new());
impl_stream_chip!(Ym2612, YmfmOutput2, Self::new());
impl_stream_chip!(Ymf276, YmfmOutput2, Self::new());
impl_stream_chip!(Ym2151, YmfmOutput2, Self::new());
impl_stream_chip!(Ym2414, YmfmOutput2, Self::new());
impl_stream_chip!(Y8950, YmfmOutput1, Self::new());
impl_stream_chip!(Ymf262, YmfmOutput4, Self::new(), write_address_hi);

/// Plays a stream with a crossfade of `fade` samples and returns all samples.
fn play<Chip: StreamChip>(steps: &[Step], fade: u16) -> Vec<Vec<i32>> {
    let mut chip = Chip::create();
    chip.set_fade(fade);
    let mut samples = Vec::new();
    for step in steps {
        match step {
            Write(address, data) => chip.write(*address, *data),
            Run(count) => samples.extend(chip.run(*count)),
            TimerA => chip.expire_timer_a(),
        }
    }
    samples
}

/// Register writes of one tone on channel 0 and of its key.
struct Tone {
    setup: Vec<Step>,
    key_on: Step,
    key_off: Step,
}

impl Tone {
    /// First note up to the key-off with the gap behind it.
    fn first_note(&self) -> Vec<Step> {
        let mut steps = self.setup.clone();
        steps.extend([Run(1), self.key_on.clone(), Run(NOTE - 1)]);
        steps.extend([self.key_off.clone(), Run(GAP)]);
        steps
    }

    /// Two notes. The second one starts in the release of the first one.
    fn restart(&self, rest: usize) -> Vec<Step> {
        let mut steps = self.first_note();
        steps.extend([self.key_on.clone(), Run(rest)]);
        steps
    }
}

/// OPN tone. `attack` is the attack rate and `release` the release rate of all operators.
fn opn_tone(algorithm: u8, feedback: u8, attack: u8, release: u8) -> Tone {
    let mut setup = vec![
        Write(0xB0, (feedback << 3) | algorithm),
        Write(0xB4, 0xC0),
        Write(0xA4, 0x22),
        Write(0xA0, 0x69),
    ];
    for operator in [0x00, 0x04, 0x08, 0x0C] {
        setup.extend([
            Write(0x30 + operator, 0x01),
            Write(0x40 + operator, if operator == 0x0C { 0x00 } else { 0x18 }),
            Write(0x50 + operator, attack),
            Write(0x80 + operator, release),
        ]);
    }
    Tone {
        setup,
        key_on: Write(0x28, 0xF0),
        key_off: Write(0x28, 0x00),
    }
}

/// OPM tone with a slow release.
fn opm_tone(algorithm: u8) -> Tone {
    let mut setup = vec![Write(0x20, 0xC0 | (3 << 3) | algorithm), Write(0x28, 0x4A)];
    for operator in [0x00, 0x08, 0x10, 0x18] {
        setup.extend([
            Write(0x40 + operator, 0x01),
            Write(0x60 + operator, if operator == 0x18 { 0x00 } else { 0x18 }),
            Write(0x80 + operator, 0x1F),
            Write(0xE0 + operator, 0x01),
        ]);
    }
    Tone {
        setup,
        key_on: Write(0x08, 0x78),
        key_off: Write(0x08, 0x00),
    }
}

/// OPZ tone with a slow release. `is_fixed` selects the fixed frequency mode.
fn opz_tone(is_fixed: bool) -> Tone {
    let mut setup = vec![Write(0x08, 0x00), Write(0x28, 0x4A), Write(0x30, 0x01)];
    for operator in [0x00, 0x08, 0x10, 0x18] {
        setup.extend([
            Write(0x40 + operator, if is_fixed { 0x35 } else { 0x01 }),
            Write(0x60 + operator, if operator == 0x18 { 0x00 } else { 0x18 }),
            Write(0x80 + operator, if is_fixed { 0x3F } else { 0x1F }),
            Write(0xE0 + operator, 0x01),
        ]);
    }
    setup.push(Write(0x20, 0x80));
    Tone {
        setup,
        key_on: Write(0x20, 0xC0),
        key_off: Write(0x20, 0x80),
    }
}

/// Two operators of an OPL channel with a slow release.
fn opl_operators(channel: u8) -> Vec<Step> {
    (0..2)
        .flat_map(|operator| {
            let offset = u16::from(opl_op_offset(channel, operator));
            [
                Write(0x20 + offset, 0x21),
                Write(0x40 + offset, if operator == 1 { 0x00 } else { 0x18 }),
                Write(0x60 + offset, 0xF0),
                Write(0x80 + offset, 0x01),
            ]
        })
        .collect()
}

/// OPL tone. `algorithm` holds the feedback, the connection and the outputs of register C0.
fn opl_tone(algorithm: u8) -> Tone {
    let mut setup = opl_operators(0);
    setup.extend([Write(0xC0, algorithm), Write(0xA0, 0x41)]);
    Tone {
        setup,
        key_on: Write(0xB0, 0x31),
        key_off: Write(0xB0, 0x11),
    }
}

/// OPL3 tone with four operators.
fn opl3_four_operator_tone() -> Tone {
    let tone = opl_tone(0x30);
    let mut setup = vec![Write(0x105, 0x01), Write(0x104, 0x01), Write(0xC3, 0x30)];
    setup.extend(opl_operators(3));
    setup.extend(tone.setup);
    Tone { setup, ..tone }
}

/// Checks the start and the end of the crossfade of a restarted note.
fn check_restart<Chip: StreamChip>(name: &str, tone: &Tone) {
    let restart = tone.restart(400);
    let mut released = tone.first_note();
    released.push(Run(400));

    let off = play::<Chip>(&restart, 0);
    let on = play::<Chip>(&restart, FADE);
    let old_note = play::<Chip>(&released, 0);
    let key_on = NOTE + GAP;
    let end = key_on + usize::from(FADE);

    assert_eq!(on[..key_on], off[..key_on], "{name}: before the key-on");
    assert_ne!(off[key_on], old_note[key_on], "{name}: the phase jumps");
    assert_eq!(on[key_on], old_note[key_on], "{name}: the old note goes on");
    assert_ne!(on[key_on..end], off[key_on..end], "{name}: the fade");
    assert_eq!(on[end..], off[end..], "{name}: after the fade");
}

/// Verifies the crossfade for all register families with an audible effect.
#[test]
fn a_restarted_note_fades_from_the_old_note_to_the_new_one() {
    for algorithm in 0..8 {
        let tone = opn_tone(algorithm, 5, 0x1F, 0x01);
        check_restart::<Ym2203>("YM2203", &tone);
        check_restart::<Ym2608>("YM2608", &tone);
        check_restart::<Ym2612>("YM2612", &tone);
        check_restart::<Ymf276>("YMF276", &tone);
        check_restart::<Ym2151>("YM2151", &opm_tone(algorithm));
    }
    check_restart::<Ym2414>("YM2414", &opz_tone(false));
    check_restart::<Ym2414>("YM2414 fixed frequency", &opz_tone(true));
    for connection in 0..2 {
        check_restart::<Y8950>("Y8950", &opl_tone(0x06 | connection));
        check_restart::<Ymf262>("YMF262", &opl_tone(0x36 | connection));
    }
    check_restart::<Ymf262>("YMF262 four operators", &opl3_four_operator_tone());
}

/// Verifies that a note after silence keeps its attack.
#[test]
fn a_note_after_silence_has_no_crossfade() {
    let mut steps = opn_tone(0, 5, 0x1F, 0x0F).setup;
    for _ in 0..3 {
        steps.extend([Write(0x28, 0xF0), Run(NOTE), Write(0x28, 0x00), Run(2_000)]);
    }
    let off = play::<Ym2203>(&steps, 0);
    assert!(off.iter().any(|sample| sample[0].abs() > 1_000));
    assert_eq!(play::<Ym2203>(&steps, FADE), off);
}

/// Verifies that a key-off within the fade leaves the state of the next note unchanged.
#[test]
fn a_short_note_with_a_slow_attack_keeps_its_successor_unchanged() {
    let mut steps = opn_tone(7, 7, 0x1F, 0x01).restart(0);
    for operator in [0x00, 0x04, 0x08, 0x0C] {
        steps.extend([
            Write(0x50 + operator, 0x01),
            Write(0x80 + operator, 0x0F),
            Write(0x40 + operator, 0x00),
        ]);
    }
    steps.extend([Run(10), Write(0x28, 0x00), Run(2_000)]);
    steps.extend([Write(0x50, 0x1F), Write(0x28, 0xF0), Run(400)]);
    let off = play::<Ym2203>(&steps, 0);
    let on = play::<Ym2203>(&steps, FADE);
    let end = NOTE + GAP + usize::from(FADE);
    assert_ne!(on[..end], off[..end]);
    assert_eq!(on[end..], off[end..]);
}

/// Verifies that a second restart within the fade continues from the current mix.
#[test]
fn a_restart_within_the_fade_continues_without_a_step() {
    const SECOND: usize = 20;
    let tone = opn_tone(0, 5, 0x1F, 0x01);
    let mut first_restart = tone.restart(SECOND);
    first_restart.push(tone.key_off.clone());
    first_restart.push(Run(1));
    let mut second_restart = first_restart.clone();
    first_restart.push(Run(400));
    second_restart.extend([tone.key_on.clone(), Run(400)]);

    let once = play::<Ym2203>(&first_restart, FADE);
    let twice = play::<Ym2203>(&second_restart, FADE);
    let off = play::<Ym2203>(&second_restart, 0);
    let key_on = NOTE + GAP + SECOND + 1;
    assert_ne!(off[key_on], once[key_on]);
    assert_eq!(twice[key_on], once[key_on]);
    let end = key_on + usize::from(FADE);
    assert_eq!(twice[end..], off[end..]);
}

/// Verifies that the key-ons of the CSM mode have no crossfade.
#[test]
fn csm_key_ons_have_no_crossfade() {
    let mut steps: Vec<Step> = opn_tone(0, 5, 0x1F, 0x01)
        .setup
        .into_iter()
        .map(|step| match step {
            Write(0xA0..=0xB4, _) | Run(_) | TimerA => step,
            Write(address, data) => Write(address + 2, data),
        })
        .collect();
    steps.extend([Write(0xB2, 0x28), Write(0xA6, 0x22), Write(0xA2, 0x69)]);
    steps.extend([Write(0x24, 0xFF), Write(0x25, 0x03), Write(0x27, 0x85)]);
    for _ in 0..4 {
        steps.extend([TimerA, Run(77)]);
    }
    let off = play::<Ym2203>(&steps, 0);
    assert!(off.iter().any(|sample| sample[0].abs() > 1_000));
    assert_eq!(play::<Ym2203>(&steps, FADE), off);
}

/// Verifies that the percussion of the rhythm mode has no crossfade.
#[test]
fn rhythm_channels_have_no_crossfade() {
    let mut steps = Vec::new();
    for channel in 6..9 {
        steps.extend(opl_operators(channel));
        let channel = u16::from(channel);
        steps.extend([Write(0xA0 + channel, 0x41), Write(0xB0 + channel, 0x11)]);
    }
    for _ in 0..4 {
        steps.extend([Write(0xBD, 0x3F), Run(77), Write(0xBD, 0x20), Run(GAP)]);
    }
    let off = play::<Y8950>(&steps, 0);
    assert!(off.iter().any(|sample| sample[0].abs() > 1_000));
    assert_eq!(play::<Y8950>(&steps, FADE), off);
}

/// Verifies a fade on an OPL3 channel that gives its operators to a channel with four operators.
#[test]
fn a_channel_that_joins_a_four_operator_pair_ends_its_fade() {
    let mut steps = vec![Write(0x105, 0x01), Write(0xC3, 0x30), Write(0xA3, 0x41)];
    steps.extend(opl_operators(3));
    steps.extend([Write(0xB3, 0x31), Run(NOTE), Write(0xB3, 0x11), Run(GAP)]);
    steps.extend([Write(0xB3, 0x31), Run(10), Write(0x104, 0x01), Run(400)]);
    let off = play::<Ymf262>(&steps, 0);
    let on = play::<Ymf262>(&steps, FADE);
    let end = NOTE + GAP + usize::from(FADE);
    assert_ne!(on[..end], off[..end]);
    assert_eq!(on[end..], off[end..]);
}

/// Verifies that the YM2413 plays a crossfade setting without a change of a note after silence.
#[test]
fn the_opll_accepts_the_crossfade() {
    let play = |fade| {
        let mut chip: Ym2413 = setup_ym2413();
        chip.set_crossfade_samples(fade);
        setup_opll_channel(&mut chip, 0, 3, 0x40, 0x15, 0);
        generate_2_opll(&mut chip, 2_000)
    };
    let off = play(0);
    assert!(off.iter().any(|sample| sample[0] != 0));
    assert_eq!(play(FADE), off);
}

/// Verifies that a reset ends a running fade.
#[test]
fn a_reset_ends_the_fade() {
    let mut chip = Ym2203::create();
    chip.set_fade(FADE);
    for step in opn_tone(0, 5, 0x1F, 0x01).restart(10) {
        match step {
            Write(address, data) => StreamChip::write(&mut chip, address, data),
            Run(count) => drop(chip.run(count)),
            TimerA => chip.expire_timer_a(),
        }
    }
    chip.reset();
    assert!(chip.run(100).iter().all(|sample| sample[0] == 0));
}
