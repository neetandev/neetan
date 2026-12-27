//! Data rates of the controller and its latencies at the clock of each rate.

use crate::floppy_drive::{DriveModel, FloppyDrive, MediaDensity, TrackEncoding};

/// Nanoseconds per second.
pub(super) const NANOSECONDS_PER_SECOND: u64 = 1_000_000_000;

/// uPD765A clock cycles per MFM bit cell: an 8 MHz clock records 500 kbit/s.
const UPD765A_CLOCKS_PER_MFM_BIT: u64 = 16;

/// uPD765A clock cycles from the opcode byte to RQM, and from the last byte
/// of a data command to the start of the execution phase: 19.5 us at 8 MHz,
/// measured on a PC-9801VM2.
pub(super) const UPD765A_COMMAND_DECODE_CYCLES: u64 = 156;

/// uPD765A clock cycles from the last byte of SENSE DRIVE STATUS or SENSE
/// INTERRUPT STATUS to the result phase: 27 us at 8 MHz, fitted to a
/// PC-9801VM2. Software on its CPU reads 19.53 us from the last byte to the
/// result, and this latency gives the same reading.
const UPD765A_SENSE_RESULT_CYCLES: u64 = 216;

/// uPD765A clock cycles from an invalid opcode byte to the result phase:
/// 50.5 us at 8 MHz on a PC-9801VM2.
const UPD765A_INVALID_COMMAND_RESULT_CYCLES: u64 = 404;

/// uPD765A clock cycles from the end of the last field a read passes (ID CRC,
/// data CRC or index pulse) to the result phase and the interrupt: 24 us at
/// 8 MHz. Measured on a PC-9801VM2: 92 us from the last DMA byte of READ DATA
/// to the interrupt, of which about 73 us are the DMA count polling of the
/// measurement.
pub(super) const UPD765A_READ_COMPLETION_CYCLES: u64 = 192;

/// uPD765A clock cycles from the end of the data CRC of a write, or the index
/// pulse that ends FORMAT TRACK, to the result phase and the interrupt: 35 us
/// at 8 MHz. A PC-9801VM2 completes WRITE DATA 11 us after READ DATA of the
/// same sector, counted from the interrupt of the preceding READ ID.
pub(super) const UPD765A_WRITE_COMPLETION_CYCLES: u64 = 280;

/// Byte cells by which a uPD765A requests a write data byte ahead of its
/// cell. A read byte follows one cell after its cell. The first byte of WRITE
/// DATA thus transfers 64 us before the first byte of READ DATA. Measured on a
/// PC-9801VM2: 73 us, with a resolution of about 73 us.
const UPD765A_WRITE_REQUEST_LEAD_BYTES: u32 = 3;

/// uPD765A clock cycles of one step rate unit, one tick of the internal timer
/// that issues the step pulses: 1023.25 us at 8 MHz. Measured on a
/// PC-9801VM2: 5116 us per cylinder at SRT=Bh (5 units) and 10232 us at
/// SRT=6h (10 units).
const UPD765A_STEP_UNIT_CYCLES: u64 = 8186;

/// Step rate units of one HLT unit: HLT counts 2 ms at 8 MHz.
const UPD765A_HEAD_LOAD_UNIT_STEPS: u64 = 2;

/// Step rate units of one HUT unit: HUT counts 16 ms at 8 MHz.
const UPD765A_HEAD_UNLOAD_UNIT_STEPS: u64 = 16;

/// uPD765A clock cycles from the seek decision (no step needed, Track 0
/// found, or the target cylinder reached on a tick) to the Seek End
/// interrupt: 25.75 us at 8 MHz. A PC-9801VM2 raises the interrupt of SEEK
/// to the present cylinder 51 us after the last command byte, as timed by
/// software on the CPU. The command decode and this latency give 45 us. The
/// remaining 6 us are the time the CPU takes from the port write and to the
/// interrupt handler.
const UPD765A_SEEK_END_CYCLES: u64 = 206;

/// uPD765A clock cycles from the release of a reset to the ready polling and
/// its interrupt: 1083 us at 8 MHz. A PC-9801VM2 shows the interrupt 1108 us
/// after the release, as timed by software on the CPU, which adds the time
/// from the port write and to the interrupt handler.
const UPD765A_RESET_POLL_CYCLES: u64 = 8664;

/// Data rate a controller runs at. The controller clock follows it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ControllerDataRate {
    /// Bit rate of the drive at a media density.
    Density(MediaDensity),
    /// Bit rate at which the drive reads no disk, in MFM bits per second.
    Unmatched(u32),
}

/// State tag of [`ControllerDataRate::Density`] with [`MediaDensity::High`].
const HIGH_DENSITY_STATE_TAG: u8 = 0;

/// State tag of [`ControllerDataRate::Density`] with [`MediaDensity::Double`].
const DOUBLE_DENSITY_STATE_TAG: u8 = 1;

/// State tag of [`ControllerDataRate::Unmatched`]. The bit rate follows it.
const UNMATCHED_STATE_TAG: u8 = 2;

impl save_state::StateEncode for ControllerDataRate {
    fn encode_state(&self, output: &mut Vec<u8>) {
        match self {
            Self::Density(MediaDensity::High) => HIGH_DENSITY_STATE_TAG.encode_state(output),
            Self::Density(MediaDensity::Double) => DOUBLE_DENSITY_STATE_TAG.encode_state(output),
            Self::Unmatched(bits_per_second) => {
                UNMATCHED_STATE_TAG.encode_state(output);
                bits_per_second.encode_state(output);
            }
        }
    }
}

impl save_state::StateDecode for ControllerDataRate {
    fn decode_state(
        decoder: &mut save_state::StateDecoder<'_>,
    ) -> Result<Self, save_state::StateDecodeError> {
        match u8::decode_state(decoder)? {
            HIGH_DENSITY_STATE_TAG => Ok(Self::Density(MediaDensity::High)),
            DOUBLE_DENSITY_STATE_TAG => Ok(Self::Density(MediaDensity::Double)),
            UNMATCHED_STATE_TAG => Ok(Self::Unmatched(u32::decode_state(decoder)?)),
            _ => Err(save_state::StateDecodeError::InvalidTag),
        }
    }
}

impl From<MediaDensity> for ControllerDataRate {
    fn from(density: MediaDensity) -> Self {
        Self::Density(density)
    }
}

impl ControllerDataRate {
    /// Returns the media density the drive reads at this rate, or `None` when
    /// it reads no disk.
    pub fn readable_density(self) -> Option<MediaDensity> {
        match self {
            Self::Density(density) => Some(density),
            Self::Unmatched(_) => None,
        }
    }

    /// Returns the bytes per second the controller writes on a drive in a
    /// recording mode.
    pub(super) fn bytes_per_second(self, drive: &FloppyDrive, encoding: TrackEncoding) -> u32 {
        match self {
            Self::Density(density) => drive.bytes_per_second(density, encoding),
            Self::Unmatched(bits_per_second) => bits_per_second / encoding.bits_per_byte(),
        }
    }
}

/// Latencies of a controller at one clock.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SequencerLatencies {
    /// Last command byte of a data command to the start of the execution phase.
    pub execution_start_nanoseconds: u64,
    /// Opcode byte to RQM.
    pub command_decode_nanoseconds: u64,
    /// Last byte of SENSE DRIVE STATUS or SENSE INTERRUPT STATUS to the result.
    pub sense_result_nanoseconds: u64,
    /// Invalid opcode byte to the result.
    pub invalid_command_result_nanoseconds: u64,
    /// End of the last field a read passes to the result phase.
    pub read_completion_nanoseconds: u64,
    /// End of the data CRC of a write to the result phase.
    pub write_completion_nanoseconds: u64,
    /// Byte cells by which a write requests a data byte ahead of its cell.
    pub write_request_lead_bytes: u32,
    /// One step rate unit, the tick of the internal timer.
    pub step_unit_nanoseconds: u64,
    /// Seek decision to the Seek End interrupt.
    pub seek_end_nanoseconds: u64,
    /// One HLT unit.
    pub head_load_unit_nanoseconds: u64,
    /// One HUT unit.
    pub head_unload_unit_nanoseconds: u64,
    /// Release of a reset to the ready polling.
    pub reset_poll_nanoseconds: u64,
}

impl SequencerLatencies {
    /// Returns the latencies of a uPD765A whose clock fits an MFM bit rate.
    fn at_bit_rate(bits_per_second: u32) -> Self {
        Self::upd765a(u64::from(bits_per_second) * UPD765A_CLOCKS_PER_MFM_BIT)
    }

    /// Returns the latencies of a uPD765A that runs at `controller_clock_hz`.
    /// They scale with the clock period.
    fn upd765a(controller_clock_hz: u64) -> Self {
        let clock_hz = controller_clock_hz.max(1);
        let duration = |cycles: u64| cycles * NANOSECONDS_PER_SECOND / clock_hz;
        Self {
            execution_start_nanoseconds: duration(UPD765A_COMMAND_DECODE_CYCLES),
            command_decode_nanoseconds: duration(UPD765A_COMMAND_DECODE_CYCLES),
            sense_result_nanoseconds: duration(UPD765A_SENSE_RESULT_CYCLES),
            invalid_command_result_nanoseconds: duration(UPD765A_INVALID_COMMAND_RESULT_CYCLES),
            read_completion_nanoseconds: duration(UPD765A_READ_COMPLETION_CYCLES),
            write_completion_nanoseconds: duration(UPD765A_WRITE_COMPLETION_CYCLES),
            write_request_lead_bytes: UPD765A_WRITE_REQUEST_LEAD_BYTES,
            step_unit_nanoseconds: duration(UPD765A_STEP_UNIT_CYCLES),
            seek_end_nanoseconds: duration(UPD765A_SEEK_END_CYCLES),
            head_load_unit_nanoseconds: duration(
                UPD765A_STEP_UNIT_CYCLES * UPD765A_HEAD_LOAD_UNIT_STEPS,
            ),
            head_unload_unit_nanoseconds: duration(
                UPD765A_STEP_UNIT_CYCLES * UPD765A_HEAD_UNLOAD_UNIT_STEPS,
            ),
            reset_poll_nanoseconds: duration(UPD765A_RESET_POLL_CYCLES),
        }
    }
}

/// Timing model of a controller and its drives, with the latencies of the
/// controller clock of each media density.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SequencerTiming {
    /// Latencies while the controller runs at the high density data rate.
    pub high_density: SequencerLatencies,
    /// Latencies while the controller runs at the double density data rate.
    pub double_density: SequencerLatencies,
}

impl SequencerTiming {
    /// Returns the timing of a uPD765A in front of drives of a drive model. The
    /// controller clock of each density follows the MFM bit rate of the drive
    /// at that density.
    pub fn upd765a(drive: &DriveModel) -> Self {
        Self {
            high_density: SequencerLatencies::at_bit_rate(drive.high_density_bits_per_second),
            double_density: SequencerLatencies::at_bit_rate(drive.double_density_bits_per_second),
        }
    }

    /// Returns the latencies at a data rate.
    pub fn latencies(&self, data_rate: ControllerDataRate) -> SequencerLatencies {
        match data_rate {
            ControllerDataRate::Density(MediaDensity::High) => self.high_density,
            ControllerDataRate::Density(MediaDensity::Double) => self.double_density,
            ControllerDataRate::Unmatched(bits_per_second) => {
                SequencerLatencies::at_bit_rate(bits_per_second)
            }
        }
    }
}
