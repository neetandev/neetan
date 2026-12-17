//! Whole-machine PC-6000 save-state replay tests.

mod harness;

use common::{AutomatedMachine, RunRequest, RunTarget, StopReason, tracing::ApplicationTraceSink};
use machine_60::{Pc6000Bus, Pc6000Model};

/// Boot ROM loop: increments the byte at F000H and jumps back.
const COUNTER_LOOP: [u8; 6] = [
    0x21, 0x00, 0xF0, // LD HL,F000H
    0x34, // loop: INC (HL)
    0x18, 0xFD, // JR loop
];

#[test]
fn frame_boundary_state_restores_and_replays_exactly() {
    for model in [Pc6000Model::Pc6001, Pc6000Model::Pc6001Mk2Sr] {
        let mut roms = harness::synthetic_roms(model);
        for rom in [roms.basic.as_mut(), roms.system_rom1.as_mut()]
            .into_iter()
            .flatten()
        {
            rom[..COUNTER_LOOP.len()].copy_from_slice(&COUNTER_LOOP);
        }
        let mut bus =
            Pc6000Bus::new_with_trace_sink(model, 48_000, ApplicationTraceSink::default());
        bus.load_roms(&roms);
        let mut machine = machine_60::build_automated_machine(bus);
        assert_frame_boundary_replay(machine.as_mut());
    }
}

/// Saves at several automation frame boundaries and checks that each state
/// restores and continues bit-identically, the drained audio included.
fn assert_frame_boundary_replay(machine: &mut dyn AutomatedMachine) {
    for replay_frames in 1..=8 {
        run_frames(machine, 1);
        let snapshot = machine.capture_state().expect("capture succeeds");
        run_frames(machine, replay_frames);
        let expected_screen = machine.display_framebuffer().to_vec();
        let expected = machine.capture_state().expect("expected capture succeeds");

        machine
            .restore_state(&snapshot)
            .expect("a frame boundary state restores");
        run_frames(machine, replay_frames);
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

fn run_frames(machine: &mut dyn AutomatedMachine, frames: u64) {
    let outcome = machine.run_automation(RunRequest {
        target: RunTarget::Frames(frames),
        max_ticks: 50_000_000,
        audio_drain_interval_ticks: 1_000_000,
    });
    assert_eq!(outcome.stop_reason, StopReason::TargetReached);
}
