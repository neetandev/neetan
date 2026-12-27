//! INT 13h floppy disk services, also reachable through the INT 40h alias.
//!
//! The reset, the read, the write, the verify, the format, the disk change check
//! and the selection of a DASD type run in steps on the controller. The other
//! services answer at once from the BIOS data area and the CMOS drive types.
//! Behavior details (status codes, register effects, BDA bytes) are matched to
//! the real AMI BIOS through the side-by-side probe tests in
//! `tests/bios/int13h_floppy.rs`.

use common::{Cpu, SegmentRegister, TraceSink};
use device::upd765a_fdc::{
    ST1_DATA_ERROR, ST1_END_OF_CYLINDER, ST1_MISSING_ADDRESS_MARK, ST1_NO_DATA, ST1_NOT_WRITABLE,
    ST1_OVERRUN,
};

use super::{AtBus, BIOS_CODE_SEGMENT, METADATA_DISKETTE_PARAMETER_TABLES};
use crate::cmos::{
    FLOPPY_TYPE_360K, FLOPPY_TYPE_720K, FLOPPY_TYPE_1200K, FLOPPY_TYPE_1440K, FLOPPY_TYPE_NONE,
};

/// BIOS data area: diskette recalibrate and interrupt status.
pub(super) const BDA_FLOPPY_RECALIBRATE: u32 = 0x43E;
/// BIOS data area: diskette motor status.
pub(super) const BDA_FLOPPY_MOTOR: u32 = 0x43F;
/// BIOS data area: diskette motor shutoff counter.
pub(super) const BDA_FLOPPY_MOTOR_COUNT: u32 = 0x440;
/// BIOS data area: diskette status of the last operation.
pub(super) const BDA_FLOPPY_STATUS: u32 = 0x441;
/// BIOS data area: the seven FDC result bytes of the last operation.
pub(super) const BDA_FLOPPY_FDC_RESULT: u32 = 0x442;
/// BIOS data area: diskette media control byte.
const BDA_FLOPPY_MEDIA_CONTROL: u32 = 0x48B;
/// BIOS data area: drive 0 media state (drive 1 follows at 40:91).
pub(super) const BDA_FLOPPY_MEDIA_STATE_0: u32 = 0x490;
/// BIOS data area: drive 0 current track (drive 1 follows at 40:95).
pub(super) const BDA_FLOPPY_TRACK_0: u32 = 0x494;
/// BIOS data area: equipment word.
const BDA_EQUIPMENT: u32 = 0x410;
/// Equipment word bit 0: diskette drives installed.
const EQUIPMENT_FLOPPY_INSTALLED: u16 = 0x0001;

/// Diskette status: success.
pub(super) const STATUS_OK: u8 = 0x00;
/// Diskette status: invalid function or parameter.
const STATUS_BAD_COMMAND: u8 = 0x01;
/// Diskette status: address mark not found. The track has no readable ID, or
/// the sector lacks an address mark.
const STATUS_ADDRESS_MARK: u8 = 0x02;
/// Diskette status: write attempted on a protected disk.
const STATUS_WRITE_PROTECT: u8 = 0x03;
/// Diskette status: sector not found. The track has IDs, but not the one of the
/// sector.
const STATUS_SECTOR_NOT_FOUND: u8 = 0x04;
/// Diskette status: media changed.
pub(super) const STATUS_MEDIA_CHANGE: u8 = 0x06;
/// Diskette status: the DMA controller did not serve the drive in time.
const STATUS_DMA_OVERRUN: u8 = 0x08;
/// Diskette status: DMA transfer would cross a 64 KiB boundary.
pub(super) const STATUS_DMA_BOUNDARY: u8 = 0x09;
/// Diskette status: CRC error in the ID or the data of a sector.
const STATUS_CRC_ERROR: u8 = 0x10;
/// Diskette status: the controller failed.
pub(super) const STATUS_CONTROLLER_FAILURE: u8 = 0x20;
/// Diskette status: unsupported track or media combination.
const STATUS_UNSUPPORTED_COMBINATION: u8 = 0x0C;
/// Diskette status: drive timeout, no media present.
pub(super) const STATUS_TIMEOUT: u8 = 0x80;

/// INT 13h AH=15h: no drive present.
const DRIVE_TYPE_NONE: u8 = 0x00;
/// INT 13h AH=15h: diskette drive with a change line.
const DRIVE_TYPE_FLOPPY_CHANGE_LINE: u8 = 0x02;

/// INT 13h function: reset.
pub(super) const FUNCTION_RESET: u8 = 0x00;
/// INT 13h function: read sectors.
pub(super) const FUNCTION_READ: u8 = 0x02;
/// INT 13h function: write sectors.
pub(super) const FUNCTION_WRITE: u8 = 0x03;
/// INT 13h function: verify sectors.
pub(super) const FUNCTION_VERIFY: u8 = 0x04;
/// INT 13h function: format a track.
pub(super) const FUNCTION_FORMAT: u8 = 0x05;
/// INT 13h function: check the disk change line.
pub(super) const FUNCTION_DISK_CHANGE: u8 = 0x16;
/// INT 13h function: select the DASD type for a format.
pub(super) const FUNCTION_SET_DASD_TYPE: u8 = 0x17;

/// INT 13h AH=17h: 360 KB disk in a 360 KB drive.
const DASD_TYPE_360K_IN_360K: u8 = 0x01;
/// INT 13h AH=17h: 360 KB disk in a 1.2 MB drive.
const DASD_TYPE_360K_IN_1200K: u8 = 0x02;
/// INT 13h AH=17h: 1.2 MB disk in a 1.2 MB drive.
const DASD_TYPE_1200K: u8 = 0x03;
/// INT 13h AH=17h: 720 KB disk in a 720 KB drive.
const DASD_TYPE_720K: u8 = 0x04;

/// First DL value addressing a hard disk.
pub(super) const FIRST_HARD_DISK_DRIVE: u8 = 0x80;
/// Number of diskette drive slots on the controller.
const FLOPPY_DRIVE_COUNT: usize = 2;

/// BDA 40:3E bit 7: a diskette interrupt occurred.
pub(super) const FLOPPY_INTERRUPT_FLAG: u8 = 0x80;
/// BDA 40:3E bits 3:0: drives whose position is calibrated.
pub(super) const RECALIBRATED_MASK: u8 = 0x0F;
/// Media state bit 4: the media geometry has been established.
pub(super) const MEDIA_STATE_ESTABLISHED: u8 = 0x10;
/// Media state: 360K media in a 360K drive, established.
const MEDIA_STATE_360K_IN_360K: u8 = 0x93;
/// Media state: 360K media in a 1.2M drive, established.
const MEDIA_STATE_360K_IN_1200K: u8 = 0x74;
/// Media state: 1.2M media in a 1.2M drive, established.
const MEDIA_STATE_1200K: u8 = 0x15;
/// Media state: 720K media in a 720K drive, established.
const MEDIA_STATE_720K: u8 = 0x97;
/// Media state: media in a 1.44M drive, established.
const MEDIA_STATE_1440K: u8 = 0x17;
/// Media state of a drive that found no disk for a DASD type: a rate of 300 kbps
/// with the media not established.
pub(super) const MEDIA_STATE_UNKNOWN: u8 = 0x61;
/// Media control byte the real AMI BIOS leaves in 40:8B after establishing
/// media, captured from the post-boot state.
const MEDIA_CONTROL_ESTABLISHED: u8 = 0x81;
/// Bits 7:6 of the media state and control bytes hold the data transfer rate in
/// the encoding of the data rate select bits.
const DATA_RATE_MASK: u8 = 0xC0;
/// Position of the data transfer rate in the media state byte.
const DATA_RATE_SHIFT: u32 = 6;

/// FDC configuration control register port.
const FDC_CCR_PORT: u16 = 0x3F7;
/// DOR bit 2: controller out of reset.
pub(super) const DOR_NOT_RESET: u8 = 0x04;
/// DOR bit 3: IRQ and DMA gates open.
pub(super) const DOR_IRQ_DMA_ENABLE: u8 = 0x08;
/// DMA mode: single transfer, device to memory, channel 2.
pub(super) const DMA_MODE_DEVICE_TO_MEMORY: u8 = 0x46;
/// DMA mode: single transfer, memory to device, channel 2.
pub(super) const DMA_MODE_MEMORY_TO_DEVICE: u8 = 0x4A;
/// DMA mode: single transfer, verify, channel 2.
pub(super) const DMA_MODE_VERIFY: u8 = 0x42;

/// Interrupt vector table entry of INT 1Eh, the far pointer to the active
/// diskette parameter table.
const DISKETTE_PARAMETER_TABLE_VECTOR: u32 = 0x78;
/// Size of a diskette parameter table in bytes.
const DISKETTE_PARAMETER_TABLE_SIZE: u16 = 11;
/// Largest FDC size code.
const MAXIMUM_SECTOR_SIZE_CODE: u8 = 7;

/// CMOS register holding the diskette drive type nibbles.
const CMOS_FLOPPY_TYPE: usize = 0x10;

/// One diskette drive type the INT 13h service can address. The geometry
/// follows the CMOS drive type.
struct FloppyGeometry {
    /// CMOS drive type.
    drive_type: u8,
    /// Cylinder count.
    cylinders: u8,
    /// Sectors per track and head.
    sectors_per_track: u8,
    /// BDA 40:90/91 value after the media is established.
    media_state: u8,
}

/// 360K drive: 40 cylinders of 9 sectors at 250 kbps.
const GEOMETRY_360K: FloppyGeometry = FloppyGeometry {
    drive_type: FLOPPY_TYPE_360K,
    cylinders: 40,
    sectors_per_track: 9,
    media_state: MEDIA_STATE_360K_IN_360K,
};
/// 720K drive: 80 cylinders of 9 sectors at 250 kbps.
const GEOMETRY_720K: FloppyGeometry = FloppyGeometry {
    drive_type: FLOPPY_TYPE_720K,
    cylinders: 80,
    sectors_per_track: 9,
    media_state: MEDIA_STATE_720K,
};
/// 1.2M drive: 80 cylinders of 15 sectors at 500 kbps.
const GEOMETRY_1200K: FloppyGeometry = FloppyGeometry {
    drive_type: FLOPPY_TYPE_1200K,
    cylinders: 80,
    sectors_per_track: 15,
    media_state: MEDIA_STATE_1200K,
};
/// 1.44M drive: 80 cylinders of 18 sectors at 500 kbps.
const GEOMETRY_1440K: FloppyGeometry = FloppyGeometry {
    drive_type: FLOPPY_TYPE_1440K,
    cylinders: 80,
    sectors_per_track: 18,
    media_state: MEDIA_STATE_1440K,
};
/// Every drive geometry the INT 13h service can address.
const FLOPPY_GEOMETRIES: [&FloppyGeometry; 4] = [
    &GEOMETRY_360K,
    &GEOMETRY_720K,
    &GEOMETRY_1200K,
    &GEOMETRY_1440K,
];

/// Maps a CMOS drive type nibble to its geometry. Unknown types fall back
/// to the 1.44M drive like the POST default in `cmos.rs`.
fn geometry_for_drive_type(drive_type: u8) -> &'static FloppyGeometry {
    match drive_type {
        FLOPPY_TYPE_360K => &GEOMETRY_360K,
        FLOPPY_TYPE_720K => &GEOMETRY_720K,
        FLOPPY_TYPE_1200K => &GEOMETRY_1200K,
        FLOPPY_TYPE_1440K => &GEOMETRY_1440K,
        _ => &GEOMETRY_1440K,
    }
}

/// Fields of the active diskette parameter table.
pub(super) struct DisketteParameters {
    /// Step rate and head unload time in the format of SPECIFY.
    pub(super) step_rate_and_unload: u8,
    /// Head load time and DMA mode in the format of SPECIFY.
    pub(super) load_and_dma_mode: u8,
    /// Timer ticks from the end of an operation to the motor shutoff.
    pub(super) motor_off_ticks: u8,
    /// FDC size code of the sectors.
    pub(super) sector_size_code: u8,
    /// Last sector number of a track.
    pub(super) last_sector: u8,
    /// Gap length of a read or a write.
    pub(super) gap_length: u8,
    /// Data length parameter of a read or a write.
    pub(super) data_length: u8,
    /// Gap length of a format.
    pub(super) format_gap_length: u8,
    /// Fill byte of formatted sectors.
    pub(super) format_fill_byte: u8,
    /// Head settle time in milliseconds.
    pub(super) head_settle_milliseconds: u8,
    /// Motor start time in eighths of a second.
    pub(super) motor_start_eighths: u8,
}

impl DisketteParameters {
    /// Returns the size of a sector in bytes.
    pub(super) fn sector_bytes(&self) -> usize {
        128 << self.sector_size_code.min(MAXIMUM_SECTOR_SIZE_CODE)
    }
}

/// Returns the diskette status of a failed data command with the status register
/// `st1`.
pub(super) fn transfer_status(st1: u8) -> u8 {
    if st1 & ST1_END_OF_CYLINDER != 0 {
        STATUS_SECTOR_NOT_FOUND
    } else if st1 & ST1_DATA_ERROR != 0 {
        STATUS_CRC_ERROR
    } else if st1 & ST1_OVERRUN != 0 {
        STATUS_DMA_OVERRUN
    } else if st1 & ST1_NO_DATA != 0 {
        STATUS_SECTOR_NOT_FOUND
    } else if st1 & ST1_NOT_WRITABLE != 0 {
        STATUS_WRITE_PROTECT
    } else if st1 & ST1_MISSING_ADDRESS_MARK != 0 {
        STATUS_ADDRESS_MARK
    } else {
        STATUS_CONTROLLER_FAILURE
    }
}

/// Returns the media state that a DASD type of INT 13h AH=17h selects.
pub(super) fn dasd_media_state(dasd_type: u8) -> Option<u8> {
    match dasd_type {
        DASD_TYPE_360K_IN_360K => Some(MEDIA_STATE_360K_IN_360K),
        DASD_TYPE_360K_IN_1200K => Some(MEDIA_STATE_360K_IN_1200K),
        DASD_TYPE_1200K => Some(MEDIA_STATE_1200K),
        DASD_TYPE_720K => Some(MEDIA_STATE_720K),
        _ => None,
    }
}

/// Returns the shortest head settle time of a write on a drive type in
/// milliseconds.
pub(super) fn write_settle_milliseconds(drive_type: u8) -> u8 {
    match drive_type {
        FLOPPY_TYPE_360K | FLOPPY_TYPE_720K => 20,
        _ => 15,
    }
}

/// Returns whether a transfer from `address` would cross a 64 KiB DMA page.
pub(super) fn dma_boundary_violated(address: u32, byte_count: usize) -> bool {
    (address & 0xFFFF) as usize + byte_count > 0x1_0000
}

impl<T: TraceSink> AtBus<T> {
    /// INT 13h diskette services dispatch, entered directly through the
    /// INT 40h alias and for DL < 80h through INT 13h. Hard disk requests
    /// reaching the diskette handler (a DL >= 80h call through INT 40h)
    /// fail with a bad command like on the real revectored BIOS.
    pub(super) fn hle_int13h_floppy(&mut self, cpu: &mut impl Cpu) {
        if cpu.dl() >= FIRST_HARD_DISK_DRIVE {
            self.set_floppy_result(cpu, STATUS_BAD_COMMAND);
            return;
        }
        match cpu.ah() {
            FUNCTION_RESET => Self::request_guest_steps(cpu),
            0x01 => self.int13h_last_status(cpu),
            FUNCTION_READ | FUNCTION_WRITE | FUNCTION_VERIFY => self.int13h_transfer(cpu),
            FUNCTION_FORMAT => self.int13h_format(cpu),
            FUNCTION_DISK_CHANGE => self.int13h_disk_change(cpu),
            0x08 => self.int13h_drive_parameters(cpu),
            0x15 => self.int13h_drive_type(cpu),
            FUNCTION_SET_DASD_TYPE => self.int13h_set_dasd_type(cpu),
            0x18 => self.int13h_set_media_type(cpu),
            _ => self.set_floppy_result(cpu, STATUS_BAD_COMMAND),
        }
    }

    /// Stores the diskette status to AH, BDA 40:41 and the IRET carry flag.
    fn set_floppy_result(&mut self, cpu: &mut impl Cpu, status: u8) {
        cpu.set_ah(status);
        self.write_mem_byte(BDA_FLOPPY_STATUS, status);
        self.set_iret_cf(cpu, status != STATUS_OK);
    }

    /// AH=01h: returns the status of the last operation. 40:41 keeps its
    /// value; the real AMI handler does not consume it.
    fn int13h_last_status(&mut self, cpu: &mut impl Cpu) {
        let status = self.read_mem_byte(BDA_FLOPPY_STATUS);
        cpu.set_ah(status);
        self.set_iret_cf(cpu, status != STATUS_OK);
    }

    /// Returns the status of a call for a drive number that is out of range or that
    /// has no CMOS drive type.
    fn missing_drive_status(&self, drive: usize) -> Option<u8> {
        if drive >= FLOPPY_DRIVE_COUNT {
            Some(STATUS_BAD_COMMAND)
        } else if self.floppy_cmos_drive_type(drive) == FLOPPY_TYPE_NONE {
            Some(STATUS_TIMEOUT)
        } else {
            None
        }
    }

    /// AH=02h/03h/04h: checks the drive and the sector count, and starts the steps
    /// of the transfer.
    fn int13h_transfer(&mut self, cpu: &mut impl Cpu) {
        let bad_count = (cpu.al() == 0).then_some(STATUS_BAD_COMMAND);
        match self
            .missing_drive_status(usize::from(cpu.dl()))
            .or(bad_count)
        {
            Some(status) => {
                cpu.set_al(0);
                self.set_floppy_result(cpu, status);
            }
            None => Self::request_guest_steps(cpu),
        }
    }

    /// AH=05h: checks the drive and starts the steps of the format. A media state
    /// of zero names no drive.
    fn int13h_format(&mut self, cpu: &mut impl Cpu) {
        let drive = usize::from(cpu.dl());
        let status = self.missing_drive_status(drive).or_else(|| {
            let media_state = self.read_mem_byte(BDA_FLOPPY_MEDIA_STATE_0 + drive as u32);
            (media_state == 0).then_some(STATUS_TIMEOUT)
        });
        match status {
            Some(status) => self.set_floppy_result(cpu, status),
            None => Self::request_guest_steps(cpu),
        }
    }

    /// AH=16h: checks the drive and starts the steps of the call.
    fn int13h_disk_change(&mut self, cpu: &mut impl Cpu) {
        match self.missing_drive_status(usize::from(cpu.dl())) {
            Some(status) => self.set_floppy_result(cpu, status),
            None => Self::request_guest_steps(cpu),
        }
    }

    /// AH=08h: returns the drive parameters from the CMOS drive type. An
    /// invalid drive number is not an error: like the real AMI handler it
    /// returns zeroed parameters with the drive count in DL and CF clear.
    fn int13h_drive_parameters(&mut self, cpu: &mut impl Cpu) {
        let drive = usize::from(cpu.dl());
        let drive_count = self.floppy_drive_count();
        let drive_type = self.floppy_cmos_drive_type(drive);
        if drive_type == FLOPPY_TYPE_NONE {
            cpu.set_ax(0);
            cpu.set_bx(0);
            cpu.set_cx(0);
            cpu.set_dx(u16::from(drive_count));
            cpu.load_segment_real_mode(SegmentRegister::ES, 0);
            cpu.set_di(0);
            self.set_floppy_result(cpu, STATUS_OK);
            return;
        }

        let geometry = geometry_for_drive_type(drive_type);
        cpu.set_al(0);
        cpu.set_bh(0);
        cpu.set_bl(drive_type);
        cpu.set_ch(geometry.cylinders - 1);
        cpu.set_cl(geometry.sectors_per_track);
        cpu.set_dh(1);
        cpu.set_dl(drive_count);
        self.return_diskette_parameter_table(cpu, geometry);
        self.set_floppy_result(cpu, STATUS_OK);
    }

    /// AH=15h: reports the drive type.
    fn int13h_drive_type(&mut self, cpu: &mut impl Cpu) {
        let drive = usize::from(cpu.dl());
        if drive >= FLOPPY_DRIVE_COUNT {
            self.set_floppy_result(cpu, STATUS_BAD_COMMAND);
            return;
        }
        let drive_type = if (cpu.dl()) < self.floppy_drive_count() {
            DRIVE_TYPE_FLOPPY_CHANGE_LINE
        } else {
            DRIVE_TYPE_NONE
        };
        cpu.set_ah(drive_type);
        self.write_mem_byte(BDA_FLOPPY_STATUS, STATUS_OK);
        self.set_iret_cf(cpu, false);
    }

    /// AH=17h: checks the drive and the DASD type. The type of a 360 KB drive sets
    /// the media state at once. The other types start the steps that check the disk
    /// change line first.
    fn int13h_set_dasd_type(&mut self, cpu: &mut impl Cpu) {
        let drive = usize::from(cpu.dl());
        let dasd_type = cpu.al();
        if let Some(status) = self.missing_drive_status(drive) {
            self.set_floppy_result(cpu, status);
            return;
        }
        match dasd_media_state(dasd_type) {
            None => self.set_floppy_result(cpu, STATUS_BAD_COMMAND),
            Some(media_state) if dasd_type == DASD_TYPE_360K_IN_360K => {
                self.write_mem_byte(BDA_FLOPPY_MEDIA_STATE_0 + drive as u32, media_state);
                self.set_floppy_result(cpu, STATUS_OK);
            }
            Some(_) => Self::request_guest_steps(cpu),
        }
    }

    /// AH=18h: sets the media type for format from the track and sector
    /// counts, returning the parameter table like AH=08h. An error keeps the
    /// value of 40:41.
    fn int13h_set_media_type(&mut self, cpu: &mut impl Cpu) {
        let drive = usize::from(cpu.dl());
        if drive >= FLOPPY_DRIVE_COUNT {
            cpu.set_ah(STATUS_BAD_COMMAND);
            self.set_iret_cf(cpu, true);
            return;
        }
        let drive_type = self.floppy_cmos_drive_type(drive);
        let cylinders_minus_one = cpu.ch();
        let sectors_per_track = cpu.cl();
        let matched = FLOPPY_GEOMETRIES.iter().find(|geometry| {
            drive_type != FLOPPY_TYPE_NONE
                && geometry.cylinders - 1 == cylinders_minus_one
                && geometry.sectors_per_track == sectors_per_track
        });
        match matched {
            Some(geometry) => {
                self.write_mem_byte(
                    BDA_FLOPPY_MEDIA_STATE_0 + drive as u32,
                    geometry.media_state,
                );
                let data_rate = self.select_media_data_rate(drive);
                self.fdc_io_write(FDC_CCR_PORT, data_rate);
                self.return_diskette_parameter_table(cpu, geometry);
                self.set_floppy_result(cpu, STATUS_OK);
            }
            None => {
                cpu.set_ah(STATUS_UNSUPPORTED_COMBINATION);
                self.set_iret_cf(cpu, true);
            }
        }
    }

    /// Returns the CMOS drive type of `drive`. A drive number without a slot has
    /// none.
    pub(in crate::bus) fn floppy_cmos_drive_type(&self, drive: usize) -> u8 {
        let type_nibbles = self.rtc.cmos[CMOS_FLOPPY_TYPE];
        match drive {
            0 => type_nibbles >> 4,
            1 => type_nibbles & 0x0F,
            _ => FLOPPY_TYPE_NONE,
        }
    }

    /// Returns the data rate register value for the media of `drive`. The first
    /// use establishes the media from the CMOS drive type and writes the media
    /// state and control bytes. Media the drive type cannot address fails at the
    /// sector level. A later use takes the data rate of the media state into the
    /// upper bits of 40:8B.
    pub(super) fn select_media_data_rate(&mut self, drive: usize) -> u8 {
        let media_state_address = BDA_FLOPPY_MEDIA_STATE_0 + drive as u32;
        let mut media_state = self.read_mem_byte(media_state_address);
        let control = if media_state & MEDIA_STATE_ESTABLISHED == 0 {
            let geometry = geometry_for_drive_type(self.floppy_cmos_drive_type(drive));
            media_state = geometry.media_state;
            self.write_mem_byte(media_state_address, media_state);
            MEDIA_CONTROL_ESTABLISHED
        } else {
            let control = self.read_mem_byte(BDA_FLOPPY_MEDIA_CONTROL);
            (control & !DATA_RATE_MASK) | (media_state & DATA_RATE_MASK)
        };
        self.write_mem_byte(BDA_FLOPPY_MEDIA_CONTROL, control);
        media_state >> DATA_RATE_SHIFT
    }

    /// Returns the data rate register value for a format on `drive`. The format
    /// takes the rate of the media state, stores it in the upper bits of 40:8B and
    /// leaves the state.
    pub(super) fn select_format_data_rate(&mut self, drive: usize) -> u8 {
        let media_state = self.read_mem_byte(BDA_FLOPPY_MEDIA_STATE_0 + drive as u32);
        let control = self.read_mem_byte(BDA_FLOPPY_MEDIA_CONTROL);
        self.write_mem_byte(
            BDA_FLOPPY_MEDIA_CONTROL,
            (control & !DATA_RATE_MASK) | (media_state & DATA_RATE_MASK),
        );
        media_state >> DATA_RATE_SHIFT
    }

    /// Reads the active diskette parameter table, the target of INT 1Eh.
    pub(super) fn diskette_parameters(&mut self) -> DisketteParameters {
        let table_offset = self.read_mem_word(DISKETTE_PARAMETER_TABLE_VECTOR);
        let table_segment = self.read_mem_word(DISKETTE_PARAMETER_TABLE_VECTOR + 2);
        let table_address = (u32::from(table_segment) << 4) + u32::from(table_offset);
        let [
            step_rate_and_unload,
            load_and_dma_mode,
            motor_off_ticks,
            sector_size_code,
            last_sector,
            gap_length,
            data_length,
            format_gap_length,
            format_fill_byte,
            head_settle_milliseconds,
            motor_start_eighths,
        ]: [u8; DISKETTE_PARAMETER_TABLE_SIZE as usize] =
            std::array::from_fn(|index| self.read_mem_byte(table_address + index as u32));
        DisketteParameters {
            step_rate_and_unload,
            load_and_dma_mode,
            motor_off_ticks,
            sector_size_code,
            last_sector,
            gap_length,
            data_length,
            format_gap_length,
            format_fill_byte,
            head_settle_milliseconds,
            motor_start_eighths,
        }
    }

    /// Loads ES:DI with the ROM diskette parameter table of `geometry`.
    fn return_diskette_parameter_table(&self, cpu: &mut impl Cpu, geometry: &FloppyGeometry) {
        let table_index = u16::from(geometry.drive_type - FLOPPY_TYPE_360K);
        let table_offset = self.stub_rom_metadata_word(METADATA_DISKETTE_PARAMETER_TABLES)
            + table_index * DISKETTE_PARAMETER_TABLE_SIZE;
        cpu.load_segment_real_mode(SegmentRegister::ES, BIOS_CODE_SEGMENT);
        cpu.set_di(table_offset);
    }

    /// Returns the diskette drive count from the BDA equipment word.
    fn floppy_drive_count(&mut self) -> u8 {
        let equipment = self.read_mem_word(BDA_EQUIPMENT);
        if equipment & EQUIPMENT_FLOPPY_INSTALLED == 0 {
            0
        } else {
            ((equipment >> 6) as u8 & 0x03) + 1
        }
    }
}
