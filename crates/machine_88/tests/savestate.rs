//! Whole-machine save-state replay tests for the PC-8801MC.

mod harness;

use common::{
    AutomatedMachine, Machine, RunRequest, RunTarget, StopReason, tracing::ApplicationTraceSink,
};
use machine_88::{ClockSelect, Pc8801Machine};

/// Main CPU loop: toggles port 31H between the 200-line and the 400-line mode,
/// which switches the monitor timing, then counts BC down from 2000H.
const MAIN_LINE_MODE_TOGGLE: [u8; 18] = [
    0x16, 0x31, // LD D,31H
    0x7A, // loop: LD A,D
    0xD3, 0x31, // OUT (31H),A
    0xEE, 0x31, // XOR 31H
    0x57, // LD D,A
    0x01, 0x00, 0x20, // LD BC,2000H
    0x0B, // wait: DEC BC
    0x78, // LD A,B
    0xB1, // OR C
    0x20, 0xFB, // JR NZ,wait
    0x18, 0xF0, // JR loop
];
/// Sub CPU loop: `LD HL,4000H` then `INC (HL)`, `INC L` and `JR` back.
const SUB_COUNTER_LOOP: [u8; 7] = [0x21, 0x00, 0x40, 0x34, 0x2C, 0x18, 0xFC];

#[test]
fn dual_z80_mailbox_and_dma_replay_exactly() {
    let mut machine = harness::build_machine_with_synthetic_roms(|roms| {
        roms.n88[0] = 0x18;
        roms.n88[1] = 0xFE;
        roms.disk[0] = 0x18;
        roms.disk[1] = 0xFE;
    });
    machine.bus.io_write(0xFF, (4 << 1) | 1);
    machine.bus.io_write(0xFE, 0x01);
    machine.bus.io_write(0x64, 0x00);
    machine.bus.io_write(0x64, 0x80);
    machine.bus.io_write(0x65, 0x1F);
    machine.bus.io_write(0x65, 0x00);
    machine.bus.io_write(0x68, 1 << 2);
    machine.run_for(1_337);

    assert_exact_replay(&mut machine);
}

#[test]
fn frame_boundary_state_restores_and_replays_exactly_at_4mhz() {
    assert_frame_boundary_replay(ClockSelect::FourMhz);
}

#[test]
fn frame_boundary_state_restores_and_replays_exactly_at_8mhz() {
    assert_frame_boundary_replay(ClockSelect::EightMhz);
}

#[test]
fn corrupt_payload_is_rejected_without_mutation() {
    let mut machine = harness::build_machine_with_synthetic_roms(|roms| {
        roms.n88[0] = 0x18;
        roms.n88[1] = 0xFE;
    });
    machine.run_for(511);
    let valid = machine.capture_state().expect("capture succeeds");
    let before = valid.payload().to_vec();
    let corrupt = valid
        .with_payload(before[..before.len() / 2].to_vec())
        .expect("corrupt blob container is valid");

    assert!(machine.restore_state(&corrupt).is_err());
    assert_eq!(
        machine
            .capture_state()
            .expect("recapture succeeds")
            .payload(),
        before
    );
}

#[test]
fn rom_identity_mismatch_is_rejected() {
    let source = harness::synthetic_roms();
    let mut source_machine = harness::build_machine_with_roms(&source);
    let snapshot = source_machine.capture_state().expect("capture succeeds");

    let mut different = harness::synthetic_roms();
    different.n88[0x1234] = 1;
    let mut target_machine = harness::build_machine_with_roms(&different);
    assert!(target_machine.restore_state(&snapshot).is_err());
}

fn assert_exact_replay(machine: &mut machine_88::Pc8801Machine) {
    let snapshot = machine.capture_state().expect("capture succeeds");
    machine.run_for(2_003);
    let mut expected_audio = vec![0.0; 384];
    machine.generate_audio_samples(0.5, &mut expected_audio);
    let expected = machine.capture_state().expect("expected capture succeeds");

    machine.restore_state(&snapshot).expect("restore succeeds");
    machine.run_for(2_003);
    let mut actual_audio = vec![0.0; 384];
    machine.generate_audio_samples(0.5, &mut actual_audio);
    let actual = machine.capture_state().expect("actual capture succeeds");

    assert_eq!(actual_audio, expected_audio);
    assert_eq!(actual.payload(), expected.payload());
}

/// Saves at several automation frame boundaries, where the sub CPU still owes
/// the time of the main CPU slice that reached the boundary, and checks that
/// each state restores and continues bit-identically while the guest switches
/// the monitor timing.
fn assert_frame_boundary_replay(clock_select: ClockSelect) {
    let mut machine = harness::build_automated_machine_with_synthetic_roms(clock_select, |roms| {
        roms.n88[..MAIN_LINE_MODE_TOGGLE.len()].copy_from_slice(&MAIN_LINE_MODE_TOGGLE);
        roms.disk[..SUB_COUNTER_LOOP.len()].copy_from_slice(&SUB_COUNTER_LOOP);
    });

    for replay_frames in 1..=4 {
        run_frames(&mut machine, 1);
        let snapshot = machine.capture_state().expect("capture succeeds");
        run_frames(&mut machine, replay_frames);
        let expected_screen = machine.display_framebuffer().to_vec();
        let expected = machine.capture_state().expect("expected capture succeeds");

        machine
            .restore_state(&snapshot)
            .expect("a frame boundary state restores");
        run_frames(&mut machine, replay_frames);
        let actual = machine.capture_state().expect("actual capture succeeds");

        assert!(
            machine.display_framebuffer() == expected_screen,
            "the restored screen diverged from the original"
        );
        assert!(
            actual.payload() == expected.payload(),
            "the restored machine diverged from the original"
        );
    }
}

fn run_frames(machine: &mut Pc8801Machine<ApplicationTraceSink>, frames: u64) {
    let outcome = machine.run_automation(RunRequest {
        target: RunTarget::Frames(frames),
        max_ticks: 50_000_000,
        audio_drain_interval_ticks: 1_000_000,
    });
    assert_eq!(outcome.stop_reason, StopReason::TargetReached);
}
