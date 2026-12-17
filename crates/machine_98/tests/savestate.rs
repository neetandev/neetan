//! Whole-machine PC-98 save-state replay tests.

use std::sync::Arc;

use common::{
    AutomatedMachine, CpuMode, FixedHostDateTime, HostDateTime, MachineModel, RunRequest,
    RunTarget, StopReason, tracing::ApplicationTraceSink,
};
use machine_98::Pc9801Bus;

/// Saves at several automation frame boundaries and checks that each state
/// restores and continues bit-identically, the drained audio included.
#[test]
fn frame_boundary_state_restores_and_replays_exactly() {
    let bus = Pc9801Bus::new_with_trace_sink(
        MachineModel::PC9801VM,
        CpuMode::High,
        48_000,
        ApplicationTraceSink::default(),
    );
    let mut machine = machine_98::build_automated_machine(MachineModel::PC9801VM, bus);
    machine.set_host_date_time_source(Arc::new(FixedHostDateTime(HostDateTime {
        year: 2000,
        month: 1,
        day: 1,
        day_of_week: 6,
        hour: 0,
        minute: 0,
        second: 0,
    })));

    for replay_frames in 1..=8 {
        run_frames(machine.as_mut(), 1);
        let snapshot = machine.capture_state().expect("capture succeeds");
        run_frames(machine.as_mut(), replay_frames);
        let expected_screen = machine.display_framebuffer().to_vec();
        let expected = machine.capture_state().expect("expected capture succeeds");

        machine
            .restore_state(&snapshot)
            .expect("a frame boundary state restores");
        run_frames(machine.as_mut(), replay_frames);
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
