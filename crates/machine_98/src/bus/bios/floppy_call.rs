//! Steps of the INT 1Bh floppy calls that run on the FDC.
//!
//! Each step decides the next port accesses and writes them as a script into
//! the frame of the call. The ROM stub executes the script. A call runs up to
//! eight attempts. An attempt starts the motor, selects the density, serves a
//! pending recalibration, seeks and runs the function. The INT 12h and INT 13h
//! handlers store the FDC results in the work area and set the interrupt flag
//! of the unit. The steps take the results from there.

use common::{Cpu, MachineModel};
use device::{
    fdd640k_hle::{Fdd640kHle, ROM_SEGMENT},
    floppy_drive::{MediaDensity, disk_access::AccessMode},
    upd765a_fdc::{CMD_RECALIBRATE, CMD_SEEK, CMD_SENSE_DRIVE_STATUS, CMD_SPECIFY, ST3_READY},
};

use super::{
    super::{
        FDC_1MB_INPUT_REGISTER, FDC_640K_INPUT_REGISTER, FDC_INPUT_READY, Pc9801Bus,
        fdc_execution::{BIOS_FLAG, bios_access_mode, bios_media_density},
    },
    DISK_BIOS_VECTOR, F2DD_MODE, F2HD_MODE, FLAGS_CARRY,
    disk::{
        BIOS_FLAG_ATTENTION_INTERRUPT, FDD_RESULT_EQUIPMENT_CHECK, SLAVE_PIC_MASK_FDC_1MB,
        SLAVE_PIC_MASK_FDC_640K,
    },
    floppy_interrupt::{
        DATA_RESULTS_640K, FLAGS_1MB, FLAGS_640K, INTERFACE_640K, RESULTS_1MB, RESULTS_1MB_STRIDE,
        SEEK_RESULTS_640K, SEEK_RESULTS_640K_STRIDE, ST0_READY_REPORT, ST0_SEEK_END,
    },
    floppy_script::{FloppyCallFrame, FloppyPort, FloppyScript, SCRIPT_BYTES},
    floppy_transfer::{FDD_RESULT_NOT_READY, floppy_result},
    iret_stack_base,
};
use crate::TraceSink;

/// INT 1Bh floppy result of a call whose FDC did not answer in time.
const FDD_RESULT_TIME_OUT: u8 = 0x90;

/// Smallest INT 1Bh floppy result that sets the carry flag.
pub(super) const FDD_RESULT_FIRST_ERROR: u8 = 0x20;

/// ST0 of a seek on a unit without a drive: abnormal end, seek end and equipment
/// check.
const ST0_MISSING_DRIVE: u8 = 0x70;

/// Smallest INT 1Bh floppy result that starts another attempt.
const FDD_RESULT_FIRST_RETRIED: u8 = 0x40;

/// AH bit that turns the retries off.
const COMMAND_WITHOUT_RETRIES: u8 = 0x20;

/// AH bit that seeks before the function runs.
const COMMAND_SEEKS: u8 = 0x10;

/// AH bit that selects the second variant of a function.
const COMMAND_VARIANT: u8 = 0x80;

/// Function code of the seek.
const FUNCTION_SEEK: u8 = 0x00;

/// Function code of the verify.
pub(super) const FUNCTION_VERIFY: u8 = 0x01;

/// Function code of the diagnostic read.
pub(super) const FUNCTION_READ_DIAGNOSTIC: u8 = 0x02;

/// Function code of the initialization.
const FUNCTION_INITIALIZE: u8 = 0x03;

/// Function code of the sense.
const FUNCTION_SENSE: u8 = 0x04;

/// Function code of the write.
pub(super) const FUNCTION_WRITE_DATA: u8 = 0x05;

/// Function code of the read.
pub(super) const FUNCTION_READ_DATA: u8 = 0x06;

/// Function code of the recalibration.
const FUNCTION_RECALIBRATE: u8 = 0x07;

/// Function code of the write with a deleted data address mark.
pub(super) const FUNCTION_WRITE_DELETED_DATA: u8 = 0x09;

/// Function code of the read ID.
const FUNCTION_READ_ID: u8 = 0x0A;

/// Function code of the read of sectors with a deleted data address mark.
pub(super) const FUNCTION_READ_DELETED_DATA: u8 = 0x0C;

/// Function code of the format.
pub(super) const FUNCTION_FORMAT: u8 = 0x0D;

/// Function code of the operation mode.
const FUNCTION_SET_MODE: u8 = 0x0E;

/// Function codes that end without an operation after the seek of the call.
const FUNCTIONS_WITHOUT_OPERATION: [u8; 3] = [0x08, 0x0B, 0x0F];

/// AH of the sense that reports the capabilities of a drive.
const COMMAND_SENSE_CAPABILITIES: u8 = 0x84;

/// Unit and head bits of AL.
const DEVICE_HEAD_AND_UNIT: u8 = 0x07;

/// Attempts of a call with retries.
const ATTEMPTS: u8 = 8;

/// Units of an FDC.
const UNITS: usize = 4;

/// Work area address of the system type flags.
const SYSTEM_TYPE: usize = 0x0480;

/// System type flag of the SPECIFY timing for the built-in drives.
const SYSTEM_TYPE_BUILT_IN_TIMING: u8 = 0x08;

/// System type flag of the motor control in the 1 MB interface mode.
const SYSTEM_TYPE_MOTOR_CONTROL: u8 = 0x10;

/// Work area address of the motor counter of the 1 MB interface.
const MOTOR_COUNTER_1MB: usize = 0x0485;

/// Work area address of the motor counter of the 640 KB interface.
const MOTOR_COUNTER_640K: usize = 0x05D7;

/// Work area address of the start value of the motor counters.
const MOTOR_COUNTER_RELOAD: usize = 0x05CB;

/// Start value of the motor counters after the initialization.
const MOTOR_COUNTER_START: u8 = 0x96;

/// Work area address of the units that need a recalibration.
const PENDING_RECALIBRATIONS: usize = 0x0492;

/// Work area address of the 1 MB drives in the 640 KB interface mode.
const DUAL_MODE_EQUIPMENT: usize = 0x0494;

/// Work area address of the clock lineage flags.
const CLOCK_FLAGS: usize = 0x0501;

/// Work area address of the equipment word. The low nibble names the units of
/// the 1 MB interface and the high nibble the units of the 640 KB interface.
const EQUIPMENT: usize = 0x055C;

/// Work area address of the high byte of the equipment word.
const EQUIPMENT_HIGH: usize = 0x055D;

/// Offset of the current cylinder in the results of a 1 MB unit.
const RESULTS_1MB_CYLINDER: usize = 7;

/// Offset of the current cylinder in the seek results of a 640 KB unit.
const RESULTS_640K_CYLINDER: usize = 1;

/// ST0 interrupt code bits.
pub(super) const ST0_INTERRUPT_CODE: u8 = 0xC0;

/// ST0 bits of a report that a drive lost its ready signal.
const ST0_NOT_READY_REPORT: u8 = 0xC8;

/// Poll rounds of the wait for the interrupt of a command. A round has 10000h
/// polls. The rounds take 2.8 seconds on a PC-9801RA and 4.2 seconds on a
/// PC-9801RS.
const COMMAND_WAIT_ROUNDS: u8 = 0x28;

/// Poll rounds of the wait for the interrupt of a command on the PC-9821. A
/// round has 10000h polls, and its 486 takes 12 clocks for a poll. The rounds
/// take 4.8 seconds on a PC-9821AS and 2.4 seconds on a PC-9821AP. A read of
/// both sides of a 1.44 MB disk after a speed change of the drive takes up to
/// 1.1 seconds.
const COMMAND_WAIT_ROUNDS_PC9821: u8 = 0xC8;

/// Poll rounds of the initialization of the PC-9801VM generation.
const INITIALIZE_WAIT_ROUNDS_VM: u8 = 0x10;

/// Poll rounds of the initialization of the PC-9801RS generation.
const INITIALIZE_WAIT_ROUNDS_RS: u8 = 0x30;

/// Delay units of a loop with 10000h turns.
const DELAY_FULL_LOOP: u16 = 0x40;

/// Delay units after a recalibration.
const DELAY_RECALIBRATION: u16 = 0x10;

/// Longest wait for a ready drive after a motor start or a speed change, in
/// milliseconds. The slowest drive becomes ready after 505 ms.
const READY_WAIT_MILLISECONDS: u16 = 600;

/// Control value of the 1 MB interface that enables DMA and the motor.
const CONTROL_DMA_AND_MOTOR: u8 = 0x18;

/// Control value that resets the FDC for a new data rate.
const CONTROL_RESET_FOR_DENSITY: u8 = 0x98;

/// Control value that turns the motor on.
const CONTROL_MOTOR_ON: u8 = 0x08;

/// Control value that starts the motor timer.
const CONTROL_START_MOTOR_TIMER: u8 = 0x09;

/// Control value that lets the motor timer raise its interrupt.
const CONTROL_ARM_MOTOR_TIMER: u8 = 0x0C;

/// Control value of the FDC reset with the forced ready signal.
const CONTROL_RESET: u8 = 0xC8;

/// Control value of the FDC reset that also sets the forced ready signal of
/// the 640 KB interface.
const CONTROL_RESET_AND_FORCE_READY: u8 = 0xE8;

/// Control value of the FDC reset of the separate 640 KB drives.
const CONTROL_RESET_SEPARATE_640K: u8 = 0x88;

/// Control value after the FDC reset.
const CONTROL_FORCED_READY: u8 = 0x48;

/// Control value after the FDC reset that sets the forced ready signal of the
/// 640 KB interface.
const CONTROL_FORCE_READY: u8 = 0x68;

/// Control value that clears the forced ready signal of the 640 KB interface.
const CONTROL_CLEAR_FORCED_READY: u8 = 0x28;

/// Port BEh bits of the interface mode and the density.
const INTERFACE_MODE_BITS: u8 = 0x03;

/// Port BEh bit of the 1 MB interface mode.
const INTERFACE_MODE_1MB: u8 = 0x01;

/// Port BEh bit of the high density.
const INTERFACE_MODE_HIGH_DENSITY: u8 = 0x02;

/// Port BEh write bit that enables the motor control of the 1 MB interface
/// mode.
const INTERFACE_MODE_MOTOR_CONTROL: u8 = 0x04;

/// Port BEh, the interface mode of the dual mode drives.
const INTERFACE_MODE_PORT: u16 = 0xBE;

/// Port BEh read bit of DIP switch 3-1, which fixes the interface mode.
const INTERFACE_MODE_IS_FIXED: u8 = 0x04;

/// Port 04BEh value that sets an access mode. The drive number is in bits 5
/// and 6.
const ACCESS_MODE_CHANGE: u8 = 0x10;

/// Port 04BEh bit of the 1.44 MB access mode.
const ACCESS_MODE_1440K: u8 = 0x01;

/// Port 31h, DIP switch 2.
const DIP_SWITCH_2_PORT: u16 = 0x31;

/// DIP switch 2 bit that keeps all units of both interfaces.
const DIP_SWITCH_2_ALL_UNITS: u8 = 0x40;

/// BIOS flag of the 1 MB interface mode.
const BIOS_FLAG_1MB_INTERFACE: u8 = 0x02;

/// Generation of the floppy service in the system BIOS.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BiosGeneration {
    /// The PC-9801VM and the PC-9801VX, and the 1 MB interface of the
    /// PC-9801F. The BIOS controls the motor only for the 640 KB interface.
    Vm,
    /// The separate 640 KB drives of the PC-9801F with the extension ROM.
    Separate640K,
    /// The PC-9801RS and the later models. The BIOS also controls the motor of
    /// the 1 MB interface mode and has timings for the built-in drives.
    Rs,
}

impl BiosGeneration {
    /// Returns the generation that serves an interface of a machine model.
    const fn of_interface(model: MachineModel, interface: FloppyInterface) -> Self {
        match model {
            MachineModel::PC9801F => match interface {
                FloppyInterface::High => Self::Vm,
                FloppyInterface::Double => Self::Separate640K,
            },
            MachineModel::PC9801VM | MachineModel::PC9801VX => Self::Vm,
            MachineModel::PC9801RS
            | MachineModel::PC9801RA
            | MachineModel::PC9821AS
            | MachineModel::PC9821AP => Self::Rs,
        }
    }
}

/// Firmware that serves a floppy call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::bus) enum FloppyService {
    /// The INT 1Bh handler of the system BIOS.
    SystemBios,
    /// The extension ROM of the PC-9801F.
    ExtensionRom,
}

/// Parameter bytes of the SPECIFY command.
type SpecifyTiming = [u8; 2];

/// SPECIFY timing of 1 MB disks.
const TIMING_HIGH_DENSITY_VM: SpecifyTiming = [0xBA, 0x32];

/// SPECIFY timing of 640 KB disks in the PC-9801VM generation.
const TIMING_DOUBLE_DENSITY_VM: SpecifyTiming = [0xE6, 0x1E];

/// SPECIFY timing of 640 KB disks after an initialization in the PC-9801VM
/// generation.
const TIMING_INITIAL_DOUBLE_DENSITY_VM: SpecifyTiming = [0xD6, 0x1E];

/// SPECIFY timing of the separate 640 KB drives.
const TIMING_SEPARATE_640K: SpecifyTiming = [0xE6, 0x18];

/// SPECIFY timing of the separate 640 KB drives during an initialization.
const TIMING_INITIAL_SEPARATE_640K: SpecifyTiming = [0xD6, 0x18];

/// SPECIFY timing of 1 MB disks in the built-in drives.
const TIMING_HIGH_DENSITY_BUILT_IN: SpecifyTiming = [0xCF, 0x24];

/// SPECIFY timing of 640 KB disks in the built-in drives.
const TIMING_DOUBLE_DENSITY_BUILT_IN: SpecifyTiming = [0xDF, 0x16];

/// SPECIFY timing of 1 MB disks in the external drives.
const TIMING_HIGH_DENSITY_EXTERNAL: SpecifyTiming = [0xBF, 0x32];

/// SPECIFY timing of 640 KB disks in the external drives.
const TIMING_DOUBLE_DENSITY_EXTERNAL: SpecifyTiming = [0xDF, 0x1E];

/// Interface that serves a floppy call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum FloppyInterface {
    /// The FDC at port 90h.
    High,
    /// The FDC at port C8h.
    Double,
}

impl FloppyInterface {
    /// Returns the interface of a BIOS device type.
    const fn of_device(device: u8) -> Self {
        match device & 0xF0 {
            0x50 | 0x70 | 0xF0 => Self::Double,
            _ => Self::High,
        }
    }

    /// Returns the MSR port of the FDC.
    const fn status_port(self) -> u8 {
        match self {
            Self::High => 0x90,
            Self::Double => 0xC8,
        }
    }

    /// Returns the control port.
    const fn control_port(self) -> FloppyPort {
        match self {
            Self::High => FloppyPort::Control1Mb,
            Self::Double => FloppyPort::Control640Kb,
        }
    }

    /// Returns the slave IMR bit of the FDC interrupt.
    const fn interrupt_mask(self) -> u8 {
        match self {
            Self::High => SLAVE_PIC_MASK_FDC_1MB,
            Self::Double => SLAVE_PIC_MASK_FDC_640K,
        }
    }

    /// Returns the interrupt vector of the FDC.
    const fn interrupt_vector(self) -> u16 {
        match self {
            Self::High => 0x13,
            Self::Double => 0x12,
        }
    }

    /// Returns the flag of a unit in the work area bytes with one bit for each
    /// unit of an interface.
    const fn unit_flag(self, unit: usize) -> u8 {
        match self {
            Self::High => 0x01 << unit,
            Self::Double => 0x10 << unit,
        }
    }

    /// Returns the flags of all units.
    const fn all_unit_flags(self) -> u8 {
        match self {
            Self::High => 0x0F,
            Self::Double => 0xF0,
        }
    }

    /// Returns the work area address of the interrupt flags.
    const fn interrupt_flags(self) -> usize {
        match self {
            Self::High => FLAGS_1MB,
            Self::Double => FLAGS_640K,
        }
    }

    /// Returns the work area address of the equipment flags.
    const fn equipment_flags(self) -> usize {
        match self {
            Self::High => EQUIPMENT,
            Self::Double => EQUIPMENT_HIGH,
        }
    }

    /// Returns the work area address of the results of a data command.
    pub(super) const fn data_results(self, unit: usize) -> usize {
        match self {
            Self::High => RESULTS_1MB + unit * RESULTS_1MB_STRIDE,
            Self::Double => DATA_RESULTS_640K,
        }
    }

    /// Returns the work area address of the seek results of a unit.
    const fn seek_results(self, unit: usize) -> usize {
        match self {
            Self::High => RESULTS_1MB + unit * RESULTS_1MB_STRIDE,
            Self::Double => SEEK_RESULTS_640K + unit * SEEK_RESULTS_640K_STRIDE,
        }
    }

    /// Returns the work area address of the current cylinder of a unit.
    const fn current_cylinder(self, unit: usize) -> usize {
        match self {
            Self::High => self.seek_results(unit) + RESULTS_1MB_CYLINDER,
            Self::Double => self.seek_results(unit) + RESULTS_640K_CYLINDER,
        }
    }

    /// Returns the work area address of the motor counter.
    const fn motor_counter(self) -> usize {
        match self {
            Self::High => MOTOR_COUNTER_1MB,
            Self::Double => MOTOR_COUNTER_640K,
        }
    }

    /// Returns whether the type signal of the external input register names a
    /// unit as a built-in drive. Units 0 and 1 share the signal in bit 2, units
    /// 2 and 3 the signal in bit 3.
    const fn drive_is_built_in(self, unit: u8) -> bool {
        self.input_register() & (0x04 << (unit >> 1)) != 0
    }

    /// Returns the external input register with the type signals of the drives.
    const fn input_register(self) -> u8 {
        match self {
            Self::High => FDC_1MB_INPUT_REGISTER,
            Self::Double => FDC_640K_INPUT_REGISTER,
        }
    }
}

/// Steps of a floppy call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub(super) enum FloppyStep {
    /// Starts an attempt and the motor.
    BeginAttempt,
    /// Checks the ready signal of a starting drive.
    AwaitMotor,
    /// Selects the access mode, the density and the drive timing.
    SelectDensity,
    /// Reads the ready signal of a drive that changes its speed.
    SpeedChange,
    /// Checks the ready signal of a drive that changes its speed.
    AwaitSpeed,
    /// Starts a pending recalibration.
    PendingFirst,
    /// Runs the second command of a pending recalibration.
    PendingSecond,
    /// Waits after a pending recalibration.
    PendingSettle,
    /// Ends a pending recalibration.
    PendingEnd,
    /// Starts the seek of the call.
    Seek,
    /// Takes the result of the seek.
    SeekEnd,
    /// Reads the ready signal of the drive.
    Ready,
    /// Checks the ready signal of the drive.
    ReadyEnd,
    /// Starts the function of the call.
    Function,
    /// Programs the DMA channel of a transfer.
    ProgramDma,
    /// Opens the DMA channel and starts the command of a transfer.
    StartTransfer,
    /// Writes the other parameters of the command of a transfer.
    ContinueTransfer,
    /// Takes the result of a transfer.
    EndTransfer,
    /// Ends the attempt of a write or a format after its delay.
    EndWrite,
    /// Takes the result of a read ID.
    EndReadId,
    /// Takes the drive status of a sense.
    EndSense,
    /// Runs the second command of a recalibration.
    RecalibrateSecond,
    /// Waits after a recalibration.
    RecalibrateSettle,
    /// Ends a recalibration.
    RecalibrateEnd,
    /// Masks the interrupt of the FDC for an initialization.
    InitializeMask,
    /// Resets the FDC and sets the drive timing.
    InitializeReset,
    /// Recalibrates all units.
    InitializeRecalibrate,
    /// Waits for all units.
    InitializeWait,
    /// Takes the results of all units.
    InitializeResults,
    /// Stores the connected units and ends an initialization.
    InitializeEnd,
    /// Ends the attempt without an error.
    Complete,
}

impl FloppyStep {
    /// All steps in the order of their codes.
    const ALL: [Self; 31] = [
        Self::BeginAttempt,
        Self::AwaitMotor,
        Self::SelectDensity,
        Self::SpeedChange,
        Self::AwaitSpeed,
        Self::PendingFirst,
        Self::PendingSecond,
        Self::PendingSettle,
        Self::PendingEnd,
        Self::Seek,
        Self::SeekEnd,
        Self::Ready,
        Self::ReadyEnd,
        Self::Function,
        Self::ProgramDma,
        Self::StartTransfer,
        Self::ContinueTransfer,
        Self::EndTransfer,
        Self::EndWrite,
        Self::EndReadId,
        Self::EndSense,
        Self::RecalibrateSecond,
        Self::RecalibrateSettle,
        Self::RecalibrateEnd,
        Self::InitializeMask,
        Self::InitializeReset,
        Self::InitializeRecalibrate,
        Self::InitializeWait,
        Self::InitializeResults,
        Self::InitializeEnd,
        Self::Complete,
    ];

    /// Returns the step of a code in a frame.
    fn from_code(code: u8) -> Option<Self> {
        Self::ALL.get(usize::from(code)).copied()
    }

    /// Returns whether the step belongs to an initialization.
    const fn is_initialization(self) -> bool {
        matches!(
            self,
            Self::InitializeMask
                | Self::InitializeReset
                | Self::InitializeRecalibrate
                | Self::InitializeWait
                | Self::InitializeResults
                | Self::InitializeEnd
        )
    }
}

/// Floppy call during one step.
pub(super) struct FloppyCall {
    /// State and registers in the frame.
    pub(super) frame: FloppyCallFrame,
    /// Interface of the device type.
    pub(super) interface: FloppyInterface,
    /// Unit number of the drive.
    pub(super) unit: usize,
    /// Generation that decides the steps.
    generation: BiosGeneration,
    /// Firmware that runs the script.
    service: FloppyService,
    /// Script for the ROM stub.
    pub(super) script: FloppyScript,
    /// Result of a call that ends with the step.
    result: Option<u8>,
}

impl FloppyCall {
    /// Selects the next step.
    pub(super) fn next(&mut self, step: FloppyStep) {
        self.frame.step = step as u8;
    }

    /// Returns the function code.
    fn function(&self) -> u8 {
        self.frame.command & 0x0F
    }

    /// Returns whether the function runs without a ready drive. The PC-9801RS
    /// generation senses a drive without a ready check. The separate 640 KB
    /// drives check the ready signal only for the functions that need the disk.
    fn needs_no_ready_drive(&self) -> bool {
        match self.function() {
            FUNCTION_INITIALIZE | FUNCTION_SET_MODE => true,
            FUNCTION_SENSE => self.generation == BiosGeneration::Rs,
            function => {
                self.generation == BiosGeneration::Separate640K
                    && (matches!(function, FUNCTION_SEEK | FUNCTION_RECALIBRATE)
                        || FUNCTIONS_WITHOUT_OPERATION.contains(&function))
            }
        }
    }

    /// Returns whether the input byte holds an active ready signal. The 1 MB
    /// interface gives it in ST3 and the 640 KB interface in the external input
    /// register.
    fn drive_is_ready(&self) -> bool {
        let ready = match self.interface {
            FloppyInterface::High => ST3_READY,
            FloppyInterface::Double => FDC_INPUT_READY,
        };
        self.frame.input & ready != 0
    }

    /// Reads the ready signal of the drive into the input byte. SENSE DRIVE
    /// STATUS selects the drive.
    fn read_ready_signal(&mut self) {
        let head_and_unit = self.head_and_unit();
        self.script
            .command(CMD_SENSE_DRIVE_STATUS, &[head_and_unit]);
        self.script.read_result();
        match self.interface {
            FloppyInterface::High => {}
            FloppyInterface::Double => self.script.read_input_register(),
        }
    }

    /// Returns the flag of the unit in the work area bytes of the interface.
    pub(super) fn unit_flag(&self) -> u8 {
        self.interface.unit_flag(self.unit)
    }

    /// Returns the head and unit parameter of the FDC commands.
    pub(super) fn head_and_unit(&self) -> u8 {
        (self.frame.head << 2 ^ self.frame.device) & 0x07
    }

    /// Writes a value to the control port of the interface.
    pub(super) fn write_control(&mut self, value: u8) {
        self.script.write_port(self.interface.control_port(), value);
    }
}

impl<T: TraceSink> Pc9801Bus<T> {
    /// Asks the ROM stub to run the INT 1Bh call in steps.
    pub(super) fn request_floppy_steps(cpu: &mut impl Cpu) {
        cpu.set_flags(cpu.flags() | FLAGS_CARRY);
    }

    /// Returns whether the INT 1Bh call continues in steps.
    pub(super) fn floppy_steps_are_requested(cpu: &impl Cpu) -> bool {
        cpu.flags() & FLAGS_CARRY != 0
    }

    /// Runs the next step of the floppy call whose frame is on the stack. The
    /// stack pointer addresses the script area. The last step traces the exit
    /// of INT 1Bh.
    pub(super) fn hle_floppy_step(&mut self, cpu: &impl Cpu) {
        let address = iret_stack_base(cpu).wrapping_add(SCRIPT_BYTES);
        let FloppyCallFrame {
            command, device, ..
        } = self.load_floppy_frame(address);
        let Some(result) = self.run_floppy_step(address, FloppyService::SystemBios) else {
            return;
        };
        self.trace_call(
            common::trace_id::provider::PC98_BIOS,
            common::TraceCallInterface::Interrupt(u32::from(DISK_BIOS_VECTOR)),
            Some(u64::from(command)),
            Some(u64::from(device)),
            common::TraceCallPhase::Exit,
            Some(u64::from(u16::from_le_bytes([device, result]))),
        );
    }

    /// Runs the next step of a floppy call of the extension ROM. The stack
    /// pointer addresses the script area. The first step traces the entry of the
    /// call and the last step its exit.
    pub(in crate::bus) fn hle_extension_rom_floppy_step(&mut self, cpu: &impl Cpu) {
        let address = iret_stack_base(cpu).wrapping_add(SCRIPT_BYTES);
        let FloppyCallFrame {
            command,
            device,
            status_port,
            ..
        } = self.load_floppy_frame(address);
        if status_port == 0 {
            self.trace_extension_rom_call(command, device, None);
        }
        if let Some(result) = self.run_floppy_step(address, FloppyService::ExtensionRom) {
            self.trace_extension_rom_call(command, device, Some(result));
        }
    }

    /// Traces the entry of a call of the extension ROM, or its exit with a
    /// result.
    fn trace_extension_rom_call(&mut self, command: u8, device: u8, result: Option<u8>) {
        let phase = match result {
            Some(_) => common::TraceCallPhase::Exit,
            None => common::TraceCallPhase::Enter,
        };
        self.trace_call(
            common::trace_id::provider::PC98_FDD_640K,
            common::TraceCallInterface::Named(common::trace_id::interface::EXTENSION_ROM),
            Some(u64::from(command)),
            Some(u64::from(device)),
            phase,
            result.map(u64::from),
        );
    }

    /// Runs the next step of the floppy call whose state is at the linear
    /// address `address` and stores the script for the ROM stub. Returns the
    /// result of a call that ends with the step.
    pub(super) fn run_floppy_step(&mut self, address: u32, service: FloppyService) -> Option<u8> {
        let frame = self.load_floppy_frame(address);
        let interface = FloppyInterface::of_device(frame.device);
        let mut call = FloppyCall {
            frame,
            interface,
            unit: usize::from(frame.device & 0x03),
            generation: BiosGeneration::of_interface(self.machine_model, interface),
            service,
            script: FloppyScript::new(),
            result: None,
        };
        if call.frame.status_port == 0 {
            call.frame.status_port = interface.status_port();
            call.frame.attempts = ATTEMPTS;
            if service == FloppyService::ExtensionRom && self.fdd_call_rejected(frame.device) {
                self.finish_floppy_call(&mut call, FDD_RESULT_EQUIPMENT_CHECK);
            }
        }
        if call.frame.timed_out {
            self.handle_floppy_timeout(&mut call);
        }
        while call.script.is_empty() {
            match FloppyStep::from_code(call.frame.step) {
                Some(step) => self.advance_floppy_call(&mut call, step),
                None => self.finish_floppy_call(&mut call, FDD_RESULT_TIME_OUT),
            }
        }
        self.store_floppy_frame(&call.frame);
        self.store_floppy_script(&call.frame, &call.script);
        call.result
    }

    /// Handles an FDC that did not answer in time. An initialization unmasks
    /// the FDC interrupt and continues with its last step. Every other command
    /// starts an initialization, and the attempt ends with a timeout after it.
    fn handle_floppy_timeout(&mut self, call: &mut FloppyCall) {
        let initializes =
            FloppyStep::from_code(call.frame.step).is_some_and(FloppyStep::is_initialization);
        if initializes {
            call.script
                .unmask_interrupt(call.interface.interrupt_mask());
            call.next(FloppyStep::InitializeEnd);
        } else if call.frame.command != 0 {
            call.frame.reinitializes = true;
            call.next(FloppyStep::InitializeMask);
        } else {
            self.finish_floppy_attempt(call, FDD_RESULT_TIME_OUT);
        }
    }

    /// Runs a step. It adds operations to the script or selects the next step.
    fn advance_floppy_call(&mut self, call: &mut FloppyCall, step: FloppyStep) {
        match step {
            FloppyStep::BeginAttempt => self.begin_floppy_attempt(call),
            FloppyStep::AwaitMotor => self.await_floppy_motor(call),
            FloppyStep::SelectDensity => self.select_floppy_density(call),
            FloppyStep::SpeedChange => {
                self.start_floppy_ready_wait(call);
                call.next(FloppyStep::AwaitSpeed);
            }
            FloppyStep::AwaitSpeed => {
                if !self.await_ready_floppy_drive(call) {
                    call.next(FloppyStep::PendingFirst);
                }
            }
            FloppyStep::PendingFirst => {
                let flag = call.unit_flag();
                let pending = &mut self.memory.state.ram[PENDING_RECALIBRATIONS];
                if *pending & flag == 0 {
                    call.next(FloppyStep::Seek);
                    return;
                }
                *pending &= !flag;
                call.frame.on_cylinder = false;
                self.start_floppy_recalibration(call, FloppyStep::PendingSecond);
            }
            FloppyStep::PendingSecond => {
                self.start_floppy_recalibration(call, FloppyStep::PendingSettle);
            }
            FloppyStep::PendingSettle => {
                self.settle_floppy_recalibration(call, FloppyStep::PendingEnd);
            }
            FloppyStep::PendingEnd => {
                self.store_floppy_track_zero(call);
                call.next(FloppyStep::Seek);
            }
            FloppyStep::Seek => self.start_floppy_seek(call),
            FloppyStep::SeekEnd => self.end_floppy_seek(call),
            FloppyStep::Ready => self.start_floppy_ready_check(call),
            FloppyStep::ReadyEnd => {
                if call.drive_is_ready() {
                    call.next(FloppyStep::Function);
                } else {
                    let reports_capabilities =
                        call.frame.command & !COMMAND_SEEKS == COMMAND_SENSE_CAPABILITIES;
                    let capabilities = if reports_capabilities {
                        self.fdd_sense_capabilities(call.frame.command, call.frame.device)
                    } else {
                        0x00
                    };
                    self.finish_floppy_attempt(call, FDD_RESULT_NOT_READY | capabilities);
                }
            }
            FloppyStep::Function => self.start_floppy_function(call),
            FloppyStep::ProgramDma => self.program_floppy_dma(call),
            FloppyStep::StartTransfer => self.start_floppy_transfer(call),
            FloppyStep::ContinueTransfer => self.continue_floppy_transfer(call),
            FloppyStep::EndTransfer => self.end_floppy_transfer(call),
            FloppyStep::EndWrite => self.finish_floppy_attempt(call, call.frame.input),
            FloppyStep::EndReadId => self.end_floppy_read_id(call),
            FloppyStep::EndSense => {
                let FloppyCallFrame {
                    command,
                    device,
                    input,
                    ..
                } = call.frame;
                let result = self.fdd_sense_result(command, device, input);
                self.finish_floppy_attempt(call, result);
            }
            FloppyStep::RecalibrateSecond => {
                self.start_floppy_recalibration(call, FloppyStep::RecalibrateSettle);
            }
            FloppyStep::RecalibrateSettle => {
                self.settle_floppy_recalibration(call, FloppyStep::RecalibrateEnd);
            }
            FloppyStep::RecalibrateEnd => {
                self.store_floppy_track_zero(call);
                self.finish_floppy_attempt(call, call.frame.input);
            }
            FloppyStep::InitializeMask => self.mask_floppy_initialization(call),
            FloppyStep::InitializeReset => self.reset_floppy_controller(call),
            FloppyStep::InitializeRecalibrate => {
                for unit in 0..UNITS as u8 {
                    call.script.command(CMD_RECALIBRATE, &[unit]);
                }
                call.next(FloppyStep::InitializeWait);
            }
            FloppyStep::InitializeWait => self.await_floppy_initialization(call),
            FloppyStep::InitializeResults => self.take_floppy_initialization_results(call),
            FloppyStep::InitializeEnd => {
                self.store_floppy_equipment(call.interface);
                let result = if std::mem::take(&mut call.frame.reinitializes) {
                    call.frame.on_cylinder = false;
                    FDD_RESULT_TIME_OUT
                } else {
                    if call.function() == FUNCTION_SET_MODE {
                        self.set_fdd_operation_mode(call.frame.command, call.frame.device);
                    }
                    0x00
                };
                self.finish_floppy_attempt(call, result);
            }
            FloppyStep::Complete => self.finish_floppy_attempt(call, 0x00),
        }
    }

    /// Returns whether the BIOS rejects a call while the FDC interrupt is
    /// masked. The BIOS of the PC-9801VM and the PC-9801VX checks only the
    /// interrupt of the 640 KB interface.
    pub(super) fn floppy_interrupt_is_required(&self, device: u8) -> bool {
        let interface = FloppyInterface::of_device(device);
        match BiosGeneration::of_interface(self.machine_model, interface) {
            BiosGeneration::Vm => interface == FloppyInterface::Double,
            BiosGeneration::Separate640K | BiosGeneration::Rs => true,
        }
    }

    /// Returns whether the slave PIC masks the FDC interrupt of a device type.
    pub(super) fn floppy_interrupt_is_masked(&self, device: u8) -> bool {
        self.pic.state.chips[1].imr & FloppyInterface::of_device(device).interrupt_mask() != 0
    }

    /// Returns whether the BIOS controls the motor of an interface. The 1 MB
    /// interface mode has the motor control after INT 1Bh function 83h.
    fn floppy_motor_is_controlled(&self, interface: FloppyInterface) -> bool {
        match (
            interface,
            BiosGeneration::of_interface(self.machine_model, interface),
        ) {
            (FloppyInterface::Double, _) => true,
            (FloppyInterface::High, BiosGeneration::Vm | BiosGeneration::Separate640K) => false,
            (FloppyInterface::High, BiosGeneration::Rs) => {
                self.memory.state.ram[SYSTEM_TYPE] & SYSTEM_TYPE_MOTOR_CONTROL != 0
            }
        }
    }

    /// Returns whether a call initializes the separate 640 KB drives, which
    /// unmasks the FDC interrupt.
    fn opens_floppy_interrupt(call: &FloppyCall) -> bool {
        call.generation == BiosGeneration::Separate640K
            && (call.function() == FUNCTION_INITIALIZE || Self::mode_starts_initialization(call))
    }

    /// Returns whether the operation mode function of a call first initializes
    /// the FDC. 8Eh does this for the separate 640 KB drives.
    fn mode_starts_initialization(call: &FloppyCall) -> bool {
        call.generation == BiosGeneration::Separate640K
            && call.function() == FUNCTION_SET_MODE
            && call.frame.command & COMMAND_VARIANT != 0
    }

    /// Starts an attempt. A drive whose motor timer ran out gets time to reach
    /// its speed.
    fn begin_floppy_attempt(&mut self, call: &mut FloppyCall) {
        if self.floppy_interrupt_is_required(call.frame.device)
            && self.floppy_interrupt_is_masked(call.frame.device)
            && !Self::opens_floppy_interrupt(call)
        {
            self.finish_floppy_attempt(call, FDD_RESULT_EQUIPMENT_CHECK);
            return;
        }
        call.next(FloppyStep::SelectDensity);
        if !self.floppy_motor_is_controlled(call.interface) {
            return;
        }
        let counter = &mut self.memory.state.ram[call.interface.motor_counter()];
        let motor_was_off = std::mem::take(counter) == 0;
        call.write_control(CONTROL_MOTOR_ON);
        if !self.floppy_motor_needs_time(call, motor_was_off) {
            return;
        }
        if self.memory.state.ram[DUAL_MODE_EQUIPMENT] & call.unit_flag() == 0 {
            call.script.delay(DELAY_FULL_LOOP);
            self.start_floppy_ready_wait(call);
            call.next(FloppyStep::AwaitMotor);
        }
    }

    /// Returns the emulated time in milliseconds. The value wraps.
    fn floppy_milliseconds(&self) -> u16 {
        (self.fdc_now() / 1_000_000) as u16
    }

    /// Starts the wait for a ready drive and reads the ready signal.
    fn start_floppy_ready_wait(&self, call: &mut FloppyCall) {
        call.frame.ready_wait_end = self
            .floppy_milliseconds()
            .wrapping_add(READY_WAIT_MILLISECONDS);
        call.read_ready_signal();
    }

    /// Returns whether a call waits for the speed of the motor. The PC-9801RS
    /// generation also waits after a report that the drive lost its ready
    /// signal, and takes the report.
    fn floppy_motor_needs_time(&mut self, call: &FloppyCall, motor_was_off: bool) -> bool {
        if motor_was_off {
            return true;
        }
        match call.generation {
            BiosGeneration::Vm | BiosGeneration::Separate640K => false,
            BiosGeneration::Rs => {
                let results = call.interface.seek_results(call.unit);
                let status = &mut self.memory.state.ram[results];
                let not_ready = *status & ST0_NOT_READY_REPORT == ST0_NOT_READY_REPORT;
                if not_ready {
                    *status &= !ST0_READY_REPORT;
                }
                not_ready
            }
        }
    }

    /// Repeats the ready check until the drive is ready or the wait ends. Returns
    /// whether the wait continues.
    fn await_ready_floppy_drive(&self, call: &mut FloppyCall) -> bool {
        let wait_end = call.frame.ready_wait_end;
        let continues =
            !call.drive_is_ready() && self.floppy_milliseconds().wrapping_sub(wait_end) as i16 <= 0;
        if continues {
            call.script.delay(DELAY_FULL_LOOP);
            call.read_ready_signal();
        }
        continues
    }

    /// Waits for a ready drive after a motor start. After the wait the 1 MB
    /// interface ends the attempt of a function that needs a ready drive. The 640
    /// KB interface checks the ready signal again before the function.
    fn await_floppy_motor(&mut self, call: &mut FloppyCall) {
        if self.await_ready_floppy_drive(call) {
            return;
        }
        if !call.drive_is_ready()
            && call.interface == FloppyInterface::High
            && !call.needs_no_ready_drive()
        {
            self.finish_floppy_attempt(call, FDD_RESULT_NOT_READY);
            return;
        }
        call.next(FloppyStep::SelectDensity);
    }

    /// Marks all units of the interface of a device type for a recalibration.
    pub(super) fn request_floppy_recalibration(&mut self, device: u8) {
        let units = FloppyInterface::of_device(device).all_unit_flags();
        self.memory.state.ram[PENDING_RECALIBRATIONS] |= units;
    }

    /// Selects the access mode and the density of the device type. A density
    /// change resets the FDC, sets the timing of the drives and marks all units
    /// for a recalibration. A density change can change the speed of every drive
    /// with several access modes. The first attempt of each unit after the change
    /// waits until its drive is ready again or the wait ends. Its recalibration
    /// follows the wait.
    fn select_floppy_density(&mut self, call: &mut FloppyCall) {
        call.next(FloppyStep::PendingFirst);
        if !self.machine_model.has_dual_mode_floppy_drives() {
            return;
        }
        let device = call.frame.device;
        let access_mode = bios_access_mode(device);
        let selected_mode = self.floppy_access_mode(call.unit);
        let mode_changes = selected_mode.is_some_and(|mode| mode != access_mode);
        if mode_changes {
            let mode = match access_mode {
                AccessMode::HighCapacity => ACCESS_MODE_1440K,
                AccessMode::Standard => 0x00,
            };
            let value = (call.unit as u8) << 5 | ACCESS_MODE_CHANGE | mode;
            call.script.write_port(FloppyPort::AccessMode, value);
        }

        let density_changes = self.floppy_density_changes(device);
        if density_changes {
            let motor_control =
                if self.memory.state.ram[SYSTEM_TYPE] & SYSTEM_TYPE_MOTOR_CONTROL != 0 {
                    INTERFACE_MODE_MOTOR_CONTROL
                } else {
                    0x00
                };
            let modes = self.floppy.fdc_media() ^ INTERFACE_MODE_HIGH_DENSITY;
            call.script.write_port(
                FloppyPort::InterfaceMode,
                modes & INTERFACE_MODE_BITS | motor_control,
            );
            self.request_floppy_recalibration(device);
            call.write_control(CONTROL_RESET_FOR_DENSITY);
            call.write_control(CONTROL_DMA_AND_MOTOR);
        }
        if let Some(timing) = self.take_floppy_timing(call.generation, device, density_changes) {
            call.script.command(CMD_SPECIFY, &timing);
        }
        let recalibrates = self.memory.state.ram[PENDING_RECALIBRATIONS] & call.unit_flag() != 0;
        if mode_changes || recalibrates && selected_mode.is_some() {
            call.next(FloppyStep::SpeedChange);
        }
    }

    /// Returns whether port BEh selects another density than a device type.
    fn floppy_density_changes(&self, device: u8) -> bool {
        let is_high_density = self.floppy.fdc_media() & INTERFACE_MODE_HIGH_DENSITY != 0;
        is_high_density != (bios_media_density(device) == MediaDensity::High)
    }

    /// Returns the timing for the drive of a call when the FDC holds another
    /// one. The PC-9801RS generation notes the timing of the built-in drives in
    /// the system type flags.
    fn take_floppy_timing(
        &mut self,
        generation: BiosGeneration,
        device: u8,
        density_changes: bool,
    ) -> Option<SpecifyTiming> {
        let density = bios_media_density(device);
        match generation {
            BiosGeneration::Separate640K => None,
            BiosGeneration::Vm => density_changes.then_some(match density {
                MediaDensity::High => TIMING_HIGH_DENSITY_VM,
                MediaDensity::Double => TIMING_DOUBLE_DENSITY_VM,
            }),
            BiosGeneration::Rs => {
                let built_in = FloppyInterface::of_device(device).drive_is_built_in(device & 0x03);
                let system_type = &mut self.memory.state.ram[SYSTEM_TYPE];
                let timing_is_built_in = *system_type & SYSTEM_TYPE_BUILT_IN_TIMING != 0;
                if !density_changes && timing_is_built_in == built_in {
                    return None;
                }
                if built_in {
                    *system_type |= SYSTEM_TYPE_BUILT_IN_TIMING;
                } else {
                    *system_type &= !SYSTEM_TYPE_BUILT_IN_TIMING;
                }
                Some(match (built_in, density) {
                    (true, MediaDensity::High) => TIMING_HIGH_DENSITY_BUILT_IN,
                    (true, MediaDensity::Double) => TIMING_DOUBLE_DENSITY_BUILT_IN,
                    (false, MediaDensity::High) => TIMING_HIGH_DENSITY_EXTERNAL,
                    (false, MediaDensity::Double) => TIMING_DOUBLE_DENSITY_EXTERNAL,
                })
            }
        }
    }

    /// Clears the interrupt flag of the unit of a call.
    pub(super) fn clear_floppy_interrupt_flag(&mut self, call: &FloppyCall) {
        self.memory.state.ram[call.interface.interrupt_flags()] &= !call.unit_flag();
    }

    /// Adds the wait for the interrupt of a command to the script.
    pub(super) fn await_floppy_command(&self, call: &mut FloppyCall) {
        let rounds = match self.machine_model {
            MachineModel::PC9801F
            | MachineModel::PC9801VM
            | MachineModel::PC9801VX
            | MachineModel::PC9801RS
            | MachineModel::PC9801RA => COMMAND_WAIT_ROUNDS,
            MachineModel::PC9821AS | MachineModel::PC9821AP => COMMAND_WAIT_ROUNDS_PC9821,
        };
        call.script.wait_interrupt(call.unit_flag(), rounds);
    }

    /// Starts a command and the wait for its interrupt.
    pub(super) fn start_floppy_command(
        &mut self,
        call: &mut FloppyCall,
        command: u8,
        parameters: &[u8],
        next: FloppyStep,
    ) {
        self.clear_floppy_interrupt_flag(call);
        call.script.command(command, parameters);
        self.await_floppy_command(call);
        call.next(next);
    }

    /// Starts one of the two commands of a recalibration.
    fn start_floppy_recalibration(&mut self, call: &mut FloppyCall, next: FloppyStep) {
        let unit = call.unit as u8;
        self.start_floppy_command(call, CMD_RECALIBRATE, &[unit], next);
    }

    /// Keeps the result of a recalibration in the input byte and waits.
    fn settle_floppy_recalibration(&mut self, call: &mut FloppyCall, next: FloppyStep) {
        call.frame.input = self.take_floppy_seek_result(call);
        call.script.delay(DELAY_RECALIBRATION);
        call.next(next);
    }

    /// Takes the result of a seek command after its interrupt.
    fn take_floppy_seek_result(&mut self, call: &FloppyCall) -> u8 {
        let status = self.memory.state.ram[call.interface.seek_results(call.unit)];
        self.clear_floppy_interrupt_flag(call);
        floppy_result(status, 0x00, 0x00)
    }

    /// Stores cylinder 0 as the current cylinder of a 1 MB unit. The interrupt
    /// handler stores the cylinder of a 640 KB unit.
    fn store_floppy_track_zero(&mut self, call: &FloppyCall) {
        if call.interface == FloppyInterface::High {
            self.memory.state.ram[call.interface.current_cylinder(call.unit)] = 0;
        }
    }

    /// Returns the drive cylinder of a disk cylinder. A disk with 40 cylinders
    /// uses every second cylinder of a 640 KB drive. The disks of device type 50h
    /// have 40 cylinders. The drive mode tells it for the other device types.
    fn floppy_target_cylinder(&self, device: u8, cylinder: u8) -> u8 {
        let unit = device & 0x03;
        let has_40_cylinders = device & 0xF0 == 0x50
            || bios_media_density(device) == MediaDensity::Double
                && self
                    .fdd_mode_address(device)
                    .is_some_and(|address| self.memory.state.ram[address] & 0x10 << unit == 0);
        if has_40_cylinders {
            cylinder << 1
        } else {
            cylinder
        }
    }

    /// Starts the seek of a call. A drive on the wanted cylinder needs no
    /// command. The separate 640 KB drives always get the command.
    fn start_floppy_seek(&mut self, call: &mut FloppyCall) {
        if call.frame.command & COMMAND_SEEKS == 0 || call.frame.on_cylinder {
            call.next(FloppyStep::Ready);
            return;
        }
        let target = self.floppy_target_cylinder(call.frame.device, call.frame.cylinder);
        let ram = &self.memory.state.ram;
        let cylinder_is_known = match (call.interface, call.generation) {
            (_, BiosGeneration::Separate640K) => false,
            (FloppyInterface::High, _) => true,
            (FloppyInterface::Double, _) => {
                ram[call.interface.seek_results(call.unit)] & ST0_SEEK_END != 0
            }
        };
        if cylinder_is_known && ram[call.interface.current_cylinder(call.unit)] == target {
            Self::complete_floppy_seek(call);
            return;
        }
        let parameters = [call.head_and_unit(), target];
        self.start_floppy_command(call, CMD_SEEK, &parameters, FloppyStep::SeekEnd);
    }

    /// Takes the result of the seek of a call.
    fn end_floppy_seek(&mut self, call: &mut FloppyCall) {
        let result = self.take_floppy_seek_result(call);
        if call.interface == FloppyInterface::High {
            let results = call.interface.seek_results(call.unit);
            let ram = &mut self.memory.state.ram;
            ram[results + RESULTS_1MB_CYLINDER] = ram[results + 1];
        }
        if result >= FDD_RESULT_FIRST_ERROR {
            self.finish_floppy_attempt(call, result);
        } else {
            Self::complete_floppy_seek(call);
        }
    }

    /// Notes that the drive is on the wanted cylinder. The later attempts of
    /// the call keep the cylinder until a recalibration.
    fn complete_floppy_seek(call: &mut FloppyCall) {
        call.frame.on_cylinder = true;
        call.next(FloppyStep::Ready);
    }

    /// Reads the ready signal of a drive on the 640 KB interface before the
    /// function. With attention interrupts the FDC sees the ready signal itself
    /// and reports a drive that is not ready.
    fn start_floppy_ready_check(&mut self, call: &mut FloppyCall) {
        let attention_enabled = call.generation != BiosGeneration::Separate640K
            && self.memory.state.ram[BIOS_FLAG] & BIOS_FLAG_ATTENTION_INTERRUPT != 0;
        if call.interface == FloppyInterface::High
            || call.needs_no_ready_drive()
            || attention_enabled
        {
            call.next(FloppyStep::Function);
            return;
        }
        call.read_ready_signal();
        call.next(FloppyStep::ReadyEnd);
    }

    /// Starts the function of a call after its seek.
    fn start_floppy_function(&mut self, call: &mut FloppyCall) {
        match call.function() {
            FUNCTION_SEEK => call.next(FloppyStep::Complete),
            FUNCTION_VERIFY
            | FUNCTION_READ_DIAGNOSTIC
            | FUNCTION_WRITE_DATA
            | FUNCTION_READ_DATA
            | FUNCTION_WRITE_DELETED_DATA
            | FUNCTION_READ_DELETED_DATA
            | FUNCTION_FORMAT => call.next(FloppyStep::ProgramDma),
            FUNCTION_SENSE => {
                let head_and_unit = call.frame.device & DEVICE_HEAD_AND_UNIT;
                call.script
                    .command(CMD_SENSE_DRIVE_STATUS, &[head_and_unit]);
                call.script.read_result();
                call.next(FloppyStep::EndSense);
            }
            FUNCTION_SET_MODE if Self::mode_starts_initialization(call) => {
                call.next(FloppyStep::InitializeMask);
            }
            FUNCTION_SET_MODE => {
                self.set_fdd_operation_mode(call.frame.command, call.frame.device);
                call.next(FloppyStep::Complete);
            }
            function if FUNCTIONS_WITHOUT_OPERATION.contains(&function) => {
                call.next(FloppyStep::Complete);
            }
            FUNCTION_READ_ID => self.start_floppy_read_id(call),
            FUNCTION_RECALIBRATE => {
                self.start_floppy_recalibration(call, FloppyStep::RecalibrateSecond);
            }
            FUNCTION_INITIALIZE => self.start_floppy_initialization(call),
            _ => self.finish_floppy_attempt(call, FDD_RESULT_EQUIPMENT_CHECK),
        }
    }

    /// Starts INT 1Bh function 03h or 83h. 83h enables the attention interrupts
    /// of the 640 KB interface. For the 1 MB interface it enables the motor
    /// control of the PC-9801RS generation. It equals 03h for the 1 MB interface
    /// of the PC-9801VM generation and for the separate 640 KB drives.
    fn start_floppy_initialization(&mut self, call: &mut FloppyCall) {
        if call.frame.command & COMMAND_VARIANT == 0 {
            call.next(FloppyStep::InitializeMask);
            return;
        }
        match (call.interface, call.generation) {
            (FloppyInterface::High, BiosGeneration::Vm) | (_, BiosGeneration::Separate640K) => {
                call.next(FloppyStep::InitializeMask);
            }
            (FloppyInterface::High, BiosGeneration::Rs) => {
                let ram = &mut self.memory.state.ram;
                ram[MOTOR_COUNTER_RELOAD] = MOTOR_COUNTER_START;
                ram[MOTOR_COUNTER_1MB] = 0;
                ram[SYSTEM_TYPE] |= SYSTEM_TYPE_MOTOR_CONTROL;
                self.enable_floppy_motor_control(call);
                call.write_control(CONTROL_MOTOR_ON);
                call.next(FloppyStep::Complete);
            }
            (FloppyInterface::Double, BiosGeneration::Vm | BiosGeneration::Rs) => {
                self.memory.state.ram[BIOS_FLAG] |= BIOS_FLAG_ATTENTION_INTERRUPT;
                call.write_control(CONTROL_CLEAR_FORCED_READY);
                call.write_control(CONTROL_MOTOR_ON);
                call.next(FloppyStep::Complete);
            }
        }
    }

    /// Lets MTON control the motor in the 1 MB interface mode.
    fn enable_floppy_motor_control(&mut self, call: &mut FloppyCall) {
        let modes = self.floppy.fdc_media() & INTERFACE_MODE_BITS;
        call.script.write_port(
            FloppyPort::InterfaceMode,
            modes | INTERFACE_MODE_MOTOR_CONTROL,
        );
    }

    /// Masks the FDC interrupt for the reset of an initialization. All units
    /// get the modes for two sides and 80 cylinders. 8Eh of the separate 640 KB
    /// drives keeps the modes.
    fn mask_floppy_initialization(&mut self, call: &mut FloppyCall) {
        call.frame.counter = 0;
        call.script.mask_interrupt(call.interface.interrupt_mask());
        call.next(FloppyStep::InitializeReset);
        if Self::mode_starts_initialization(call) {
            return;
        }
        if let Some(mode) = self.fdd_mode_address(call.frame.device) {
            self.memory.state.ram[mode] = 0xFF;
        }
        match call.interface {
            FloppyInterface::High => self.install_1mb_format_pointer(),
            FloppyInterface::Double => {
                self.install_640k_format_pointer();
                self.memory.state.ram[MOTOR_COUNTER_RELOAD] = MOTOR_COUNTER_START;
                if call.generation != BiosGeneration::Separate640K {
                    call.write_control(CONTROL_MOTOR_ON);
                    call.script.delay(self.floppy_reset_delay());
                }
            }
        }
    }

    /// Returns the delay before the reset of the 640 KB interface of the dual
    /// mode drives. It follows the clock lineage and the CPU flag of the work
    /// area.
    fn floppy_reset_delay(&self) -> u16 {
        let is_8mhz_lineage = self.memory.state.ram[CLOCK_FLAGS] & 0x80 != 0;
        let is_v30 = self.memory.state.ram[CLOCK_FLAGS] & 0x40 != 0;
        let full_loops = match (is_8mhz_lineage, is_v30) {
            (false, true) => 7,
            (true, false) => 8,
            (false, false) | (true, true) => 6,
        };
        full_loops * DELAY_FULL_LOOP
    }

    /// Resets the FDC, installs its interrupt handler and sets the timing of
    /// the drives.
    fn reset_floppy_controller(&mut self, call: &mut FloppyCall) {
        let interface = call.interface;
        let units = interface.all_unit_flags();
        self.memory.state.ram[interface.equipment_flags()] &= !units;
        self.memory.state.ram[interface.interrupt_flags()] &= !units;
        match call.service {
            FloppyService::SystemBios => {
                self.install_stub_bios_vector(interface.interrupt_vector());
            }
            FloppyService::ExtensionRom => self.write_ivt_entry(
                usize::from(interface.interrupt_vector()),
                ROM_SEGMENT,
                Fdd640kHle::interrupt_handler_offset(interface == FloppyInterface::High),
            ),
        }
        let (reset, release) = match (interface, call.generation) {
            (_, BiosGeneration::Separate640K) => (CONTROL_RESET_SEPARATE_640K, CONTROL_MOTOR_ON),
            (FloppyInterface::High, _) | (FloppyInterface::Double, BiosGeneration::Vm) => {
                (CONTROL_RESET, CONTROL_FORCED_READY)
            }
            (FloppyInterface::Double, BiosGeneration::Rs) => {
                let attention_enabled =
                    self.memory.state.ram[BIOS_FLAG] & BIOS_FLAG_ATTENTION_INTERRUPT != 0;
                let release = if attention_enabled {
                    CONTROL_FORCE_READY
                } else {
                    CONTROL_FORCED_READY
                };
                (CONTROL_RESET_AND_FORCE_READY, release)
            }
        };
        match call.generation {
            BiosGeneration::Vm | BiosGeneration::Separate640K => {}
            BiosGeneration::Rs => {
                self.memory.state.ram[SYSTEM_TYPE] &= !SYSTEM_TYPE_BUILT_IN_TIMING;
            }
        }
        if interface == FloppyInterface::Double {
            self.memory.state.ram[MOTOR_COUNTER_640K] = 0;
        }
        call.write_control(reset);
        call.write_control(release);
        let timing = self.floppy_initial_timing(call.generation);
        call.script.command(CMD_SPECIFY, &timing);
        call.next(FloppyStep::InitializeRecalibrate);
    }

    /// Returns the timing of the drives after an initialization.
    fn floppy_initial_timing(&self, generation: BiosGeneration) -> SpecifyTiming {
        let is_high_density = self.floppy.fdc_media() & INTERFACE_MODE_HIGH_DENSITY != 0;
        match (generation, is_high_density) {
            (BiosGeneration::Separate640K, _) => TIMING_INITIAL_SEPARATE_640K,
            (BiosGeneration::Vm, true) => TIMING_HIGH_DENSITY_VM,
            (BiosGeneration::Vm, false) => TIMING_INITIAL_DOUBLE_DENSITY_VM,
            (BiosGeneration::Rs, true) => TIMING_HIGH_DENSITY_EXTERNAL,
            (BiosGeneration::Rs, false) => TIMING_DOUBLE_DENSITY_EXTERNAL,
        }
    }

    /// Unmasks the FDC interrupt and waits for the results of all units.
    fn await_floppy_initialization(&mut self, call: &mut FloppyCall) {
        let rounds = match call.generation {
            BiosGeneration::Vm | BiosGeneration::Separate640K => INITIALIZE_WAIT_ROUNDS_VM,
            BiosGeneration::Rs => INITIALIZE_WAIT_ROUNDS_RS,
        };
        call.script
            .unmask_interrupt(call.interface.interrupt_mask());
        if call.interface == FloppyInterface::High
            && call.frame.counter == 0
            && self.floppy_motor_is_controlled(call.interface)
        {
            self.enable_floppy_motor_control(call);
        }
        call.script
            .wait_interrupt(call.interface.all_unit_flags(), rounds);
        call.next(FloppyStep::InitializeResults);
    }

    /// Takes the results of a recalibration of all units. The first round only
    /// clears the ready line reports after the reset. The second round finds
    /// the connected units.
    fn take_floppy_initialization_results(&mut self, call: &mut FloppyCall) {
        let interface = call.interface;
        self.memory.state.ram[interface.interrupt_flags()] &= !interface.all_unit_flags();
        if call.frame.counter == 0 {
            call.frame.counter = 1;
            call.script.mask_interrupt(interface.interrupt_mask());
            call.next(FloppyStep::InitializeRecalibrate);
            return;
        }
        let ram = &mut self.memory.state.ram;
        for unit in 0..UNITS {
            if ram[interface.seek_results(unit)] & ST0_INTERRUPT_CODE == 0 {
                ram[interface.equipment_flags()] |= interface.unit_flag(unit);
            }
            ram[interface.current_cylinder(unit)] = 0;
        }
        match interface {
            FloppyInterface::High => call.write_control(CONTROL_DMA_AND_MOTOR),
            FloppyInterface::Double => {
                self.memory.state.ram[MOTOR_COUNTER_640K] = MOTOR_COUNTER_START;
                Self::arm_floppy_motor_timer(call);
            }
        }
        if call.generation == BiosGeneration::Separate640K {
            call.script.command(CMD_SPECIFY, &TIMING_SEPARATE_640K);
        }
        call.next(FloppyStep::InitializeEnd);
    }

    /// Stores the units that the type signals and DIP switch 2 leave in the
    /// equipment word of a model with dual mode drives.
    fn store_floppy_equipment(&mut self, interface: FloppyInterface) {
        if !self.machine_model.has_dual_mode_floppy_drives() {
            return;
        }
        let has_640kb_mode = self.floppy.fdc_media() & INTERFACE_MODE_1MB == 0;
        if interface == FloppyInterface::Double && has_640kb_mode {
            let input = interface.input_register();
            let mut dual_mode_units = 0x00;
            if input & 0x04 != 0 {
                dual_mode_units |= 0x30;
            }
            if input & 0x08 != 0 {
                dual_mode_units |= 0xC0;
            }
            let mode_is_fixed =
                self.io_read_byte_impl(INTERFACE_MODE_PORT) & INTERFACE_MODE_IS_FIXED != 0;
            let ram = &mut self.memory.state.ram;
            ram[DUAL_MODE_EQUIPMENT] = ram[EQUIPMENT_HIGH] & 0xF0 & !dual_mode_units;
            ram[EQUIPMENT_HIGH] &= dual_mode_units | 0x0F;
            if mode_is_fixed {
                ram[DUAL_MODE_EQUIPMENT] &= 0x0F;
            }
        }
        if self.io_read_byte_impl(DIP_SWITCH_2_PORT) & DIP_SWITCH_2_ALL_UNITS == 0 {
            let interface_is_1mb = self.memory.state.ram[BIOS_FLAG] & BIOS_FLAG_1MB_INTERFACE != 0;
            let units = if interface_is_1mb { 0xFFF3 } else { 0x3FFF };
            let equipment = self.ram_read_u16(EQUIPMENT) & units;
            self.ram_write_u16(EQUIPMENT, equipment);
        }
    }

    /// Sets the floppy work area to the state after the initialization of both
    /// interfaces. All motors run.
    pub(in crate::bus) fn initialize_floppy_work_area(&mut self) {
        self.install_640k_format_pointer();
        self.install_1mb_format_pointer();
        let ram = &mut self.memory.state.ram;
        // All drives have two sides and 80 cylinders.
        ram[F2HD_MODE] = 0xFF;
        ram[F2DD_MODE] = 0xFF;
        ram[PENDING_RECALIBRATIONS] = 0x00;
        ram[DUAL_MODE_EQUIPMENT] = 0x00;
        ram[MOTOR_COUNTER_640K] = MOTOR_COUNTER_START;
        ram[MOTOR_COUNTER_RELOAD] = MOTOR_COUNTER_START;
        ram[FLAGS_1MB] = 0x00;
        ram[FLAGS_640K] = 0x00;
        ram[RESULTS_1MB..RESULTS_1MB + UNITS * RESULTS_1MB_STRIDE].fill(0);
        ram[SEEK_RESULTS_640K..SEEK_RESULTS_640K + UNITS * SEEK_RESULTS_640K_STRIDE].fill(0);
        if self.machine_model.has_dual_mode_floppy_drives() {
            self.store_floppy_recalibrations(FloppyInterface::High);
        } else {
            for unit in 0..UNITS {
                let results = FloppyInterface::Double.seek_results(unit);
                self.memory.state.ram[results] = ST0_INTERRUPT_CODE | unit as u8;
            }
        }
        let units = self.floppy.fdc_1mb().state.drive_equipped & 0x0F;
        let ram = &mut self.memory.state.ram;
        ram[EQUIPMENT] = units;
        ram[EQUIPMENT_HIGH] = if self.machine_model.has_dual_mode_floppy_drives() {
            0x00
        } else {
            units << 4
        };
    }

    /// Sets the timing of both FDCs to the state after the initialization of the
    /// 1 MB interface mode. The control register of the separate 640 KB drives
    /// gets no forced ready signal.
    pub(in crate::bus) fn initialize_floppy_controllers(&mut self) {
        let (high, double) = match self.machine_model {
            MachineModel::PC9801F => {
                self.floppy.fdc_640k_mut().state.control = CONTROL_MOTOR_ON;
                (TIMING_HIGH_DENSITY_VM, TIMING_SEPARATE_640K)
            }
            MachineModel::PC9801VM | MachineModel::PC9801VX => {
                (TIMING_HIGH_DENSITY_VM, TIMING_INITIAL_DOUBLE_DENSITY_VM)
            }
            MachineModel::PC9801RS
            | MachineModel::PC9801RA
            | MachineModel::PC9821AS
            | MachineModel::PC9821AP => {
                (TIMING_HIGH_DENSITY_BUILT_IN, TIMING_DOUBLE_DENSITY_BUILT_IN)
            }
        };
        self.set_floppy_timing(FloppyInterface::High, high);
        self.set_floppy_timing(FloppyInterface::Double, double);
    }

    /// Sets the timing of an FDC like the SPECIFY command.
    fn set_floppy_timing(&mut self, interface: FloppyInterface, timing: SpecifyTiming) {
        let fdc = match interface {
            FloppyInterface::High => self.floppy.fdc_1mb_mut(),
            FloppyInterface::Double => self.floppy.fdc_640k_mut(),
        };
        let [step_and_unload, load] = timing;
        fdc.state.srt = step_and_unload >> 4;
        fdc.state.hut = step_and_unload & 0x0F;
        fdc.state.hlt = load >> 1;
    }

    /// Stores the results of a recalibration of all units of an interface.
    fn store_floppy_recalibrations(&mut self, interface: FloppyInterface) {
        let units = self.floppy.fdc_1mb().state.drive_equipped;
        let ram = &mut self.memory.state.ram;
        for unit in 0..UNITS {
            let status = if units & 0x01 << unit != 0 {
                ST0_SEEK_END
            } else {
                ST0_MISSING_DRIVE
            };
            ram[interface.seek_results(unit)] = status | unit as u8;
            ram[interface.current_cylinder(unit)] = 0;
        }
    }

    /// Changes the dual mode drives to the 640 KB interface. The FDC and the work
    /// area get the state after an initialization of the interface, and the motor
    /// timer starts.
    pub(super) fn take_640k_interface(&mut self) {
        self.select_floppy_interface_mode(false);
        let ram = &mut self.memory.state.ram;
        let units = ram[EQUIPMENT] & 0x0F;
        ram[EQUIPMENT] &= 0xF0;
        ram[EQUIPMENT_HIGH] = ram[EQUIPMENT_HIGH] & 0x0F | units << 4;
        ram[DUAL_MODE_EQUIPMENT] = 0x00;
        ram[MOTOR_COUNTER_640K] = MOTOR_COUNTER_START;
        self.store_floppy_recalibrations(FloppyInterface::Double);

        let generation = BiosGeneration::of_interface(self.machine_model, FloppyInterface::Double);
        match generation {
            BiosGeneration::Vm | BiosGeneration::Separate640K => {}
            BiosGeneration::Rs => {
                self.memory.state.ram[SYSTEM_TYPE] &= !SYSTEM_TYPE_BUILT_IN_TIMING;
            }
        }
        let timing = self.floppy_initial_timing(generation);
        self.set_floppy_timing(FloppyInterface::Double, timing);
        for control in [CONTROL_START_MOTOR_TIMER, CONTROL_ARM_MOTOR_TIMER] {
            self.write_fdc_control(INTERFACE_640K, control);
        }

        let mask = &mut self.pic.state.chips[1].imr;
        *mask = *mask & !SLAVE_PIC_MASK_FDC_640K | SLAVE_PIC_MASK_FDC_1MB;
        self.pic.invalidate_irq_cache();
    }

    /// Restarts the motor timer of the interface of a call.
    fn arm_floppy_motor_timer(call: &mut FloppyCall) {
        call.write_control(CONTROL_START_MOTOR_TIMER);
        call.write_control(CONTROL_ARM_MOTOR_TIMER);
    }

    /// Ends an attempt with a result. An error starts the next attempt, or ends
    /// the call without retries.
    pub(super) fn finish_floppy_attempt(&mut self, call: &mut FloppyCall, result: u8) {
        if self.floppy_motor_is_controlled(call.interface) {
            let ram = &mut self.memory.state.ram;
            ram[call.interface.motor_counter()] = ram[MOTOR_COUNTER_RELOAD];
        }
        let retries = result >= FDD_RESULT_FIRST_RETRIED
            && call.frame.command & COMMAND_WITHOUT_RETRIES == 0
            && call.frame.attempts > 1;
        if retries {
            call.frame.attempts -= 1;
            call.next(FloppyStep::BeginAttempt);
            return;
        }
        if self.floppy_motor_is_controlled(call.interface) {
            Self::arm_floppy_motor_timer(call);
        }
        self.finish_floppy_call(call, result);
    }

    /// Returns a result to the caller of INT 1Bh.
    fn finish_floppy_call(&mut self, call: &mut FloppyCall, result: u8) {
        call.result = Some(result);
        call.frame.command = result;
        self.set_floppy_frame_carry(&call.frame, result >= FDD_RESULT_FIRST_ERROR);
        call.script.finish();
    }
}

#[cfg(test)]
mod tests {
    use common::{Bus, Cpu, CpuMode, MachineModel, NoTrace};
    use device::floppy::{D88Disk, D88MediaType, FloppyImage};

    use super::{
        super::{F2DD_MODE, floppy_script::tests::run_int1bh_with, tests::TestCpu},
        *,
    };

    /// Command byte of READ DATA with MFM.
    const READ_DATA: u8 = 0x46;

    /// Builds an unformatted disk.
    fn blank_disk(media_type: D88MediaType) -> FloppyImage {
        FloppyImage::from_d88(D88Disk::from_tracks(
            String::new(),
            false,
            media_type,
            Vec::new(),
        ))
    }

    /// Builds a bus with unmasked FDC interrupts and a disk in drive 0. A 640
    /// KB disk selects the 640 KB interface.
    fn bus_with_disk(machine_model: MachineModel, media_type: D88MediaType) -> Pc9801Bus<NoTrace> {
        let mut bus = Pc9801Bus::<NoTrace>::new(machine_model, CpuMode::Low, 48_000);
        bus.pic.state.chips[0].imr = 0x3F;
        bus.pic.state.chips[1].imr = 0xF3;
        bus.insert_floppy(0, blank_disk(media_type), None);
        bus.select_floppy_interface_mode(media_type == D88MediaType::Disk2HD);
        bus
    }

    /// Runs INT 1Bh with AX and CL and returns AH.
    fn call(bus: &mut Pc9801Bus<NoTrace>, ax: u16, cylinder: u8) -> u8 {
        call_with(bus, ax, cylinder, |_, _| {})
    }

    /// Runs INT 1Bh like `call`. `interrupt` acts as guest code before each
    /// script and gets the code of the step that follows the script.
    fn call_with(
        bus: &mut Pc9801Bus<NoTrace>,
        ax: u16,
        cylinder: u8,
        interrupt: impl FnMut(&mut Pc9801Bus<NoTrace>, u8),
    ) -> u8 {
        let mut cpu = TestCpu::default();
        cpu.set_ax(ax);
        cpu.set_cx(u16::from(cylinder));
        run_int1bh_with(bus, &mut cpu, interrupt);
        cpu.ah()
    }

    /// Returns the cylinder on which the head of a drive of the 1 MB interface
    /// rests. The dual mode drives serve both interfaces.
    fn carriage(bus: &Pc9801Bus<NoTrace>, drive: usize) -> u8 {
        carriage_on(bus, FloppyInterface::High, drive)
    }

    /// Returns the cylinder on which the head of a drive of an interface rests.
    fn carriage_on(bus: &Pc9801Bus<NoTrace>, interface: FloppyInterface, drive: usize) -> u8 {
        let set = bus.floppy_drive_set(match interface {
            FloppyInterface::High => 0,
            FloppyInterface::Double => 1,
        });
        bus.floppy_drives[set][drive].resting_cylinder()
    }

    #[test]
    fn step_codes_name_their_steps() {
        for step in FloppyStep::ALL {
            assert_eq!(FloppyStep::from_code(step as u8), Some(step));
        }
        assert_eq!(FloppyStep::from_code(FloppyStep::ALL.len() as u8), None);
    }

    #[test]
    fn seek_and_recalibration_move_the_carriage() {
        use MachineModel::{PC9801F, PC9801RA, PC9801RS, PC9801VM, PC9801VX, PC9821AP, PC9821AS};
        for machine_model in [
            PC9801F, PC9801VM, PC9801VX, PC9801RS, PC9801RA, PC9821AS, PC9821AP,
        ] {
            for (media_type, device) in
                [(D88MediaType::Disk2HD, 0x90), (D88MediaType::Disk2DD, 0x70)]
            {
                let name = format!("{machine_model:?} {device:02X}h");
                let mut bus = bus_with_disk(machine_model, media_type);
                for (command, cylinder, position) in
                    [(0x1000, 30, 30), (0x1000, 4, 4), (0x0700, 9, 0)]
                {
                    assert_eq!(call(&mut bus, command | device, cylinder), 0x00, "{name}");
                    let interface = FloppyInterface::of_device(device as u8);
                    assert_eq!(carriage_on(&bus, interface, 0), position, "{name}");
                }
            }
        }
    }

    #[test]
    fn a_disk_with_40_cylinders_uses_every_second_cylinder_of_the_drive() {
        let mut bus = bus_with_disk(MachineModel::PC9801RA, D88MediaType::Disk2DD);
        assert_eq!(call(&mut bus, 0x8E70, 0), 0x00);
        assert_eq!(bus.memory.state.ram[PENDING_RECALIBRATIONS], 0xF0);
        assert_eq!(call(&mut bus, 0x1070, 12), 0x00);
        assert_eq!(bus.memory.state.ram[PENDING_RECALIBRATIONS], 0xE0);
        assert_eq!(carriage(&bus, 0), 24);
    }

    #[test]
    fn a_density_change_recalibrates_each_unit_before_its_next_call() {
        for machine_model in [MachineModel::PC9801VM, MachineModel::PC9801RA] {
            let mut bus = bus_with_disk(machine_model, D88MediaType::Disk2HD);
            assert_eq!(call(&mut bus, 0x1090, 40), 0x00);
            assert_eq!(call(&mut bus, 0x0010, 0), 0x00);
            assert_eq!(bus.io_read_byte(0xBE) & INTERFACE_MODE_BITS, 0x01);
            assert_eq!(bus.memory.state.ram[PENDING_RECALIBRATIONS], 0x0E);
            assert_eq!(carriage(&bus, 0), 0, "{machine_model:?}");
        }
    }

    #[test]
    fn an_initialization_stores_the_connected_units() {
        for (machine_model, media_type, device, equipment) in [
            (MachineModel::PC9801F, D88MediaType::Disk2HD, 0x90, 0x0003),
            (MachineModel::PC9801F, D88MediaType::Disk2DD, 0x70, 0x3000),
            (MachineModel::PC9801VM, D88MediaType::Disk2HD, 0x90, 0x0003),
            (MachineModel::PC9801VM, D88MediaType::Disk2DD, 0x70, 0x3000),
            (MachineModel::PC9801RA, D88MediaType::Disk2HD, 0x90, 0x0003),
            (MachineModel::PC9801RA, D88MediaType::Disk2DD, 0x70, 0x3000),
            (MachineModel::PC9821AS, D88MediaType::Disk2HD, 0x90, 0x0003),
        ] {
            let mut bus = bus_with_disk(machine_model, media_type);
            bus.ram_write_u16(EQUIPMENT, 0x0000);
            let name = format!("{machine_model:?} {device:02X}h");
            assert_eq!(call(&mut bus, 0x0300 | device, 0), 0x00, "{name}");
            assert_eq!(bus.ram_read_u16(EQUIPMENT), equipment, "{name}");
            assert_eq!(bus.ram_read_u16(FLAGS_1MB), 0x0000, "{name}");
            assert_eq!(bus.pic.state.chips[1].imr, 0xF3, "{name}");
        }
    }

    #[test]
    fn a_call_starts_a_stopped_motor_of_the_1mb_interface() {
        for machine_model in [MachineModel::PC9801RS, MachineModel::PC9821AP] {
            let mut bus = bus_with_disk(machine_model, D88MediaType::Disk2HD);
            assert_eq!(call(&mut bus, 0x8390, 0), 0x00);
            assert!(bus.floppy_drives[0][0].spindle().motor_on());

            bus.io_write_byte(0x94, 0x00);
            bus.memory.state.ram[MOTOR_COUNTER_1MB] = 0;
            assert!(!bus.floppy_drives[0][0].spindle().motor_on());
            assert_eq!(call(&mut bus, 0x1090, 7), 0x00, "{machine_model:?}");
            assert!(bus.floppy_drives[0][0].spindle().motor_on());
            assert_eq!(bus.memory.state.ram[MOTOR_COUNTER_1MB], MOTOR_COUNTER_START);

            bus.memory.state.ram[MOTOR_COUNTER_1MB] = 0;
            assert_eq!(call(&mut bus, 0x3091, 7), 0x60, "empty drive");
        }
    }

    #[test]
    fn a_call_ends_while_the_fdc_waits_for_the_parameters_of_another_command() {
        let mut bus = bus_with_disk(MachineModel::PC9801RA, D88MediaType::Disk2HD);
        bus.write_fdc_data(0, READ_DATA);
        assert_eq!(call(&mut bus, 0x3090, 7), FDD_RESULT_TIME_OUT);
        assert_eq!(call(&mut bus, 0x3090, 7), 0x00);
        assert_eq!(carriage(&bus, 0), 7);
    }

    #[test]
    fn a_ready_line_report_does_not_end_the_wait_of_a_seek() {
        let mut bus = bus_with_disk(MachineModel::PC9801RA, D88MediaType::Disk2HD);
        bus.set_current_cycle(1_000);
        bus.eject_floppy(0);
        assert_eq!(call(&mut bus, 0x3090, 20), FDD_RESULT_NOT_READY);
        assert_eq!(bus.memory.state.ram[RESULTS_1MB], 0x68);
        assert_eq!(bus.memory.state.ram[FLAGS_1MB], 0x00);
    }

    #[test]
    fn a_retry_after_a_reinitialization_seeks_again() {
        let mut bus = bus_with_disk(MachineModel::PC9801RA, D88MediaType::Disk2DD);
        assert_eq!(call(&mut bus, 0x1070, 20), 0x00);
        let position = carriage(&bus, 0);
        assert_ne!(position, 0);

        let mut bus = bus_with_disk(MachineModel::PC9801RA, D88MediaType::Disk2DD);
        let mut ready_checks = 0;
        let result = call_with(&mut bus, 0x1070, 20, |bus, step| {
            if step == FloppyStep::ReadyEnd as u8 {
                ready_checks += 1;
                if ready_checks == 1 {
                    assert_eq!(carriage(bus, 0), position);
                    bus.write_fdc_data(1, READ_DATA);
                }
            }
        });
        assert_eq!((result, ready_checks), (0x00, 2));
        assert_eq!(carriage(&bus, 0), position);
    }

    #[test]
    fn a_retry_after_a_pending_recalibration_seeks_again() {
        let mut bus = bus_with_disk(MachineModel::PC9801RA, D88MediaType::Disk2DD);
        let mut position = 0;
        let mut ready_checks = 0;
        let result = call_with(&mut bus, 0x1070, 20, |bus, step| {
            let checks_ready = step == FloppyStep::ReadyEnd as u8;
            ready_checks += u8::from(checks_ready);
            let disturbed = checks_ready && ready_checks == 1;
            if disturbed {
                position = carriage(bus, 0);
                bus.request_floppy_recalibration(0x70);
            }
            bus.floppy.fdc_640k_mut().state.drive_has_disk = u8::from(!disturbed);
        });
        assert_eq!((result, ready_checks), (0x00, 2));
        assert_ne!(position, 0);
        assert_eq!(carriage(&bus, 0), position);
    }

    #[test]
    fn a_density_change_recalibrates_the_drive_before_a_write_a_sense_and_a_format() {
        use MachineModel::{PC9801RA, PC9801VM};
        for (machine_model, double_density_rate, high_density_rate) in
            [(PC9801VM, 14, 11), (PC9801RA, 13, 12)]
        {
            for command in [0x5590, 0x4490, 0x4D90] {
                let mut bus = bus_with_disk(machine_model, D88MediaType::Disk2HD);
                assert_eq!(call(&mut bus, 0x1010, 2), 0x00);
                assert_eq!(bus.floppy.fdc_1mb().state.srt, double_density_rate);

                call(&mut bus, command, 0);
                let name = format!("{machine_model:?} {command:04X}h");
                assert_eq!(bus.floppy.fdc_1mb().state.srt, high_density_rate, "{name}");
                let units = bus.memory.state.ram[PENDING_RECALIBRATIONS];
                assert_eq!(units, 0x0E, "{name}");
                assert_eq!(carriage(&bus, 0), 0, "{name}");
                assert_eq!(call(&mut bus, 0x1090, 40), 0x00, "{name}");
                assert_eq!(carriage(&bus, 0), 40, "{name}");
                assert_eq!(bus.memory.state.ram[PENDING_RECALIBRATIONS], 0x0E, "{name}");

                call(&mut bus, command & 0xFF7F, 0);
                assert_eq!(call(&mut bus, 0x1010, 30), 0x00, "{name}");
                assert_eq!(carriage(&bus, 0), 30, "{name}");
            }
        }
    }

    #[test]
    fn a_write_and_a_format_with_a_seek_position_the_head() {
        for (media_type, device, address) in [
            (D88MediaType::Disk2HD, 0x90, 0x056B),
            (D88MediaType::Disk2DD, 0x70, 0x05D9),
        ] {
            for command in [0x5500, 0x5D00] {
                let mut bus = bus_with_disk(MachineModel::PC9801RA, media_type);
                let name = format!("{command:04X}h {device:02X}h");
                call(&mut bus, command | device, 33);
                assert_eq!(carriage(&bus, 0), 33, "{name}");
                assert_eq!(bus.memory.state.ram[address], 33, "{name}");
                assert_eq!(call(&mut bus, 0x1000 | device, 34), 0x00, "{name}");
                assert_eq!(carriage(&bus, 0), 34, "{name}");
            }
        }
    }

    #[test]
    fn an_empty_640k_drive_of_the_pc9801f_fails_only_where_the_disk_is_needed() {
        let mut bus = bus_with_disk(MachineModel::PC9801F, D88MediaType::Disk2DD);
        for (command, result) in [
            (0x1000, 0x00),
            (0x0300, 0x00),
            (0x0700, 0x00),
            (0x0800, 0x00),
            (0x0400, FDD_RESULT_NOT_READY),
            (0x4A00, FDD_RESULT_NOT_READY),
            (0x5600, FDD_RESULT_NOT_READY),
        ] {
            for device in [0x51, 0x71] {
                assert_eq!(
                    call(&mut bus, command | device, 7),
                    result,
                    "{command:04X}h"
                );
            }
        }
    }

    #[test]
    fn the_40_cylinder_mode_of_the_pc9801f_keeps_the_side_modes() {
        let mut bus = bus_with_disk(MachineModel::PC9801F, D88MediaType::Disk2DD);
        assert_eq!(call(&mut bus, 0x0E75, 0), 0x00);
        assert_eq!(call(&mut bus, 0x8E72, 0), 0x00);
        assert_eq!(bus.memory.state.ram[F2DD_MODE], 0x25);
        assert_eq!(call(&mut bus, 0x0370, 0), 0x00);
        assert_eq!(bus.memory.state.ram[F2DD_MODE], 0xFF);
    }

    #[test]
    fn an_empty_drive_of_the_640k_interface_is_not_ready() {
        use MachineModel::{PC9801RA, PC9801VM, PC9821AS};
        for machine_model in [PC9801VM, PC9801RA, PC9821AS] {
            let mut bus = bus_with_disk(machine_model, D88MediaType::Disk2DD);
            for attention in [false, true] {
                if attention {
                    assert_eq!(call(&mut bus, 0x8370, 0), 0x00);
                }
                for command in [0x1000, 0x0700] {
                    let name = format!("{machine_model:?} {command:04X}h {attention}");
                    assert_eq!(call(&mut bus, command | 0x70, 7), 0x00, "{name}");
                    let result = call(&mut bus, command | 0x71, 7);
                    assert_eq!(result, FDD_RESULT_NOT_READY, "{name}");
                }
                assert_eq!(call(&mut bus, 0x0371, 0), 0x00, "{machine_model:?}");
            }
        }
    }

    #[test]
    fn a_masked_interrupt_of_the_1mb_interface_recovers_with_the_initialization() {
        for (command, result, cylinder) in [(0x1090, 0x00, 7), (0x3090, FDD_RESULT_TIME_OUT, 0)] {
            let mut bus = bus_with_disk(MachineModel::PC9801VM, D88MediaType::Disk2HD);
            bus.pic.state.chips[1].imr = 0xFF;
            assert_eq!(call(&mut bus, command, 7), result);
            assert_eq!(carriage(&bus, 0), cylinder);
            assert_eq!(bus.pic.state.chips[1].imr, 0xF7);
        }
    }

    #[test]
    fn the_units_of_the_built_in_drives_leave_the_dual_mode_equipment() {
        for motor_control in [0x00, INTERFACE_MODE_MOTOR_CONTROL] {
            let mut bus = bus_with_disk(MachineModel::PC9801RA, D88MediaType::Disk2DD);
            bus.io_write_byte(INTERFACE_MODE_PORT, motor_control);
            bus.floppy.fdc_640k_mut().state.drive_equipped = 0x0F;
            assert_eq!(call(&mut bus, 0x0370, 0), 0x00);
            assert_eq!(bus.memory.state.ram[EQUIPMENT_HIGH], 0x30);
            assert_eq!(bus.memory.state.ram[DUAL_MODE_EQUIPMENT], 0xC0);
        }
    }
}
