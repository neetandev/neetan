//! Guest ejects: a disk that the guest ejects by command leaves the mount
//! records of the session. Media information, inserts, ejects, saves, moves
//! and hard resets then see the empty drive.

#[path = "common/harness.rs"]
mod harness;

use std::{path::Path, sync::Arc};

use automation::{AutomationSession, MediaKind, OpError};
use common::{
    AutomatedMachine, AutomationDescriptor, AutomationTimeline, CpuMode, FixedHostDateTime,
    FlushError, Machine, MediaBacking, MediaImage, RunOutcome, RunRequest, RunTarget,
    StartupCapabilities, TraceCatalog, temporary::TemporaryFolder,
};
use device::floppy::{FddType, FloppyContainer, blank_floppy_image_bytes};
use harness::{build_pc98, fixed_date_time, make_session, trace_sink};
use machine_factory::config::settings::blank_images::BlankFormat;

/// Tick budget of every frame run.
const MAX_TICKS: u64 = u64::MAX / 4;

/// Tick interval between two input drains.
const DRAIN_INTERVAL_TICKS: u64 = 1_000_000;

/// Ticks of one run step while the test waits for the guest eject.
const WAIT_STEP_TICKS: u64 = 1_000_000;

/// Run steps after which a disk the guest ejects must be gone.
const WAIT_STEPS: usize = 200;

/// Offset of the reset program counter 0xFF0008 in the IPL ROM.
const IPL_PROGRAM_OFFSET: usize = 0x10008;

/// A loop that writes the drive option control register 0xE94005 with EJT
/// set and PRV clear for drive 1: `move.b #$22,($E94005).l` and `bra.s` back.
const EJECT_DRIVE_ONE_LOOP: [u8; 10] = [0x13, 0xFC, 0x00, 0x22, 0x00, 0xE9, 0x40, 0x05, 0x60, 0xF6];

/// Builds an automated X68000 whose IPL ROM ejects the disk of drive 1 in a
/// loop.
fn build_ejecting_x68k() -> Box<dyn AutomatedMachine> {
    let mut ipl = vec![0u8; 0x20000];
    ipl[0x10000..0x10008].copy_from_slice(&[0, 0xBF, 0xF0, 0, 0, 0xFF, 0, 8]);
    ipl[IPL_PROGRAM_OFFSET..IPL_PROGRAM_OFFSET + EJECT_DRIVE_ONE_LOOP.len()]
        .copy_from_slice(&EJECT_DRIVE_ONE_LOOP);
    let roms = machine_x68k::LoadedRoms {
        model: machine_x68k::X68kModel::X68000,
        cgrom: vec![0; 0xC0000],
        ipl,
        internal_scsi: None,
        uses_compatibility_scsi: false,
    };
    let bus = machine_x68k::X68kBus::new_with_trace_sink(
        machine_x68k::X68kModel::X68000,
        CpuMode::High,
        roms,
        48000,
        trace_sink(),
    )
    .expect("build x68k bus");
    let mut machine =
        machine_x68k::build_automated_machine(machine_x68k::X68kModel::X68000, CpuMode::High, bus);
    machine.set_host_date_time_source(Arc::new(FixedHostDateTime(fixed_date_time())));
    machine
}

/// Runs the machine of `session` for `frames` frames.
fn run_frames(session: &mut AutomationSession, frames: u64) {
    session
        .run(RunTarget::Frames(frames), MAX_TICKS, DRAIN_INTERVAL_TICKS)
        .expect("frame run");
}

/// Runs the machine of `session` until the floppy of `slot` leaves the
/// mount records and returns whether it left.
fn run_until_floppy_leaves(session: &mut AutomationSession, slot: usize) -> bool {
    for _ in 0..WAIT_STEPS {
        session
            .run(
                RunTarget::Ticks(WAIT_STEP_TICKS),
                MAX_TICKS,
                DRAIN_INTERVAL_TICKS,
            )
            .expect("tick run");
        if session.media_info(MediaKind::Floppy, slot).is_none() {
            return true;
        }
    }
    false
}

/// Creates a blank 2HD floppy in `slot` of `session`.
fn create_floppy(session: &mut AutomationSession, slot: usize) {
    session
        .media_create(MediaKind::Floppy, slot, BlankFormat::Floppy(FddType::Hd2))
        .expect("create floppy");
}

/// Checks that the media operations of the session see the drive that the
/// X68000 guest emptied with the eject command.
#[test]
fn x68k_guest_eject_empties_the_mount_record() {
    let folder = TemporaryFolder::new("auto_guest_eject_x68k");
    let (mut session, _receiver) = make_session(folder.path(), folder.path());
    session.install_machine(build_ejecting_x68k());
    create_floppy(&mut session, 1);
    assert!(session.media_info(MediaKind::Floppy, 1).is_some());

    assert!(run_until_floppy_leaves(&mut session, 1));
    assert!(matches!(
        session.media_eject(MediaKind::Floppy, 1),
        Err(OpError::Argument(_))
    ));
    assert!(matches!(
        session.media_save(MediaKind::Floppy, 1, "ejected.d88"),
        Err(OpError::Argument(_))
    ));

    folder.write_file(
        "disk.d88",
        &blank_floppy_image_bytes(FddType::Hd2, FloppyContainer::D88).expect("blank image"),
    );
    session
        .media_insert(MediaKind::Floppy, 1, "disk.d88".to_owned())
        .expect("insert into the emptied drive");
    let mount = session
        .media_info(MediaKind::Floppy, 1)
        .expect("inserted floppy");
    assert_eq!(mount.requested, "disk.d88");
    assert!(run_until_floppy_leaves(&mut session, 1));

    create_floppy(&mut session, 0);
    let mount = session
        .media_move(MediaKind::Floppy, 0, 1)
        .expect("move into the emptied drive");
    assert_eq!(mount.slot, 1);
    assert!(session.media_info(MediaKind::Floppy, 0).is_none());
    assert!(session.media_info(MediaKind::Floppy, 1).is_some());

    assert!(run_until_floppy_leaves(&mut session, 1));
}

/// A machine wrapper that ejects the disk of drive 0 after every run, like a
/// guest that ejects it by command.
struct EjectingMachine {
    inner: Box<dyn AutomatedMachine>,
}

impl Machine for EjectingMachine {
    fn cpu_clock_hz(&self) -> f64 {
        self.inner.cpu_clock_hz()
    }

    fn run_for(&mut self, budget: u64) -> u64 {
        self.inner.run_for(budget)
    }

    fn shutdown_requested(&self) -> bool {
        self.inner.shutdown_requested()
    }

    fn display_framebuffer(&self) -> &[u8] {
        self.inner.display_framebuffer()
    }

    fn display_dimensions(&self) -> (u32, u32) {
        self.inner.display_dimensions()
    }

    fn push_keyboard_scancode(&mut self, code: u8) {
        self.inner.push_keyboard_scancode(code);
    }

    fn generate_audio_samples(&mut self, volume: f32, output: &mut [f32]) -> usize {
        self.inner.generate_audio_samples(volume, output)
    }

    fn startup_capabilities(&self) -> StartupCapabilities {
        self.inner.startup_capabilities()
    }

    fn insert_floppy(
        &mut self,
        drive: usize,
        image: MediaImage<'_>,
        backing: MediaBacking,
    ) -> Result<String, String> {
        self.inner.insert_floppy(drive, image, backing)
    }

    fn floppy_image_bytes(&self, drive: usize) -> Option<Vec<u8>> {
        self.inner.floppy_image_bytes(drive)
    }

    fn eject_floppy(&mut self, drive: usize) {
        self.inner.eject_floppy(drive);
    }

    fn floppy_inserted(&self, drive: usize) -> bool {
        self.inner.floppy_inserted(drive)
    }

    fn flush_floppies(&mut self) -> Result<(), FlushError> {
        self.inner.flush_floppies()
    }
}

impl AutomatedMachine for EjectingMachine {
    fn automation_descriptor(&self) -> AutomationDescriptor {
        self.inner.automation_descriptor()
    }

    fn automation_timeline(&self) -> AutomationTimeline {
        self.inner.automation_timeline()
    }

    fn run_automation(&mut self, request: RunRequest) -> RunOutcome {
        let outcome = self.inner.run_automation(request);
        self.inner.eject_floppy(0);
        outcome
    }

    fn trace_catalog(&self) -> TraceCatalog {
        self.inner.trace_catalog()
    }
}

/// Checks that a hard reset leaves a drive empty that the guest emptied.
#[test]
fn hard_reset_keeps_a_guest_ejected_drive_empty() {
    let (mut session, _receiver) = make_session(Path::new("."), Path::new("."));
    session.install_machine(Box::new(EjectingMachine {
        inner: build_pc98(),
    }));
    create_floppy(&mut session, 0);
    create_floppy(&mut session, 1);

    run_frames(&mut session, 1);
    assert!(session.media_info(MediaKind::Floppy, 0).is_none());

    session.reset(true).expect("hard reset");
    assert!(session.media_info(MediaKind::Floppy, 0).is_none());
    assert!(session.media_info(MediaKind::Floppy, 1).is_some());
}
