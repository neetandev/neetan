use common::Bus as _;
use machine_msx::{MainBusView, MsxBus, MsxMachine, MsxModel};

/// VDP VRAM data port.
const VDP_DATA_PORT: u16 = 0x98;
/// VDP control and status port.
const VDP_CONTROL_PORT: u16 = 0x99;
/// V9938 palette port.
const VDP_PALETTE_PORT: u16 = 0x9A;
/// V9938 indirect-register port.
const VDP_INDIRECT_PORT: u16 = 0x9B;
/// First line-interrupt event cycle for display line zero.
const FIRST_LINE_INTERRUPT_CYCLE: u64 = 8_194;
/// First vertical-blank cycle in 212-line mode.
const FIRST_212_LINE_VBLANK_CYCLE: u64 = 54_070;
/// Normal-Z80 cycles in one Japanese NTSC frame.
const FRAME_CYCLES: u64 = 59_736;
/// Command-execute flag in status register two.
const STATUS_COMMAND_EXECUTE: u8 = 0x01;
/// Transfer-ready flag in status register two.
const STATUS_TRANSFER_READY: u8 = 0x80;

/// Writes one VDP register through the control port.
fn write_register(bus: &mut MsxBus, register: u8, value: u8) {
    let mut view = MainBusView { bus };
    view.io_write_byte(VDP_CONTROL_PORT, value);
    view.io_write_byte(VDP_CONTROL_PORT, 0x80 | register);
}

/// Writes one little-endian VDP command word.
fn write_command_word(bus: &mut MsxBus, register: u8, value: u16) {
    write_register(bus, register, value as u8);
    write_register(bus, register + 1, (value >> 8) as u8);
}

/// Selects a CPU VRAM address for reading or writing.
fn select_vram_address(bus: &mut MsxBus, address: u32, write: bool) {
    write_register(bus, 14, (address >> 14) as u8);
    let mut view = MainBusView { bus };
    view.io_write_byte(VDP_CONTROL_PORT, address as u8);
    view.io_write_byte(
        VDP_CONTROL_PORT,
        ((address >> 8) as u8 & 0x3F) | if write { 0x40 } else { 0 },
    );
    if !write {
        let end = bus.current_cycle() + 12;
        run_bus_to(bus, end);
    }
}

/// Writes bytes through the CPU VRAM port.
fn write_vram(bus: &mut MsxBus, address: u32, values: &[u8]) {
    select_vram_address(bus, address, true);
    let mut view = MainBusView { bus };
    for value in values {
        view.io_write_byte(VDP_DATA_PORT, *value);
        let end = view.bus.current_cycle() + 12;
        run_bus_to(view.bus, end);
    }
}

/// Reads one buffered byte through the CPU VRAM port.
fn read_vram(bus: &mut MsxBus, address: u32) -> u8 {
    select_vram_address(bus, address, false);
    MainBusView { bus }.io_read_byte(VDP_DATA_PORT)
}

/// Reads one selected V9938 status register.
fn read_status(bus: &mut MsxBus, status: u8) -> u8 {
    write_register(bus, 15, status);
    MainBusView { bus }.io_read_byte(VDP_CONTROL_PORT)
}

/// Advances a bus and processes every event through one cycle.
fn run_bus_to(bus: &mut MsxBus, end: u64) {
    while bus.current_cycle() < end {
        let next = bus.next_event_cycle().unwrap_or(end).min(end);
        bus.set_current_cycle(next);
        bus.process_events();
    }
}

#[test]
/// MSX2 exposes the complete V9938 I/O and 128 KiB VRAM address space.
fn ports_and_extended_vram_are_visible_only_on_v99x8_models() {
    let mut msx = MsxBus::new(MsxModel::Msx, 48_000);
    let mut msx_view = MainBusView { bus: &mut msx };
    assert_eq!(msx_view.io_read_byte(VDP_PALETTE_PORT), 0xFF);
    assert_eq!(msx_view.io_read_byte(VDP_INDIRECT_PORT), 0xFF);

    let mut msx2 = MsxBus::new(MsxModel::Msx2, 48_000);
    assert_eq!(msx2.display_dimensions(), (568, 240));
    write_register(&mut msx2, 0, 0x06);
    write_register(&mut msx2, 1, 0x40);
    write_vram(&mut msx2, 0x1FFFF, &[0xA5, 0x5A]);
    assert_eq!(read_vram(&mut msx2, 0x1FFFF), 0xA5);
    assert_eq!(read_vram(&mut msx2, 0), 0x5A);

    write_register(&mut msx2, 17, 14);
    MainBusView { bus: &mut msx2 }.io_write_byte(VDP_INDIRECT_PORT, 7);
    write_vram(&mut msx2, 0x1C000, &[0x3C]);
    assert_eq!(read_vram(&mut msx2, 0x1C000), 0x3C);
}

#[test]
/// Enabling a line interrupt after its phase waits until the next frame.
fn late_line_interrupt_enable_does_not_consume_a_disabled_event() {
    let mut bus = MsxBus::new(MsxModel::Msx2, 48_000);
    write_register(&mut bus, 19, 0);
    run_bus_to(&mut bus, FIRST_LINE_INTERRUPT_CYCLE);
    assert!(!bus.has_irq());
    assert_eq!(read_status(&mut bus, 1) & 1, 1);
    assert!(!bus.has_irq());

    write_register(&mut bus, 0, 0x10);
    assert!(!bus.has_irq());
    run_bus_to(&mut bus, FIRST_LINE_INTERRUPT_CYCLE + FRAME_CYCLES - 1);
    assert!(!bus.has_irq());
    run_bus_to(&mut bus, FIRST_LINE_INTERRUPT_CYCLE + FRAME_CYCLES);
    assert!(bus.has_irq());
    assert_eq!(read_status(&mut bus, 1) & 1, 1);
    assert!(!bus.has_irq());
}

/// Returns the first cycle at which one scanline passes the vertical phase.
fn vertical_phase_cycle(line: u64) -> u64 {
    (line * 1_368 + 202).div_ceil(6)
}

/// Returns a bus at its second frame in a bitmap mode with one line count and display adjustment.
fn adjusted_display_bus(register_nine: u8, register_eighteen: u8) -> MsxBus {
    let mut bus = MsxBus::new(MsxModel::Msx2, 48_000);
    write_register(&mut bus, 0, 0x06);
    write_register(&mut bus, 9, register_nine);
    write_register(&mut bus, 18, register_eighteen);
    run_bus_to(&mut bus, FRAME_CYCLES);
    read_status(&mut bus, 0);
    bus
}

#[test]
/// A VBlank handler that alternates the vertical adjust gets one VBlank in each frame.
fn alternating_vertical_adjust_keeps_one_vblank_per_frame() {
    const FRAMES: u64 = 8;

    for (register_nine, neutral_start, lines) in [(0x00, 35, 192), (0x80, 25, 212)] {
        let mut bus = adjusted_display_bus(register_nine, 0x00);
        let mut adjust = 0x00;
        let mut vblank_cycles = Vec::new();
        while bus.current_cycle() < (FRAMES + 1) * FRAME_CYCLES {
            let next = bus.next_event_cycle().unwrap();
            run_bus_to(&mut bus, next);
            if bus.vdp_status() & 0x80 != 0 {
                vblank_cycles.push(bus.current_cycle());
                assert_eq!(read_status(&mut bus, 0) & 0x80, 0x80);
                adjust ^= 0x80;
                write_register(&mut bus, 18, adjust);
            }
        }
        let expected: Vec<u64> = (1..=FRAMES)
            .map(|frame| {
                let offset = if frame % 2 == 0 { 8 } else { 0 };
                vertical_phase_cycle(frame * 262 + neutral_start + offset + lines)
            })
            .collect();
        assert_eq!(vblank_cycles, expected, "{lines} lines");
    }
}

#[test]
/// A vertical adjust write takes effect at the start of the next frame.
fn vertical_adjust_write_takes_effect_at_the_next_frame() {
    let mut bus = adjusted_display_bus(0x80, 0x00);
    write_register(&mut bus, 18, 0x83);
    assert_eq!(bus.vdp_render_state().active_start_line(), 25);
    assert_eq!(bus.vdp_render_state().register(18), 0x83);
    run_bus_to(&mut bus, 2 * FRAME_CYCLES);
    assert_eq!(bus.vdp_render_state().active_start_line(), 33);
}

#[test]
/// The frame flag rises at the display end, shifted up to 7 and down from 8 by the adjust.
fn frame_flag_rises_at_the_adjusted_display_end() {
    for (register_nine, neutral_start, lines) in [(0x00, 35, 192), (0x80, 25, 212)] {
        for (register_eighteen, offset) in [(0x00, 0), (0x10, -1), (0x70, -7), (0x80, 8), (0xF0, 1)]
        {
            let start = 262 + (neutral_start + offset) as u64;
            let mut bus = adjusted_display_bus(register_nine, register_eighteen);
            run_bus_to(&mut bus, vertical_phase_cycle(start + lines) - 1);
            assert_eq!(bus.vdp_status() & 0x80, 0, "R#18 {register_eighteen:#04X}");
            run_bus_to(&mut bus, vertical_phase_cycle(start + lines));
            assert_eq!(
                bus.vdp_status() & 0x80,
                0x80,
                "R#18 {register_eighteen:#04X}"
            );
        }
    }
}

#[test]
/// The vertical retrace status covers every line outside the adjusted display window.
fn vertical_retrace_follows_the_adjusted_display_window() {
    for (register_nine, neutral_start, lines) in [(0x00, 35, 192), (0x80, 25, 212)] {
        for (register_eighteen, offset) in [(0x00, 0), (0x10, -1), (0x70, -7), (0x80, 8), (0xF0, 1)]
        {
            let start = 262 + (neutral_start + offset) as u64;
            let mut bus = adjusted_display_bus(register_nine, register_eighteen);
            for (cycle, retrace) in [
                (vertical_phase_cycle(start - 1) - 1, 0x40),
                (vertical_phase_cycle(start - 1), 0x00),
                (vertical_phase_cycle(start + lines) - 1, 0x00),
                (vertical_phase_cycle(start + lines), 0x40),
            ] {
                run_bus_to(&mut bus, cycle);
                let context = format!("{lines} lines, R#18 {register_eighteen:#04X}, {cycle}");
                assert_eq!(read_status(&mut bus, 2) & 0x40, retrace, "{context}");
            }
        }
    }
}

/// Display modes and adjustments that shift the right border, with its master tick.
const RIGHT_BORDER_CASES: [(u8, u8, u8, u64); 8] = [
    (0x06, 0x00, 0x00, 1_282),
    (0x06, 0x07, 0x00, 1_254),
    (0x06, 0x08, 0x00, 1_314),
    (0x06, 0x00, 0x08, 1_298),
    (0x06, 0x08, 0x08, 1_330),
    (0x00, 0x00, 0x00, 1_254),
    (0x00, 0x07, 0x00, 1_226),
    (0x00, 0x08, 0x08, 1_302),
];

/// Returns the register one value of a right border case: Text 1 or a bitmap mode.
fn right_border_register_one(register_zero: u8) -> u8 {
    if register_zero == 0x00 { 0x10 } else { 0x00 }
}

#[test]
/// The line interrupt and the polled line flag rise at the same right border cycle.
fn line_interrupt_and_polled_flag_share_the_right_border() {
    const MATCH_LINE: u64 = 262 + 35 + 10;

    for (register_zero, register_eighteen, register_twenty_five, tick) in RIGHT_BORDER_CASES {
        let context = format!(
            "R#0 {register_zero:#04X}, R#18 {register_eighteen:#04X}, \
             R#25 {register_twenty_five:#04X}"
        );
        let mut bus = MsxBus::new(MsxModel::Msx2Plus, 48_000);
        write_register(&mut bus, 19, 10);
        write_register(&mut bus, 0, register_zero | 0x10);
        write_register(&mut bus, 1, right_border_register_one(register_zero));
        write_register(&mut bus, 18, register_eighteen);
        write_register(&mut bus, 25, register_twenty_five);
        let cycle = (MATCH_LINE * 1_368 + tick).div_ceil(6);
        run_bus_to(&mut bus, 262 * 1_368 / 6);
        read_status(&mut bus, 1);
        run_bus_to(&mut bus, cycle - 1);
        assert!(!bus.has_irq(), "{context}");
        run_bus_to(&mut bus, cycle);
        assert!(bus.has_irq(), "{context}");

        write_register(&mut bus, 0, register_zero);
        run_bus_to(&mut bus, cycle + FRAME_CYCLES - 1);
        assert_eq!(read_status(&mut bus, 1) & 1, 0, "{context}");
        run_bus_to(&mut bus, cycle + FRAME_CYCLES);
        assert_eq!(read_status(&mut bus, 1) & 1, 1, "{context}");
    }
}

/// Runs to one cycle and returns every cycle at which an acknowledged line interrupt rose.
fn line_interrupt_cycles(bus: &mut MsxBus, end: u64) -> Vec<u64> {
    let mut cycles = Vec::new();
    while bus.current_cycle() < end {
        let next = bus.next_event_cycle().unwrap_or(end).min(end);
        run_bus_to(bus, next);
        if bus.has_irq() {
            cycles.push(bus.current_cycle());
            read_status(bus, 1);
        }
    }
    cycles
}

/// Returns the cycle of one master tick within a scanline.
fn line_tick_cycle(line: u64, tick: u64) -> u64 {
    (line * 1_368 + tick).div_ceil(6)
}

/// Returns a bus at its second frame with an enabled interrupt on one display line.
fn line_interrupt_bus(display_line: u8, setup: &[(u8, u8)]) -> MsxBus {
    let mut bus = MsxBus::new(MsxModel::Msx2Plus, 48_000);
    write_register(&mut bus, 19, display_line);
    for (register, value) in setup {
        write_register(&mut bus, *register, *value);
    }
    run_bus_to(&mut bus, FRAME_CYCLES);
    read_status(&mut bus, 1);
    bus
}

/// Asserts one interrupt a frame around a border shift: first at the old and then at the new tick.
fn assert_border_shift_keeps_the_match(
    setup: &[(u8, u8)],
    (register, value): (u8, u8),
    old_tick: u64,
    new_tick: u64,
) {
    const MATCH_LINE: u64 = 262 + 35 + 10;

    let old_cycle = line_tick_cycle(MATCH_LINE, old_tick);
    let new_cycle = line_tick_cycle(MATCH_LINE, new_tick);
    let first_write = old_cycle.min(new_cycle) - 3;
    let last_write = old_cycle.max(new_cycle) + 3;
    for write_cycle in first_write..=last_write {
        let mut bus = line_interrupt_bus(10, setup);
        let mut cycles = line_interrupt_cycles(&mut bus, write_cycle);
        write_register(&mut bus, register, value);
        cycles.extend(line_interrupt_cycles(&mut bus, 3 * FRAME_CYCLES));
        assert_eq!(
            cycles,
            [old_cycle, new_cycle + FRAME_CYCLES],
            "R#{register} {value:#04X} at {write_cycle}"
        );
    }
}

#[test]
/// A horizontal adjust write keeps the pending line match and applies to the next one.
fn horizontal_adjust_write_keeps_the_pending_line_interrupt() {
    assert_border_shift_keeps_the_match(&[(0, 0x16)], (18, 0x01), 1_282, 1_278);
    assert_border_shift_keeps_the_match(&[(0, 0x16)], (18, 0x07), 1_282, 1_254);
    assert_border_shift_keeps_the_match(&[(0, 0x16), (18, 0x01)], (18, 0x00), 1_278, 1_282);
}

#[test]
/// A YJK write keeps the pending line match and applies to the next one.
fn yjk_write_keeps_the_pending_line_interrupt() {
    assert_border_shift_keeps_the_match(&[(0, 0x16), (25, 0x08)], (25, 0x00), 1_298, 1_282);
    assert_border_shift_keeps_the_match(&[(0, 0x16)], (25, 0x08), 1_282, 1_298);
}

#[test]
/// A text mode switch keeps the pending line match and applies to the next one.
fn text_mode_switch_keeps_the_pending_line_interrupt() {
    assert_border_shift_keeps_the_match(&[(0, 0x10)], (1, 0x10), 1_282, 1_254);
    assert_border_shift_keeps_the_match(&[(0, 0x10), (1, 0x10)], (1, 0x00), 1_254, 1_282);
}

#[test]
/// The frame start keeps a line match that is pending in the last physical line.
fn frame_start_keeps_the_pending_line_interrupt() {
    const LAST_LINE: u64 = 262 + 261;

    for (old_adjust, new_adjust, old_tick, new_tick) in [
        (0x08, 0x00, 1_314, 1_282),
        (0x08, 0x07, 1_314, 1_254),
        (0x00, 0x08, 1_282, 1_314),
        (0x07, 0x08, 1_254, 1_314),
    ] {
        let mut bus = line_interrupt_bus(226, &[(0, 0x16), (18, old_adjust)]);
        write_register(&mut bus, 18, new_adjust);
        assert_eq!(
            line_interrupt_cycles(&mut bus, 3 * FRAME_CYCLES),
            [
                line_tick_cycle(LAST_LINE, old_tick),
                line_tick_cycle(LAST_LINE + 262, new_tick),
            ],
            "R#18 {old_adjust:#04X} to {new_adjust:#04X}"
        );
    }
}

#[test]
/// An interrupt line or scroll write recalculates the line match within the frame.
fn interrupt_line_write_fires_at_the_later_line_of_the_same_frame() {
    const FIRST_LINE: u64 = 262 + 35 + 10;
    const LATER_LINE: u64 = 262 + 35 + 60;

    for (register, value) in [(19, 60), (23, 206)] {
        for (write_line, first) in [(FIRST_LINE - 5, false), (FIRST_LINE + 5, true)] {
            let mut bus = line_interrupt_bus(10, &[(0, 0x16)]);
            let mut cycles = line_interrupt_cycles(&mut bus, line_tick_cycle(write_line, 0));
            write_register(&mut bus, register, value);
            cycles.extend(line_interrupt_cycles(&mut bus, 2 * FRAME_CYCLES));
            let mut expected = vec![line_tick_cycle(LATER_LINE, 1_282)];
            if first {
                expected.insert(0, line_tick_cycle(FIRST_LINE, 1_282));
            }
            assert_eq!(cycles, expected, "R#{register} at line {write_line}");
        }
    }
}

#[test]
/// A line count write recalculates the line match until the display start in force before it.
fn line_count_write_recalculates_the_match_before_the_display_start() {
    const DISPLAY_START_TICK: u64 = 202;

    for (old_value, new_value, old_start, new_start) in [
        (0x00, 0x80, 262 + 35, 262 + 25),
        (0x80, 0x00, 262 + 25, 262 + 35),
    ] {
        let display_start = line_tick_cycle(old_start, DISPLAY_START_TICK);
        let mut write_cycles = vec![
            line_tick_cycle(261, 1_300),
            line_tick_cycle(262 + 20, 0),
            display_start - 1,
            display_start,
            line_tick_cycle(262 + 36, 0),
        ];
        write_cycles.extend((262 + 25..262 + 35).map(|line| line_tick_cycle(line, 600)));
        for write_cycle in write_cycles {
            let first_start = if write_cycle < display_start {
                new_start
            } else {
                old_start
            };
            let mut bus = MsxBus::new(MsxModel::Msx2, 48_000);
            write_register(&mut bus, 19, 10);
            write_register(&mut bus, 9, old_value);
            write_register(&mut bus, 0, 0x16);
            run_bus_to(&mut bus, line_tick_cycle(260, 0));
            read_status(&mut bus, 1);
            let mut cycles = line_interrupt_cycles(&mut bus, write_cycle);
            write_register(&mut bus, 9, new_value);
            cycles.extend(line_interrupt_cycles(&mut bus, 3 * FRAME_CYCLES));
            assert_eq!(
                cycles,
                [
                    line_tick_cycle(first_start + 10, 1_282),
                    line_tick_cycle(new_start + 10 + 262, 1_282),
                ],
                "R#9 {new_value:#04X} at {write_cycle}"
            );
        }
    }
}

#[test]
/// The fastest line interrupt handler changes the line after the match and keeps the match line.
fn line_interrupt_handler_write_starts_at_the_next_line() {
    const HANDLER_ADDRESS: usize = 0x38;
    const MATCH_ROW: usize = 35 + 10 - 18;
    const ROW_BYTES: usize = 568 * 4;

    for (register_zero, register_eighteen, register_twenty_five, _) in RIGHT_BORDER_CASES {
        let mut program = vec![0x31, 0x00, 0xF0]; // LD SP,0xF000
        for (register, value) in [
            (25, register_twenty_five),
            (18, register_eighteen),
            (19, 10),
            (1, right_border_register_one(register_zero)),
            (0, register_zero | 0x10),
        ] {
            program.extend([0x3E, value, 0xD3, 0x99]); // LD A,value ; OUT (0x99),A
            program.extend([0x3E, 0x80 | register, 0xD3, 0x99]); // LD A,register ; OUT (0x99),A
        }
        program.extend([0xED, 0x56]); // IM 1
        program.extend([0x3E, 0x02, 0xD3, 0x99]); // LD A,0x02 ; OUT (0x99),A
        program.extend([0x3E, 0x87, 0xFB, 0x76]); // LD A,0x87 ; EI ; HALT
        assert!(program.len() <= HANDLER_ADDRESS);
        program.resize(HANDLER_ADDRESS, 0x00);
        program.extend([0xD3, 0x99, 0x76]); // OUT (0x99),A ; HALT

        let mut bus = MsxBus::new(MsxModel::Msx2Plus, 48_000);
        bus.load_synthetic_program(&program).unwrap();
        let main_cpu = cpu_z80::Z80::new(bus.cpu_clock_hz());
        let mut machine = MsxMachine::new(main_cpu, bus);
        machine.run_for(FRAME_CYCLES);
        let framebuffer = machine.bus.display_framebuffer();
        let row = |index: usize| &framebuffer[index * ROW_BYTES..(index + 1) * ROW_BYTES];
        let context = format!(
            "R#0 {register_zero:#04X}, R#18 {register_eighteen:#04X}, \
             R#25 {register_twenty_five:#04X}"
        );
        assert!(row(MATCH_ROW) == row(MATCH_ROW - 1), "{context}");
        assert!(row(MATCH_ROW + 1) != row(MATCH_ROW), "{context}");
        assert!(row(MATCH_ROW + 2) == row(MATCH_ROW + 1), "{context}");
    }
}

#[test]
/// The line count bit sets picture end, retrace and counter limit in every display mode.
fn line_count_bit_applies_to_every_display_mode() {
    for (register_zero, register_one) in [
        (0x00, 0x00),
        (0x00, 0x08),
        (0x00, 0x10),
        (0x02, 0x00),
        (0x04, 0x00),
        (0x04, 0x10),
        (0x06, 0x00),
        (0x0E, 0x00),
    ] {
        for (register_nine, start, lines, reset_line) in
            [(0x00, 35, 192, 235u8), (0x80, 25, 212, 245)]
        {
            let context = format!("R#0 {register_zero:#04X}, R#1 {register_one:#04X}, {lines}");
            let mut bus = adjusted_display_bus(register_nine, 0x00);
            write_register(&mut bus, 0, register_zero);
            write_register(&mut bus, 1, register_one);
            assert_eq!(bus.vdp_render_state().active_lines(), lines, "{context}");
            let display_end = vertical_phase_cycle(262 + start + u64::from(lines));
            run_bus_to(&mut bus, display_end - 1);
            assert_eq!(bus.vdp_status() & 0x80, 0, "{context}");
            assert_eq!(read_status(&mut bus, 2) & 0x40, 0, "{context}");
            run_bus_to(&mut bus, display_end);
            assert_eq!(bus.vdp_status() & 0x80, 0x80, "{context}");
            assert_eq!(read_status(&mut bus, 2) & 0x40, 0x40, "{context}");

            for (display_line, expected) in [(reset_line - 1, true), (reset_line, false)] {
                write_register(&mut bus, 0, register_zero);
                write_register(&mut bus, 19, display_line);
                write_register(&mut bus, 0, register_zero | 0x10);
                let end = bus.current_cycle() + 2 * FRAME_CYCLES;
                run_bus_to(&mut bus, end);
                assert_eq!(bus.has_irq(), expected, "line {display_line}, {context}");
            }
        }
    }
}

#[test]
/// An interrupt line at or past the counter reset matches neither the flag nor the interrupt.
fn interrupt_line_past_the_counter_reset_never_matches() {
    for (register_nine, reset_line) in [(0x00, 235u8), (0x80, 245)] {
        for register_eighteen in [0x00, 0x70, 0x80] {
            for scroll in [0u8, 30] {
                for (display_line, expected) in
                    [(0, 1), (reset_line - 1, 1), (reset_line, 0), (u8::MAX, 0)]
                {
                    let context = format!(
                        "line {display_line}, scroll {scroll}, R#9 {register_nine:#04X}, \
                         R#18 {register_eighteen:#04X}"
                    );
                    let mut bus = MsxBus::new(MsxModel::Msx2, 48_000);
                    write_register(&mut bus, 0, 0x06);
                    write_register(&mut bus, 9, register_nine);
                    write_register(&mut bus, 18, register_eighteen);
                    write_register(&mut bus, 23, scroll);
                    write_register(&mut bus, 19, display_line.wrapping_add(scroll));
                    let mut matches = 0;
                    for line in 262..524u64 {
                        run_bus_to(&mut bus, (line * 1_368 + 1_290).div_ceil(6));
                        matches += read_status(&mut bus, 1) & 1;
                    }
                    assert_eq!(matches, expected, "flag, {context}");

                    write_register(&mut bus, 0, 0x16);
                    run_bus_to(&mut bus, 4 * FRAME_CYCLES);
                    assert_eq!(bus.has_irq(), expected == 1, "interrupt, {context}");
                }
            }
        }
    }
}

#[test]
/// A register write at the line interrupt cycle keeps the due line interrupt.
fn register_write_at_the_line_interrupt_cycle_keeps_the_interrupt() {
    for (register, value) in [
        (0, 0x12),
        (1, 0x40),
        (9, 0x80),
        (18, 0x10),
        (19, 5),
        (23, 5),
    ] {
        for delay in 0..12 {
            let mut bus = MsxBus::new(MsxModel::Msx2, 48_000);
            write_register(&mut bus, 0, 0x10);
            run_bus_to(&mut bus, FIRST_LINE_INTERRUPT_CYCLE - 1);
            assert!(!bus.has_irq());

            bus.set_current_cycle(FIRST_LINE_INTERRUPT_CYCLE + delay);
            write_register(&mut bus, register, value);
            bus.process_events();
            assert!(bus.has_irq(), "register {register} delay {delay}");
        }
    }
}

#[test]
/// A register write at the VBlank cycle keeps the due vertical interrupt.
fn register_write_at_the_vblank_cycle_keeps_the_interrupt() {
    for (register, value) in [
        (0, 0x16),
        (1, 0x60),
        (9, 0x00),
        (18, 0x10),
        (19, 5),
        (23, 5),
    ] {
        for delay in 0..12 {
            let mut bus = MsxBus::new(MsxModel::Msx2, 48_000);
            write_register(&mut bus, 0, 0x06);
            write_register(&mut bus, 1, 0x20);
            write_register(&mut bus, 9, 0x80);
            run_bus_to(&mut bus, FIRST_212_LINE_VBLANK_CYCLE - 1);
            assert!(!bus.has_irq());

            bus.set_current_cycle(FIRST_212_LINE_VBLANK_CYCLE + delay);
            write_register(&mut bus, register, value);
            bus.process_events();
            assert!(bus.has_irq(), "register {register} delay {delay}");
        }
    }
}

#[test]
/// A program that rewrites the mode register around the line match never loses the interrupt.
fn program_write_across_the_line_interrupt_keeps_the_interrupt() {
    const FIRST_SLED_NOPS: usize = 1_612;

    for nops in FIRST_SLED_NOPS..FIRST_SLED_NOPS + 20 {
        let mut program = vec![
            0xF3, // DI
            0x3E, 0x10, // LD A,0x10
            0xD3, 0x99, // OUT (0x99),A
            0x3E, 0x80, // LD A,0x80
            0xD3, 0x99, // OUT (0x99),A
            0x3E, 0x12, // LD A,0x12
            0xD3, 0x99, // OUT (0x99),A
            0x3E, 0x80, // LD A,0x80
        ];
        program.resize(program.len() + nops, 0x00);
        program.extend([0xD3, 0x99, 0x76]); // OUT (0x99),A ; HALT

        let mut bus = MsxBus::new(MsxModel::Msx2, 48_000);
        bus.load_synthetic_program(&program).unwrap();
        let main_cpu = cpu_z80::Z80::new(bus.cpu_clock_hz());
        let mut machine = MsxMachine::new(main_cpu, bus);
        machine.run_for(FIRST_LINE_INTERRUPT_CYCLE + 3 * 228);
        assert!(machine.bus.has_irq(), "{nops} NOPs");
    }
}

#[test]
/// The 212-line VBlank status can assert an IRQ after a late enable.
fn vertical_interrupt_uses_the_212_line_boundary() {
    let mut bus = MsxBus::new(MsxModel::Msx2, 48_000);
    write_register(&mut bus, 0, 0x06);
    write_register(&mut bus, 9, 0x80);
    run_bus_to(&mut bus, FIRST_212_LINE_VBLANK_CYCLE - 1);
    assert_eq!(bus.vdp_status() & 0x80, 0);

    run_bus_to(&mut bus, FIRST_212_LINE_VBLANK_CYCLE);
    assert_eq!(bus.vdp_status() & 0x80, 0x80);
    assert!(!bus.has_irq());
    write_register(&mut bus, 1, 0x20);
    assert!(bus.has_irq());
    assert_eq!(read_status(&mut bus, 0) & 0x80, 0x80);
    assert!(!bus.has_irq());
}

#[test]
/// Commands progress over time while CPU VRAM access remains available.
fn command_execution_is_asynchronous_during_cpu_vram_access() {
    let mut bus = MsxBus::new(MsxModel::Msx2, 48_000);
    write_register(&mut bus, 0, 0x06);
    write_register(&mut bus, 1, 0x40);
    write_command_word(&mut bus, 36, 0);
    write_command_word(&mut bus, 38, 0);
    write_command_word(&mut bus, 40, 4);
    write_command_word(&mut bus, 42, 1);
    write_register(&mut bus, 44, 0x0A);
    write_register(&mut bus, 46, 0xC0);
    assert_eq!(
        read_status(&mut bus, 2) & (STATUS_COMMAND_EXECUTE | STATUS_TRANSFER_READY),
        STATUS_COMMAND_EXECUTE
    );

    write_vram(&mut bus, 0x100, &[0x5C]);
    run_bus_to(&mut bus, 100);
    assert_eq!(
        read_status(&mut bus, 2) & (STATUS_COMMAND_EXECUTE | STATUS_TRANSFER_READY),
        0
    );
    assert_eq!(read_vram(&mut bus, 0), 0xAA);
    assert_eq!(read_vram(&mut bus, 1), 0xAA);
    assert_eq!(read_vram(&mut bus, 0x100), 0x5C);
}
