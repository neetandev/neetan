//! Differences between the chips with an SSG part: the clocks of one tick, the I/O ports and the
//! registers that reach the SSG part.

mod common;

use common::golden_view::SsgChip;
use ymfm_oxide::{
    Ay38910, SSG_GENERATOR_REGISTERS, SSG_REGISTERS, Ym2149, Ym2203, Ym2608, Ym2610, Ym2610b,
    Ymf288,
};

/// Address that sets the prescaler 6 of the FM part.
const PRESCALER_6: u8 = 0x2D;
/// Address that sets the prescaler 3 of the FM part after the prescaler 6.
const PRESCALER_3: u8 = 0x2E;
/// Address that sets the prescaler 2 of the FM part.
const PRESCALER_2: u8 = 0x2F;

#[test]
fn ay_3_8910_and_ym2149_have_ticks_of_8_clocks() {
    assert_eq!(Ay38910::new().sample_clocks(), 8);
    assert_eq!(Ym2149::new().sample_clocks(), 8);
}

#[test]
fn prescaler_selects_the_clocks_of_the_fm_samples_and_the_ssg_ticks() {
    let mut opn = Ym2203::new();
    let mut opna = Ym2608::new();
    for (address, fm_prescaler, ssg_prescaler) in [
        (PRESCALER_6, 6, 4),
        (PRESCALER_3, 3, 2),
        (PRESCALER_2, 2, 1),
        (PRESCALER_3, 2, 1),
        (PRESCALER_6, 6, 4),
    ] {
        opn.write_address(address);
        opna.write_address(address);
        assert_eq!(opn.sample_clocks(), 12 * fm_prescaler);
        assert_eq!(opna.sample_clocks(), 24 * fm_prescaler);
        assert_eq!(opn.ssg_tick_clocks(), 4 * ssg_prescaler);
        assert_eq!(opna.ssg_tick_clocks(), 8 * ssg_prescaler);
    }
}

#[test]
fn ym2610_and_ymf288_have_a_fixed_prescaler() {
    fn check(mut chip: impl SsgChip) {
        for address in [PRESCALER_6, PRESCALER_3, PRESCALER_2] {
            chip.write_register(u16::from(address), 0);
            assert_eq!(chip.sample_clocks(), 144);
            assert_eq!(chip.ssg_tick_clocks(), 32);
        }
    }
    check(Ym2610::new());
    check(Ym2610b::new());
    check(Ymf288::new());
}

/// Writes 0x33 to the ports as inputs and as outputs and returns the values that a chip reads.
macro_rules! port_reads {
    ($chip:expr) => {{
        let mut chip = $chip;
        chip.reset();
        [0x3F, 0xFF].map(|mixer| {
            chip.write_address(0x07);
            chip.write_data(mixer);
            [0x0E, 0x0F].map(|register| {
                chip.write_address(register);
                chip.write_data(0x33);
                chip.read_data()
            })
        })
    }};
}

#[test]
fn every_chip_has_its_own_ports() {
    const LATCH: [u8; 2] = [0x33; 2];
    let mut psg = Ay38910::new();
    let mut ssg = Ym2149::new();
    let mut opn = Ym2203::new();
    assert_eq!(port_reads!(psg.clone()), [[0; 2], LATCH]);
    assert_eq!(port_reads!(ssg.clone()), [[0; 2], LATCH]);
    assert_eq!(port_reads!(opn.clone()), [[0; 2], LATCH]);
    for (port, input) in [(0, 0xA5), (1, 0x5A)] {
        psg.set_io_input(port, input);
        ssg.set_io_input(port, input);
        opn.set_io_input(port, input);
    }
    assert_eq!(port_reads!(psg), [[0xA5, 0x5A], LATCH]);
    assert_eq!(port_reads!(ssg), [[0xA5, 0x5A], LATCH]);
    assert_eq!(port_reads!(opn), [[0xA5, 0x5A], LATCH]);

    assert_eq!(port_reads!(Ym2608::new()), [LATCH; 2]);
    assert_eq!(port_reads!(Ymf288::new()), [[0xFF; 2]; 2]);
    assert_eq!(port_reads!(Ym2610::new()), [[0xFF; 2]; 2]);
    assert_eq!(port_reads!(Ym2610b::new()), [[0xFF; 2]; 2]);
}

/// Checks the writes that reach the SSG part. Returns the number of registers that read back.
macro_rules! check_ssg_writes {
    ($chip:expr) => {{
        let mut chip = $chip;
        chip.reset();
        assert_eq!(chip.take_ssg_write(), None);
        let mut readable = 0;
        for address in 0..=0xFF {
            if (PRESCALER_6..=PRESCALER_2).contains(&address) {
                continue;
            }
            chip.write_address(address);
            chip.write_data(0x15);
            let write = chip
                .take_ssg_write()
                .map(|write| [write.register, write.value]);
            let is_generator = usize::from(address) < SSG_GENERATOR_REGISTERS;
            assert_eq!(write, is_generator.then_some([address, 0x15]));
            assert_eq!(chip.take_ssg_write(), None);
            if usize::from(address) < SSG_REGISTERS && chip.read_data() == 0x15 {
                readable += 1;
            }
            chip.write_data(0x15);
            let repeated = chip.take_ssg_write().map(|write| write.register);
            assert_eq!(repeated, (address == 0x0D).then_some(address));
        }
        chip.write_address(0x08);
        chip.write_data(0x0F);
        chip.reset();
        assert_eq!(chip.take_ssg_write(), None);
        assert_eq!(chip.read_data(), 0);
        readable
    }};
}

#[test]
fn changed_registers_and_envelope_starts_reach_the_ssg_part() {
    // The mixer value selects the input for both ports of the YM2203.
    assert_eq!(check_ssg_writes!(Ym2203::new()), SSG_GENERATOR_REGISTERS);
    assert_eq!(check_ssg_writes!(Ym2608::new()), SSG_REGISTERS);
    assert_eq!(check_ssg_writes!(Ymf288::new()), SSG_GENERATOR_REGISTERS);
    assert_eq!(check_ssg_writes!(Ym2610::new()), SSG_GENERATOR_REGISTERS);
    assert_eq!(check_ssg_writes!(Ym2610b::new()), SSG_GENERATOR_REGISTERS);
}
