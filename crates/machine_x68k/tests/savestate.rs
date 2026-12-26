//! Whole-machine X68000 save-state replay and rejection tests.

#[path = "common/harness.rs"]
mod harness;
#[path = "common/spc.rs"]
mod spc;

use common::{
    AutomatedMachine, CpuMode, Machine, RunRequest, RunTarget, StopReason,
    temporary::TemporaryFile, tracing::ApplicationTraceSink,
};
use device::floppy::file::insert_floppy_from_path;
use harness::{
    machine, machine_from_roms, patterned_sasi_hdf, patterned_scsi_hdf, read_byte, scripted_roms,
    test_roms, word_write_script, write_byte,
};
use machine_x68k::{X68kBus, X68kMachine, X68kModel};

const SASI_DATA: u32 = 0xE96001;
const SASI_STATUS: u32 = 0xE96003;
const SASI_SELECT: u32 = 0xE96007;
const MIDI_CONTROL: u32 = 0xEAFA03;
const MIDI_RATE: u32 = 0xEAFA09;
const MIDI_ENABLE: u32 = 0xEAFA0B;
const MIDI_DATA: u32 = 0xEAFA0D;
/// `addq.w #1,($2000).l` and `bra.s` back to it.
const COUNTER_LOOP: [u16; 4] = [0x5279, 0x0000, 0x2000, 0x60F8];

fn capture(machine: &mut impl Machine) -> common::MachineStateBlob {
    machine.capture_state().expect("capture must succeed")
}

fn exercise(machine: &mut X68kMachine) -> (Vec<u32>, Vec<u8>) {
    write_byte(machine, 0x2000, 0x5A);
    write_byte(machine, 0xE8E001, 12);
    write_byte(machine, 0xE88001, 0x40);
    machine.push_keyboard_scancode(0x1E);
    machine.push_mouse_delta(7, -5);
    machine.set_mouse_buttons(true, false, false);
    machine.run_for(20_000);
    let mut audio = vec![0.0; 512];
    machine.generate_audio_samples(0.75, &mut audio);
    (
        audio.into_iter().map(f32::to_bits).collect(),
        capture(machine).payload().to_vec(),
    )
}

fn start_partial_sasi_read(machine: &mut X68kMachine) {
    machine.insert_hdd(0, patterned_sasi_hdf(), None).unwrap();
    write_byte(machine, SASI_SELECT, 1);
    write_byte(machine, SASI_STATUS, 0);
    for byte in [0x08, 0x00, 0x00] {
        write_byte(machine, SASI_DATA, byte);
    }
}

fn finish_partial_sasi_read(machine: &mut X68kMachine) -> (Vec<u8>, Vec<u8>) {
    for byte in [0x05, 1, 0] {
        write_byte(machine, SASI_DATA, byte);
    }
    let data = (0..256)
        .map(|_| read_byte(machine, SASI_DATA))
        .collect::<Vec<_>>();
    let _status = read_byte(machine, SASI_DATA);
    let _message = read_byte(machine, SASI_DATA);
    (data, capture(machine).payload().to_vec())
}

#[test]
fn all_models_restore_immediately_without_mutation() {
    for model in [
        X68kModel::X68000,
        X68kModel::X68000Super,
        X68kModel::X68000Xvi,
    ] {
        let mut machine = machine(model);
        let saved = capture(&mut machine);
        machine.restore_state(&saved).expect("restore must succeed");
        assert_eq!(saved.payload(), capture(&mut machine).payload(), "{model}");
    }
}

#[test]
fn cpu_video_input_and_audio_replay_exactly() {
    let mut machine = machine(X68kModel::X68000Xvi);
    machine.run_for(10_000);
    let saved = capture(&mut machine);

    let expected = exercise(&mut machine);
    machine.restore_state(&saved).unwrap();
    let actual = exercise(&mut machine);

    assert_eq!(expected, actual);
}

#[test]
fn partial_sasi_command_replays_through_data_completion() {
    let mut machine = machine(X68kModel::X68000);
    start_partial_sasi_read(&mut machine);
    let saved = capture(&mut machine);

    let expected = finish_partial_sasi_read(&mut machine);
    machine.restore_state(&saved).unwrap();
    let actual = finish_partial_sasi_read(&mut machine);

    assert_eq!(expected, actual);
}

#[test]
fn active_midi_serializer_replays_exactly() {
    let mut machine = machine(X68kModel::X68000Super);
    machine.install_midi_card();
    write_byte(&mut machine, MIDI_CONTROL, 0x04);
    write_byte(&mut machine, MIDI_RATE, 0x08);
    write_byte(&mut machine, MIDI_CONTROL, 0x05);
    write_byte(&mut machine, MIDI_ENABLE, 0x01);
    for byte in [0x90, 0x40, 0x7F, 0x80] {
        write_byte(&mut machine, MIDI_DATA, byte);
    }
    machine.run_for(5_000);
    let saved = capture(&mut machine);

    let finish = |machine: &mut X68kMachine| {
        machine.run_for(20_000);
        let mut midi = [0; 8];
        let length = machine.flush_midi_into(&mut midi);
        (midi[..length].to_vec(), capture(machine).payload().to_vec())
    };
    let expected = finish(&mut machine);
    machine.restore_state(&saved).unwrap();
    let actual = finish(&mut machine);

    assert_eq!(expected, actual);
}

#[test]
fn partial_internal_scsi_command_replays_exactly() {
    let mut machine = machine(X68kModel::X68000Super);
    machine.insert_hdd(0, patterned_scsi_hdf(2), None).unwrap();
    spc::select(&mut machine, 0);
    write_byte(&mut machine, spc::SPC_PCTL, spc::PHASE_COMMAND);
    spc::set_transfer_counter(&mut machine, 10);
    write_byte(
        &mut machine,
        spc::SPC_SCMD,
        spc::SCMD_TRANSFER | spc::SCMD_PROGRAM_TRANSFER,
    );
    let command = [0x28, 0, 0, 0, 0, 3, 0, 0, 1, 0];
    for &byte in &command[..5] {
        write_byte(&mut machine, spc::SPC_DREG, byte);
    }
    let saved = capture(&mut machine);

    let finish = |machine: &mut X68kMachine| {
        for &byte in &command[5..] {
            write_byte(machine, spc::SPC_DREG, byte);
        }
        write_byte(machine, spc::SPC_INTS, 0xFF);
        let data = spc::read_data_in(machine, 512);
        let status = spc::read_status_and_message(machine);
        (data, status, capture(machine).payload().to_vec())
    };
    let expected = finish(&mut machine);
    machine.restore_state(&saved).unwrap();
    let actual = finish(&mut machine);

    assert_eq!(expected, actual);
}

#[test]
fn partial_floppy_command_replays_exactly() {
    let file = TemporaryFile::new("x68k_savestate", "image.xdf", &vec![0x5A; 1_261_568]);
    let path = file.path().to_path_buf();
    let mut machine = machine(X68kModel::X68000);
    insert_floppy_from_path(&mut machine, 0, &path).unwrap();
    write_byte(&mut machine, 0xE94007, 0x80);
    machine.run_for(6_000_000);
    for byte in [0x03, 0xD1, 0x02] {
        write_byte(&mut machine, 0xE94003, byte);
    }
    let command = [0x46, 0, 0, 0, 1, 3, 1, 0x1B, 0xFF];
    for &byte in &command[..4] {
        write_byte(&mut machine, 0xE94003, byte);
    }
    let saved = capture(&mut machine);

    let finish = |machine: &mut X68kMachine| {
        for &byte in &command[4..] {
            write_byte(machine, 0xE94003, byte);
        }
        let execution = capture(machine).payload().to_vec();
        machine.run_for(3_000_000);
        assert_eq!(read_byte(machine, 0xE94001), 0xD0, "the result phase");
        (execution, capture(machine).payload().to_vec())
    };
    let expected = finish(&mut machine);
    machine.restore_state(&saved).unwrap();
    let actual = finish(&mut machine);

    assert_eq!(expected, actual);
}

#[test]
fn corrupt_payload_is_rejected_transactionally() {
    let mut machine = machine(X68kModel::X68000Super);
    let saved = capture(&mut machine);
    let corrupt = saved
        .with_payload(saved.payload()[..saved.payload().len() - 1].to_vec())
        .unwrap();

    assert!(machine.restore_state(&corrupt).is_err());
    assert_eq!(saved.payload(), capture(&mut machine).payload());
}

#[test]
fn model_and_rom_mismatches_are_rejected() {
    let mut source = machine(X68kModel::X68000Super);
    let saved = capture(&mut source);
    let mut wrong_model = machine(X68kModel::X68000Xvi);
    assert!(wrong_model.restore_state(&saved).is_err());

    let mut roms = test_roms(X68kModel::X68000Super);
    roms.ipl[0] ^= 0xFF;
    let mut wrong_rom = machine_from_roms(X68kModel::X68000Super, common::CpuMode::High, roms);
    assert!(wrong_rom.restore_state(&saved).is_err());
}

#[test]
fn frame_boundary_state_restores_and_replays_exactly() {
    let model = X68kModel::X68000;
    let mut program = word_write_script(&[
        // CRTC R00-R09: an 11-column, 4-raster frame with a 16x1 display.
        (0xE80000, 10),
        (0xE80002, 0),
        (0xE80004, 0),
        (0xE80006, 2),
        (0xE80008, 3),
        (0xE8000A, 0),
        (0xE8000C, 0),
        (0xE8000E, 1),
        (0xE80010, 0),
        (0xE80012, 3),
    ]);
    program.extend(COUNTER_LOOP);
    let bus = X68kBus::new_with_trace_sink(
        model,
        CpuMode::High,
        scripted_roms(model, &program),
        48_000,
        ApplicationTraceSink::default(),
    )
    .expect("build of the bus");
    let mut machine = machine_x68k::build_automated_machine(model, CpuMode::High, bus);
    assert_frame_boundary_replay(machine.as_mut());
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
