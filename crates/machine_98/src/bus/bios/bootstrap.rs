//! Bootstrap of the HLE BIOS.
//!
//! The bootstrap finds the interface and the format of a floppy disk with
//! INT 1Bh calls. The ROM stub executes each call as guest code and traps with
//! its result. The state between two calls is in the registers that INT 1Bh
//! preserves: SI holds the step, DI a counter and ES the segment of the IPL.
//! The other boot devices load inside one trap.

use core::ops::Range;

use common::{Cpu, MachineModel, SegmentRegister};
use device::floppy_drive::MediaDensity;

use super::{
    super::{
        BootDevice, Pc9801Bus,
        dos_adapter::{DosDiskIo, DosMemoryAccess},
        fdc_execution::bios_media_density,
    },
    BIOS_CODE_OFFSET, BIOS_CODE_SEGMENT, FLAGS_CARRY, boot_sector_has_signature,
    disk::{FDD_RESULT_DATA_CRC_ERROR, FDD_RESULT_ID_CRC_ERROR, FDD_RESULT_NO_DATA_ADDRESS_MARK},
    floppy_call::FDD_RESULT_FIRST_ERROR,
    floppy_transfer::FDD_RESULT_NOT_READY,
    iret_stack_base, real_mode_address,
};
use crate::TraceSink;

/// Device type of a 1 MB disk.
const DEVICE_1MB: u8 = 0x90;

/// Device type of a 1.44 MB disk.
const DEVICE_1440K: u8 = 0x30;

/// Device type of a 640 KB disk on the 1 MB interface of the dual mode drives.
const DEVICE_640K_ON_1MB: u8 = 0x10;

/// Device type of a 640 KB disk on the 640 KB interface.
const DEVICE_640K: u8 = 0x70;

/// AH of the sense without retries.
const COMMAND_SENSE: u8 = 0x24;

/// AH of the recalibration without retries.
const COMMAND_RECALIBRATE: u8 = 0x27;

/// AH of the read ID without retries.
const COMMAND_READ_ID: u8 = 0x2A;

/// AH of the read without retries.
const COMMAND_READ: u8 = 0x26;

/// AH of the read with retries.
const COMMAND_READ_RETRIED: u8 = 0x06;

/// AH of the verify without retries.
const COMMAND_VERIFY: u8 = 0x21;

/// AH bit of the MFM recording mode.
const COMMAND_MFM: u8 = 0x40;

/// Segment of an IPL. The ROM entry for the IPL call holds the same value.
const IPL_SEGMENT: u16 = 0x1FC0;

/// Segment of an IPL from an FM track. The ROM entry for the IPL call holds the
/// same value.
const IPL_SEGMENT_FM: u16 = 0x1FE0;

/// Bytes of an IPL.
const IPL_BYTES: u16 = 0x0400;

/// Bytes of an IPL from an FM track.
const IPL_BYTES_FM: u16 = 0x0200;

/// Bytes at the start of a 640 KB disk that hold the IPL.
const IPL_BYTES_640K: u16 = 0x0200;

/// CL and DX of the first sector of a disk after a read ID.
const FIRST_SECTOR: (u8, u16) = (0, 0x0001);

/// Largest number of IDs that a search on a track reads after the first one. A
/// track has at most 26 sectors.
const ID_SEARCHES: u16 = 32;

/// Number of the last sector of a 1.44 MB track.
const LAST_RECORD_1440K: u8 = 18;

/// Size code of the sectors of a 1.44 MB disk.
const SIZE_CODE_1440K: u8 = 2;

/// Work area address of the DA/UA of the boot device.
const BOOT_DEVICE: usize = 0x0584;

/// Work area address of the far pointer to the IPL.
const IPL_POINTER: usize = 0x04AC;

/// DI at the entry of a floppy IPL.
const IPL_DI: u16 = 0x055C;

/// SI at the entry of a floppy IPL on the PC-9801F.
const IPL_SI_F: u16 = 0x02D6;

/// SI at the entry of an IPL from an FM track on the PC-9801F.
const IPL_SI_FM_F: u16 = 0x02D0;

/// DI at the entry of a floppy IPL on the PC-9801F.
const IPL_DI_F: u16 = 0x0500;

/// Metadata header slot with the offset of the ROM entry that far-calls the
/// IPL. When the IPL returns, the entry shows the system disk message and
/// halts.
const IPL_CALL_HEADER_SLOT: usize = 4;

/// Metadata header slot of the ROM entry that far-calls an IPL from an FM
/// track.
const IPL_CALL_FM_HEADER_SLOT: usize = 6;

/// FLAGS at the entry of the IPL: IF and the reserved bit 1.
const IPL_FLAGS: u16 = 0x0202;

/// Stack segment of the IPL.
const IPL_STACK_SEGMENT: u16 = 0x0030;

/// Stack pointer below the IRET frame of the IPL call.
const IPL_STACK_POINTER: u16 = 0x00E4;

/// Stack pointer below the IRET frame of the call of a floppy IPL on the
/// PC-9801F.
const IPL_STACK_POINTER_F: u16 = 0x00E2;

/// Steps of the floppy boot. Each step takes the result of an INT 1Bh call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u16)]
enum BootStep {
    /// Recalibrates the drive for a device type.
    Recalibrate,
    /// Searches an ID on an FM track.
    FindFmTrack,
    /// Searches an ID on an MFM track.
    FindMfmTrack,
    /// Verifies the last sector of a 1.44 MB track.
    ProbeTrackEnd,
    /// Reads the IPL.
    ReadIpl,
    /// Searches the ID of the first sector.
    FindFirstSector,
    /// Reads the first sector.
    ReadFirstSector,
    /// Selects the 1 MB density again after a disk that does not boot.
    RestoreDensity,
}

impl BootStep {
    /// Every step in the order of the codes.
    const ALL: [Self; 8] = [
        Self::Recalibrate,
        Self::FindFmTrack,
        Self::FindMfmTrack,
        Self::ProbeTrackEnd,
        Self::ReadIpl,
        Self::FindFirstSector,
        Self::ReadFirstSector,
        Self::RestoreDensity,
    ];

    /// Returns the step of a code in SI.
    fn from_code(code: u16) -> Option<Self> {
        Self::ALL.get(usize::from(code)).copied()
    }
}

/// Registers at the entry of an IPL.
struct IplRegisters {
    ax: u16,
    bx: u16,
    cx: u16,
    dx: u16,
    si: u16,
    di: u16,
    es: u16,
    /// Stack pointer below the IRET frame of the IPL call.
    sp: u16,
}

impl Default for IplRegisters {
    fn default() -> Self {
        Self {
            ax: 0,
            bx: 0,
            cx: 0,
            dx: 0,
            si: 0,
            di: 0,
            es: 0,
            sp: IPL_STACK_POINTER,
        }
    }
}

impl<T: TraceSink> Pc9801Bus<T> {
    /// Starts the bootstrap. A start after the first one initializes the machine
    /// like a reset, and the disks on their way are present at once. The flags
    /// tell the ROM stub whether an INT 1Bh call follows.
    pub(super) fn hle_bootstrap(&mut self, cpu: &mut impl Cpu) {
        cpu.set_flags(cpu.flags() & !FLAGS_CARRY);
        if std::mem::replace(&mut self.needs_full_reinit, true) {
            self.complete_floppy_arrivals(u64::MAX);
            self.initialize_post_boot_state();
        }
        self.receive_power_on_scan_codes();
        self.initialize_hard_disks();
        self.boot_next_floppy(cpu, 0);
    }

    /// Takes the result of an INT 1Bh call of the bootstrap and runs the next
    /// call, or starts an IPL or the HLE DOS.
    pub(super) fn hle_boot_step(&mut self, cpu: &mut impl Cpu) {
        cpu.set_flags(cpu.flags() & !FLAGS_CARRY);
        let device = cpu.al();
        let result = cpu.ah();
        let succeeded = result < FDD_RESULT_FIRST_ERROR;
        let is_fm = cpu.es() == IPL_SEGMENT_FM;
        let Some(step) = BootStep::from_code(cpu.si()) else {
            self.boot_other_device(cpu);
            return;
        };
        // The FDC stops at an ID with a CRC error. The next call goes on after it.
        let continues_search = result == FDD_RESULT_ID_CRC_ERROR && cpu.di() > 0;
        match step {
            BootStep::RestoreDensity => self.boot_next_floppy(cpu, (device & 0x03) + 1),
            BootStep::Recalibrate if result == FDD_RESULT_NOT_READY => {
                self.leave_boot_drive(cpu, device);
            }
            BootStep::Recalibrate if !succeeded => self.boot_next_device_type(cpu, device),
            BootStep::Recalibrate => {
                Self::find_boot_track(cpu, device, BootStep::FindFmTrack, ID_SEARCHES);
            }
            BootStep::FindFmTrack | BootStep::FindMfmTrack if continues_search => {
                Self::find_boot_track(cpu, device, step, cpu.di() - 1);
            }
            BootStep::FindFmTrack if succeeded => {
                Self::read_boot_sectors(cpu, device, BootStep::ReadIpl, IPL_BYTES_FM);
            }
            BootStep::FindFmTrack => {
                Self::find_boot_track(cpu, device, BootStep::FindMfmTrack, ID_SEARCHES);
            }
            BootStep::FindMfmTrack if !succeeded => self.boot_next_device_type(cpu, device),
            BootStep::FindMfmTrack if self.needs_track_end_probe(device, cpu.ch()) => {
                Self::probe_track_end(cpu, device, ID_SEARCHES);
            }
            BootStep::FindMfmTrack => {
                Self::read_boot_sectors(cpu, device, BootStep::ReadIpl, IPL_BYTES);
            }
            BootStep::ProbeTrackEnd if continues_search => {
                Self::probe_track_end(cpu, device, cpu.di() - 1);
            }
            BootStep::ProbeTrackEnd => {
                // A defect in the data field leaves the sector on the track.
                let has_last_sector = succeeded
                    || matches!(
                        result,
                        FDD_RESULT_DATA_CRC_ERROR | FDD_RESULT_NO_DATA_ADDRESS_MARK
                    );
                let device_type = if has_last_sector {
                    DEVICE_1440K
                } else {
                    DEVICE_1MB
                };
                let device = device_type | device & 0x03;
                Self::read_boot_sectors(cpu, device, BootStep::ReadIpl, IPL_BYTES);
            }
            BootStep::ReadIpl | BootStep::ReadFirstSector if succeeded => {
                self.start_floppy_ipl(cpu, device);
            }
            // A disk boots with its first sector when another sector of the IPL
            // area is missing or has a defect.
            BootStep::ReadIpl => Self::find_first_sector(cpu, device, is_fm, ID_SEARCHES),
            BootStep::FindFirstSector if succeeded && (cpu.cl(), cpu.dx()) == FIRST_SECTOR => {
                let bytes = 128 << cpu.ch().min(3);
                Self::read_boot_sectors(cpu, device, BootStep::ReadFirstSector, bytes);
            }
            BootStep::FindFirstSector if continues_search || succeeded && cpu.di() > 0 => {
                Self::find_first_sector(cpu, device, is_fm, cpu.di() - 1);
            }
            BootStep::FindFirstSector | BootStep::ReadFirstSector => {
                self.reject_boot_track(cpu, device, is_fm);
            }
        }
    }

    /// Returns the floppy units of the boot device setting.
    fn boot_floppy_units(&self) -> Range<u8> {
        match self.boot_device {
            BootDevice::Auto => 0..4,
            BootDevice::Fdd1 => 0..1,
            BootDevice::Fdd2 => 1..2,
            BootDevice::Hdd1 | BootDevice::Hdd2 | BootDevice::Dos => 0..0,
        }
    }

    /// Recalibrates the next connected floppy drive from `unit` on. Without
    /// another drive the other boot devices follow.
    fn boot_next_floppy(&mut self, cpu: &mut impl Cpu, unit: u8) {
        let connected = self.floppy.fdc_1mb().state.drive_equipped;
        let next = self
            .boot_floppy_units()
            .find(|&next| next >= unit && connected & 0x01 << next != 0);
        match next {
            Some(unit) => Self::recalibrate_boot_drive(cpu, DEVICE_1MB | unit),
            None => self.boot_other_device(cpu),
        }
    }

    /// Asks the ROM stub for an INT 1Bh call whose result the next trap takes
    /// with `step`. The caller sets the registers of the command.
    fn request_boot_call(cpu: &mut impl Cpu, step: BootStep, command: u8, device: u8) {
        cpu.set_ax(u16::from_le_bytes([device, command]));
        cpu.set_bp(0);
        cpu.set_si(step as u16);
        cpu.set_flags(cpu.flags() | FLAGS_CARRY);
    }

    /// Recalibrates the drive for a device type.
    fn recalibrate_boot_drive(cpu: &mut impl Cpu, device: u8) {
        Self::request_boot_call(cpu, BootStep::Recalibrate, COMMAND_RECALIBRATE, device);
    }

    /// Searches an ID in the recording mode of a step. `searches` more IDs can
    /// follow.
    fn find_boot_track(cpu: &mut impl Cpu, device: u8, step: BootStep, searches: u16) {
        let (segment, encoding) = match step {
            BootStep::FindFmTrack => (IPL_SEGMENT_FM, 0),
            _ => (IPL_SEGMENT, COMMAND_MFM),
        };
        cpu.load_segment_real_mode(SegmentRegister::ES, segment);
        cpu.set_di(searches);
        cpu.set_cl(0);
        cpu.set_dh(0);
        Self::request_boot_call(cpu, step, COMMAND_READ_ID | encoding, device);
    }

    /// Verifies the last sector of a 1.44 MB track. `searches` more calls can
    /// follow after an ID with a CRC error.
    fn probe_track_end(cpu: &mut impl Cpu, device: u8, searches: u16) {
        cpu.set_di(searches);
        cpu.set_bx(128 << SIZE_CODE_1440K);
        cpu.set_ch(SIZE_CODE_1440K);
        cpu.set_cl(0);
        cpu.set_dx(u16::from(LAST_RECORD_1440K));
        Self::request_boot_call(
            cpu,
            BootStep::ProbeTrackEnd,
            COMMAND_VERIFY | COMMAND_MFM,
            DEVICE_1440K | device & 0x03,
        );
    }

    /// Reads from the first sector on into the IPL area. CH holds the size code
    /// and ES the segment of the recording mode. The read of the first sector
    /// alone runs with retries, which can find a second copy of it.
    fn read_boot_sectors(cpu: &mut impl Cpu, device: u8, step: BootStep, bytes: u16) {
        let encoding = match cpu.es() {
            IPL_SEGMENT_FM => 0,
            _ => COMMAND_MFM,
        };
        cpu.set_bx(bytes);
        cpu.set_cl(0);
        cpu.set_dx(0x0001);
        let command = match step {
            BootStep::ReadFirstSector => COMMAND_READ_RETRIED,
            _ => COMMAND_READ,
        };
        Self::request_boot_call(cpu, step, command | encoding, device);
    }

    /// Reads the next ID in the search for the first sector. `searches` more IDs
    /// can follow.
    fn find_first_sector(cpu: &mut impl Cpu, device: u8, is_fm: bool, searches: u16) {
        let encoding = if is_fm { 0 } else { COMMAND_MFM };
        cpu.set_di(searches);
        cpu.set_cl(0);
        cpu.set_dh(0);
        Self::request_boot_call(
            cpu,
            BootStep::FindFirstSector,
            COMMAND_READ_ID | encoding,
            device,
        );
    }

    /// Returns whether only the last sector of the track tells a 1.44 MB disk
    /// from a 1 MB disk. The drives of these models have no access mode, and
    /// both device types find its IDs.
    fn needs_track_end_probe(&self, device: u8, size_code: u8) -> bool {
        self.machine_model.has_dual_mode_floppy_drives()
            && !self.machine_model.has_1440k_floppy_drives()
            && device & 0xF0 == DEVICE_1MB
            && size_code == SIZE_CODE_1440K
    }

    /// Returns whether a device type reads 640 KB disks.
    fn is_640k_device(device: u8) -> bool {
        bios_media_density(device) == MediaDensity::Double
    }

    /// Continues after a track without an IPL. The MFM sectors of a track follow
    /// its FM sectors.
    fn reject_boot_track(&mut self, cpu: &mut impl Cpu, device: u8, is_fm: bool) {
        if is_fm {
            Self::find_boot_track(cpu, device, BootStep::FindMfmTrack, ID_SEARCHES);
        } else {
            self.leave_boot_drive(cpu, device);
        }
    }

    /// Tries the device type that follows on a disk without an ID.
    fn boot_next_device_type(&mut self, cpu: &mut impl Cpu, device: u8) {
        let next = match (self.machine_model, device & 0xF0) {
            (MachineModel::PC9801F, DEVICE_1MB) => DEVICE_640K,
            (MachineModel::PC9821AS | MachineModel::PC9821AP, DEVICE_1MB) => DEVICE_1440K,
            (MachineModel::PC9821AS | MachineModel::PC9821AP, DEVICE_1440K)
            | (
                MachineModel::PC9801VM
                | MachineModel::PC9801VX
                | MachineModel::PC9801RS
                | MachineModel::PC9801RA,
                DEVICE_1MB,
            ) => DEVICE_640K_ON_1MB,
            (
                MachineModel::PC9801F
                | MachineModel::PC9801VM
                | MachineModel::PC9801VX
                | MachineModel::PC9801RS
                | MachineModel::PC9801RA
                | MachineModel::PC9821AS
                | MachineModel::PC9821AP,
                _,
            ) => {
                self.leave_boot_drive(cpu, device);
                return;
            }
        };
        Self::recalibrate_boot_drive(cpu, next | device & 0x03);
    }

    /// Continues with the next drive after a disk that does not boot. A dual
    /// mode drive first gets the density and the access mode of 1 MB disks.
    fn leave_boot_drive(&mut self, cpu: &mut impl Cpu, device: u8) {
        let unit = device & 0x03;
        let keeps_density =
            device & 0xF0 == DEVICE_1MB || !self.machine_model.has_dual_mode_floppy_drives();
        if keeps_density {
            self.boot_next_floppy(cpu, unit + 1);
        } else {
            let device = DEVICE_1MB | unit;
            Self::request_boot_call(cpu, BootStep::RestoreDensity, COMMAND_SENSE, device);
        }
    }

    /// Starts the IPL that the last read stored. An IPL of zeros does not boot.
    /// The dual mode drives change to the 640 KB interface for a 640 KB disk.
    fn start_floppy_ipl(&mut self, cpu: &mut impl Cpu, device: u8) {
        let segment = cpu.es();
        let bytes = if Self::is_640k_device(device) {
            cpu.bx().min(IPL_BYTES_640K)
        } else {
            cpu.bx()
        };
        let start = real_mode_address(segment, 0);
        let is_empty =
            (start..start + u32::from(bytes)).all(|address| self.read_mem_byte(address) == 0);
        if is_empty {
            self.reject_boot_track(cpu, device, segment == IPL_SEGMENT_FM);
            return;
        }

        let (si, di, sp) = match self.machine_model {
            MachineModel::PC9801F if segment == IPL_SEGMENT_FM => {
                (IPL_SI_FM_F, IPL_DI_F, IPL_STACK_POINTER_F)
            }
            MachineModel::PC9801F => (IPL_SI_F, IPL_DI_F, IPL_STACK_POINTER_F),
            MachineModel::PC9801VM
            | MachineModel::PC9801VX
            | MachineModel::PC9801RS
            | MachineModel::PC9801RA
            | MachineModel::PC9821AS
            | MachineModel::PC9821AP => (segment, IPL_DI, IPL_STACK_POINTER),
        };
        let registers = IplRegisters {
            si,
            di,
            sp,
            es: segment,
            ..IplRegisters::default()
        };
        let registers = if device & 0xF0 == DEVICE_640K_ON_1MB {
            self.take_640k_interface();
            // The interface change leaves its own values in the other registers.
            IplRegisters {
                ax: u16::from_le_bytes([DEVICE_640K | device & 0x03, 0x40]),
                bx: 0x05E0,
                cx: 0x0000,
                dx: 0x00C8,
                ..registers
            }
        } else {
            IplRegisters {
                ax: u16::from(device),
                bx: cpu.bx(),
                cx: cpu.cx(),
                dx: cpu.dx(),
                ..registers
            }
        };
        if self.machine_model.has_dual_mode_floppy_drives() {
            self.ram_write_u16(IPL_POINTER, 0x0000);
            self.ram_write_u16(IPL_POINTER + 2, segment);
        }
        let [boot_device, _] = registers.ax.to_le_bytes();
        self.start_ipl(cpu, boot_device, &registers);
    }

    /// Starts the IPL in memory with the BIOS stack and DS 0.
    fn start_ipl(&mut self, cpu: &mut impl Cpu, boot_device: u8, registers: &IplRegisters) {
        self.memory.state.ram[BOOT_DEVICE] = boot_device;
        let header_slot = if registers.es == IPL_SEGMENT_FM {
            IPL_CALL_FM_HEADER_SLOT
        } else {
            IPL_CALL_HEADER_SLOT
        };
        let entry = self.stub_bios_word(BIOS_CODE_OFFSET + header_slot);
        cpu.set_ax(registers.ax);
        cpu.set_bx(registers.bx);
        cpu.set_cx(registers.cx);
        cpu.set_dx(registers.dx);
        cpu.set_si(registers.si);
        cpu.set_di(registers.di);
        cpu.set_bp(0);
        cpu.load_segment_real_mode(SegmentRegister::ES, registers.es);
        cpu.load_segment_real_mode(SegmentRegister::DS, 0);
        cpu.load_segment_real_mode(SegmentRegister::SS, IPL_STACK_SEGMENT);
        cpu.set_sp(registers.sp);
        self.write_boot_frame(cpu, BIOS_CODE_SEGMENT, entry, IPL_FLAGS);
    }

    /// Writes the IRET frame that ends the bootstrap.
    fn write_boot_frame(&mut self, cpu: &impl Cpu, segment: u16, offset: u16, flags: u16) {
        let iret_base = iret_stack_base(cpu);
        self.write_mem_word(iret_base, offset);
        self.write_mem_word(iret_base + 2, segment);
        self.write_mem_word(iret_base + 4, flags);
    }

    /// Starts the boot sector of a hard disk or a CD-ROM and returns whether it
    /// holds data.
    fn try_boot_from_data(
        &mut self,
        cpu: &mut impl Cpu,
        boot_data: &[u8],
        boot_device: u8,
    ) -> bool {
        if boot_data.iter().all(|&byte| byte == 0) {
            return false;
        }
        for (address, &byte) in (real_mode_address(IPL_SEGMENT, 0)..).zip(boot_data) {
            self.memory.write_byte(address, byte);
        }
        self.start_ipl(cpu, boot_device, &IplRegisters::default());
        true
    }

    /// Initializes the hard disks and stores their equipment and parameters in
    /// the work area.
    fn initialize_hard_disks(&mut self) {
        // Initialize SASI drives before boot attempt (equivalent of INT 1Bh AH=03).
        for hdd in 0..2usize {
            if self.sasi.drive_geometry(hdd).is_some() {
                let current_lo = self.memory.state.ram[0x055C];
                let current_hi = self.memory.state.ram[0x055D];
                let current_equip = u16::from(current_lo) | (u16::from(current_hi) << 8);
                let disk_equip = self.sasi.execute_init(current_equip);
                self.memory.state.ram[0x055C] = disk_equip as u8;
                self.memory.state.ram[0x055D] = (disk_equip >> 8) as u8;
                break;
            }
        }

        // Initialize IDE drives before boot attempt (equivalent of INT 1Bh AH=03).
        for hdd in 0..2usize {
            if self.ide.drive_geometry(hdd).is_some() {
                let current_lo = self.memory.state.ram[0x055C];
                let current_hi = self.memory.state.ram[0x055D];
                let current_equip = u16::from(current_lo) | (u16::from(current_hi) << 8);
                let disk_equip = self.ide.execute_init(current_equip);
                self.memory.state.ram[0x055C] = disk_equip as u8;
                self.memory.state.ram[0x055D] = (disk_equip >> 8) as u8;
                break;
            }
        }
        self.ide.apply_bios_translation();

        // Set IDE device connection flags and BIOS work area.
        if self.machine_model.has_ide() {
            let hdd_flags = self.ide.compute_connection_flags();
            // 0x05BA: HDD-only connection flags (compatibility mode - no CD-ROM bit).
            self.memory.state.ram[0x05BA] = hdd_flags;
            // 0x05BB: same HDD-only backup used by the WinNT4.0 workaround.
            self.memory.state.ram[0x05BB] = hdd_flags;
            // 0x0457: IDE drive capacity (1).
            // Ref: undoc98 `memsys.txt`
            self.memory.state.ram[0x0457] = self.ide.bios_capacity_byte();
            // 0x05B0: IDE HDD capacity type ("IDE drive capacity (2)").
            // Ref: undoc98 `memsys.txt`
            self.memory.state.ram[0x05B0] = 0xFF;
            // ROM 0xF8E80+0x10 (offset 0x10E90): all connected device bits including CD-ROM.
            // Bit 2 set when CD-ROM present on channel 1 master - read by NECCD.SYS to detect the drive.
            let all_device_flags = hdd_flags | if self.ide.has_cdrom() { 0x04 } else { 0x00 };
            self.memory.set_rom_byte(0x10E90, all_device_flags);
            // ROM 0xF8E80+0x11 (offset 0x10E91): clear bit 7 for 17KB NECCDD.SYS compatibility.
            let flags_byte = self.memory.rom_byte(0x10E91);
            self.memory.set_rom_byte(0x10E91, flags_byte & !0x80);
        }

        // Install IDE expansion ROM's IRQ 9 handler and presence markers.
        // The real BIOS scans expansion ROMs and calls their init code.
        // Our ide.rom's init entry installs the IRQ handler at D800:007F
        // and sets ROM presence markers at 0x04B0/0x04B8.
        if self.ide.rom_installed() {
            // IVT[0x11] = D800:007F (IDE IRQ 9 handler in expansion ROM)
            self.memory.state.ram[0x0044] = 0x7F; // offset low
            self.memory.state.ram[0x0045] = 0x00; // offset high
            self.memory.state.ram[0x0046] = 0x00; // segment low (D800)
            self.memory.state.ram[0x0047] = 0xD8; // segment high
            // ROM presence markers (segment >> 8)
            self.memory.state.ram[0x04B0] = 0xD8;
            self.memory.state.ram[0x04B8] = 0xD8;
            // DISK_PRM0/DISK_PRM1 = D800:0100/D800:0108 (drive parameter tables).
            // Ref: undoc98 `memsys.txt`
            for (drive, pointer) in [0x05E8usize, 0x05EC].into_iter().enumerate() {
                let offset =
                    device::ide::PARAMETER_TABLE_OFFSET + drive * device::ide::PARAMETER_TABLE_SIZE;
                self.memory.state.ram[pointer] = offset as u8;
                self.memory.state.ram[pointer + 1] = (offset >> 8) as u8;
                self.memory.state.ram[pointer + 2] = 0x00;
                self.memory.state.ram[pointer + 3] = 0xD8;
            }
            // Unmask IRQ 9 (slave PIC IR1) so IDE/ATAPI interrupts can fire.
            self.pic.state.chips[1].imr &= !0x02;
            self.pic.invalidate_irq_cache();
        }
    }

    /// Boots the CD-ROM or a hard disk of the boot device setting. Without a
    /// bootable device the HLE DOS boots.
    fn boot_other_device(&mut self, cpu: &mut impl Cpu) {
        let hard_disks = match self.boot_device {
            BootDevice::Auto => 0..2,
            BootDevice::Hdd1 => 0..1,
            BootDevice::Hdd2 => 1..2,
            BootDevice::Fdd1 | BootDevice::Fdd2 | BootDevice::Dos => 0..0,
        };
        if self.boot_device == BootDevice::Auto && self.try_boot_cdrom(cpu) {
            return;
        }
        for hard_disk in hard_disks.clone() {
            if let Some(data) = self.sasi.read_boot_sector(hard_disk)
                && self.try_boot_from_data(cpu, &data, 0x80 | hard_disk as u8)
            {
                return;
            }
        }
        for hard_disk in hard_disks {
            if let Some(data) = self.ide.read_boot_sector(hard_disk)
                && self.try_boot_from_data(cpu, &data, 0x80 | hard_disk as u8)
            {
                return;
            }
        }
        self.boot_hle_dos(cpu);
    }

    /// Starts the boot sector of the CD-ROM and returns whether it boots.
    fn try_boot_cdrom(&mut self, cpu: &mut impl Cpu) -> bool {
        let boots = self.machine_model.has_ide()
            && self.ide.read_cdrom_boot_sector().is_some_and(|boot_data| {
                boot_sector_has_signature(&boot_data)
                    && self.try_boot_from_data(cpu, &boot_data, 0x82)
            });
        if boots {
            let equipment = self.ram_read_u16(0x055C) | 0x0400;
            self.ram_write_u16(0x055C, equipment);
        }
        boots
    }

    /// Boots the HLE DOS.
    fn boot_hle_dos(&mut self, cpu: &mut impl Cpu) {
        let mut neetan_dos = dos::NeetanDos::new(dos::DosPlatform::pc98(self.dos_version));
        neetan_dos.set_host_date_time_source(self.host_date_time_source.clone());
        neetan_dos.set_ems_enabled(self.ems_enabled);
        neetan_dos.set_xms_enabled(self.xms_enabled);
        neetan_dos.set_xms_32_enabled(self.xms_32_enabled);
        neetan_dos.set_xms_hmamin_kb(self.xms_hmamin_kb);

        self.trace_call(
            common::trace_id::provider::NEETAN_DOS,
            common::TraceCallInterface::Named(common::trace_id::interface::BOOT),
            None,
            None,
            common::TraceCallPhase::Enter,
            None,
        );
        {
            let access_page = self.access_page_index();
            let mut mem_access = DosMemoryAccess::new(
                &mut self.memory,
                access_page,
                self.b_bank_ems,
                self.vram_ems_bank,
            );
            let mut disk_io = DosDiskIo {
                floppy: &mut self.floppy,
                sasi: &mut self.sasi,
                ide: &mut self.ide,
                machine_model: self.machine_model,
                current_cycle: self.current_cycle,
            };
            neetan_dos.boot(&mut mem_access, &mut disk_io);
        }
        self.trace_call(
            common::trace_id::provider::NEETAN_DOS,
            common::TraceCallInterface::Named(common::trace_id::interface::BOOT),
            None,
            None,
            common::TraceCallPhase::Exit,
            None,
        );

        // The DOS start shows the text screen and the hardware cursor. The BIOS of the
        // PC-9801F and PC-9801VM leaves the text display off.
        self.gdc_master.state.display_enabled = true;
        self.gdc_master.state.cursor_display = true;

        // Redirect IRET to the DOS boot entry. This is normally COMMAND.COM at
        // PSP:0100h, but CONFIG.SYS native drivers may install an init
        // trampoline that transfers to COMMAND.COM after driver INIT completes.
        let entry = neetan_dos.boot_entry_point();
        self.dos = Some(neetan_dos);
        cpu.set_ax(0);
        cpu.set_bx(0);
        cpu.set_cx(0);
        cpu.set_dx(0);
        cpu.set_si(0);
        cpu.set_di(0);
        cpu.set_bp(0);
        cpu.load_segment_real_mode(SegmentRegister::ES, 0);
        self.write_boot_frame(cpu, entry.segment, entry.offset, entry.flags);
    }
}
