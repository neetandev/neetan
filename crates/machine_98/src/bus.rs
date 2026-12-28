//! PC-9801 system bus implementing [`common::Bus`].
//!
//! Routes memory accesses to RAM/VRAM/ROM and I/O port accesses to
//! the appropriate peripheral (PIC, PIT, etc.).

mod bios;
mod bus_timing;
mod cache_status;
mod dos_adapter;
mod fdc;
mod fdc_execution;
mod fdd_hle;
mod graphics;
mod hdd;
mod init;
mod io_read;
mod io_write;
mod three_mode_port;

use std::path::PathBuf;

use bios::{PRXDUPD_5MHZ_ALLOWED, PRXDUPD_ADDRESS};
use bus_timing::{BUS_READ, BUS_WRITE, DISPLAY_CG_WINDOW, DISPLAY_TEXT_RAM, DISPLAY_VRAM};
use common::{
    BootDevice, CpuType, HleDosVersion, JoystickState, LineDoubling, MachineModel,
    SharedHostDateTimeSource, TraceAccessKind, TraceAccessWidth, TraceAddressSpace, TraceCall,
    TraceCallInterface, TraceCallPhase, TraceContext, TraceEvent, TraceEventKey, TraceField,
    TraceInterruptAction, TraceInterruptKind, TracePresentation, TraceValue, trace_id,
};
use device::{
    beeper::Beeper,
    cdrom::CdImage,
    cgrom::Cgrom,
    disk::HddImage,
    display_control::DisplayControl,
    egc::Egc,
    extended_sdip::ExtendedSdip,
    fdd320_ppi::Fdd320Ppi,
    fdd640k_hle::Fdd640kHle,
    floppy::FloppyImage,
    floppy_drive::FloppyDrive,
    ga1280a::{Ga1280a, Ga1280aRenderSnapshot, is_ga1280a_port},
    gameport::GamePort,
    grcg::Grcg,
    i8237_dma::I8237Dma,
    i8251_keyboard::I8251Keyboard,
    i8251_serial::I8251Serial,
    i8253_pit::I8253Pit,
    i8255_mouse_ppi::I8255MousePpi,
    i8255_system_ppi::I8255SystemPpi,
    i8259a_pic::I8259aPic,
    palette::Palette,
    pegc::Pegc,
    printer::Printer,
    sasi::SasiController,
    sdip::Sdip,
    setup_settings,
    sound_blaster_16::{SB16_PLATFORM_PC98, SoundBlaster16, SoundboardSb16Action},
    soundboard_14::{Soundboard14, Soundboard14Action},
    soundboard_26k::{Soundboard26k, Soundboard26kAction},
    soundboard_86::{Soundboard86, Soundboard86Action},
    soundboard_amd98::{SoundboardAmd98, SoundboardAmd98Action},
    upd765a_fdc::{FloppyController, sequencer::FdcSequencer},
    upd4990a_rtc::Upd4990aRtc,
    upd7220_gdc::{DISPLAY_MODE_GRAPHICS, Gdc},
    upd52611_crtc::Upd52611Crtc,
};
use dos::drive_map::pc98 as pc98_drives;
use software_renderer::{
    Ga1280aCursorRenderInputs, Ga1280aRenderInputs, Ga1280aRenderMode, GdcGraphicsInput,
    GraphicsInput, PegcRenderInputs, RenderInputs, SoftwareRenderer, compose_ga1280a,
};
use stack_vec::StackVec;
use step_synthesis::{Clock, StereoMixer, StereoMixerState};
use three_mode_port::ThreeModePort;

use crate::{
    NoTrace, TraceSink,
    bus::cache_status::CacheStatus,
    config::ClockConfig,
    memory::{EXTENDED_RAM_START, MemoryPageSet, Pc9801Memory, add_memory_pages},
    scheduler::{Event98, Pc98Scheduler},
};

/// Traces a handled main-CPU bus access when tracing is enabled.
macro_rules! trace_access {
    (
        $sink:ty,
        $bus:expr,
        $space:ident,
        ($kind:expr),
        $address:expr,
        $width:ident,
        $value:expr $(,)?
    ) => {
        trace_access!(@emit, $sink, $bus, $space, $kind, $address, $width, $value);
    };
    (
        $sink:ty,
        $bus:expr,
        $space:ident,
        $kind:ident,
        $address:expr,
        $width:ident,
        $value:expr $(,)?
    ) => {
        trace_access!(
            @emit,
            $sink,
            $bus,
            $space,
            TraceAccessKind::$kind,
            $address,
            $width,
            $value
        );
    };
    (
        @emit,
        $sink:ty,
        $bus:expr,
        $space:ident,
        $kind:expr,
        $address:expr,
        $width:ident,
        $value:expr
    ) => {
        if <$sink as TraceSink>::ENABLED
            && ($bus)
                .tracer
                .collects_class(common::TraceEventClass::Access)
        {
            ($bus).trace_main_cpu_access(
                TraceAddressSpace::$space,
                $kind,
                u64::from($address),
                TraceAccessWidth::$width,
                u64::from($value),
            );
        }
    };
}

const DIGITAL_GRAPHICS_PALETTE_BASE: usize = 8;

/// Joystick port count of the analog game port.
const GAME_PORT_JOYSTICK_PORTS: u8 = 2;

/// DMA access control register (port 0x0439) default: 20-bit DMA mask.
///
/// Used by 8/10 MHz machines (VM, VX). On 386+ machines (RA, PC-9821),
/// the register starts at 0x00 (full 24/32-bit DMA addressing).
/// Ref: undoc98 `io_dma.txt` (port 0x0439).
const DMA_ACCESS_CTRL_20BIT: u8 = 0x04;

/// System status register (port 0xF0 read) default of the 80286 and later machines.
/// All bits clear = built-in hard disk present, fast refresh, 80286/80386 CPU mode.
/// Ref: undoc98 `io_cpu.txt` (port 0xF0)
const SYSTEM_STATUS_DEFAULT: u8 = 0x00;
/// System status bit 6: the machine holds no built-in SCSI hard disk.
const SYSTEM_STATUS_NO_BUILT_IN_SCSI_DISK: u8 = 0x40;
/// System status bit 7 of the PC-9821Ap, As, Ae and Af: the CPU mode switch selects High or Low.
const SYSTEM_STATUS_CPU_MODE_HIGH_OR_LOW: u8 = 0x80;

/// Normal/hi-res mode detection register (port 0x0431 read).
/// Bit 2 = 1 means normal mode (640x400/640x200).
/// Hi-res mode (1120x750) is only on PC-H98, PC-98XA/XL/RL, and some PC-9821 models.
/// Ref: undoc98 `io_hires.txt` (port 0x0431)
const MODE_DETECT_NORMAL: u8 = 0x04;

/// Sets a PIC IRQ line and traces state transitions.
fn update_pic_irq<T: TraceSink>(
    pic: &mut I8259aPic,
    tracer: &mut T,
    current_cycle: u64,
    cpu_clock_hz: u32,
    irq: u8,
    asserted: bool,
) {
    let changed = if asserted {
        pic.set_irq(irq)
    } else {
        pic.clear_irq(irq)
    };
    if T::ENABLED && changed {
        let action = if asserted {
            TraceInterruptAction::Assert
        } else {
            TraceInterruptAction::Clear
        };
        tracer.trace(
            TraceContext::main_cpu(current_cycle, Some(u64::from(cpu_clock_hz))),
            TraceEvent::maskable_interrupt(
                trace_id::controller::PC98_PIC,
                u16::from(irq),
                action,
                None,
            ),
        );
    }
}

/// Save state tag of the HLE DOS version 3.10.
const DOS310_STATE_TAG: u8 = 0;

/// Save state tag of the HLE DOS version 6.20.
const DOS620_STATE_TAG: u8 = 1;

/// Returns the save state tag of the HLE DOS `version`.
fn hle_dos_version_state_tag(version: HleDosVersion) -> u8 {
    match version {
        HleDosVersion::Dos310 => DOS310_STATE_TAG,
        HleDosVersion::Dos620 => DOS620_STATE_TAG,
    }
}

/// Returns the HLE DOS version of the save state tag `tag`, or `None` for an
/// unknown tag.
fn hle_dos_version_from_state(tag: u8) -> Option<HleDosVersion> {
    match tag {
        DOS310_STATE_TAG => Some(HleDosVersion::Dos310),
        DOS620_STATE_TAG => Some(HleDosVersion::Dos620),
        _ => None,
    }
}

fn pack_rgba(red: u8, green: u8, blue: u8) -> u32 {
    u32::from(red) | (u32::from(green) << 8) | (u32::from(blue) << 16) | 0xFF00_0000
}

fn pack_fixed_color(index: u8) -> u32 {
    let blue = if index & 0x01 != 0 { 0xFF } else { 0 };
    let red = if index & 0x02 != 0 { 0xFF } else { 0 };
    let green = if index & 0x04 != 0 { 0xFF } else { 0 };

    pack_rgba(red, green, blue)
}

fn digital_palette_register_index(color_index: usize) -> usize {
    match color_index & 0x03 {
        0 => 3,
        1 => 1,
        2 => 2,
        3 => 0,
        _ => unreachable!(),
    }
}

fn pack_digital_graphics_color(digital_palette: &[u8; 4], color_index: usize) -> u32 {
    let register_index = digital_palette_register_index(color_index);
    let packed_pair = digital_palette[register_index];
    let packed_color = if color_index < 4 {
        packed_pair >> 4
    } else {
        packed_pair & 0x0F
    };

    pack_fixed_color(packed_color)
}

fn digital_monochrome_mask(digital_palette: &[u8; 4]) -> u32 {
    let mut mask = 0;
    for color_index in 0..4 {
        let packed_pair = digital_palette[digital_palette_register_index(color_index)];
        if packed_pair & 0x40 != 0 {
            mask |= (1 << color_index) | (1 << (color_index + 8));
        }
        if packed_pair & 0x04 != 0 {
            mask |= (1 << (color_index + 4)) | (1 << (color_index + 12));
        }
    }
    mask
}

/// 1MB FDC external circuit input register value (port 0x0094 read).
/// Bit 6: FINT0 = 1 (fixed for dual-mode FD I/F).
/// Bit 2: TYP0 = 1 (internal drives are #1, #2, DIP SW 1-4 OFF).
/// Ref: undoc98 `io_fdd.txt`
const FDC_1MB_INPUT_REGISTER: u8 = 0x44;

/// 640KB FDC external circuit input register value (port 0x00CC read).
/// Bit 6: FINT0 = 1 (fixed for dual-mode FD I/F).
/// Bit 5: DMACH = 1 (fixed for 640KB I/F mode).
/// Bit 4: RDY = 0 (set while the selected drive is ready).
/// Bit 2: TYP0 = 1 (internal drives are #1, #2, DIP SW 1-4 OFF).
/// Ref: undoc98 `io_fdd.txt`
const FDC_640K_INPUT_REGISTER: u8 = 0x64;

/// Bit of the 640KB FDC external circuit input register that gives the RDY
/// signal of the selected drive.
const FDC_INPUT_READY: u8 = 0x10;

/// FDC media read mask: bits 0-1 from stored value, upper bits fixed at 1.
const FDC_MEDIA_READ_FIXED_BITS: u8 = 0xF8;

/// Interrupt delay after data transfer completes.
const INTERRUPT_DELAY_CYCLES: u64 = 512;

/// Rotation speed of a 1.23 MB floppy disk in revolutions per minute. It times
/// the arrival of every inserted disk.
const FLOPPY_REVOLUTIONS_PER_MINUTE: u64 = 360;

/// Mouse interrupt timer register default (port 0xBFDB).
///
/// Lower 2 bits select periodic interrupt rate: 0x00 = 120 Hz (default).
const MOUSE_TIMER_DEFAULT_SETTING: u8 = 0x00;

/// Mouse timer IRQ line on PC-98 (slave IR5 -> INT 15h).
const MOUSE_TIMER_IRQ_LINE: u8 = 13;

/// MPU timer IRQ line.
const MPU_IRQ_LINE: u8 = 3;

/// Keyboard shift/code table offset within the BIOS code segment (FD80h).
///
/// PC-9801F uses an earlier table layout than the VM and later models.
const KEYBOARD_ROM_OFFSET_F: usize = 0x0A58;
const KEYBOARD_ROM_OFFSET_VM: usize = 0x0B28;

/// First address of the 640 KB FDD HLE ROM.
const FDD640K_ROM_START: u32 = 0xD6000;
/// Last address of the 640 KB FDD HLE ROM.
const FDD640K_ROM_END: u32 = 0xD6FFF;
/// First address of the SASI HLE ROM.
const SASI_ROM_START: u32 = 0xD7000;
/// Last address of the SASI HLE ROM.
const SASI_ROM_END: u32 = 0xD7FFF;
/// First address of the IDE HLE ROM.
const IDE_ROM_START: u32 = 0xD8000;
/// Last address of the IDE HLE ROM.
const IDE_ROM_END: u32 = 0xD9FFF;

/// First byte of the device windows above the first megabyte: the flat aperture of the
/// GA-1280A and the upper VRAM window of the PEGC.
const UPPER_DEVICE_WINDOWS_START: u32 = 0xF0_0000;

/// Smallest end of the inlined path: the size of the widest access.
const MINIMUM_INLINED_MAIN_MEMORY_END: u32 = 4;

/// First byte of the main memory area 80000h-9FFFFh that the RAM window remaps.
const RAM_WINDOW_AREA_START: u32 = 0x8_0000;

/// Last byte of the main memory area that the RAM window remaps.
const RAM_WINDOW_AREA_END: u32 = 0x9_FFFF;

/// RAM window register value that maps 80000h-9FFFFh to the main memory at the same address.
const RAM_WINDOW_IDENTITY: u8 = 0x08;

/// Start of the CG window at A4000h.
const CG_WINDOW_START: u32 = 0xA4000;
/// End of the CG window, inclusive.
const CG_WINDOW_END: u32 = 0xA4FFF;

/// End of the text board area A4000h-A7FFFh, inclusive. Every access in it takes the CG window
/// timing.
const CG_TIMING_END: u32 = 0xA7FFF;

/// Graphics VRAM bytes per page for the B/R/G planes.
const GRAPHICS_PAGE_SIZE_BYTES: usize = 0x18000;

/// E-plane VRAM bytes per page.
const E_PLANE_PAGE_SIZE_BYTES: usize = 0x8000;

save_state::runtime_state! {
/// Complete non-threaded PC-98 bus state.
#[derive(Clone)]
pub(crate) struct Pc9801BusState {
    current_cycle: u64,
    presented_frames: u64,
    mixer: StereoMixerState,
    nmi_enabled: bool,
    memory: crate::Pc9801MemoryState,
    pic: device::i8259a_pic::I8259aPicState,
    scheduler: crate::Pc98SchedulerState,
    pit: device::i8253_pit::I8253PitState,
    dma: device::i8237_dma::I8237DmaState,
    keyboard: device::i8251_keyboard::I8251KeyboardState,
    serial: device::i8251_serial::I8251SerialState,
    gdc_master: device::upd7220_gdc::GdcState,
    gdc_slave: device::upd7220_gdc::GdcState,
    floppy: device::upd765a_fdc::FloppyControllerState,
    three_mode_port: Option<three_mode_port::ThreeModePortState>,
    floppy_drives: [[device::floppy_drive::FloppyDriveState; 4]; 2],
    fdc_interrupt_interfaces: u8,
    fdc_sequencers: [device::upd765a_fdc::sequencer::FdcSequencerState; 2],
    fdd640k_hle: device::fdd640k_hle::Fdd640kHleState,
    fdd320_ppi: device::fdd320_ppi::Fdd320PpiState,
    system_ppi: device::i8255_system_ppi::I8255SystemPpiState,
    printer: device::printer::PrinterState,
    display_control: device::display_control::DisplayControlState,
    cgrom: device::cgrom::CgromState,
    crtc: device::upd52611_crtc::Upd52611CrtcState,
    grcg: device::grcg::GrcgState,
    egc: device::egc::EgcState,
    pegc: device::pegc::PegcState,
    palette: device::palette::PaletteState,
    soundboard_14: Option<device::soundboard_14::Soundboard14RuntimeState>,
    soundboard_26k: Option<device::soundboard_26k::Soundboard26kRuntimeState>,
    soundboard_86: Option<device::soundboard_86::Soundboard86RuntimeState>,
    sound_blaster_16: Option<device::sound_blaster_16::SoundBlaster16RuntimeState>,
    gameport: Option<GamePort>,
    soundboard_amd98: Option<device::soundboard_amd98::SoundboardAmd98RuntimeState>,
    ga1280a: Option<device::ga1280a::Ga1280aState>,
    beeper: device::beeper::BeeperState,
    rtc: device::upd4990a_rtc::Upd4990aState,
    mpu401: device::mpu401::Mpu401State,
    #[cfg(feature = "mt32")]
    mt32: Option<device::mt32::MuntActorState>,
    #[cfg(feature = "sc55")]
    sc55: Option<device::sc55::Sc55ActorState>,
    mouse_ppi: device::i8255_mouse_ppi::I8255MousePpiState,
    mouse_timer_setting: u8,
    sasi: device::sasi::SasiControllerState,
    ide: device::ide::IdeControllerState,
    sdip: device::sdip::SdipState,
    extended_sdip: device::extended_sdip::ExtendedSdipState,
    cache_status: cache_status::CacheStatusState,
    bios: device::bios::BiosControllerState,
    bios_interval_timer_active: bool,
    a20_enabled: bool,
    reset_pending: bool,
    shutdown_requested: bool,
    needs_full_reinit: bool,
    warm_reset_context: Option<[u16; 4]>,
    dma_access_ctrl: u8,
    vram_ems_bank: u8,
    ram_window: u8,
    hole_15m_control: u8,
    protected_memory_max: u8,
    b_bank_ems: bool,
    graphics_extension_enabled: bool,
    pending_wait_cycles: i64,
    memory_cycle_wait_cycles: i64,
    display_cycle_wait_cycles: i64,
    io_cycle_wait_cycles: i64,
    bus_cycle_defers_refresh: bool,
    bus_cycle_waits_for_refresh: bool,
    bus_cycle_io_recovery_clocks: u64,
    bus_cycle_waits_for_display_floor: bool,
    bus_cycle_display_start_clocks: u64,
    bus_cycle_display_floor_clocks: u64,
    earlier_cycles_clocks: u64,
    earlier_cycles_defer_refresh: bool,
    earlier_cycles_wait_for_refresh: bool,
    earlier_cycles_wait_for_display_floor: bool,
    earlier_cycles_display_floor_end_clocks: u64,
    dram_refresh_request_cycle: u64,
    dram_refresh_busy_until: u64,
    io_recovery_until: u64,
    display_floor_until: u64,
    rtc_control_22: u8,
    key_sense_0ec: u8,
    external_interrupt_43a: u8,
    video_ff2_index: u8,
    wab_index: u8,
    wab_data: [u8; 8],
    wab_relay: u8,
    cpu_mode_534: u8,
    simm_address_register: u8,
    simm_data: [u8; 32],
    memory_bank_063c: u8,
    cache_control_063f: u8,
    hle_cr0: u32,
    hle_cr3: u32,
    boot_device: u8,
    dos: Option<dos::NeetanDos>,
    ems_enabled: bool,
    xms_enabled: bool,
    xms_32_enabled: bool,
    xms_hmamin_kb: u16,
    dos_version: u8,
}}

/// PC-9801 system bus.
pub struct Pc9801Bus<T: TraceSink = NoTrace> {
    pub(crate) current_cycle: u64,
    pub(crate) next_event_cycle: u64,
    pub(crate) nmi_enabled: bool,
    memory: Pc9801Memory,
    pub(crate) pic: I8259aPic,
    pub(crate) scheduler: Pc98Scheduler,
    clocks: ClockConfig,
    pit: I8253Pit,
    dma: I8237Dma,
    keyboard: I8251Keyboard,
    serial: I8251Serial,
    gdc_master: Gdc,
    gdc_slave: Gdc,
    /// PC-98 floppy controller (both FDC interfaces + drive storage).
    floppy: FloppyController,
    /// Port 04BEh of the models with 1.44 MB floppy drives.
    three_mode_port: Option<ThreeModePort>,
    /// The four floppy disk drives of each FDC interface with their spindles.
    /// Both interfaces of dual mode drives use the first set.
    floppy_drives: [[FloppyDrive; 4]; 2],
    /// Execution phase sequencers of the 1MB and the 640KB FDC interface.
    fdc_sequencers: [FdcSequencer; 2],
    /// Interfaces whose interrupt the scheduled FDC interrupt event delivers.
    /// Bit 0 is the 1 MB and bit 1 the 640 KB interface.
    fdc_interrupt_interfaces: u8,
    /// PC-9801-09-style 640KB FDD BIOS HLE extension.
    fdd640k_hle: Fdd640kHle,
    fdd320_ppi: Fdd320Ppi,
    system_ppi: I8255SystemPpi,
    printer: Printer,
    display_control: DisplayControl,
    cgrom: Cgrom,
    crtc: Upd52611Crtc,
    grcg: Grcg,
    egc: Egc,
    pegc: Pegc,
    palette: Palette,
    soundboard_14: Option<Soundboard14>,
    soundboard_26k: Option<Soundboard26k>,
    soundboard_86: Option<Soundboard86>,
    sound_blaster_16: Option<SoundBlaster16<SB16_PLATFORM_PC98>>,
    /// Analog game port of the Sound Blaster 16.
    gameport: Option<GamePort>,
    soundboard_amd98: Option<SoundboardAmd98>,
    ga1280a: Option<Ga1280a>,
    beeper: Beeper,
    rtc: Upd4990aRtc,
    /// Source of the current host local time, used by the RTC and DOS HLE.
    host_date_time_source: SharedHostDateTimeSource,
    /// Clock of the current cycle.
    cycle_clock: Clock,
    /// Sum of the band limited sources. Its frame count applies to every source.
    mixer: StereoMixer,
    /// MPU-PC98II MIDI interface (C-Bus, default base 0xE0D0).
    mpu401: device::mpu401::Mpu401,
    /// MT-32 sound module (optional, requires munt).
    #[cfg(feature = "mt32")]
    mt32: Option<device::mt32::Mt32>,
    /// SC-55 sound module (optional, requires Nuked-SC55).
    #[cfg(feature = "sc55")]
    sc55: Option<device::sc55::Sc55>,
    mouse_ppi: I8255MousePpi,
    /// Mouse interrupt timer register (port 0xBFDB).
    mouse_timer_setting: u8,
    /// PC-9801-27 SASI hard disk controller.
    sasi: SasiController,
    /// PC-98 IDE (ATA) hard disk controller.
    ide: device::ide::IdeController,
    /// Software DIP Switch (SDIP) - NVRAM configuration on PC-9821.
    sdip: Sdip,
    /// Extended software DIP switch: battery-backed configuration of the PC-9821As.
    extended_sdip: ExtendedSdip,
    /// Cache hit status of the 486 machines.
    cache_status: CacheStatus,
    /// BIOS HLE trap controller.
    bios: device::bios::BiosController,
    /// Whether the BIOS interval timer single-shot service is currently armed.
    bios_interval_timer_active: bool,
    a20_enabled: bool,
    machine_model: MachineModel,
    reset_pending: bool,
    /// Set when the guest triggers a SYSTEM SHUTDOWN (SHUT0=1, SHUT1=0 when
    /// port 0xF0 is written). The host application should exit cleanly.
    shutdown_requested: bool,
    /// Set by a cold reset (port 0xF0 write) and by the first start of the HLE
    /// bootstrap. A bootstrap that finds it set initializes all devices to the
    /// post-BIOS state.
    needs_full_reinit: bool,
    /// Warm-reset context captured at the moment of the port 0xF0 write.
    /// On real hardware the CPU stops immediately; in our emulator the CPU
    /// continues until the machine loop checks, so we snapshot the state.
    warm_reset_context: Option<(u16, u16, u16, u16)>,
    /// CPU-side software renderer that produces the composed framebuffer
    /// uploaded by the graphics engine..
    software_renderer: Box<SoftwareRenderer>,
    /// Treatment of the gap rasters of a repeated graphics row. A presentation
    /// option outside the save state.
    line_doubling: LineDoubling,
    /// Active output width in pixels from the most recent composed frame.
    display_width: u32,
    /// Active output height in pixels from the most recent composed frame.
    display_height: u32,
    /// Number assigned to the next published frame.
    presented_frames: u64,
    /// DMA access control register (port 0x0439). Bit 2: mask DMA above 1MB.
    dma_access_ctrl: u8,
    /// VRAM/EMS bank register (write-only via port 0x043F).
    vram_ems_bank: u8,
    /// RAM window register (write-only via port 0x0461).
    ram_window: u8,
    /// First byte above the main memory that the CPU accesses reach on the inlined path:
    /// A0000h while 80000h-9FFFFh maps the main memory at the same address, and 80000h while
    /// the RAM window or a device window remaps a part of it.
    inlined_main_memory_end: u32,
    /// 15M hole control register (port 0x043B). Controls F00000-FFFFFF accessibility.
    hole_15m_control: u8,
    /// Protected memory registration register (port 0x0567).
    protected_memory_max: u8,
    /// Whether NEC B-bank EMS (port 0x043F bit 1) is supported.
    /// Switches B0000-BFFFF between graphics VRAM and extended RAM at 0x100000.
    /// Present on RA and later 386+ models.
    /// Ref: undoc98 memsys.txt line 1767, io_mem.txt port 0x043F.
    b_bank_ems: bool,
    /// Whether the 16-color graphics extension (E-plane VRAM) is installed.
    graphics_extension_enabled: bool,
    pending_wait_cycles: i64,
    /// Bus timing of the machine model and CPU mode resolved to CPU clocks.
    timing_table: bus_timing::BusTimingTable,
    /// Wait states of the memory bus cycle in progress outside display memory. The byte
    /// accesses of a word cycle set it to the same value, so the cycle counts its wait states
    /// once.
    memory_cycle_wait_cycles: i64,
    /// Wait states of the display memory bus cycle in progress with access durations. The byte
    /// accesses of a word cycle set it to the same value, so the cycle counts its wait states
    /// once.
    display_cycle_wait_cycles: i64,
    /// I/O wait states of the bus cycle in progress when a word I/O access is one cycle.
    io_cycle_wait_cycles: i64,
    /// The bus cycle in progress defers a refresh request during the cycle until its end.
    bus_cycle_defers_refresh: bool,
    /// The bus cycle in progress waits for a refresh in progress.
    bus_cycle_waits_for_refresh: bool,
    /// Clocks of the I/O recovery after the bus cycle in progress, zero without a recovery.
    bus_cycle_io_recovery_clocks: u64,
    /// The bus cycle in progress is a display memory cycle that waits for the display memory
    /// floor.
    bus_cycle_waits_for_display_floor: bool,
    /// Clocks from the start of the instruction in progress to the start of the display memory
    /// cycle in progress.
    bus_cycle_display_start_clocks: u64,
    /// Clocks of the display memory floor after the start of the bus cycle in progress.
    bus_cycle_display_floor_clocks: u64,
    /// Clocks of the earlier bus cycles of the instruction in progress with their wait states.
    earlier_cycles_clocks: u64,
    /// An earlier bus cycle of the instruction in progress defers a refresh request.
    earlier_cycles_defer_refresh: bool,
    /// An earlier bus cycle of the instruction in progress waits for a refresh in progress.
    earlier_cycles_wait_for_refresh: bool,
    /// An earlier bus cycle of the instruction in progress waits for the display memory floor.
    earlier_cycles_wait_for_display_floor: bool,
    /// Clocks from the start of the instruction in progress to the end of the display memory
    /// floor of its earlier bus cycles.
    earlier_cycles_display_floor_end_clocks: u64,
    /// Cycle of the next DRAM refresh request that the bus has not evaluated yet.
    dram_refresh_request_cycle: u64,
    /// First cycle after the last DRAM refresh that the bus has started.
    dram_refresh_busy_until: u64,
    /// First cycle after the last I/O recovery.
    io_recovery_until: u64,
    /// First cycle after the last display memory floor.
    display_floor_until: u64,
    /// Undocumented RTC control/mode latch (port 0x0022).
    rtc_control_22: u8,
    /// Key-down sense latch (port 0x00EC).
    key_sense_0ec: u8,
    /// Expansion-slot socket processing latch (port 0x043A).
    external_interrupt_43a: u8,
    /// Extended video flip-flop index register (port 0x09A0).
    video_ff2_index: u8,
    /// Window Accelerator Board index register (port 0x0FAA).
    /// Used on PC-9821 for built-in graphics accelerator control.
    wab_index: u8,
    /// Window Accelerator Board data registers (indexed by `wab_index`).
    wab_data: [u8; 8],
    /// Display output relay control (port 0x0FAC).
    wab_relay: u8,
    /// CPU mode / wait control register (port 0x0534).
    cpu_mode_534: u8,
    /// SIMM memory controller address register (port 0x0530).
    /// Bit 7: 1=limit address, 0=base address. Bits 3-0: socket number.
    /// Ref: undoc98 `io_mem.txt` (port 0x0530)
    simm_address_register: u8,
    /// SIMM memory controller data (indexed by simm_address_register).
    /// 16 sockets × 2 (base + limit) = 32 entries.
    simm_data: [u8; 32],
    /// Memory bank switching register (port 0x063C).
    /// Ref: undoc98 `io_mem.txt` (port 0x063C)
    memory_bank_063c: u8,
    /// CPU/cache control register (port 0x063F).
    /// Ref: undoc98 `io_mem.txt` (port 0x063F)
    cache_control_063f: u8,
    /// Trace sink that receives the trace events of the bus and its devices.
    tracer: T,
    /// Cached CR0 from the CPU, set before HLE dispatch.
    hle_cr0: u32,
    /// Cached CR3 from the CPU, set before HLE dispatch.
    hle_cr3: u32,
    /// Port writes of the running HLE BIOS call, one word each with the port table index in
    /// the high byte and the value in the low byte. The ROM stub executes them after the trap.
    bios_port_writes: Vec<u16>,
    /// NEETAN DOS HLE DOS instance. `None` when running with real DOS media.
    boot_device: BootDevice,
    dos: Option<dos::NeetanDos>,
    /// Whether EMS expanded memory is enabled for the HLE DOS.
    ems_enabled: bool,
    /// Whether XMS extended memory is enabled for the HLE DOS.
    xms_enabled: bool,
    /// Whether 32-bit XMS super functions (0x88-0x8F) are enabled.
    xms_32_enabled: bool,
    /// /HMAMIN= threshold in KB for XMS Request HMA (XMS.txt priority).
    xms_hmamin_kb: u16,
    /// DOS version that the HLE DOS emulates.
    dos_version: HleDosVersion,
    /// Optional sink that receives JIS codes observed at the CGROM glyph
    /// fetch port (0xA9). Host-side runtime configuration; intentionally
    /// excluded from save/load.
    text_extractor: Option<Box<dyn common::TextExtractor>>,
}

impl<T: TraceSink> Pc9801Bus<T> {
    /// Records a memory or I/O access of the main CPU. The access paths call it only while the
    /// sink collects access events.
    #[cold]
    #[inline(never)]
    fn trace_main_cpu_access(
        &mut self,
        space: TraceAddressSpace,
        kind: TraceAccessKind,
        address: u64,
        width: TraceAccessWidth,
        value: u64,
    ) {
        self.tracer.trace(
            TraceContext::main_cpu(
                self.current_cycle,
                Some(u64::from(self.clocks.cpu_clock_hz)),
            ),
            TraceEvent::access(space, kind, address, width, Some(value), true),
        );
    }

    /// Sets the boot device for the HLE bootstrap.
    pub fn set_boot_device(&mut self, device: BootDevice) {
        self.boot_device = device;
    }

    /// Sets the DOS version that the HLE DOS emulates.
    pub fn set_dos_version(&mut self, version: HleDosVersion) {
        self.dos_version = version;
    }

    /// Enables or disables EMS expanded memory for the HLE DOS.
    pub fn set_ems_enabled(&mut self, enabled: bool) {
        self.ems_enabled = enabled;
    }

    /// Enables or disables XMS extended memory for the HLE DOS.
    pub fn set_xms_enabled(&mut self, enabled: bool) {
        self.xms_enabled = enabled;
    }

    /// Sets the XMS /HMAMIN= threshold in KB for the HLE DOS.
    pub fn set_xms_hmamin_kb(&mut self, hmamin_kb: u16) {
        self.xms_hmamin_kb = hmamin_kb;
    }

    /// Enables or disables 32-bit XMS super functions (0x88-0x8F).
    pub fn set_xms_32_enabled(&mut self, enabled: bool) {
        self.xms_32_enabled = enabled;
    }

    /// Enables the NEETAN DOS HLE DOS subsystem.
    ///
    /// When enabled, DOS interrupt vectors (INT 20h-2Ah, 2Fh, 33h, 67h, DCh)
    /// and the NeetanDos trap codes go to the built-in Rust implementation.
    /// A real DOS loaded from disk receives none of them.
    pub fn enable_neetan_dos(&mut self) {
        let mut dos = dos::NeetanDos::new(dos::DosPlatform::pc98(self.dos_version));
        dos.set_host_date_time_source(self.host_date_time_source.clone());
        self.dos = Some(dos);
    }

    /// Returns the active built-in HLE DOS command, if any.
    pub fn hle_active_command_name(&self) -> Option<&'static str> {
        self.dos
            .as_ref()
            .and_then(dos::NeetanDos::active_command_name)
    }

    /// Loads BIOS ROM data mapped at E8000-FFFFF: an image of one or two 96 KB banks or the
    /// 512 KB flash ROM of the PC-9821.
    ///
    /// Clears the IVT and BDA entries that were populated for the embedded
    /// stub BIOS during construction. A real BIOS ROM sets these up during
    /// its own boot sequence; stale stub entries would point to wrong handler
    /// offsets and cause crashes on interrupt.
    pub fn load_bios_rom(&mut self, data: &[u8]) {
        self.memory.load_rom(data);
        if self.memory.has_flash_rom() {
            self.ide.use_machine_rom();
        }
        self.update_device_pages();
        self.memory.state.ram[0x0000..0x0400].fill(0);
        self.memory.state.ram[0x0400] = 0;
        self.memory.state.ram[0x0480] = 0;
        self.memory.state.ram[0x0500] = 0;
        self.memory.state.ram[0x0501] = 0;
        // Reset HLE-specific state that would interfere with real BIOS execution.
        // Shadow RAM redirect must be off so the CPU reads code from ROM.
        self.memory.set_shadow_control(0);
        self.vram_ems_bank = 0;
        self.protected_memory_max = 0;
    }

    /// Loads a V98-format font ROM into the CGROM buffer and propagates the
    /// new bytes to the software renderer.
    pub fn load_font_rom(&mut self, data: &[u8]) {
        self.memory.load_font_rom(data);
        self.software_renderer
            .update_font_rom(self.memory.font_rom_data());
    }

    /// Loads the PC-9801-26K sound ROM (16 KB at CC000-CFFFF).
    ///
    /// Pass `Some(data)` for a full ROM dump, or `None` to install a
    /// minimal stub that provides a no-op INT D2h handler.
    pub fn load_sound_rom(&mut self, data: Option<&[u8]>) {
        self.memory.load_sound_rom(data);
    }

    /// Maps the sound BIOS stub of a board unless a full sound ROM is loaded.
    fn install_sound_bios_stub(&mut self) {
        if !self.memory.has_sound_rom() {
            self.memory.load_sound_rom(None);
        }
    }

    /// Inserts a floppy disk image into the specified drive (0-3).
    pub fn insert_floppy(&mut self, drive: usize, image: FloppyImage, path: Option<PathBuf>) {
        self.insert_floppy_backed(drive, image, path.into());
    }

    /// Inserts a floppy disk image with the requested backing (drive 0-3). A
    /// disk that replaces another one drops the ready line first, like the
    /// removal of a physical disk. A disk inserted while the machine runs
    /// raises the ready line after `floppy_drive::INSERT_DELAY_REVOLUTIONS`
    /// revolutions. A disk mounted at power-on is ready at once.
    pub fn insert_floppy_backed(
        &mut self,
        drive: usize,
        image: FloppyImage,
        backing: common::MediaBacking,
    ) {
        self.insert_mounted_floppy(drive, device::floppy::mounted_from_backing(image, backing));
    }

    /// Inserts a mounted floppy into the specified drive (0-3), with the
    /// ready line changes of [`Self::insert_floppy_backed`].
    pub fn insert_mounted_floppy(&mut self, drive: usize, mounted: device::floppy::MountedFloppy) {
        let delay_cycles = device::floppy_drive::insert_delay_cycles(
            u64::from(self.clocks.cpu_clock_hz),
            FLOPPY_REVOLUTIONS_PER_MINUTE,
        );
        self.change_floppy_drives(|bus| {
            bus.floppy
                .insert_mounted(drive, mounted, bus.current_cycle, delay_cycles);
            bus.sync_floppy_arrival_event();
        });
        self.change_floppy_medium(drive);
        self.invalidate_floppy_drive_caches(drive);
    }

    /// Tells a drive of both interfaces that its disk changed.
    fn change_floppy_medium(&mut self, drive: usize) {
        for drives in &mut self.floppy_drives {
            if let Some(floppy_drive) = drives.get_mut(drive) {
                floppy_drive.change_medium();
            }
        }
    }

    /// Returns whether the disk in the given drive is present. A disk on its
    /// way is absent.
    pub fn floppy_present(&self, drive: usize) -> bool {
        self.floppy.has_drive(drive)
    }

    /// Returns the disk image mounted in the given drive, present or on its
    /// way. The view belongs to the host side.
    pub fn floppy_disk(&self, drive: usize) -> Option<&FloppyImage> {
        self.floppy.mounted_image(drive)
    }

    /// Returns the current in-memory bytes of the floppy in `drive`, if mounted.
    pub fn floppy_image_bytes(&self, drive: usize) -> Option<Vec<u8>> {
        self.floppy.drive_image_bytes(drive)
    }

    /// Returns whether the disk in the given drive has been modified.
    pub fn is_floppy_dirty(&self, drive: usize) -> bool {
        self.floppy.is_drive_dirty(drive)
    }

    /// Ejects the floppy disk from the specified drive, flushing if dirty. A
    /// disk on its way never arrives.
    pub fn eject_floppy(&mut self, drive: usize) {
        if let Some(mounted) = self.take_floppy(drive) {
            mounted.eject();
        }
    }

    /// Takes the floppy out of the specified drive without a flush, with the
    /// ready line changes of an eject. A disk on its way never arrives.
    pub fn take_floppy(&mut self, drive: usize) -> Option<device::floppy::MountedFloppy> {
        let mounted = self.change_floppy_drives(|bus| {
            let (mounted, _) = bus.floppy.take_drive(drive);
            bus.change_floppy_medium(drive);
            bus.sync_floppy_arrival_event();
            mounted
        });
        self.invalidate_floppy_drive_caches(drive);
        mounted
    }

    /// Flushes all dirty floppy images to disk.
    pub fn flush_all_floppies(&mut self) -> Result<(), common::FlushError> {
        self.floppy.flush_all_drives()
    }

    /// Inserts a hard disk image into the specified drive (0-1).
    pub fn insert_hdd(&mut self, drive: usize, image: HddImage, path: Option<PathBuf>) {
        self.insert_hdd_backed(drive, image, path.into());
    }

    /// Inserts a hard disk image with the requested backing (drive 0-1).
    pub fn insert_hdd_backed(
        &mut self,
        drive: usize,
        image: HddImage,
        backing: common::MediaBacking,
    ) {
        match self.machine_model {
            MachineModel::PC9801F
            | MachineModel::PC9801VM
            | MachineModel::PC9801VX
            | MachineModel::PC9801RS
            | MachineModel::PC9801RA => {
                self.sasi.insert_drive_backed(drive, image, backing);
            }
            MachineModel::PC9821AS | MachineModel::PC9821AP => {
                self.ide.insert_drive_backed(drive, image, backing);
                let sector_size_512 = (0..2).all(|index| {
                    self.ide
                        .drive_geometry(index)
                        .is_none_or(|geometry| geometry.sector_size != 256)
                });
                self.sdip.set_front_bank_bit(0, 6, sector_size_512);
                for settings in [self.sdip.settings_mut(), self.extended_sdip.settings_mut()] {
                    setup_settings::set_hard_disk_sector_size_512(settings, sector_size_512);
                }
            }
        }
        self.update_device_pages();
        if let Some(dos) = self.dos.as_mut() {
            dos.invalidate_drive_caches(pc98_drives::HARD_DISK_CLASS | drive as u8);
        }
    }

    /// Returns the current in-memory bytes of the disk in `drive`, if mounted.
    pub fn hdd_image_bytes(&self, drive: usize) -> Option<Vec<u8>> {
        match self.machine_model {
            MachineModel::PC9801F
            | MachineModel::PC9801VM
            | MachineModel::PC9801VX
            | MachineModel::PC9801RS
            | MachineModel::PC9801RA => self.sasi.drive_image_bytes(drive),
            MachineModel::PC9821AS | MachineModel::PC9821AP => self.ide.drive_image_bytes(drive),
        }
    }

    /// Writes the HDD image back to its file if it has been modified.
    pub fn flush_hdd(&mut self, drive: usize) -> Result<(), common::FlushError> {
        match self.machine_model {
            MachineModel::PC9801F
            | MachineModel::PC9801VM
            | MachineModel::PC9801VX
            | MachineModel::PC9801RS
            | MachineModel::PC9801RA => self.sasi.flush_drive(drive),
            MachineModel::PC9821AS | MachineModel::PC9821AP => self.ide.flush_drive(drive),
        }
    }

    /// Flushes all dirty HDD images to disk.
    pub fn flush_all_hdds(&mut self) -> Result<(), common::FlushError> {
        match self.machine_model {
            MachineModel::PC9801F
            | MachineModel::PC9801VM
            | MachineModel::PC9801VX
            | MachineModel::PC9801RS
            | MachineModel::PC9801RA => self.sasi.flush_all_drives(),
            MachineModel::PC9821AS | MachineModel::PC9821AP => self.ide.flush_all_drives(),
        }
    }

    /// Inserts a CD-ROM image into the IDE controller (channel 1).
    /// Only available on PC-9821 models with IDE.
    pub fn insert_cdrom(&mut self, image: CdImage) {
        if self.machine_model.has_ide() {
            self.ide.insert_cdrom(image, self.current_cycle);
            self.update_device_pages();
        }
    }

    /// Ejects the CD-ROM image from the IDE controller.
    pub fn eject_cdrom(&mut self) {
        if self.machine_model.has_ide() {
            self.ide.eject_cdrom(self.current_cycle);
        }
    }

    /// Returns true if a CD-ROM image is loaded.
    pub fn has_cdrom(&self) -> bool {
        self.ide.has_cdrom()
    }

    /// Returns the drive types with a guest data transfer since the last call
    /// and clears them.
    pub fn take_drive_activity(&mut self) -> common::DriveActivity {
        let sasi_access = self.sasi.take_drive_access();
        let ide_access = self.ide.take_hard_disk_access();
        common::DriveActivity {
            floppy: self.floppy.take_drive_access(),
            hard_disk: sasi_access || ide_access,
            cdrom: self.ide.take_cdrom_access(),
        }
    }

    /// Returns the current CD audio playback state and positions.
    pub fn cd_audio_status(&self) -> Option<common::CdAudioStatus> {
        if !self.ide.has_cdrom() {
            return None;
        }

        let player = self.ide.cd_audio_player();
        let (current_lba, start_lba, end_lba) = player.current_position(self.current_cycle);
        let state = match player.state(self.current_cycle) {
            device::cd_audio::CdAudioState::Stopped => common::CdAudioState::Stopped,
            device::cd_audio::CdAudioState::Playing => common::CdAudioState::Playing,
            device::cd_audio::CdAudioState::Paused => common::CdAudioState::Paused,
        };
        Some(common::CdAudioStatus {
            state,
            current_lba,
            start_lba,
            end_lba,
        })
    }

    /// Attaches a file handle for printer output.
    pub fn attach_printer(&mut self, file: std::fs::File) {
        self.printer.attach(file);
    }

    /// Flushes the printer output file.
    pub fn flush_printer(&mut self) -> Result<(), common::FlushError> {
        self.printer.flush()
    }

    /// Installs a text extractor sink that receives JIS codes observed at
    /// the CGROM glyph fetch port.
    pub fn install_text_extractor(&mut self, extractor: Box<dyn common::TextExtractor>) {
        self.text_extractor = Some(extractor);
    }

    /// Drives the installed text extractor's heartbeat. No-op when no
    /// extractor is installed.
    pub fn tick_text_extractor(&mut self) {
        if let Some(extractor) = self.text_extractor.as_deref_mut() {
            extractor.tick();
        }
    }

    /// Queues one scan code in the keyboard. IRQ1 rises when the keyboard
    /// interface has received the code.
    pub fn push_keyboard_scancode(&mut self, code: u8) {
        self.keyboard.push_scancode(code);
        self.start_keyboard_transmission();
    }

    /// Starts to send the next queued scan code when the serial line is idle
    /// and the receive register is free.
    fn start_keyboard_transmission(&mut self) {
        if !self.keyboard.can_send_scancode()
            || self.scheduler.is_scheduled(Event98::KeyboardReceive)
        {
            return;
        }
        let transmission_cycles =
            I8251Keyboard::scancode_transmission_cycles(self.clocks.cpu_clock_hz);
        self.scheduler.schedule(
            Event98::KeyboardReceive,
            self.current_cycle + transmission_cycles,
        );
        self.update_next_event_cycle();
    }

    /// Reads the received scan code, clears IRQ1 and lets the keyboard send
    /// its next scan code.
    fn read_keyboard_data(&mut self) -> u8 {
        let data = self.keyboard.read_data();
        self.clear_pic_irq(1);
        self.start_keyboard_transmission();
        data
    }

    /// Injects one serial byte and raises IRQ4.
    pub fn push_serial_byte(&mut self, data: u8) {
        self.serial.push_received_byte(data);
        self.raise_pic_irq(4);
    }

    /// Injects mouse movement deltas for the current frame.
    pub fn push_mouse_delta(&mut self, dx: i16, dy: i16) {
        self.mouse_ppi.sync_frame(dx, dy, self.current_cycle);
    }

    /// Updates mouse button state.
    pub fn set_mouse_buttons(&mut self, left: bool, right: bool, middle: bool) {
        self.mouse_ppi.set_buttons(left, right, middle);
    }

    /// Sets the held controls of the joystick `index` on every installed sound board.
    pub fn set_joystick(&mut self, index: usize, state: JoystickState) {
        if let Some(soundboard_26k) = &mut self.soundboard_26k {
            soundboard_26k.set_joystick(index, state);
        }
        if let Some(soundboard_86) = &mut self.soundboard_86 {
            soundboard_86.set_joystick(index, state);
        }
        if let Some(soundboard_amd98) = &mut self.soundboard_amd98 {
            soundboard_amd98.set_joystick(index, state);
        }
        if let Some(gameport) = &mut self.gameport {
            gameport.set_buttons(index, state.trigger1, state.trigger2);
        }
    }

    /// Sets the analog axes of the joystick `index` on the game port and marks the stick present.
    ///
    /// `None` marks the stick absent.
    pub fn set_joystick_axes(&mut self, index: usize, axes: Option<(i16, i16)>) {
        if let Some(gameport) = &mut self.gameport {
            gameport.set_present(index, axes.is_some());
            if let Some((x, y)) = axes {
                gameport.set_axes(index, x, y);
            }
        }
    }

    /// Returns the highest joystick port count of the installed sound boards.
    pub fn joystick_ports(&self) -> u8 {
        let soundboard_26k = self
            .soundboard_26k
            .as_ref()
            .map_or(0, |_| Soundboard26k::JOYSTICK_PORTS);
        let soundboard_86 = self
            .soundboard_86
            .as_ref()
            .map_or(0, |_| Soundboard86::JOYSTICK_PORTS);
        let soundboard_amd98 = self
            .soundboard_amd98
            .as_ref()
            .map_or(0, |_| SoundboardAmd98::JOYSTICK_PORTS);
        let gameport = self
            .gameport
            .as_ref()
            .map_or(0, |_| GAME_PORT_JOYSTICK_PORTS);
        soundboard_26k
            .max(soundboard_86)
            .max(soundboard_amd98)
            .max(gameport)
    }

    /// Returns whether the user-defined character codes address the setup memory of the SDIP.
    fn setup_memory_selected(&self) -> bool {
        self.machine_model.has_sdip() && self.sdip.setup_memory_selected()
    }

    /// Sets or clears a single bit in DIP switch 2.
    pub fn set_dip_switch_2_bit(&mut self, bit: u8, value: bool) {
        if value {
            self.system_ppi.state.dip_switch_2 |= 1 << bit;
        } else {
            self.system_ppi.state.dip_switch_2 &= !(1 << bit);
        }
        for settings in [self.sdip.settings_mut(), self.extended_sdip.settings_mut()] {
            setup_settings::set_dip_switch_2(settings, self.system_ppi.state.dip_switch_2);
        }
    }

    /// Sets DIP switch 2-8 to ON: the BIOS may run the graphics GDC at 5 MHz in 640x400.
    ///
    /// The GDC keeps the 2.5 MHz boot clock (undoc98 `memsys.txt` 0000:054Dh bits 2 and 5). A
    /// model without the 5 MHz switch keeps its 2.5 MHz setup.
    pub fn set_gdc_clock_5mhz(&mut self) {
        self.set_dip_switch_2_bit(7, false);
        if self.machine_model.has_sdip() {
            // SDIP register 1 (0x851E) bit 7 = GDC clock.
            // Clearing it selects 5 MHz; parity at bit 4 is recomputed.
            self.sdip.set_front_bank_bit(1, 7, false);
        }
        if self.machine_model.has_5mhz_graphics_gdc_switch() {
            self.memory.state.ram[PRXDUPD_ADDRESS] |= PRXDUPD_5MHZ_ALLOWED;
            self.gdc_slave.state.lines_per_row = 1;
        }
    }

    /// Returns the CPU clock frequency in Hz.
    pub fn cpu_clock_hz(&self) -> u32 {
        self.clocks.cpu_clock_hz
    }

    /// Returns the PIT clock frequency in Hz.
    pub fn pit_clock_hz(&self) -> u32 {
        self.clocks.pit_clock_hz
    }

    /// Returns a reference to the tracer.
    pub fn tracer(&self) -> &T {
        &self.tracer
    }

    /// Returns a mutable reference to the tracer.
    pub fn tracer_mut(&mut self) -> &mut T {
        &mut self.tracer
    }

    /// Sets a PIC IRQ line and traces state transitions.
    pub(crate) fn set_pic_irq(&mut self, irq: u8, asserted: bool) {
        update_pic_irq(
            &mut self.pic,
            &mut self.tracer,
            self.current_cycle,
            self.clocks.cpu_clock_hz,
            irq,
            asserted,
        );
    }

    /// Raises a PIC IRQ line and traces the transition.
    pub(crate) fn raise_pic_irq(&mut self, irq: u8) {
        self.set_pic_irq(irq, true);
    }

    /// Clears the timer interrupt request IRQ 0 and drops a request that is on its way.
    pub(crate) fn clear_timer_interrupt(&mut self) {
        self.scheduler.cancel(Event98::PitTimer0Interrupt);
        self.clear_pic_irq(0);
    }

    /// Clears a PIC IRQ line and traces the transition.
    pub(crate) fn clear_pic_irq(&mut self, irq: u8) {
        self.set_pic_irq(irq, false);
    }

    pub(crate) fn trace_call(
        &mut self,
        provider: &'static str,
        interface: TraceCallInterface,
        function: Option<u64>,
        subfunction: Option<u64>,
        phase: TraceCallPhase,
        result: Option<u64>,
    ) {
        if !T::ENABLED
            || !self
                .tracer
                .interested(TraceEventKey::Call { provider, phase })
        {
            return;
        }
        let mut fields = StackVec::<TraceField<'_>, 3>::new();
        if let Some(function) = function {
            fields.push(TraceField {
                name: trace_id::field::FUNCTION,
                value: TraceValue::Unsigned(function),
            });
        }
        if let Some(subfunction) = subfunction {
            fields.push(TraceField {
                name: trace_id::field::SUBFUNCTION,
                value: TraceValue::Unsigned(subfunction),
            });
        }
        if let Some(result) = result {
            fields.push(TraceField {
                name: trace_id::field::RESULT,
                value: TraceValue::Unsigned(result),
            });
        }
        self.tracer.trace(
            TraceContext::main_cpu(
                self.current_cycle,
                Some(u64::from(self.clocks.cpu_clock_hz)),
            ),
            TraceEvent::Call(TraceCall {
                provider,
                interface,
                phase,
                fields: &fields,
            }),
        );
    }

    /// Returns and clears the CPU reset pending flag. If a warm-reset
    /// context was captured at the time of the port 0xF0 write, it is
    /// returned as `Some((ss, sp, cs, ip))`.
    pub fn take_reset_pending(&mut self) -> Option<Option<(u16, u16, u16, u16)>> {
        if std::mem::replace(&mut self.reset_pending, false) {
            Some(self.warm_reset_context.take())
        } else {
            None
        }
    }

    /// Returns `true` if the guest triggered a SYSTEM SHUTDOWN
    /// (SHUT0=1, SHUT1=0 when port 0xF0 was written).
    pub fn shutdown_requested(&self) -> bool {
        self.shutdown_requested
    }

    /// Reads a 16-bit little-endian word directly from physical memory
    /// without side effects.
    fn read_word_direct(&self, physical_address: u32) -> u16 {
        let lo = self.read_byte_direct(physical_address) as u16;
        let hi = self.read_byte_direct(physical_address + 1) as u16;
        lo | (hi << 8)
    }

    /// Selects the ITF ROM bank for the F8000-FFFFF window.
    pub fn select_rom_bank_itf(&mut self) {
        self.select_banked_rom_window(false);
    }

    /// Returns the CPU type configured for this bus.
    pub fn cpu_type(&self) -> CpuType {
        self.machine_model.cpu_type()
    }

    /// Returns the machine model configured for this bus.
    pub fn machine_model(&self) -> MachineModel {
        self.machine_model
    }

    /// Enables CG RAM mode (VX+). All character codes become writable.
    fn set_cg_ram(&mut self, enabled: bool) {
        self.cgrom.state.cg_ram = enabled;
    }

    /// Sets the host local time source for the µPD4990A RTC.
    ///
    /// Also updates Memory Switch 8 (`A000:3FFEh`) with the BCD year of the
    /// calendar clock.
    pub(crate) fn set_host_date_time_source(&mut self, source: SharedHostDateTimeSource) {
        self.memory.state.text_vram[0x3FFE] = self.rtc.calendar(source.now())[0];
        self.host_date_time_source = source;
    }

    /// Sets the treatment of the gap rasters of a repeated graphics row.
    pub(crate) fn set_line_doubling(&mut self, line_doubling: LineDoubling) {
        self.line_doubling = line_doubling;
    }

    /// Returns the number of frames presented within the current epoch.
    pub(crate) fn presented_frames(&self) -> u64 {
        self.presented_frames
    }

    /// Returns the fixed audio output rate in Hz.
    pub(crate) fn audio_sample_rate(&self) -> u32 {
        self.clocks.sample_rate
    }

    /// Returns the primary scheduling-tick rate as `(numerator, denominator)`.
    pub(crate) fn automation_timebase(&self) -> (u64, u64) {
        (u64::from(self.cpu_clock_hz()), 1)
    }

    /// Returns the stable automation model identifier.
    pub(crate) fn model_id(&self) -> &'static str {
        match self.machine_model {
            MachineModel::PC9801F => "pc9801f",
            MachineModel::PC9801VM => "pc9801vm",
            MachineModel::PC9801VX => "pc9801vx",
            MachineModel::PC9801RS => "pc9801rs",
            MachineModel::PC9801RA => "pc9801ra",
            MachineModel::PC9821AS => "pc9821as",
            MachineModel::PC9821AP => "pc9821ap",
        }
    }

    /// Generates and discards the audio up to the current cycle.
    pub(crate) fn drain_automation_audio(&mut self) {
        let mut scratch = [0.0f32; 480];
        while self.generate_audio_samples(1.0, &mut scratch) == scratch.len() {}
    }

    /// Enables/disables the 16-color graphics extension board.
    pub fn set_graphics_extension_enabled(&mut self, enabled: bool) {
        self.graphics_extension_enabled = enabled;
        self.system_ppi.set_graphics_extension_bit(enabled);
        self.update_plane_e_mapping();
    }

    /// Installs an I-O DATA GA-1280A graphic board.
    pub fn install_ga1280a(&mut self) {
        let ga1280a = Ga1280a::new();
        let first_vsync_cycle =
            self.current_cycle + ga1280a.display_period_cycles(self.clocks.cpu_clock_hz);
        self.ga1280a = Some(ga1280a);
        self.scheduler.schedule(Event98::GaVsync, first_vsync_cycle);
        self.update_next_event_cycle();
        self.update_device_pages();
    }

    /// Tells the memory the pages that a ROM or a window of a bus device answers: the 640 KB
    /// FDD, SASI and IDE ROMs, and the GA-1280A windows wherever the WBA places them.
    fn update_device_pages(&mut self) {
        let mut pages = MemoryPageSet::default();
        for (installed, first_address, last_address) in [
            (
                self.fdd640k_hle.rom_installed(),
                FDD640K_ROM_START,
                FDD640K_ROM_END,
            ),
            (self.sasi.rom_installed(), SASI_ROM_START, SASI_ROM_END),
            (self.ide.rom_installed(), IDE_ROM_START, IDE_ROM_END),
        ] {
            if installed {
                pages = add_memory_pages(pages, first_address, last_address);
            }
        }
        if let Some(ga1280a) = self.ga1280a.as_ref() {
            ga1280a.for_each_answered_range(|first_address, last_address| {
                pages = add_memory_pages(pages, first_address, last_address);
            });
        }
        self.memory.set_device_pages(pages);
        self.update_inlined_main_memory_end();
    }

    /// Sets the RAM window register (port 0461h) that maps 80000h-9FFFFh.
    pub(crate) fn set_ram_window(&mut self, value: u8) {
        self.ram_window = value;
        self.update_inlined_main_memory_end();
    }

    /// Returns whether the cache status follows the reads of the CPU: on a 486 machine while the
    /// ITF ROM is selected.
    fn tracks_cache_status(&self) -> bool {
        self.machine_model.has_cache_status_port() && self.memory.itf_rom_selected()
    }

    /// Records a CPU read of main memory for the cache status.
    #[inline(always)]
    fn record_cache_status_read(&mut self, address: u32, bytes: u32) {
        if address <= RAM_WINDOW_AREA_END && self.tracks_cache_status() {
            self.cache_status.record_read(address, bytes);
        }
    }

    /// Selects the BIOS ROM or the ITF ROM for F8000h-FFFFFh.
    pub(crate) fn select_banked_rom_window(&mut self, bios_rom: bool) {
        self.memory.select_banked_rom_window(bios_rom);
        self.update_inlined_main_memory_end();
    }

    /// Recomputes the end of the main memory that the CPU accesses reach on the inlined path
    /// from the RAM window, the device windows and the cache status. While the cache status
    /// follows the reads, only the first bytes stay on the inlined path.
    fn update_inlined_main_memory_end(&mut self) {
        if self.tracks_cache_status() {
            self.inlined_main_memory_end = MINIMUM_INLINED_MAIN_MEMORY_END;
            return;
        }
        let identity_mapped = self.ram_window == RAM_WINDOW_IDENTITY
            && !self
                .memory
                .holds_device_page_between(RAM_WINDOW_AREA_START, RAM_WINDOW_AREA_END);
        self.inlined_main_memory_end = if identity_mapped {
            RAM_WINDOW_AREA_END + 1
        } else {
            RAM_WINDOW_AREA_START
        };
    }

    /// Returns true when an access of `bytes` bytes at `address` lies wholly in the main memory
    /// below the end of the inlined path. An access that wraps at the top of the 4 GB address
    /// space lies outside it.
    #[inline(always)]
    const fn is_inlined_main_memory_access(&self, address: u32, bytes: u32) -> bool {
        address < self.inlined_main_memory_end - (bytes - 1)
    }

    /// Composes and snapshots the GA-1280A framebuffer synchronously.
    pub fn ga1280a_present_now(&mut self) {
        if let Some(ga) = self.ga1280a.as_mut() {
            ga.on_vsync_start();
        }
        self.render_ga1280a_frame();
    }

    fn render_ga1280a_frame(&mut self) {
        let Some(ga) = self.ga1280a.as_ref() else {
            return;
        };
        let snapshot = ga.render_snapshot();
        let inputs = Self::ga1280a_render_inputs(snapshot);
        let (width, height) =
            compose_ga1280a(self.software_renderer.framebuffer_mut(), &inputs, true);
        self.display_width = width;
        self.display_height = height;
    }

    fn ga1280a_render_inputs(snapshot: Ga1280aRenderSnapshot<'_>) -> Ga1280aRenderInputs<'_> {
        let mode = match snapshot.plane_mode {
            device::ga1280a::Ga1280aPlaneMode::Indexed8 => Ga1280aRenderMode::Indexed8,
            device::ga1280a::Ga1280aPlaneMode::DirectColor16 => Ga1280aRenderMode::DirectColor16,
            device::ga1280a::Ga1280aPlaneMode::FullColor24 => Ga1280aRenderMode::FullColor24,
        };
        Ga1280aRenderInputs {
            mode,
            width: snapshot.width,
            height: snapshot.height,
            pixel_map_width: snapshot.pixel_map_width,
            pixel_map_height: snapshot.pixel_map_height,
            stride_bytes: snapshot.stride_bytes,
            display_offset_pixels: snapshot.display_offset_pixels,
            palette: snapshot.palette,
            visible_mask: snapshot.visible_mask,
            vram: snapshot.vram,
            cursor: Ga1280aCursorRenderInputs {
                visible: snapshot.cursor.visible,
                x: snapshot.cursor.x,
                y: snapshot.cursor.y,
                colors: snapshot.cursor.colors,
                xor_pattern: snapshot.cursor.xor_pattern,
                and_pattern: snapshot.cursor.and_pattern,
            },
        }
    }

    /// Returns the installed I-O DATA GA-1280A state, if any.
    pub fn ga1280a_state(&self) -> Option<&device::ga1280a::Ga1280aState> {
        self.ga1280a.as_ref().map(|ga| &ga.state)
    }

    /// Installs the PC-9801-26K sound board (YM2203 OPN).
    ///
    /// When `alternate_timers` is `true`, the board uses `FmTimer2A`/`FmTimer2B`
    /// event kinds instead of `FmTimerA`/`FmTimerB` (for dual-board configurations
    /// where the 86 board uses the primary timer events). The board maps its
    /// sound BIOS ROM at CC000h and memory switch 4 declares it.
    pub fn install_soundboard_26k(&mut self, alternate_timers: bool) {
        self.soundboard_26k = Some(Soundboard26k::new(
            self.clocks.cpu_clock_hz,
            alternate_timers,
        ));
        self.resolve_dual_soundboard_irq_conflict();
        self.install_sound_bios_stub();
        self.declare_expansion_roms_in_memory_switch();
    }

    /// Installs the PC-9801-14 Music Generator board (TMS3631). The board maps
    /// its music BIOS ROM at CC000h.
    pub fn install_soundboard_14(&mut self) {
        self.soundboard_14 = Some(Soundboard14::new(self.clocks.cpu_clock_hz));
        self.install_sound_bios_stub();
    }

    /// Installs the PC-9801-86 sound board (YM2608 OPNA + PCM86).
    ///
    /// `rhythm_rom` is the optional 8 KB `ym2608.rom` ADPCM-A rhythm ROM.
    /// `adpcm_ram` enables the 256 KiB ADPCM-B sample RAM upgrade.
    /// When installed, the 86 board replaces the 26K for FM/SSG ports
    /// and adds extended register and PCM86 ports. The board maps its sound
    /// BIOS ROM at CC000h and memory switch 4 declares it.
    pub fn install_soundboard_86(&mut self, rhythm_rom: Option<&[u8]>, adpcm_ram: bool) {
        self.soundboard_86 = Some(Soundboard86::new(
            self.clocks.cpu_clock_hz,
            rhythm_rom,
            adpcm_ram,
            self.clocks.pit_clock_hz,
        ));
        self.resolve_dual_soundboard_irq_conflict();
        self.install_sound_bios_stub();
        self.declare_expansion_roms_in_memory_switch();
    }

    /// Installs a Creative Sound Blaster 16 (CT2720) sound board with its game port.
    ///
    /// The sound ports use the base + 0x2000 range. The game port uses base + 0x0400 to
    /// base + 0x0700. The board can coexist with the NEC 26K and 86 boards.
    pub fn install_sound_blaster_16(&mut self) {
        self.sound_blaster_16 = Some(SoundBlaster16::new(self.clocks.cpu_clock_hz));
        self.gameport = Some(GamePort::new(self.clocks.cpu_clock_hz));
    }

    /// Installs the System Sacom AMD-98 sound board (three AY-3-8910).
    ///
    /// The ID port of the board lies at F0h. A model with the system status port
    /// keeps that port for its status.
    pub fn install_soundboard_amd98(&mut self) {
        self.soundboard_amd98 = Some(SoundboardAmd98::new(self.clocks.cpu_clock_hz));
    }

    /// Installs a Roland MT-32 sound module for MPU-PC98II MIDI output.
    #[cfg(feature = "mt32")]
    pub fn install_mt32(
        &mut self,
        rom_directory: &std::path::Path,
    ) -> Result<(), device::mt32::MuntError> {
        self.mt32 = Some(device::mt32::Mt32::new(rom_directory)?);
        Ok(())
    }

    /// Installs a Roland SC-55 sound module for MPU-PC98II MIDI output.
    #[cfg(feature = "sc55")]
    pub fn install_sc55(
        &mut self,
        rom_directory: &std::path::Path,
    ) -> Result<(), device::sc55::Sc55Error> {
        self.sc55 = Some(device::sc55::Sc55::new(rom_directory)?);
        Ok(())
    }

    fn resolve_dual_soundboard_irq_conflict(&mut self) {
        let (Some(soundboard_26k), Some(soundboard_86)) =
            (&mut self.soundboard_26k, &self.soundboard_86)
        else {
            return;
        };

        // 86+26K dual-board setups must not share the same IRQ line.
        // NP21W resolves the default 12/12 collision by moving the 26K
        // board to IRQ10.
        if soundboard_26k.state.irq_line == soundboard_86.state.irq_line {
            soundboard_26k.state.irq_line = if soundboard_26k.state.irq_line == 12 {
                10
            } else {
                12
            };
        }
    }

    /// Returns the CPU cycle at which the next scheduled event fires, if any.
    pub fn next_event_cycle(&self) -> Option<u64> {
        self.scheduler.next_event_cycle()
    }

    /// Returns whether the PIC has a pending IRQ for the CPU.
    pub fn has_irq_pending(&self) -> bool {
        self.pic.has_pending_irq()
    }

    /// Returns PIT channel 0 debug info (ctrl, value, flag).
    pub fn pit_debug(&self) -> (u8, u16, u8) {
        let ch = &self.pit.state.channels[0];
        (ch.ctrl, ch.value, ch.flag)
    }

    /// Returns a reference to the beeper's saveable state (buzzer enable,
    /// pit reload, etc.).
    pub fn beeper_state(&self) -> &device::beeper::BeeperState {
        self.beeper.state()
    }

    /// Returns the beeper hardware architecture variant for this machine.
    pub fn beeper_kind(&self) -> common::BeeperKind {
        self.beeper.kind()
    }

    /// Returns the next scheduled event cycle (if any).
    pub fn next_event_debug(&self) -> Option<u64> {
        self.scheduler.next_event_cycle()
    }

    /// Returns a host-formatted overview of current HLE DOS memory usage.
    pub fn debug_memory_overview_lines(&mut self) -> Option<Vec<String>> {
        let access_page = self.access_page_index();
        let dos = self.dos.as_ref()?;
        let memory = dos_adapter::DosMemoryAccess::new(
            &mut self.memory,
            access_page,
            self.b_bank_ems,
            self.vram_ems_bank,
        );
        Some(dos.debug_memory_overview_lines(&memory))
    }

    fn update_plane_e_mapping(&mut self) {
        if self.pegc.is_256_color_active() {
            self.memory.set_e_plane_enabled(false);
        } else {
            self.memory.set_e_plane_enabled(
                self.graphics_extension_enabled && self.display_control.is_palette_analog_mode(),
            );
        }
    }

    fn mouse_timer_irq_enabled(&self) -> bool {
        self.mouse_ppi.timer_interrupt_enabled()
    }

    fn mouse_timer_period_cycles(&self) -> u64 {
        let hz = match self.mouse_timer_setting & 0x03 {
            0x00 => 120u64,
            0x01 => 60u64,
            0x02 => 30u64,
            _ => 15u64,
        };
        let cpu = u64::from(self.clocks.cpu_clock_hz);
        cpu.div_ceil(hz)
    }

    fn schedule_mouse_timer(&mut self) {
        let next = self
            .current_cycle
            .wrapping_add(self.mouse_timer_period_cycles().max(1));
        self.scheduler.schedule(Event98::MouseTimer, next);
    }

    /// Runs the mouse timer while INT# (port C bit 4) is 0 and stops it while
    /// INT# is 1. A running timer keeps its pending event. `was_enabled` is the
    /// INT# state before the change, and a change to 1 clears the IR13 request.
    /// Reference: `undoc98/io_mouse.txt`, INT# = 0 raises the interrupt
    /// periodically at the BFDBh rate.
    fn update_mouse_timer(&mut self, was_enabled: bool) {
        if self.mouse_timer_irq_enabled() {
            if !self.scheduler.is_scheduled(Event98::MouseTimer) {
                self.schedule_mouse_timer();
            }
        } else {
            self.scheduler.cancel(Event98::MouseTimer);
            if was_enabled {
                self.clear_pic_irq(MOUSE_TIMER_IRQ_LINE);
            }
        }
        self.update_next_event_cycle();
    }

    fn is_memory_switch_address(address: u32) -> bool {
        (0xA3FE2..=0xA3FFE).contains(&address) && (address - 0xA3FE2).is_multiple_of(4)
    }

    fn read_byte_with_access_page(&self, address: u32) -> u8 {
        if (RAM_WINDOW_AREA_START..=RAM_WINDOW_AREA_END).contains(&address)
            && self.ram_window != RAM_WINDOW_IDENTITY
        {
            let physical = ((self.ram_window & 0xFE) as u32) * 0x10000 + (address - 0x80000);
            if (0xE0000..=0xFFFFF).contains(&physical)
                && (self.memory.state.shadow_control & 0x04) != 0
            {
                return 0xFF;
            }
            return self.memory.read_ram_window_byte(physical);
        }
        if let Some(ga) = self.ga1280a.as_ref()
            && let Some(value) = ga.window_read_byte(address)
        {
            return value;
        }
        match address {
            CG_WINDOW_START..=CG_WINDOW_END if self.machine_model.has_cg_window() => {
                let window = self
                    .cgrom
                    .compute_window(self.display_control.is_font_8x16_mode());
                let line = ((address >> 1) & 0x0F) as usize;
                if address & 1 != 0 {
                    if let Some(index) = self
                        .cgrom
                        .user_character_line_index(line as u8)
                        .filter(|_| self.setup_memory_selected())
                    {
                        return self.sdip.read_setup_memory(index);
                    }
                    self.memory.font_read(window.high + line)
                } else {
                    self.memory.font_read(window.low + line)
                }
            }
            0xA8000..=0xAFFFF => {
                if self.pegc.is_256_color_active() {
                    if self.pegc.is_packed_pixel_mode() {
                        let vram = self.memory.state.pegc_vram.as_ref().unwrap().as_slice();
                        return self.pegc.packed_read_byte(0, address - 0xA8000, vram);
                    }
                    return 0;
                }
                self.memory.read_byte_with_access_page(
                    address,
                    self.access_page_index(),
                    self.b_bank_ems,
                    self.vram_ems_bank,
                )
            }
            0xB0000..=0xBFFFF => {
                if self.pegc.is_256_color_active() && address <= 0xB7FFF {
                    if self.pegc.is_packed_pixel_mode() {
                        let vram = self.memory.state.pegc_vram.as_ref().unwrap().as_slice();
                        return self.pegc.packed_read_byte(1, address - 0xB0000, vram);
                    }
                    return 0;
                }
                self.memory.read_byte_with_access_page(
                    address,
                    self.access_page_index(),
                    self.b_bank_ems,
                    self.vram_ems_bank,
                )
            }
            // 640KB FDD HLE ROM overlay (PC-9801-09-compatible expansion ROM area).
            0xD6000..=0xD6FFF => {
                if self.fdd640k_hle.rom_installed() && !self.memory.umb_region_enabled() {
                    self.fdd640k_hle.read_rom_byte((address - 0xD6000) as usize)
                } else {
                    self.memory.read_byte(address)
                }
            }
            // SASI HLE ROM overlay (expansion ROM area).
            0xD7000..=0xD7FFF => {
                if self.sasi.rom_installed() && !self.memory.umb_region_enabled() {
                    self.sasi.read_rom_byte((address - 0xD7000) as usize)
                } else {
                    self.memory.read_byte(address)
                }
            }
            // IDE HLE ROM overlay (expansion ROM area).
            0xD8000..=0xD9FFF => {
                if self.ide.rom_installed() && !self.memory.umb_region_enabled() {
                    self.ide.read_rom_byte((address - 0xD8000) as usize)
                } else {
                    self.memory.read_byte(address)
                }
            }
            0xE0000..=0xE7FFF => {
                if self.pegc.is_256_color_active() {
                    return self.pegc.mmio_read_byte(address - 0xE0000);
                }
                self.memory.read_byte_with_access_page(
                    address,
                    self.access_page_index(),
                    self.b_bank_ems,
                    self.vram_ems_bank,
                )
            }
            _ => {
                if self.machine_model.has_pegc() {
                    let is_pegc_range = (0xF00000..=0xF7FFFF).contains(&address)
                        || (0xFFF00000..=0xFFF7FFFF).contains(&address);
                    if is_pegc_range {
                        if self.pegc.is_upper_vram_enabled() {
                            return self.memory.state.pegc_vram.as_ref().unwrap().as_slice()
                                [(address & 0x7FFFF) as usize];
                        }
                        return 0xFF;
                    }
                }
                self.memory.read_byte(address)
            }
        }
    }

    fn write_byte_with_access_page(&mut self, address: u32, value: u8) {
        if Self::is_memory_switch_address(address)
            && !self.display_control.is_memory_switch_write_enabled()
        {
            return;
        }

        if (RAM_WINDOW_AREA_START..=RAM_WINDOW_AREA_END).contains(&address)
            && self.ram_window != RAM_WINDOW_IDENTITY
        {
            let physical = ((self.ram_window & 0xFE) as u32) * 0x10000 + (address - 0x80000);
            if (0xE0000..=0xFFFFF).contains(&physical)
                && (self.memory.state.shadow_control & 0x04) != 0
            {
                return;
            }
            self.memory.write_byte(physical, value);
            return;
        }

        if let Some(ga) = self.ga1280a.as_mut()
            && ga.window_write_byte(address, value)
        {
            return;
        }

        match address {
            CG_WINDOW_START..=CG_WINDOW_END if self.machine_model.has_cg_window() => {
                let window = self
                    .cgrom
                    .compute_window(self.display_control.is_font_8x16_mode());
                if (address & 1 != 0) && window.writable {
                    let line = ((address >> 1) & 0x0F) as usize;
                    if let Some(index) = self
                        .cgrom
                        .user_character_line_index(line as u8)
                        .filter(|_| self.setup_memory_selected())
                    {
                        self.sdip.write_setup_memory(index, value);
                        return;
                    }
                    self.memory.font_write(window.high + line, value);
                }
            }
            0xA8000..=0xAFFFF => {
                if self.pegc.is_256_color_active() {
                    if self.pegc.is_packed_pixel_mode() {
                        let vram = self.memory.state.pegc_vram.as_mut().unwrap().as_mut_slice();
                        self.pegc
                            .packed_write_byte(0, address - 0xA8000, value, vram);
                    }
                    return;
                }
                self.memory.write_byte_with_access_page(
                    address,
                    self.access_page_index(),
                    self.b_bank_ems,
                    self.vram_ems_bank,
                    value,
                );
            }
            0xB0000..=0xBFFFF => {
                if self.pegc.is_256_color_active() && address <= 0xB7FFF {
                    if self.pegc.is_packed_pixel_mode() {
                        let vram = self.memory.state.pegc_vram.as_mut().unwrap().as_mut_slice();
                        self.pegc
                            .packed_write_byte(1, address - 0xB0000, value, vram);
                    }
                    return;
                }
                self.memory.write_byte_with_access_page(
                    address,
                    self.access_page_index(),
                    self.b_bank_ems,
                    self.vram_ems_bank,
                    value,
                );
            }
            0xE0000..=0xE7FFF => {
                if self.pegc.is_256_color_active() {
                    self.pegc.mmio_write_byte(address - 0xE0000, value);
                    return;
                }
                self.memory.write_byte_with_access_page(
                    address,
                    self.access_page_index(),
                    self.b_bank_ems,
                    self.vram_ems_bank,
                    value,
                );
            }
            _ => {
                if self.machine_model.has_pegc() {
                    let is_pegc_range = (0xF00000..=0xF7FFFF).contains(&address)
                        || (0xFFF00000..=0xFFF7FFFF).contains(&address);
                    if is_pegc_range {
                        if self.pegc.is_upper_vram_enabled() {
                            self.memory.state.pegc_vram.as_mut().unwrap().as_mut_slice()
                                [(address & 0x7FFFF) as usize] = value;
                        }
                        return;
                    }
                }
                self.memory.write_byte(address, value);
            }
        }
    }

    /// Returns the composed RGBA framebuffer rendered at the last VSYNC.
    ///
    /// The returned slice covers the full backing buffer; only the top-left
    /// `display_dimensions()` region holds valid pixels for the latest frame.
    pub fn display_framebuffer(&self) -> &[u8] {
        self.software_renderer.framebuffer()
    }

    /// Returns the `(width, height)` of the valid region in
    /// [`display_framebuffer`](Self::display_framebuffer).
    pub fn display_dimensions(&self) -> (u32, u32) {
        (self.display_width, self.display_height)
    }

    fn trace_presentation(&mut self) {
        if !T::ENABLED {
            return;
        }
        self.presented_frames = self.presented_frames.saturating_add(1);
        self.tracer.trace(
            TraceContext::presentation_main(
                self.current_cycle,
                Some(u64::from(self.clocks.cpu_clock_hz)),
            ),
            TraceEvent::Presentation(TracePresentation {
                display: trace_id::display::MAIN,
                frame: self.presented_frames,
                width: self.display_width,
                height: self.display_height,
            }),
        );
    }

    /// Returns whether the GA-1280A board is currently driving the monitor.
    pub fn ga1280a_is_driving_monitor(&self) -> bool {
        self.ga1280a
            .as_ref()
            .is_some_and(|ga| ga.is_driving_monitor())
    }

    /// Composes the current display state into the renderer's internal
    /// framebuffer. Called at every VSYNC.
    pub fn render_display_frame(&mut self) {
        if self.memory.take_font_rom_dirty() {
            self.software_renderer
                .update_font_rom(self.memory.font_rom_data());
        }

        // Blink timing: derive a phase counter from the monotonic VSYNC blink_counter.
        //   threshold = cursor_blink_rate * 2, or 64 when rate == 0
        //   count increments every `threshold` VSYNCs
        //   cursor: count & 1 (50% duty), text: (count & 3) != 0 (75/25% duty)
        let blink_rate = u16::from(self.gdc_master.state.cursor_blink_rate);
        let blink_threshold = if blink_rate == 0 {
            64u16
        } else {
            blink_rate * 2
        };
        let blink_count = self.gdc_master.state.blink_counter / blink_threshold;
        let text_blink_visible = (blink_count & 3) != 0;

        let video_mode = self.display_control.state.video_mode;
        let is_16_color = self.display_control.is_16_color();
        let text_enabled = self.gdc_master.state.display_enabled;
        let graphics_enabled = self.gdc_slave.state.display_enabled;
        let global_enabled = self.display_control.is_display_enabled_global();
        let is_graphics_monochrome = self.display_control.is_graphics_monochrome();
        let is_palette_analog_mode = self.display_control.is_palette_analog_mode();
        let is_kac_dot_access_mode = self.display_control.is_kac_dot_access_mode();
        let interlace_on = self.gdc_slave.state.interlace_mode == 0x09;

        let mut palette_rgba = [0u32; 16];
        if is_palette_analog_mode {
            for (i, slot) in palette_rgba.iter_mut().enumerate() {
                let [g4, r4, b4] = self.palette.state.analog[i];
                let red = (r4 & 0x0F) * 17;
                let green = (g4 & 0x0F) * 17;
                let blue = (b4 & 0x0F) * 17;
                *slot = pack_rgba(red, green, blue);
            }
        } else {
            let (fixed, digital) = palette_rgba.split_at_mut(DIGITAL_GRAPHICS_PALETTE_BASE);
            for (i, slot) in fixed.iter_mut().enumerate() {
                *slot = pack_fixed_color(i as u8);
            }
            for (i, slot) in digital.iter_mut().enumerate() {
                *slot = pack_digital_graphics_color(&self.palette.state.digital, i);
            }
        }

        let gdc_text_pitch = u32::from(self.gdc_master.state.pitch);

        let mut gdc_scroll_start_line = [0u32; 4];
        for (i, slot) in gdc_scroll_start_line.iter_mut().enumerate() {
            let area = &self.gdc_master.state.scroll[i];
            *slot = area.start_address | (u32::from(area.line_count) << 16);
        }

        // In 2.5 MHz mode (mode2 bits 9-10 clear): pitch is in words, multiply by 2.
        // In 5 MHz mode (mode2 bits 9-10 set):     pitch is already in bytes.
        //
        // PEGC packed-pixel mode is special: the display engine bypasses the
        // µPD7220's planar/word interpretation and addresses VRAM as a flat
        // byte stream (1 byte per pixel). The pitch the renderer feeds to the
        // PEGC scanline iterator is then `slave.pitch` taken verbatim - the
        // 2.5 MHz word doubling does not apply.
        let gdc_5mhz = self.display_control.is_gdc_5mhz();
        let raw_pitch = self.gdc_slave.state.pitch;
        let graphics_pitch = if gdc_5mhz || self.pegc.is_256_color_active() {
            raw_pitch
        } else {
            raw_pitch * 2
        };
        let gdc_graphics_pitch = u32::from(graphics_pitch & 0xFE);

        let graphics_monochrome_mask = if is_graphics_monochrome {
            if is_palette_analog_mode {
                let mut mask: u32 = 0;
                for i in 0..16u32 {
                    if self.palette.state.analog[i as usize][0] & 0x08 != 0 {
                        mask |= 1 << i;
                    }
                }
                mask
            } else {
                digital_monochrome_mask(&self.palette.state.digital)
            }
        } else {
            0
        };

        let gdc_graphics_lines_per_row = u32::from(self.gdc_slave.state.lines_per_row);
        let gdc_graphics_zoom_display = u32::from(self.gdc_slave.state.zoom_display);

        // Graphics scroll partitions - double partition line counts for interlace ON mode.
        let mut gdc_graphics_scroll = [0u32; 4];
        for (i, slot) in gdc_graphics_scroll.iter_mut().enumerate() {
            let area = &self.gdc_slave.state.scroll[i];
            let line_count = if interlace_on {
                area.line_count.saturating_mul(2)
            } else {
                area.line_count
            };
            *slot = area.start_address | (u32::from(line_count) << 16);
        }

        let kanji_high_mask: u8 = if is_kac_dot_access_mode { 0x00 } else { 0xFF };

        let crtc_pl_bl =
            u32::from(self.crtc.state.regs[0]) | (u32::from(self.crtc.state.regs[1]) << 16);
        let crtc_cl_ssl =
            u32::from(self.crtc.state.regs[2]) | (u32::from(self.crtc.state.regs[3]) << 16);
        let crtc_sur_sdr =
            u32::from(self.crtc.state.regs[4]) | (u32::from(self.crtc.state.regs[5]) << 16);

        let cursor_blink_visible = if self.gdc_master.state.cursor_blink {
            true
        } else {
            (blink_count & 1) != 0
        };
        let cursor_enabled = self.gdc_master.state.cursor_display && cursor_blink_visible;
        let cursor_addr = self.gdc_master.state.ead;
        let cursor_top = u32::from(self.gdc_master.state.cursor_top & 0x1F);
        let cursor_bottom = u32::from(self.gdc_master.state.cursor_bottom & 0x1F);

        let gdc_graphics_al = u32::from(self.gdc_slave.state.al);

        let graphics = match self.pegc.is_256_color_active() {
            false => {
                let display_page_base = self.display_page_index() * GRAPHICS_PAGE_SIZE_BYTES;
                let e_page_base = self.display_page_index() * E_PLANE_PAGE_SIZE_BYTES;
                GraphicsInput::Gdc(GdcGraphicsInput {
                    b_plane: &self.memory.state.graphics_vram
                        [display_page_base..display_page_base + 0x8000],
                    r_plane: &self.memory.state.graphics_vram
                        [display_page_base + 0x8000..display_page_base + 0x10000],
                    g_plane: &self.memory.state.graphics_vram
                        [display_page_base + 0x10000..display_page_base + 0x18000],
                    e_plane: &self.memory.state.e_plane_vram
                        [e_page_base..e_page_base + E_PLANE_PAGE_SIZE_BYTES],
                    lines_per_row: gdc_graphics_lines_per_row,
                    zoom_display: gdc_graphics_zoom_display,
                    monochrome_mask: graphics_monochrome_mask,
                    is_16_color,
                })
            }
            true => {
                let is_packed = self.pegc.is_packed_pixel_mode();
                let is_one_screen =
                    self.pegc.state.screen_mode == device::pegc::PegcScreenMode::OneScreen;
                let display_page = self.display_page_index() as u32;

                let mut palette_rgba_256 = [0u32; 256];
                for (i, slot) in palette_rgba_256.iter_mut().enumerate() {
                    let [green, red, blue] = self.pegc.state.palette_256[i];
                    *slot = u32::from(red)
                        | (u32::from(green) << 8)
                        | (u32::from(blue) << 16)
                        | 0xFF00_0000;
                }

                let pegc_flags =
                    u32::from(is_packed) | (u32::from(is_one_screen) << 1) | (display_page << 2);

                let vram: &[u8] = self
                    .memory
                    .state
                    .pegc_vram
                    .as_ref()
                    .map(|v| v.as_ref().as_ref())
                    .unwrap_or(&[]);

                GraphicsInput::Pegc(Box::new(PegcRenderInputs {
                    palette_rgba_256,
                    pegc_flags,
                    vram,
                }))
            }
        };

        let inputs = RenderInputs {
            text_vram: &self.memory.state.text_vram,
            gdc_text_pitch,
            gdc_scroll_start_line,
            video_mode: u32::from(video_mode),
            line_doubling: self.line_doubling,
            crtc_pl_bl,
            crtc_cl_ssl,
            crtc_sur_sdr,
            kanji_high_mask,
            attr_semigraphics_mode: self.display_control.is_attr_semigraphics_enabled(),
            fontsel_8x16: self.display_control.is_font_8x16_mode(),
            blink_visible: text_blink_visible,
            cursor_visible: cursor_enabled,
            cursor_addr,
            cursor_top,
            cursor_bottom,
            gdc_graphics_pitch,
            gdc_graphics_scroll,
            gdc_graphics_display_mode_is_graphics: self.gdc_slave.state.display_mode
                == DISPLAY_MODE_GRAPHICS,
            gdc_graphics_al,
            crt_31khz_enabled: self.display_control.is_crt_31khz_enabled(),
            palette_rgba,
            global_enabled,
            text_enabled,
            graphics_enabled,
            graphics,
        };

        self.display_width = SoftwareRenderer::WIDTH as u32;
        self.display_height = SoftwareRenderer::native_height(&inputs);

        self.software_renderer.render(&inputs);
    }

    /// Generates the audio up to the current cycle, returning the number of
    /// samples written.
    ///
    /// Band limited sources write into the open block of the mixer. The other
    /// sources add to the read frames.
    pub fn generate_audio_samples(&mut self, volume: f32, output: &mut [f32]) -> usize {
        self.mixer
            .open_block(self.cycle_clock.time(self.current_cycle));
        self.beeper.write(&mut self.mixer);
        if let Some(ref mut sb14) = self.soundboard_14 {
            sb14.write(&mut self.mixer);
        }
        if let Some(ref mut amd98) = self.soundboard_amd98 {
            amd98.write(&mut self.mixer);
        }
        if let Some(ref mut sb86) = self.soundboard_86 {
            sb86.write(&mut self.mixer, 1.0);
        }
        if let Some(ref mut sb26k) = self.soundboard_26k {
            sb26k.write(&mut self.mixer, 1.0);
        }
        if let Some(ref mut sb16) = self.sound_blaster_16 {
            sb16.write(&mut self.mixer, 1.0);
        }
        self.ide.write_cd_audio(&mut self.mixer, 1.0);
        let count = self.mixer.read(volume, output);
        #[cfg(any(feature = "mt32", feature = "sc55"))]
        let output = &mut output[..count];

        self.process_soundboard_86_actions();
        self.process_soundboard_sb16_actions();

        #[cfg(feature = "mt32")]
        if let Some(ref mut mt32) = self.mt32 {
            mt32.exchange(volume, output, |buffer| self.mpu401.flush_midi_into(buffer));
        }

        #[cfg(feature = "sc55")]
        if let Some(ref mut sc55) = self.sc55 {
            sc55.exchange(volume, output, |buffer| self.mpu401.flush_midi_into(buffer));
        }

        count
    }

    /// Reads a single byte directly from the full address space without side effects.
    pub fn read_byte_direct(&self, physical_address: u32) -> u8 {
        self.read_byte_with_access_page(physical_address)
    }

    /// Writes a single byte directly through the memory decode without device
    /// side effects. Writes to read-only regions are dropped by the memory
    /// subsystem.
    pub fn write_byte_direct(&mut self, physical_address: u32, value: u8) {
        self.write_byte_with_access_page(physical_address, value);
    }

    /// Sets the master-GDC text cursor position to (row, col).
    ///
    /// Intended for test harnesses that need to position the text cursor
    /// without going through INT 18H AH=13h. Writes only the GDC execute
    /// address (ead) - callers that also need the HLE DOS IOSYS fields
    /// updated must do that separately.
    pub fn set_text_cursor_position(&mut self, row: u8, col: u8) {
        self.gdc_master.state.ead = u32::from(row) * 80 + u32::from(col);
    }

    /// Returns a reference to the raw text VRAM contents (16 KB).
    pub fn text_vram(&self) -> &[u8] {
        self.memory.state.text_vram.as_slice()
    }

    /// Returns a reference to the raw graphics VRAM (B/R/G planes, 2 pages).
    pub fn graphics_vram(&self) -> &[u8] {
        self.memory.state.graphics_vram.as_slice()
    }

    /// Returns a reference to the E-plane VRAM (2 pages).
    pub fn e_plane_vram(&self) -> &[u8] {
        self.memory.state.e_plane_vram.as_slice()
    }

    /// Returns `true` if gaiji were written since the last call, and clears the flag.
    pub fn take_font_rom_dirty(&mut self) -> bool {
        self.memory.take_font_rom_dirty()
    }

    /// Reports whether this complete installed bus configuration is supported.
    pub(crate) fn runtime_state_supported(&self) -> bool {
        true
    }

    /// Returns the exact immutable resource identities for this bus.
    pub(crate) fn save_state_resources(
        &self,
    ) -> Result<save_state::ResourceManifest, save_state::StateValidationError> {
        #[allow(unused_mut)]
        let mut bindings = self.memory.resource_manifest()?.bindings().to_vec();
        #[cfg(feature = "mt32")]
        if let Some(module) = &self.mt32 {
            bindings.extend_from_slice(module.resource_bindings());
        }
        #[cfg(feature = "sc55")]
        if let Some(module) = &self.sc55 {
            bindings.extend_from_slice(module.resource_bindings());
        }
        save_state::ResourceManifest::new(bindings)
    }

    /// Returns the complete mounted media identity set for this bus.
    pub(crate) fn save_state_media(
        &self,
    ) -> Result<save_state::MediaManifest, save_state::StateValidationError> {
        let mut bindings = Vec::new();
        bindings.extend_from_slice(self.floppy.media_manifest()?.bindings());
        bindings.extend_from_slice(self.sasi.media_manifest()?.bindings());
        bindings.extend_from_slice(self.ide.media_manifest()?.bindings());
        save_state::MediaManifest::new(bindings)
    }

    /// Captures the complete supported bus state at a machine safe point.
    pub(crate) fn capture_runtime_state(
        &mut self,
    ) -> Result<Pc9801BusState, save_state::SaveStateError> {
        if !self.runtime_state_supported() {
            return Err(save_state::SaveStateError::Unsupported);
        }
        Ok(Pc9801BusState {
            current_cycle: self.current_cycle,
            presented_frames: self.presented_frames,
            mixer: self.mixer.capture_state(),
            nmi_enabled: self.nmi_enabled,
            memory: self.memory.state.clone(),
            pic: self.pic.capture_state(),
            scheduler: self.scheduler.state.clone(),
            pit: self.pit.state.clone(),
            dma: self.dma.state.clone(),
            keyboard: self.keyboard.state.clone(),
            serial: self.serial.state.clone(),
            gdc_master: self.gdc_master.capture_state(),
            gdc_slave: self.gdc_slave.capture_state(),
            floppy: self.floppy.capture_state()?,
            three_mode_port: self.three_mode_port.as_ref().map(|port| port.state.clone()),
            floppy_drives: std::array::from_fn(|set| {
                std::array::from_fn(|drive| self.floppy_drives[set][drive].capture_state())
            }),
            fdc_interrupt_interfaces: self.fdc_interrupt_interfaces,
            fdc_sequencers: std::array::from_fn(|interface| {
                self.fdc_sequencers[interface].capture_state()
            }),
            fdd640k_hle: self.fdd640k_hle.capture_state(),
            fdd320_ppi: self.fdd320_ppi.state.clone(),
            system_ppi: self.system_ppi.state.clone(),
            printer: self.printer.capture_state(),
            display_control: self.display_control.state.clone(),
            cgrom: self.cgrom.state.clone(),
            crtc: self.crtc.state.clone(),
            grcg: self.grcg.state.clone(),
            egc: self.egc.state.clone(),
            pegc: self.pegc.state.clone(),
            palette: self.palette.state.clone(),
            soundboard_14: self.soundboard_14.as_ref().map(Soundboard14::capture_state),
            soundboard_26k: self
                .soundboard_26k
                .as_ref()
                .map(Soundboard26k::capture_state),
            soundboard_86: self.soundboard_86.as_ref().map(Soundboard86::save_state),
            sound_blaster_16: self
                .sound_blaster_16
                .as_ref()
                .map(SoundBlaster16::capture_state),
            gameport: self.gameport.as_ref().map(GamePort::capture_state),
            soundboard_amd98: self
                .soundboard_amd98
                .as_ref()
                .map(SoundboardAmd98::capture_state),
            ga1280a: self.ga1280a.as_ref().map(Ga1280a::capture_state),
            beeper: self.beeper.capture_state(),
            rtc: self.rtc.state.clone(),
            mpu401: self.mpu401.capture_state(),
            #[cfg(feature = "mt32")]
            mt32: self
                .mt32
                .as_mut()
                .map(device::mt32::Mt32::capture_state)
                .transpose()
                .map_err(|error| save_state::SaveStateError::WorkerFailure(error.to_string()))?,
            #[cfg(feature = "sc55")]
            sc55: self
                .sc55
                .as_mut()
                .map(device::sc55::Sc55::capture_state)
                .transpose()
                .map_err(|error| save_state::SaveStateError::WorkerFailure(error.to_string()))?,
            mouse_ppi: self.mouse_ppi.state.clone(),
            mouse_timer_setting: self.mouse_timer_setting,
            sasi: self.sasi.capture_state()?,
            ide: self.ide.capture_state()?,
            sdip: self.sdip.state.clone(),
            extended_sdip: self.extended_sdip.capture_state(),
            cache_status: self.cache_status.state.clone(),
            bios: self.bios.capture_state(),
            bios_interval_timer_active: self.bios_interval_timer_active,
            a20_enabled: self.a20_enabled,
            reset_pending: self.reset_pending,
            shutdown_requested: self.shutdown_requested,
            needs_full_reinit: self.needs_full_reinit,
            warm_reset_context: self.warm_reset_context.map(
                |(stack_segment, stack_pointer, code_segment, instruction_pointer)| {
                    [
                        stack_segment,
                        stack_pointer,
                        code_segment,
                        instruction_pointer,
                    ]
                },
            ),
            dma_access_ctrl: self.dma_access_ctrl,
            vram_ems_bank: self.vram_ems_bank,
            ram_window: self.ram_window,
            hole_15m_control: self.hole_15m_control,
            protected_memory_max: self.protected_memory_max,
            b_bank_ems: self.b_bank_ems,
            graphics_extension_enabled: self.graphics_extension_enabled,
            pending_wait_cycles: self.pending_wait_cycles,
            memory_cycle_wait_cycles: self.memory_cycle_wait_cycles,
            display_cycle_wait_cycles: self.display_cycle_wait_cycles,
            io_cycle_wait_cycles: self.io_cycle_wait_cycles,
            bus_cycle_defers_refresh: self.bus_cycle_defers_refresh,
            bus_cycle_waits_for_refresh: self.bus_cycle_waits_for_refresh,
            bus_cycle_io_recovery_clocks: self.bus_cycle_io_recovery_clocks,
            bus_cycle_waits_for_display_floor: self.bus_cycle_waits_for_display_floor,
            bus_cycle_display_start_clocks: self.bus_cycle_display_start_clocks,
            bus_cycle_display_floor_clocks: self.bus_cycle_display_floor_clocks,
            earlier_cycles_clocks: self.earlier_cycles_clocks,
            earlier_cycles_defer_refresh: self.earlier_cycles_defer_refresh,
            earlier_cycles_wait_for_refresh: self.earlier_cycles_wait_for_refresh,
            earlier_cycles_wait_for_display_floor: self.earlier_cycles_wait_for_display_floor,
            earlier_cycles_display_floor_end_clocks: self.earlier_cycles_display_floor_end_clocks,
            dram_refresh_request_cycle: self.dram_refresh_request_cycle,
            dram_refresh_busy_until: self.dram_refresh_busy_until,
            io_recovery_until: self.io_recovery_until,
            display_floor_until: self.display_floor_until,
            rtc_control_22: self.rtc_control_22,
            key_sense_0ec: self.key_sense_0ec,
            external_interrupt_43a: self.external_interrupt_43a,
            video_ff2_index: self.video_ff2_index,
            wab_index: self.wab_index,
            wab_data: self.wab_data,
            wab_relay: self.wab_relay,
            cpu_mode_534: self.cpu_mode_534,
            simm_address_register: self.simm_address_register,
            simm_data: self.simm_data,
            memory_bank_063c: self.memory_bank_063c,
            cache_control_063f: self.cache_control_063f,
            hle_cr0: self.hle_cr0,
            hle_cr3: self.hle_cr3,
            boot_device: self.boot_device as u8,
            dos: self.dos.clone(),
            ems_enabled: self.ems_enabled,
            xms_enabled: self.xms_enabled,
            xms_32_enabled: self.xms_32_enabled,
            xms_hmamin_kb: self.xms_hmamin_kb,
            dos_version: hle_dos_version_state_tag(self.dos_version),
        })
    }

    /// Restores a complete bus state while retaining host resources.
    pub(crate) fn restore_runtime_state(
        &mut self,
        state: Pc9801BusState,
    ) -> Result<(), save_state::SaveStateError> {
        if !self.runtime_state_supported() {
            return Err(save_state::SaveStateError::Unsupported);
        }
        #[cfg(feature = "mt32")]
        let mt32_configuration_differs = state.mt32.is_some() != self.mt32.is_some();
        #[cfg(not(feature = "mt32"))]
        let mt32_configuration_differs = false;
        #[cfg(feature = "sc55")]
        let sc55_configuration_differs = state.sc55.is_some() != self.sc55.is_some();
        #[cfg(not(feature = "sc55"))]
        let sc55_configuration_differs = false;
        if state.memory.extended_ram.len() != self.memory.state.extended_ram.len()
            || state.memory.address_mask != self.memory.state.address_mask
            || state.memory.pegc_vram.is_some() != self.memory.state.pegc_vram.is_some()
            || state.memory.shadow_ram.is_some() != self.memory.state.shadow_ram.is_some()
            || state.three_mode_port.is_some() != self.three_mode_port.is_some()
            || state.soundboard_14.is_some() != self.soundboard_14.is_some()
            || state.soundboard_26k.is_some() != self.soundboard_26k.is_some()
            || state.soundboard_86.is_some() != self.soundboard_86.is_some()
            || state.sound_blaster_16.is_some() != self.sound_blaster_16.is_some()
            || state.gameport.is_some() != self.gameport.is_some()
            || state.soundboard_amd98.is_some() != self.soundboard_amd98.is_some()
            || state.ga1280a.is_some() != self.ga1280a.is_some()
            || mt32_configuration_differs
            || sc55_configuration_differs
            || state.boot_device > BootDevice::Dos as u8
        {
            return Err(
                save_state::StateValidationError::new("PC-98 state configuration differs").into(),
            );
        }
        let drawing_complete_pending =
            state.scheduler.fire_cycles[Event98::GdcDrawingComplete as usize].is_some();
        if state.gdc_slave.queued_figure_count != 0 && !drawing_complete_pending {
            return Err(save_state::StateValidationError::new(
                "PC-98 state has a queued GDC figure without a figure that draws",
            )
            .into());
        }
        if state.gdc_master.frame_start_cycle > state.current_cycle {
            return Err(save_state::StateValidationError::new(
                "PC-98 state has a GDC frame start after the current cycle",
            )
            .into());
        }
        self.mixer.validate_state(&state.mixer)?;
        self.validate_bus_timing_state(&state)?;
        if let Some(port_state) = &state.three_mode_port {
            port_state.validate()?;
        }
        for (sequencer_state, fdc) in state
            .fdc_sequencers
            .iter()
            .zip([self.floppy.fdc_1mb(), self.floppy.fdc_640k()])
        {
            FdcSequencer::validate_state(sequencer_state, fdc)?;
        }
        for (drive, drive_state) in self
            .floppy_drives
            .iter()
            .flatten()
            .zip(state.floppy_drives.iter().flatten())
        {
            drive.validate_state(drive_state)?;
        }
        let Some(dos_version) = hle_dos_version_from_state(state.dos_version) else {
            return Err(save_state::StateValidationError::new(
                "PC-98 state has an unknown DOS version",
            )
            .into());
        };
        if let Some(dos) = &state.dos {
            dos.validate_state(
                &dos::DosPlatform::pc98(dos_version),
                state.ems_enabled,
                state.xms_enabled,
                state.xms_32_enabled,
                state.xms_hmamin_kb,
            )?;
        }

        let mut restored_gameport = self.gameport.clone();
        if let (Some(gameport), Some(saved)) = (&mut restored_gameport, state.gameport) {
            gameport.restore_state(saved)?;
        }

        let mut restored_dos = state.dos;
        if let Some(dos) = restored_dos.as_mut() {
            dos.prepare_restore(self.host_date_time_source.clone())?;
        }

        #[cfg(feature = "mt32")]
        let mut mt32_prepared = false;
        #[cfg(feature = "mt32")]
        if let (Some(module), Some(saved)) = (&mut self.mt32, state.mt32.clone()) {
            module
                .prepare_restore(saved)
                .map_err(|error| save_state::SaveStateError::WorkerFailure(error.to_string()))?;
            mt32_prepared = true;
        }
        #[cfg(feature = "sc55")]
        let mut sc55_prepared = false;
        #[cfg(feature = "sc55")]
        if let (Some(module), Some(saved)) = (&mut self.sc55, state.sc55.clone()) {
            if let Err(error) = module.prepare_restore(saved) {
                #[cfg(feature = "mt32")]
                if mt32_prepared && let Some(module) = &mut self.mt32 {
                    let _ = module.abort_restore();
                }
                return Err(save_state::SaveStateError::WorkerFailure(error.to_string()));
            }
            sc55_prepared = true;
        }

        let restore_result = (|| -> Result<(), save_state::SaveStateError> {
            self.floppy.restore_state(state.floppy)?;
            self.sasi.restore_state(state.sasi)?;
            self.ide.restore_state(state.ide)?;
            self.pic.restore_state(state.pic)?;
            self.gdc_master.restore_state(state.gdc_master)?;
            self.gdc_slave.restore_state(state.gdc_slave)?;
            self.printer.restore_state(state.printer)?;
            self.beeper.restore_state(state.beeper)?;
            self.mpu401.restore_state(state.mpu401)?;

            if let (Some(runtime), Some(saved)) = (&mut self.soundboard_14, state.soundboard_14) {
                runtime.restore_state(saved)?;
            }
            if let (Some(runtime), Some(saved)) = (&mut self.soundboard_26k, state.soundboard_26k) {
                runtime.restore_state(saved)?;
            }
            if let (Some(runtime), Some(saved)) = (&mut self.soundboard_86, state.soundboard_86) {
                runtime.restore_state(saved)?;
            }
            if let (Some(runtime), Some(saved)) =
                (&mut self.sound_blaster_16, state.sound_blaster_16)
            {
                runtime.restore_state(saved)?;
            }
            if let (Some(runtime), Some(saved)) =
                (&mut self.soundboard_amd98, state.soundboard_amd98)
            {
                runtime.restore_state(saved, state.current_cycle)?;
            }
            if let (Some(runtime), Some(saved)) = (&mut self.ga1280a, state.ga1280a) {
                runtime.restore_state(saved)?;
            }

            self.gameport = restored_gameport;
            self.current_cycle = state.current_cycle;
            self.presented_frames = state.presented_frames;
            self.mixer.restore_state(state.mixer)?;
            self.nmi_enabled = state.nmi_enabled;
            self.memory.restore_state(state.memory);
            self.scheduler.state = state.scheduler;
            self.pit.state = state.pit;
            self.dma.state = state.dma;
            self.keyboard.state = state.keyboard;
            self.serial.state = state.serial;
            for (drive, drive_state) in self
                .floppy_drives
                .iter_mut()
                .flatten()
                .zip(state.floppy_drives.into_iter().flatten())
            {
                drive.restore_state(drive_state);
            }
            self.fdc_interrupt_interfaces = state.fdc_interrupt_interfaces;
            for (sequencer, sequencer_state) in
                self.fdc_sequencers.iter_mut().zip(state.fdc_sequencers)
            {
                sequencer.restore_state(sequencer_state);
            }
            self.fdd640k_hle.restore_state(state.fdd640k_hle);
            self.fdd320_ppi.state = state.fdd320_ppi;
            self.system_ppi.state = state.system_ppi;
            self.display_control.state = state.display_control;
            self.cgrom.state = state.cgrom;
            self.crtc.state = state.crtc;
            self.grcg.state = state.grcg;
            self.egc.state = state.egc;
            self.pegc.state = state.pegc;
            self.palette.state = state.palette;
            self.rtc.state = state.rtc;
            self.mouse_ppi.state = state.mouse_ppi;
            self.mouse_timer_setting = state.mouse_timer_setting;
            if let (Some(port), Some(port_state)) =
                (self.three_mode_port.as_mut(), state.three_mode_port)
            {
                port.state = port_state;
            }
            self.sdip.state = state.sdip;
            self.extended_sdip.restore_state(state.extended_sdip);
            self.cache_status.state = state.cache_status;
            self.bios.restore_state(state.bios);
            self.bios_interval_timer_active = state.bios_interval_timer_active;
            self.a20_enabled = state.a20_enabled;
            self.reset_pending = state.reset_pending;
            self.shutdown_requested = state.shutdown_requested;
            self.needs_full_reinit = state.needs_full_reinit;
            self.warm_reset_context = state
                .warm_reset_context
                .map(|context| (context[0], context[1], context[2], context[3]));
            self.dma_access_ctrl = state.dma_access_ctrl;
            self.vram_ems_bank = state.vram_ems_bank;
            self.ram_window = state.ram_window;
            self.update_inlined_main_memory_end();
            self.hole_15m_control = state.hole_15m_control;
            self.protected_memory_max = state.protected_memory_max;
            self.b_bank_ems = state.b_bank_ems;
            self.graphics_extension_enabled = state.graphics_extension_enabled;
            self.pending_wait_cycles = state.pending_wait_cycles;
            self.memory_cycle_wait_cycles = state.memory_cycle_wait_cycles;
            self.display_cycle_wait_cycles = state.display_cycle_wait_cycles;
            self.io_cycle_wait_cycles = state.io_cycle_wait_cycles;
            self.bus_cycle_defers_refresh = state.bus_cycle_defers_refresh;
            self.bus_cycle_waits_for_refresh = state.bus_cycle_waits_for_refresh;
            self.bus_cycle_io_recovery_clocks = state.bus_cycle_io_recovery_clocks;
            self.bus_cycle_waits_for_display_floor = state.bus_cycle_waits_for_display_floor;
            self.bus_cycle_display_start_clocks = state.bus_cycle_display_start_clocks;
            self.bus_cycle_display_floor_clocks = state.bus_cycle_display_floor_clocks;
            self.earlier_cycles_clocks = state.earlier_cycles_clocks;
            self.earlier_cycles_defer_refresh = state.earlier_cycles_defer_refresh;
            self.earlier_cycles_wait_for_refresh = state.earlier_cycles_wait_for_refresh;
            self.earlier_cycles_wait_for_display_floor =
                state.earlier_cycles_wait_for_display_floor;
            self.earlier_cycles_display_floor_end_clocks =
                state.earlier_cycles_display_floor_end_clocks;
            self.dram_refresh_request_cycle = state.dram_refresh_request_cycle;
            self.dram_refresh_busy_until = state.dram_refresh_busy_until;
            self.io_recovery_until = state.io_recovery_until;
            self.display_floor_until = state.display_floor_until;
            self.rtc_control_22 = state.rtc_control_22;
            self.key_sense_0ec = state.key_sense_0ec;
            self.external_interrupt_43a = state.external_interrupt_43a;
            self.video_ff2_index = state.video_ff2_index;
            self.wab_index = state.wab_index;
            self.wab_data = state.wab_data;
            self.wab_relay = state.wab_relay;
            self.cpu_mode_534 = state.cpu_mode_534;
            self.simm_address_register = state.simm_address_register;
            self.simm_data = state.simm_data;
            self.memory_bank_063c = state.memory_bank_063c;
            self.cache_control_063f = state.cache_control_063f;
            self.hle_cr0 = state.hle_cr0;
            self.hle_cr3 = state.hle_cr3;
            self.boot_device = match state.boot_device {
                0 => BootDevice::Auto,
                1 => BootDevice::Fdd1,
                2 => BootDevice::Fdd2,
                3 => BootDevice::Hdd1,
                4 => BootDevice::Hdd2,
                5 => BootDevice::Dos,
                _ => unreachable!(),
            };
            self.ems_enabled = state.ems_enabled;
            self.xms_enabled = state.xms_enabled;
            self.xms_32_enabled = state.xms_32_enabled;
            self.xms_hmamin_kb = state.xms_hmamin_kb;
            self.dos_version = dos_version;
            self.dos = restored_dos;

            self.sync_floppy_arrival_event();
            self.sync_floppy_ready_event();
            self.pic.invalidate_irq_cache();
            self.memory.state.font_rom_dirty = true;
            self.mouse_ppi.set_cpu_clock(self.clocks.cpu_clock_hz);
            self.update_plane_e_mapping();
            self.update_device_pages();
            self.update_next_event_cycle();
            self.render_display_frame();
            self.render_ga1280a_frame();
            Ok(())
        })();

        // The MT-32 and SC-55 modules must abort their prepared restore before
        // the error propagates, so this cannot collapse to the `?` operator.
        #[allow(clippy::question_mark)]
        if let Err(error) = restore_result {
            #[cfg(feature = "mt32")]
            if mt32_prepared && let Some(module) = &mut self.mt32 {
                let _ = module.abort_restore();
            }
            #[cfg(feature = "sc55")]
            if sc55_prepared && let Some(module) = &mut self.sc55 {
                let _ = module.abort_restore();
            }
            return Err(error);
        }

        #[cfg(feature = "mt32")]
        if mt32_prepared
            && let Some(module) = &mut self.mt32
            && let Err(error) = module.commit_restore()
        {
            #[cfg(feature = "sc55")]
            if sc55_prepared && let Some(module) = &mut self.sc55 {
                let _ = module.abort_restore();
            }
            return Err(save_state::SaveStateError::WorkerFailure(error.to_string()));
        }
        #[cfg(feature = "sc55")]
        if sc55_prepared
            && let Some(module) = &mut self.sc55
            && let Err(error) = module.commit_restore()
        {
            return Err(save_state::SaveStateError::WorkerFailure(error.to_string()));
        }
        Ok(())
    }

    /// Returns the offset in extended RAM of an access of `bytes` bytes at the bus address
    /// `address` when extended RAM answers the whole access below the device windows at
    /// F00000h.
    #[inline(always)]
    fn extended_ram_offset_below_device_windows(&self, address: u32, bytes: u32) -> Option<usize> {
        if !(EXTENDED_RAM_START..=UPPER_DEVICE_WINDOWS_START - bytes).contains(&address) {
            return None;
        }
        let offset = (address - EXTENDED_RAM_START) as usize;
        (offset + bytes as usize <= self.memory.extended_ram.len()).then_some(offset)
    }

    #[inline(always)]
    fn a20_mask(&self, address: u32) -> u32 {
        if self.a20_enabled {
            address
        } else {
            address & !0x0010_0000
        }
    }

    pub(crate) fn inspection_state(
        &self,
        cpu: crate::Pc98InspectionCpuState,
    ) -> crate::Pc98InspectionState {
        crate::Pc98InspectionState {
            cpu,
            machine_model: self.machine_model,
            memory: self.memory.state.clone(),
            clocks: self.clocks,
            pic: self.pic.state.clone(),
            scheduler: self.scheduler.state.clone(),
            pit: self.pit.state.clone(),
            gdc_master: self.gdc_master.state.clone(),
            gdc_slave: self.gdc_slave.state.clone(),
            current_cycle: self.current_cycle,
            next_event_cycle: self.next_event_cycle,
            nmi_enabled: self.nmi_enabled,
            keyboard: self.keyboard.state.clone(),
            serial: self.serial.state.clone(),
            a20_enabled: self.a20_enabled,
            fdc_1mb: self.floppy.fdc_1mb().state.clone(),
            fdc_640k: self.floppy.fdc_640k().state.clone(),
            fdc_media: self.floppy.fdc_media(),
            fdd320_ppi: self.fdd320_ppi.state.clone(),
            vram_ems_bank: self.vram_ems_bank,
            ram_window: self.ram_window,
            system_ppi: self.system_ppi.state.clone(),
            printer: self.printer.state.clone(),
            cgrom: self.cgrom.state.clone(),
            grcg: self.grcg.state.clone(),
            egc: self.egc.state.clone(),
            display_control: self.display_control.state.clone(),
            crtc: self.crtc.state.clone(),
            palette: self.palette.state.clone(),
            soundboard_14: self.soundboard_14.as_ref().map(|sb| sb.save_state()),
            soundboard_26k: self.soundboard_26k.as_ref().map(|sb| sb.save_state()),
            soundboard_86: self
                .soundboard_86
                .as_ref()
                .map(|sb| sb.capture_board_state()),
            sound_blaster_16: self.sound_blaster_16.as_ref().map(|sb| sb.save_state()),
            soundboard_amd98: self.soundboard_amd98.as_ref().map(|sb| sb.save_state()),
            ga1280a: self.ga1280a.as_ref().map(|ga| ga.state.clone()),
            beeper: self.beeper.capture_state(),
            mouse_ppi: self.mouse_ppi.state.clone(),
            mouse_timer_setting: self.mouse_timer_setting,
            hole_15m_control: self.hole_15m_control,
            protected_memory_max: self.protected_memory_max,
            b_bank_ems: self.b_bank_ems,
            bios_interval_timer_active: self.bios_interval_timer_active,
        }
    }

    fn process_soundboard_86_actions(&mut self) {
        if let Some(ref mut sb86) = self.soundboard_86 {
            let pcm86_pending =
                self.scheduler.state.fire_cycles[Event98::Pcm86Irq as usize].is_some();
            for action in sb86.drain_actions(pcm86_pending) {
                match *action {
                    Soundboard86Action::ScheduleTimer { kind, fire_cycle } => {
                        self.scheduler.schedule(kind.into(), fire_cycle);
                    }
                    Soundboard86Action::CancelTimer { kind } => {
                        self.scheduler.cancel(kind.into());
                    }
                    Soundboard86Action::AssertIrq { irq } => {
                        update_pic_irq(
                            &mut self.pic,
                            &mut self.tracer,
                            self.current_cycle,
                            self.clocks.cpu_clock_hz,
                            irq,
                            true,
                        );
                    }
                    Soundboard86Action::DeassertIrq { irq } => {
                        update_pic_irq(
                            &mut self.pic,
                            &mut self.tracer,
                            self.current_cycle,
                            self.clocks.cpu_clock_hz,
                            irq,
                            false,
                        );
                    }
                }
            }
        }
        self.update_next_event_cycle();
    }

    fn process_soundboard_14_actions(&mut self) {
        if let Some(ref mut sb14) = self.soundboard_14 {
            for action in sb14.drain_actions() {
                match *action {
                    Soundboard14Action::ScheduleTimer { kind, fire_cycle } => {
                        self.scheduler.schedule(kind.into(), fire_cycle);
                    }
                    Soundboard14Action::CancelTimer { kind } => {
                        self.scheduler.cancel(kind.into());
                    }
                    Soundboard14Action::AssertIrq { irq } => {
                        update_pic_irq(
                            &mut self.pic,
                            &mut self.tracer,
                            self.current_cycle,
                            self.clocks.cpu_clock_hz,
                            irq,
                            true,
                        );
                    }
                }
            }
        }
        self.update_next_event_cycle();
    }

    fn process_soundboard_amd98_actions(&mut self) {
        if let Some(ref mut amd98) = self.soundboard_amd98 {
            for action in amd98.drain_actions() {
                match *action {
                    SoundboardAmd98Action::ScheduleTimer { kind, fire_cycle } => {
                        self.scheduler.schedule(kind.into(), fire_cycle);
                    }
                    SoundboardAmd98Action::CancelTimer { kind } => {
                        self.scheduler.cancel(kind.into());
                    }
                    SoundboardAmd98Action::AssertIrq { irq } => {
                        update_pic_irq(
                            &mut self.pic,
                            &mut self.tracer,
                            self.current_cycle,
                            self.clocks.cpu_clock_hz,
                            irq,
                            true,
                        );
                    }
                    SoundboardAmd98Action::DeassertIrq { irq } => {
                        update_pic_irq(
                            &mut self.pic,
                            &mut self.tracer,
                            self.current_cycle,
                            self.clocks.cpu_clock_hz,
                            irq,
                            false,
                        );
                    }
                }
            }
        }
        self.update_next_event_cycle();
    }

    fn process_soundboard_actions(&mut self) {
        if let Some(ref mut sb26k) = self.soundboard_26k {
            for action in sb26k.drain_actions() {
                match *action {
                    Soundboard26kAction::ScheduleTimer { kind, fire_cycle } => {
                        self.scheduler.schedule(kind.into(), fire_cycle);
                    }
                    Soundboard26kAction::CancelTimer { kind } => {
                        self.scheduler.cancel(kind.into());
                    }
                    Soundboard26kAction::AssertIrq { irq } => {
                        update_pic_irq(
                            &mut self.pic,
                            &mut self.tracer,
                            self.current_cycle,
                            self.clocks.cpu_clock_hz,
                            irq,
                            true,
                        );
                    }
                    Soundboard26kAction::DeassertIrq { irq } => {
                        update_pic_irq(
                            &mut self.pic,
                            &mut self.tracer,
                            self.current_cycle,
                            self.clocks.cpu_clock_hz,
                            irq,
                            false,
                        );
                    }
                }
            }
        }
        self.update_next_event_cycle();
    }

    fn process_soundboard_sb16_actions(&mut self) {
        if let Some(ref mut sb16) = self.sound_blaster_16 {
            let next_dma_cycle = sb16.next_dma_cycle();
            for action in sb16.drain_actions() {
                match *action {
                    SoundboardSb16Action::ScheduleTimer { kind, fire_cycle } => {
                        self.scheduler.schedule(kind.into(), fire_cycle);
                    }
                    SoundboardSb16Action::CancelTimer { kind } => {
                        self.scheduler.cancel(kind.into());
                    }
                    SoundboardSb16Action::AssertIrq { irq } => {
                        update_pic_irq(
                            &mut self.pic,
                            &mut self.tracer,
                            self.current_cycle,
                            self.clocks.cpu_clock_hz,
                            irq,
                            true,
                        );
                    }
                    SoundboardSb16Action::DeassertIrq { irq } => {
                        update_pic_irq(
                            &mut self.pic,
                            &mut self.tracer,
                            self.current_cycle,
                            self.clocks.cpu_clock_hz,
                            irq,
                            false,
                        );
                    }
                    SoundboardSb16Action::StartDma { channel: _ } => {
                        if let Some(cycle) = next_dma_cycle {
                            self.scheduler.schedule(Event98::Sb16DspDma, cycle);
                        }
                    }
                    SoundboardSb16Action::StopDma => {
                        self.scheduler.cancel(Event98::Sb16DspDma);
                    }
                }
            }
        }
        self.update_next_event_cycle();
    }

    fn handle_mpu_timer(&mut self) {
        let reschedule = self.mpu401.tick();
        if self.mpu401.take_irq() {
            self.raise_pic_irq(MPU_IRQ_LINE);
        }
        if reschedule {
            let step_cycles = self.mpu401.step_clock_cycles(self.clocks.cpu_clock_hz);
            self.scheduler
                .schedule(Event98::MpuTimer, self.current_cycle + step_cycles);
        }
    }

    fn sync_mpu_irq_and_timer(&mut self) {
        if self.mpu401.take_irq() {
            self.raise_pic_irq(MPU_IRQ_LINE);
        } else if !self.mpu401.interrupt_request() {
            self.clear_pic_irq(MPU_IRQ_LINE);
        }
        if self.mpu401.timer_active()
            && self.scheduler.state.fire_cycles[Event98::MpuTimer as usize].is_none()
        {
            let step_cycles = self.mpu401.step_clock_cycles(self.clocks.cpu_clock_hz);
            self.scheduler
                .schedule(Event98::MpuTimer, self.current_cycle + step_cycles);
        }
        if !self.mpu401.timer_active() {
            self.scheduler.cancel(Event98::MpuTimer);
        }
    }

    /// Transfers all due sample frames of the SB16 DSP and schedules the next transfer.
    fn handle_sb16_dma_transfer(&mut self) {
        let address_mask = if self.dma_access_ctrl & 0x04 != 0 {
            0xF_FFFF
        } else {
            u32::MAX
        };
        while let Some(request) = self
            .sound_blaster_16
            .as_ref()
            .and_then(|sb16| sb16.dma_request(self.current_cycle))
        {
            let mut data: StackVec<u8, 4> = StackVec::new();
            while data.len() < request.byte_count && self.dma.channel_unmasked(request.channel) {
                let (step, step_bytes) = if request.counts_words {
                    (self.dma.transfer_word_step(request.channel), 2)
                } else {
                    (self.dma.transfer_step(request.channel), 1)
                };
                for address in step.address..step.address + step_bytes {
                    let address = address & address_mask;
                    if let Some(recorded_data) = request.recorded_data {
                        let byte = recorded_data[data.len()];
                        self.write_byte_with_access_page(address, byte);
                        data.push(byte);
                    } else {
                        data.push(self.read_byte_with_access_page(address));
                    }
                }
            }
            if let Some(ref mut sb16) = self.sound_blaster_16 {
                sb16.complete_dma_request(&data, self.current_cycle);
            }
        }
        if let Some(cycle) = self
            .sound_blaster_16
            .as_ref()
            .and_then(SoundBlaster16::next_dma_cycle)
        {
            self.scheduler.schedule(Event98::Sb16DspDma, cycle);
        }
        self.process_soundboard_sb16_actions();
    }

    fn update_next_event_cycle(&mut self) {
        self.next_event_cycle = self.scheduler.next_event_cycle().unwrap_or(u64::MAX);
    }

    #[inline(never)]
    fn process_events(&mut self) {
        let events = self.scheduler.pop_due_events(self.current_cycle);

        for event in &events {
            if T::ENABLED {
                self.tracer.trace(
                    TraceContext::scheduler_main(
                        self.current_cycle,
                        Some(u64::from(self.clocks.cpu_clock_hz)),
                    ),
                    TraceEvent::Scheduled {
                        event: event.kind.trace_name(),
                        fire_tick: event.fire_cycle,
                    },
                );
            }
            match event.kind {
                Event98::PitTimer0 => {
                    let raise_irq = self.pit.advance_timer0(self.current_cycle);
                    let cpu_cycles = self
                        .pit
                        .timer0_period_cycles(self.clocks.cpu_clock_hz, self.clocks.pit_clock_hz);
                    self.scheduler
                        .schedule(Event98::PitTimer0, self.current_cycle + cpu_cycles);
                    if raise_irq {
                        let interrupt_cycle =
                            event.fire_cycle + self.timer_interrupt_delay_clocks();
                        if interrupt_cycle <= self.current_cycle {
                            self.raise_pic_irq(0);
                        } else {
                            self.scheduler
                                .schedule(Event98::PitTimer0Interrupt, interrupt_cycle);
                        }
                    }
                }
                Event98::PitTimer0Interrupt => self.raise_pic_irq(0),
                Event98::GdcVsync => {
                    // GA-1280A and GDC/PEGC share one framebuffer; only the
                    // side that drives the monitor may compose into it.
                    if !self.ga1280a_is_driving_monitor() {
                        self.render_display_frame();
                        self.trace_presentation();
                    }
                    self.gdc_master.on_vsync_event();
                    let interrupt_cycle = event.fire_cycle + self.vsync_interrupt_delay_clocks();
                    self.scheduler
                        .schedule(Event98::GdcVsyncInterrupt, interrupt_cycle);
                }
                Event98::GdcVsyncInterrupt => {
                    if self.display_control.state.vsync_irq_enabled {
                        self.display_control.state.vsync_irq_enabled = false;
                        self.raise_pic_irq(2);
                    }
                }
                Event98::GdcDisplayStart => self.start_gdc_frame(event.fire_cycle),
                Event98::FdcExecution => {
                    self.handle_fdc_execution();
                }
                Event98::FdcInterrupt => {
                    self.handle_fdc_interrupt();
                }
                Event98::GdcDrawingStart => {
                    self.gdc_slave.on_drawing_start();
                }
                Event98::GdcDrawingComplete => self.complete_slave_drawing(),
                Event98::GdcMasterDrawingComplete => {
                    self.gdc_master.on_drawing_complete();
                }
                Event98::KeyboardReceive => {
                    if self.keyboard.receive_scancode() {
                        self.raise_pic_irq(1);
                    }
                }
                Event98::MouseTimer => {
                    if self.mouse_timer_irq_enabled() {
                        self.raise_pic_irq(MOUSE_TIMER_IRQ_LINE);
                        self.schedule_mouse_timer();
                    }
                }
                Event98::FmTimerA => {
                    if let Some(ref mut sb86) = self.soundboard_86 {
                        sb86.timer_expired(0, self.current_cycle);
                        self.process_soundboard_86_actions();
                    } else if let Some(ref mut sb26k) = self.soundboard_26k {
                        sb26k.timer_expired(0, self.current_cycle);
                        self.process_soundboard_actions();
                    }
                }
                Event98::FmTimerB => {
                    if let Some(ref mut sb86) = self.soundboard_86 {
                        sb86.timer_expired(1, self.current_cycle);
                        self.process_soundboard_86_actions();
                    } else if let Some(ref mut sb26k) = self.soundboard_26k {
                        sb26k.timer_expired(1, self.current_cycle);
                        self.process_soundboard_actions();
                    }
                }
                Event98::FmTimer2A => {
                    if let Some(ref mut sb26k) = self.soundboard_26k {
                        sb26k.timer_expired(0, self.current_cycle);
                        self.process_soundboard_actions();
                    }
                }
                Event98::FmTimer2B => {
                    if let Some(ref mut sb26k) = self.soundboard_26k {
                        sb26k.timer_expired(1, self.current_cycle);
                        self.process_soundboard_actions();
                    }
                }
                Event98::SasiExecution => {
                    self.handle_sasi_execution();
                }
                Event98::SasiInterrupt => {
                    self.handle_sasi_interrupt();
                }
                Event98::IdeExecution => {
                    self.handle_ide_execution();
                }
                Event98::IdeInterrupt => {
                    self.handle_ide_interrupt();
                }
                Event98::Pcm86Irq => {
                    if let Some(ref mut sb86) = self.soundboard_86 {
                        sb86.pcm86_timer_expired(self.current_cycle);
                        self.process_soundboard_86_actions();
                    }
                }
                Event98::Sb16OplTimerA => {
                    if let Some(ref mut sb16) = self.sound_blaster_16 {
                        sb16.timer_expired(0, self.current_cycle);
                        self.process_soundboard_sb16_actions();
                    }
                }
                Event98::Sb16OplTimerB => {
                    if let Some(ref mut sb16) = self.sound_blaster_16 {
                        sb16.timer_expired(1, self.current_cycle);
                        self.process_soundboard_sb16_actions();
                    }
                }
                Event98::Sb16DspDma => {
                    self.handle_sb16_dma_transfer();
                }
                Event98::MpuTimer => {
                    self.handle_mpu_timer();
                }
                Event98::MusicGen14Timer => {
                    if let Some(ref mut sb14) = self.soundboard_14 {
                        sb14.timer_expired(self.current_cycle);
                        self.process_soundboard_14_actions();
                    }
                }
                Event98::Amd98Timer => {
                    if let Some(ref mut amd98) = self.soundboard_amd98 {
                        amd98.timer_expired(self.current_cycle);
                        self.process_soundboard_amd98_actions();
                    }
                }
                Event98::GaVsync => {
                    if let Some(ga) = self.ga1280a.as_mut() {
                        ga.on_vsync_start();
                        let blanking = ga.blanking_period_cycles(self.clocks.cpu_clock_hz);
                        self.scheduler
                            .schedule(Event98::GaDisplayStart, self.current_cycle + blanking);
                    }
                    // GA-1280A and GDC/PEGC share one framebuffer; only the
                    // side that drives the monitor may compose into it.
                    if self.ga1280a_is_driving_monitor() {
                        self.render_ga1280a_frame();
                        self.trace_presentation();
                    }
                }
                Event98::GaDisplayStart => {
                    if let Some(ga) = self.ga1280a.as_mut() {
                        ga.on_display_start();
                        let display = ga.display_period_cycles(self.clocks.cpu_clock_hz);
                        self.scheduler
                            .schedule(Event98::GaVsync, self.current_cycle + display);
                    }
                }
                Event98::FloppyArrival => self.on_floppy_arrival(),
                Event98::FloppyReady => self.on_floppy_ready(),
            }
        }
        self.update_next_event_cycle();
    }

    fn gdc_address_to_plane_and_byte_offset(address: u32) -> (usize, usize) {
        let plane = (((address >> 14) & 0x03).wrapping_add(3) % 4) as usize;
        let byte_offset = (address as usize & 0x3FFF) * 2;
        (plane, byte_offset)
    }

    fn read_gdc_vram_word_from_access_page(&self, address: u32) -> u16 {
        let (plane, byte_offset) = Self::gdc_address_to_plane_and_byte_offset(address);
        if plane == 3 && !self.graphics_extension_enabled {
            return 0;
        }
        let page = self.access_page_index();
        let low = self.graphics_plane_read_byte_from_page(page, plane, byte_offset);
        let high = self.graphics_plane_read_byte_from_page(page, plane, byte_offset + 1);
        u16::from(low) | (u16::from(high) << 8)
    }
}

impl<T: TraceSink> Pc9801Bus<T> {
    /// Reads one byte for the CPU. Main memory below 512 KB and extended RAM below the device
    /// windows take an inlined path.
    #[inline(always)]
    fn read_byte_for_cpu<const FETCH: bool>(&mut self, address: u32) -> u8 {
        let trace_kind = if FETCH {
            TraceAccessKind::Fetch
        } else {
            TraceAccessKind::Read
        };
        if self.is_inlined_main_memory_access(address, 1) {
            self.latch_main_memory_cycle::<BUS_READ>();
            let value = self.memory.state.ram[address as usize];
            trace_access!(T, self, MAIN_MEMORY, (trace_kind), address, Byte, value);
            return value;
        }
        let masked_address = self.a20_mask(address);
        if let Some(offset) = self.extended_ram_offset_below_device_windows(masked_address, 1) {
            self.latch_main_memory_cycle::<BUS_READ>();
            let value = self.memory.extended_ram[offset];
            trace_access!(
                T,
                self,
                MAIN_MEMORY,
                (trace_kind),
                masked_address,
                Byte,
                value
            );
            return value;
        }
        self.read_byte_for_cpu_from_bus::<FETCH>(address)
    }

    /// Reads one byte for the CPU outside the inlined ranges of main memory below 512 KB and of
    /// extended RAM below the device windows.
    #[inline(never)]
    fn read_byte_for_cpu_from_bus<const FETCH: bool>(&mut self, address: u32) -> u8 {
        let trace_kind = if FETCH {
            TraceAccessKind::Fetch
        } else {
            TraceAccessKind::Read
        };
        let address = self.a20_mask(address);
        self.latch_main_memory_wait::<BUS_READ>(address);
        self.record_cache_status_read(address, 1);
        if let Some(ga) = self.ga1280a.as_mut()
            && let Some(value) = ga.flat_aperture_read_byte(address)
        {
            trace_access!(T, self, MAIN_MEMORY, (trace_kind), address, Byte, value);
            return value;
        }
        if address >= 0x100000 {
            let offset = (address - 0x100000) as usize;
            if offset < self.memory.extended_ram.len() {
                let value = self.memory.extended_ram[offset];
                trace_access!(T, self, MAIN_MEMORY, (trace_kind), address, Byte, value);
                return value;
            }
        }
        let pegc_active = self.pegc.is_256_color_active();
        let ems_b_bank = self.b_bank_ems
            && self.vram_ems_bank & 0x02 != 0
            && (0xB0000..=0xBFFFF).contains(&address);
        let in_grcg_range = !ems_b_bank && !pegc_active && self.is_vram_area(address);
        if self.grcg.is_active() && in_grcg_range {
            if self.is_egc_effective() {
                let value = self.egc_read_byte(address);
                trace_access!(T, self, MAIN_MEMORY, (trace_kind), address, Byte, value);
                return value;
            }
            let value = self.grcg_read_byte(address);
            trace_access!(T, self, MAIN_MEMORY, (trace_kind), address, Byte, value);
            return value;
        }
        if let Some(ga) = self.ga1280a.as_mut()
            && let Some(value) = ga.mapped_register_read_byte(address)
        {
            trace_access!(T, self, MAIN_MEMORY, (trace_kind), address, Byte, value);
            return value;
        }
        if !ems_b_bank && self.is_vram_area(address) {
            self.add_display_memory_wait::<BUS_READ, DISPLAY_VRAM>();
        } else if (0xA0000..=0xA3FFF).contains(&address) {
            self.add_display_memory_wait::<BUS_READ, DISPLAY_TEXT_RAM>();
        } else if (CG_WINDOW_START..=CG_TIMING_END).contains(&address) {
            self.add_display_memory_wait::<BUS_READ, DISPLAY_CG_WINDOW>();
        }
        let value = self.read_byte_with_access_page(address);
        trace_access!(T, self, MAIN_MEMORY, (trace_kind), address, Byte, value);
        value
    }

    /// Writes one byte for the CPU outside the inlined ranges of main memory below 512 KB and of
    /// extended RAM below the device windows.
    #[inline(never)]
    fn write_byte_to_bus(&mut self, address: u32, value: u8) {
        let address = self.a20_mask(address);
        self.latch_main_memory_wait::<BUS_WRITE>(address);
        if let Some(ga) = self.ga1280a.as_mut()
            && ga.flat_aperture_write_byte(address, value)
        {
            trace_access!(T, self, MAIN_MEMORY, Write, address, Byte, value);
            return;
        }
        if address >= 0x100000 {
            let offset = (address - 0x100000) as usize;
            if offset < self.memory.extended_ram.len() {
                self.memory.extended_ram[offset] = value;
                trace_access!(T, self, MAIN_MEMORY, Write, address, Byte, value);
                return;
            }
        }
        let pegc_active = self.pegc.is_256_color_active();
        let ems_b_bank = self.b_bank_ems
            && self.vram_ems_bank & 0x02 != 0
            && (0xB0000..=0xBFFFF).contains(&address);
        let in_grcg_range = !ems_b_bank && !pegc_active && self.is_vram_area(address);
        if self.grcg.is_active() && in_grcg_range {
            if self.is_egc_effective() {
                self.egc_write_byte(address, value);
                trace_access!(T, self, MAIN_MEMORY, Write, address, Byte, value);
                return;
            }
            self.grcg_write_byte(address, value);
            trace_access!(T, self, MAIN_MEMORY, Write, address, Byte, value);
            return;
        }
        if let Some(ga) = self.ga1280a.as_mut()
            && ga.mapped_register_write_byte(address, value)
        {
            self.update_device_pages();
            trace_access!(T, self, MAIN_MEMORY, Write, address, Byte, value);
            return;
        }
        if !ems_b_bank && self.is_vram_area(address) {
            self.add_display_memory_wait::<BUS_WRITE, DISPLAY_VRAM>();
        } else if (0xA0000..=0xA3FFF).contains(&address) {
            self.add_display_memory_wait::<BUS_WRITE, DISPLAY_TEXT_RAM>();
        } else if (CG_WINDOW_START..=CG_TIMING_END).contains(&address) {
            self.add_display_memory_wait::<BUS_WRITE, DISPLAY_CG_WINDOW>();
        }
        self.write_byte_with_access_page(address, value);
        trace_access!(T, self, MAIN_MEMORY, Write, address, Byte, value);
    }

    /// Writes one word for the CPU outside the inlined ranges of main memory below 512 KB and of
    /// extended RAM below the device windows.
    #[inline(never)]
    fn write_word_to_bus(&mut self, address: u32, value: u16) {
        let address = self.a20_mask(address);
        self.latch_main_memory_wait::<BUS_WRITE>(address);
        if let Some(ga) = self.ga1280a.as_mut()
            && ga.flat_aperture_write_word(address, value)
        {
            trace_access!(T, self, MAIN_MEMORY, Write, address, Word, value);
            return;
        }
        if self.machine_model.has_pegc()
            && ((0xF00000..=0xF7FFFE).contains(&address)
                || (0xFFF00000..=0xFFF7FFFE).contains(&address))
        {
            if self.pegc.is_upper_vram_enabled() {
                let vram = self.memory.state.pegc_vram.as_mut().unwrap();
                let offset = (address & 0x7FFFF) as usize;
                vram[offset] = value as u8;
                vram[offset + 1] = (value >> 8) as u8;
            }
            trace_access!(T, self, MAIN_MEMORY, Write, address, Word, value);
            return;
        }
        if address >= 0x100000 {
            let base = (address - 0x100000) as usize;
            if base + 1 < self.memory.extended_ram.len() {
                self.memory.extended_ram[base] = value as u8;
                self.memory.extended_ram[base + 1] = (value >> 8) as u8;
                trace_access!(T, self, MAIN_MEMORY, Write, address, Word, value);
                return;
            }
        }
        let pegc_active = self.pegc.is_256_color_active();
        if pegc_active && (0xA8000..=0xB7FFF).contains(&address) {
            self.add_display_memory_wait::<BUS_WRITE, DISPLAY_VRAM>();
            if self.pegc.is_plane_mode() {
                let mut offset = address - 0xA8000;
                if self.pegc.state.screen_mode == device::pegc::PegcScreenMode::TwoScreen
                    && self.access_page_index() != 0
                {
                    offset += 0x8000;
                }
                let vram = self.memory.state.pegc_vram.as_mut().unwrap().as_mut_slice();
                self.pegc.plane_write_word(offset, value, vram);
                trace_access!(T, self, MAIN_MEMORY, Write, address, Word, value);
                return;
            }
            let vram = self.memory.state.pegc_vram.as_mut().unwrap().as_mut_slice();
            let window = if address < 0xB0000 { 0 } else { 1 };
            let offset = if address < 0xB0000 {
                address - 0xA8000
            } else {
                address - 0xB0000
            };
            self.pegc.packed_write_word(window, offset, value, vram);
            trace_access!(T, self, MAIN_MEMORY, Write, address, Word, value);
            return;
        }
        if pegc_active && (0xE0000..=0xE7FFF).contains(&address) {
            self.add_display_memory_wait::<BUS_WRITE, DISPLAY_VRAM>();
            self.pegc.mmio_write_word(address - 0xE0000, value);
            trace_access!(T, self, MAIN_MEMORY, Write, address, Word, value);
            return;
        }
        let ems_b_bank = self.b_bank_ems
            && self.vram_ems_bank & 0x02 != 0
            && ((0xB0000..=0xBFFFF).contains(&address)
                || (0xB0000..=0xBFFFF).contains(&address.wrapping_add(1)));
        let in_grcg_range = !ems_b_bank
            && !pegc_active
            && self.is_vram_area(address)
            && self.is_vram_area(address.wrapping_add(1));
        if self.grcg.is_active() && in_grcg_range {
            if self.is_egc_effective() {
                self.egc_write_word(address, value);
                trace_access!(T, self, MAIN_MEMORY, Write, address, Word, value);
                return;
            }
            self.grcg_write_word(address, value);
            trace_access!(T, self, MAIN_MEMORY, Write, address, Word, value);
            return;
        }
        if let Some(ga) = self.ga1280a.as_mut()
            && ga.mapped_register_write_word(address, value)
        {
            self.update_device_pages();
            trace_access!(T, self, MAIN_MEMORY, Write, address, Word, value);
            return;
        }
        if in_grcg_range {
            self.add_display_memory_wait::<BUS_WRITE, DISPLAY_VRAM>();
        } else if (0xA0000..=0xA3FFF).contains(&address)
            && (0xA0000..=0xA3FFF).contains(&address.wrapping_add(1))
        {
            self.add_display_memory_wait::<BUS_WRITE, DISPLAY_TEXT_RAM>();
        } else if (CG_WINDOW_START..=CG_TIMING_END).contains(&address)
            && (CG_WINDOW_START..=CG_TIMING_END).contains(&address.wrapping_add(1))
        {
            self.add_display_memory_wait::<BUS_WRITE, DISPLAY_CG_WINDOW>();
        }
        self.write_byte_with_access_page(address, value as u8);
        self.write_byte_with_access_page(address.wrapping_add(1), (value >> 8) as u8);
        trace_access!(T, self, MAIN_MEMORY, Write, address, Word, value);
    }

    /// Writes one doubleword for the CPU outside the inlined ranges of main memory below 512 KB
    /// and of extended RAM below the device windows.
    #[inline(never)]
    fn write_dword_to_bus(&mut self, address: u32, value: u32) {
        let address_masked = self.a20_mask(address);
        self.latch_main_memory_wait::<BUS_WRITE>(address_masked);
        if let Some(ga) = self.ga1280a.as_mut()
            && ga.flat_aperture_write_dword(address_masked, value)
        {
            trace_access!(
                T,
                self,
                MAIN_MEMORY,
                Write,
                address_masked,
                Word,
                value as u16
            );
            trace_access!(
                T,
                self,
                MAIN_MEMORY,
                Write,
                address_masked.wrapping_add(2),
                Word,
                (value >> 16) as u16
            );
            return;
        }
        let pegc_active = self.pegc.is_256_color_active();
        let has_pegc = self.machine_model.has_pegc();
        let dword_end = address_masked.wrapping_add(3);
        let ems_b_bank = self.b_bank_ems
            && self.vram_ems_bank & 0x02 != 0
            && ((0xB0000..=0xBFFFF).contains(&address_masked)
                || (0xB0000..=0xBFFFF).contains(&dword_end));
        let in_grcg_range = !ems_b_bank
            && !pegc_active
            && self.is_vram_area(address_masked)
            && self.is_vram_area(dword_end);

        if self.grcg.is_active() && in_grcg_range && self.is_egc_effective() {
            self.egc_write_dword(address_masked, value);
            trace_access!(
                T,
                self,
                MAIN_MEMORY,
                Write,
                address_masked,
                Word,
                value as u16
            );
            trace_access!(
                T,
                self,
                MAIN_MEMORY,
                Write,
                address_masked.wrapping_add(2),
                Word,
                (value >> 16) as u16
            );
            return;
        }

        match address_masked {
            0xA8000..=0xB7FFC if pegc_active && self.pegc.is_plane_mode() => {
                self.add_display_memory_dword_wait::<BUS_WRITE, DISPLAY_VRAM>();
                let mut offset = address_masked - 0xA8000;
                if self.pegc.state.screen_mode == device::pegc::PegcScreenMode::TwoScreen
                    && self.access_page_index() != 0
                {
                    offset += 0x8000;
                }
                let vram = self.memory.state.pegc_vram.as_mut().unwrap().as_mut_slice();
                self.pegc.plane_write_dword(offset, value, vram);
                trace_access!(
                    T,
                    self,
                    MAIN_MEMORY,
                    Write,
                    address_masked,
                    Word,
                    value as u16
                );
                trace_access!(
                    T,
                    self,
                    MAIN_MEMORY,
                    Write,
                    address_masked.wrapping_add(2),
                    Word,
                    (value >> 16) as u16
                );
            }
            0xE0000..=0xE7FFC if pegc_active => {
                self.add_display_memory_dword_wait::<BUS_WRITE, DISPLAY_VRAM>();
                self.pegc.mmio_write_dword(address_masked - 0xE0000, value);
                trace_access!(
                    T,
                    self,
                    MAIN_MEMORY,
                    Write,
                    address_masked,
                    Word,
                    value as u16
                );
                trace_access!(
                    T,
                    self,
                    MAIN_MEMORY,
                    Write,
                    address_masked.wrapping_add(2),
                    Word,
                    (value >> 16) as u16
                );
            }
            0xF00000..=0xF7FFFC | 0xFFF00000..=0xFFF7FFFC if has_pegc => {
                if self.pegc.is_upper_vram_enabled() {
                    let vram = self.memory.state.pegc_vram.as_mut().unwrap();
                    let offset = (address_masked & 0x7FFFF) as usize;
                    vram[offset] = value as u8;
                    vram[offset + 1] = (value >> 8) as u8;
                    vram[offset + 2] = (value >> 16) as u8;
                    vram[offset + 3] = (value >> 24) as u8;
                }
                trace_access!(
                    T,
                    self,
                    MAIN_MEMORY,
                    Write,
                    address_masked,
                    Word,
                    value as u16
                );
                trace_access!(
                    T,
                    self,
                    MAIN_MEMORY,
                    Write,
                    address_masked.wrapping_add(2),
                    Word,
                    (value >> 16) as u16
                );
            }
            _ => {
                if address_masked >= 0x100000 {
                    let base = (address_masked - 0x100000) as usize;
                    if base + 3 < self.memory.extended_ram.len() {
                        self.memory.extended_ram[base] = value as u8;
                        self.memory.extended_ram[base + 1] = (value >> 8) as u8;
                        self.memory.extended_ram[base + 2] = (value >> 16) as u8;
                        self.memory.extended_ram[base + 3] = (value >> 24) as u8;
                        trace_access!(
                            T,
                            self,
                            MAIN_MEMORY,
                            Write,
                            address_masked,
                            Word,
                            value as u16
                        );
                        trace_access!(
                            T,
                            self,
                            MAIN_MEMORY,
                            Write,
                            address_masked.wrapping_add(2),
                            Word,
                            (value >> 16) as u16
                        );
                        return;
                    }
                }
                self.discard_bus_cycle_latch();
                common::Bus::write_word(self, address, value as u16);
                common::Bus::write_word(self, address.wrapping_add(2), (value >> 16) as u16);
            }
        }
    }
}

impl<T: TraceSink> common::Bus for Pc9801Bus<T> {
    #[inline]
    fn read_byte(&mut self, address: u32) -> u8 {
        self.read_byte_for_cpu::<false>(address)
    }

    #[inline(always)]
    fn fetch_opcode_byte(&mut self, address: u32) -> u8 {
        self.read_byte_for_cpu::<true>(address)
    }

    #[inline]
    fn fetch_opcode_word(&mut self, address: u32) -> u16 {
        self.read_word_for_cpu::<true>(address)
    }

    #[inline]
    fn fetch_opcode_dword(&mut self, address: u32) -> u32 {
        self.read_dword_for_cpu::<true>(address)
    }

    #[inline]
    fn write_byte(&mut self, address: u32, value: u8) {
        if self.is_inlined_main_memory_access(address, 1) {
            self.latch_main_memory_cycle::<BUS_WRITE>();
            self.memory.state.ram[address as usize] = value;
            trace_access!(T, self, MAIN_MEMORY, Write, address, Byte, value);
            return;
        }
        let masked_address = self.a20_mask(address);
        if let Some(offset) = self.extended_ram_offset_below_device_windows(masked_address, 1) {
            self.latch_main_memory_cycle::<BUS_WRITE>();
            self.memory.extended_ram[offset] = value;
            trace_access!(T, self, MAIN_MEMORY, Write, masked_address, Byte, value);
            return;
        }
        self.write_byte_to_bus(address, value);
    }

    #[inline]
    fn read_word(&mut self, address: u32) -> u16 {
        self.read_word_for_cpu::<false>(address)
    }

    #[inline]
    fn write_word(&mut self, address: u32, value: u16) {
        if self.is_inlined_main_memory_access(address, 2) {
            self.latch_main_memory_cycle::<BUS_WRITE>();
            let a = address as usize;
            self.memory.state.ram[a] = value as u8;
            self.memory.state.ram[a + 1] = (value >> 8) as u8;
            trace_access!(T, self, MAIN_MEMORY, Write, address, Word, value);
            return;
        }
        let masked_address = self.a20_mask(address);
        if let Some(offset) = self.extended_ram_offset_below_device_windows(masked_address, 2) {
            self.latch_main_memory_cycle::<BUS_WRITE>();
            self.memory.extended_ram[offset] = value as u8;
            self.memory.extended_ram[offset + 1] = (value >> 8) as u8;
            trace_access!(T, self, MAIN_MEMORY, Write, masked_address, Word, value);
            return;
        }
        self.write_word_to_bus(address, value);
    }

    #[inline]
    fn read_dword(&mut self, address: u32) -> u32 {
        self.read_dword_for_cpu::<false>(address)
    }

    #[inline]
    fn write_dword(&mut self, address: u32, value: u32) {
        if self.is_inlined_main_memory_access(address, 4) {
            self.latch_main_memory_cycle::<BUS_WRITE>();
            let a = address as usize;
            self.memory.state.ram[a] = value as u8;
            self.memory.state.ram[a + 1] = (value >> 8) as u8;
            self.memory.state.ram[a + 2] = (value >> 16) as u8;
            self.memory.state.ram[a + 3] = (value >> 24) as u8;
            trace_access!(T, self, MAIN_MEMORY, Write, address, Word, value as u16);
            trace_access!(
                T,
                self,
                MAIN_MEMORY,
                Write,
                address.wrapping_add(2),
                Word,
                (value >> 16) as u16
            );
            return;
        }
        let masked_address = self.a20_mask(address);
        if let Some(offset) = self.extended_ram_offset_below_device_windows(masked_address, 4) {
            self.latch_main_memory_cycle::<BUS_WRITE>();
            self.memory.extended_ram[offset] = value as u8;
            self.memory.extended_ram[offset + 1] = (value >> 8) as u8;
            self.memory.extended_ram[offset + 2] = (value >> 16) as u8;
            self.memory.extended_ram[offset + 3] = (value >> 24) as u8;
            trace_access!(
                T,
                self,
                MAIN_MEMORY,
                Write,
                masked_address,
                Word,
                value as u16
            );
            trace_access!(
                T,
                self,
                MAIN_MEMORY,
                Write,
                masked_address.wrapping_add(2),
                Word,
                (value >> 16) as u16
            );
            return;
        }
        self.write_dword_to_bus(address, value);
    }

    fn io_read_byte(&mut self, port: u16) -> u8 {
        self.latch_io_cycle();
        self.io_read_byte_impl(port)
    }

    fn io_write_byte(&mut self, port: u16, value: u8) {
        self.latch_io_cycle();
        self.io_write_byte_impl(port, value)
    }

    fn io_read_word(&mut self, port: u16) -> u16 {
        self.latch_io_cycle();
        // I-O DATA GA-1280A: word-only when the GA has an atomic
        // word handler. When it does not, fall through to the byte-split path
        // so the byte handlers compose the result.
        if is_ga1280a_port(port)
            && let Some(value) = self
                .ga1280a
                .as_mut()
                .and_then(|ga| ga.try_handle_io_read_word(port))
        {
            self.add_io_wait();
            trace_access!(T, self, MAIN_IO, Read, port, Word, value);
            return value;
        }

        match port {
            // IDE 16-bit data register.
            0x0640 if self.machine_model.has_ide() => {
                self.add_io_wait();
                let (word, action) = self.ide.read_data_word();
                self.process_ide_action(action);
                trace_access!(T, self, MAIN_IO, Read, port, Word, word);
                word
            }
            _ => {
                let low = self.io_read_byte_impl(port) as u16;
                let high = self.io_read_byte_impl(port.wrapping_add(1)) as u16;
                low | (high << 8)
            }
        }
    }

    fn io_write_word(&mut self, port: u16, value: u16) {
        self.latch_io_cycle();
        // I-O DATA GA-1280A: word-only when the GA has an atomic
        // word handler. When it does not, fall through to the byte-split path.
        if is_ga1280a_port(port)
            && self
                .ga1280a
                .as_mut()
                .is_some_and(|ga| ga.try_handle_io_write_word(port, value))
        {
            self.update_device_pages();
            self.add_io_wait();
            trace_access!(T, self, MAIN_IO, Write, port, Word, value);
            return;
        }

        match port {
            // IDE 16-bit data register.
            0x0640 if self.machine_model.has_ide() => {
                self.add_io_wait();
                let action = self.ide.write_data_word(value, self.current_cycle);
                self.process_ide_action(action);
                trace_access!(T, self, MAIN_IO, Write, port, Word, value);
            }
            // EGC registers take a word write in one step. A write to the shift
            // (0x04AC) or length (0x04AE) register starts a new operation.
            0x04A0..=0x04AE if port & 1 == 0 => {
                self.add_io_wait();

                if self.machine_model.has_egc()
                    && self.display_control.is_egc_extended_mode_effective()
                    && self.grcg.is_active()
                {
                    self.egc.write_register_word((port & 0x0F) as u8, value);
                }
                trace_access!(T, self, MAIN_IO, Write, port, Word, value);
            }
            _ => {
                self.io_write_byte_impl(port, value as u8);
                self.io_write_byte_impl(port.wrapping_add(1), (value >> 8) as u8);
            }
        }
    }

    fn is_io_port_unrestricted(&self, port: u16) -> bool {
        matches!(port, 0x07EF..=0x07F0)
    }

    fn has_irq(&self) -> bool {
        self.pic.has_pending_irq()
    }

    fn acknowledge_irq(&mut self) -> u8 {
        self.add_interrupt_acknowledge_wait();
        let acknowledge = self.pic.acknowledge_with_line();

        if T::ENABLED {
            self.tracer.trace(
                TraceContext::main_cpu(
                    self.current_cycle,
                    Some(u64::from(self.clocks.cpu_clock_hz)),
                ),
                TraceEvent::interrupt(
                    trace_id::controller::PC98_PIC,
                    TraceInterruptKind::Maskable,
                    acknowledge.line.map(u16::from),
                    TraceInterruptAction::Acknowledge,
                    Some(u32::from(acknowledge.vector)),
                ),
            );
        }
        acknowledge.vector
    }

    fn has_nmi(&self) -> bool {
        false
    }

    fn acknowledge_nmi(&mut self) {}

    fn current_cycle(&self) -> u64 {
        self.current_cycle
    }

    #[inline(always)]
    fn set_current_cycle(&mut self, cycle: u64) {
        self.current_cycle = cycle;
        if cycle >= self.next_event_cycle {
            self.process_events();
        }
    }

    #[inline]
    fn drain_wait_cycles(&mut self) -> i64 {
        if self.bus_cycles_are_empty() {
            let cycles = self.pending_wait_cycles;
            self.pending_wait_cycles = 0;
            return cycles + self.empty_bus_cycle_wait_cycles();
        }
        self.drain_latched_wait_cycles()
    }

    fn reset_pending(&self) -> bool {
        self.reset_pending
    }

    fn signal_fpu_error(&mut self) {
        // PC-98: FERR# is routed to IRQ 8 (slave PIC IR0).
        self.raise_pic_irq(8);
    }

    fn cpu_should_yield(&self) -> bool {
        T::ENABLED && self.tracer.yield_requested()
            || self.sasi.take_yield_requested()
            || self.fdd640k_hle.take_yield_requested()
            || self.bios.take_yield_requested()
    }

    fn io_write_raises_yield(&self, port: u16) -> bool {
        self.is_hle_trap_port(port)
    }
}

impl<T: TraceSink> Pc9801Bus<T> {
    /// Reads one word while preserving PC-98 wide-access behavior and trace kind. Main memory
    /// below 512 KB and extended RAM below the device windows take an inlined path.
    #[inline(always)]
    fn read_word_for_cpu<const FETCH: bool>(&mut self, address: u32) -> u16 {
        let trace_kind = if FETCH {
            TraceAccessKind::Fetch
        } else {
            TraceAccessKind::Read
        };
        if self.is_inlined_main_memory_access(address, 2) {
            self.latch_main_memory_cycle::<BUS_READ>();
            let a = address as usize;
            let value =
                self.memory.state.ram[a] as u16 | ((self.memory.state.ram[a + 1] as u16) << 8);
            trace_access!(T, self, MAIN_MEMORY, (trace_kind), address, Word, value);
            return value;
        }
        let masked_address = self.a20_mask(address);
        if let Some(offset) = self.extended_ram_offset_below_device_windows(masked_address, 2) {
            self.latch_main_memory_cycle::<BUS_READ>();
            let value = self.memory.extended_ram[offset] as u16
                | ((self.memory.extended_ram[offset + 1] as u16) << 8);
            trace_access!(
                T,
                self,
                MAIN_MEMORY,
                (trace_kind),
                masked_address,
                Word,
                value
            );
            return value;
        }
        self.read_word_for_cpu_from_bus::<FETCH>(address)
    }

    /// Reads one word for the CPU outside the inlined ranges of main memory below 512 KB and of
    /// extended RAM below the device windows.
    #[inline(never)]
    fn read_word_for_cpu_from_bus<const FETCH: bool>(&mut self, address: u32) -> u16 {
        let trace_kind = if FETCH {
            TraceAccessKind::Fetch
        } else {
            TraceAccessKind::Read
        };
        let address = self.a20_mask(address);
        self.latch_main_memory_wait::<BUS_READ>(address);
        self.record_cache_status_read(address, 2);
        if let Some(ga) = self.ga1280a.as_mut()
            && let Some(value) = ga.flat_aperture_read_word(address)
        {
            trace_access!(T, self, MAIN_MEMORY, (trace_kind), address, Word, value);
            return value;
        }
        if self.machine_model.has_pegc()
            && ((0xF00000..=0xF7FFFE).contains(&address)
                || (0xFFF00000..=0xFFF7FFFE).contains(&address))
        {
            let value = if self.pegc.is_upper_vram_enabled() {
                let vram = self.memory.state.pegc_vram.as_ref().unwrap();
                let offset = (address & 0x7FFFF) as usize;
                vram[offset] as u16 | ((vram[offset + 1] as u16) << 8)
            } else {
                0xFFFF
            };
            trace_access!(T, self, MAIN_MEMORY, (trace_kind), address, Word, value);
            return value;
        }
        if address >= 0x100000 {
            let base = (address - 0x100000) as usize;
            if base + 1 < self.memory.extended_ram.len() {
                let value = self.memory.extended_ram[base] as u16
                    | ((self.memory.extended_ram[base + 1] as u16) << 8);
                trace_access!(T, self, MAIN_MEMORY, (trace_kind), address, Word, value);
                return value;
            }
        }
        let pegc_active = self.pegc.is_256_color_active();
        if pegc_active && (0xA8000..=0xB7FFF).contains(&address) {
            self.add_display_memory_wait::<BUS_READ, DISPLAY_VRAM>();
            if self.pegc.is_plane_mode() {
                let mut offset = address - 0xA8000;
                if self.pegc.state.screen_mode == device::pegc::PegcScreenMode::TwoScreen
                    && self.access_page_index() != 0
                {
                    offset += 0x8000;
                }
                let vram = self.memory.state.pegc_vram.as_ref().unwrap().as_slice();
                let value = self.pegc.plane_read_word(offset, vram);
                trace_access!(T, self, MAIN_MEMORY, (trace_kind), address, Word, value);
                return value;
            }
            let vram = self.memory.state.pegc_vram.as_ref().unwrap().as_slice();
            let window = if address < 0xB0000 { 0 } else { 1 };
            let offset = if address < 0xB0000 {
                address - 0xA8000
            } else {
                address - 0xB0000
            };
            let value = self.pegc.packed_read_word(window, offset, vram);
            trace_access!(T, self, MAIN_MEMORY, (trace_kind), address, Word, value);
            return value;
        }
        if pegc_active && (0xE0000..=0xE7FFF).contains(&address) {
            self.add_display_memory_wait::<BUS_READ, DISPLAY_VRAM>();
            let value = self.pegc.mmio_read_word(address - 0xE0000);
            trace_access!(T, self, MAIN_MEMORY, (trace_kind), address, Word, value);
            return value;
        }
        let ems_b_bank = self.b_bank_ems
            && self.vram_ems_bank & 0x02 != 0
            && ((0xB0000..=0xBFFFF).contains(&address)
                || (0xB0000..=0xBFFFF).contains(&address.wrapping_add(1)));
        let in_grcg_range = !ems_b_bank
            && !pegc_active
            && self.is_vram_area(address)
            && self.is_vram_area(address.wrapping_add(1));
        if self.grcg.is_active() && in_grcg_range {
            if self.is_egc_effective() {
                let value = self.egc_read_word(address);
                trace_access!(T, self, MAIN_MEMORY, (trace_kind), address, Word, value);
                return value;
            }
            let value = self.grcg_read_word(address);
            trace_access!(T, self, MAIN_MEMORY, (trace_kind), address, Word, value);
            return value;
        }
        if let Some(ga) = self.ga1280a.as_mut()
            && let Some(value) = ga.mapped_register_read_word(address)
        {
            trace_access!(T, self, MAIN_MEMORY, (trace_kind), address, Word, value);
            return value;
        }
        if in_grcg_range {
            self.add_display_memory_wait::<BUS_READ, DISPLAY_VRAM>();
        } else if (0xA0000..=0xA3FFF).contains(&address)
            && (0xA0000..=0xA3FFF).contains(&address.wrapping_add(1))
        {
            self.add_display_memory_wait::<BUS_READ, DISPLAY_TEXT_RAM>();
        } else if (CG_WINDOW_START..=CG_TIMING_END).contains(&address)
            && (CG_WINDOW_START..=CG_TIMING_END).contains(&address.wrapping_add(1))
        {
            self.add_display_memory_wait::<BUS_READ, DISPLAY_CG_WINDOW>();
        }
        let low = self.read_byte_with_access_page(address) as u16;
        let high = self.read_byte_with_access_page(address.wrapping_add(1)) as u16;
        let value = low | (high << 8);
        trace_access!(T, self, MAIN_MEMORY, (trace_kind), address, Word, value);
        value
    }

    /// Reads one doubleword as PC-98 bus transactions with the requested trace kind. Main
    /// memory below 512 KB and extended RAM below the device windows take an inlined path.
    #[inline(always)]
    fn read_dword_for_cpu<const FETCH: bool>(&mut self, address: u32) -> u32 {
        let trace_kind = if FETCH {
            TraceAccessKind::Fetch
        } else {
            TraceAccessKind::Read
        };
        if self.is_inlined_main_memory_access(address, 4) {
            self.latch_main_memory_cycle::<BUS_READ>();
            let a = address as usize;
            let value = self.memory.state.ram[a] as u32
                | ((self.memory.state.ram[a + 1] as u32) << 8)
                | ((self.memory.state.ram[a + 2] as u32) << 16)
                | ((self.memory.state.ram[a + 3] as u32) << 24);
            if T::ENABLED && self.tracer.collects_class(common::TraceEventClass::Access) {
                self.trace_dword_words(trace_kind, address, value);
            }
            return value;
        }
        let masked_address = self.a20_mask(address);
        if let Some(offset) = self.extended_ram_offset_below_device_windows(masked_address, 4) {
            self.latch_main_memory_cycle::<BUS_READ>();
            let value = self.memory.extended_ram[offset] as u32
                | ((self.memory.extended_ram[offset + 1] as u32) << 8)
                | ((self.memory.extended_ram[offset + 2] as u32) << 16)
                | ((self.memory.extended_ram[offset + 3] as u32) << 24);
            if T::ENABLED && self.tracer.collects_class(common::TraceEventClass::Access) {
                self.trace_dword_words(trace_kind, masked_address, value);
            }
            return value;
        }
        self.read_dword_for_cpu_from_bus::<FETCH>(address)
    }

    /// Reads one doubleword for the CPU outside the inlined ranges of main memory below 512 KB
    /// and of extended RAM below the device windows.
    #[inline(never)]
    fn read_dword_for_cpu_from_bus<const FETCH: bool>(&mut self, address: u32) -> u32 {
        let trace_kind = if FETCH {
            TraceAccessKind::Fetch
        } else {
            TraceAccessKind::Read
        };
        let address_masked = self.a20_mask(address);
        self.latch_main_memory_wait::<BUS_READ>(address_masked);
        self.record_cache_status_read(address_masked, 4);
        if let Some(ga) = self.ga1280a.as_mut()
            && let Some(value) = ga.flat_aperture_read_dword(address_masked)
        {
            trace_access!(
                T,
                self,
                MAIN_MEMORY,
                (trace_kind),
                address_masked,
                Word,
                value as u16
            );
            trace_access!(
                T,
                self,
                MAIN_MEMORY,
                (trace_kind),
                address_masked.wrapping_add(2),
                Word,
                (value >> 16) as u16
            );
            return value;
        }
        let pegc_active = self.pegc.is_256_color_active();
        let has_pegc = self.machine_model.has_pegc();

        match address_masked {
            0xA8000..=0xB7FFC if pegc_active && self.pegc.is_plane_mode() => {
                self.add_display_memory_dword_wait::<BUS_READ, DISPLAY_VRAM>();
                let mut offset = address_masked - 0xA8000;
                if self.pegc.state.screen_mode == device::pegc::PegcScreenMode::TwoScreen
                    && self.access_page_index() != 0
                {
                    offset += 0x8000;
                }
                let vram = self.memory.state.pegc_vram.as_ref().unwrap().as_slice();
                let value = self.pegc.plane_read_dword(offset, vram);
                trace_access!(
                    T,
                    self,
                    MAIN_MEMORY,
                    (trace_kind),
                    address_masked,
                    Word,
                    value as u16
                );
                trace_access!(
                    T,
                    self,
                    MAIN_MEMORY,
                    (trace_kind),
                    address_masked.wrapping_add(2),
                    Word,
                    (value >> 16) as u16
                );
                value
            }
            0xE0000..=0xE7FFC if pegc_active => {
                self.add_display_memory_dword_wait::<BUS_READ, DISPLAY_VRAM>();
                let value = self.pegc.mmio_read_dword(address_masked - 0xE0000);
                trace_access!(
                    T,
                    self,
                    MAIN_MEMORY,
                    (trace_kind),
                    address_masked,
                    Word,
                    value as u16
                );
                trace_access!(
                    T,
                    self,
                    MAIN_MEMORY,
                    (trace_kind),
                    address_masked.wrapping_add(2),
                    Word,
                    (value >> 16) as u16
                );
                value
            }
            0xF00000..=0xF7FFFC | 0xFFF00000..=0xFFF7FFFC if has_pegc => {
                let value = if self.pegc.is_upper_vram_enabled() {
                    let vram = self.memory.state.pegc_vram.as_ref().unwrap();
                    let offset = (address_masked & 0x7FFFF) as usize;
                    vram[offset] as u32
                        | ((vram[offset + 1] as u32) << 8)
                        | ((vram[offset + 2] as u32) << 16)
                        | ((vram[offset + 3] as u32) << 24)
                } else {
                    0xFFFF_FFFF
                };
                trace_access!(
                    T,
                    self,
                    MAIN_MEMORY,
                    (trace_kind),
                    address_masked,
                    Word,
                    value as u16
                );
                trace_access!(
                    T,
                    self,
                    MAIN_MEMORY,
                    (trace_kind),
                    address_masked.wrapping_add(2),
                    Word,
                    (value >> 16) as u16
                );
                value
            }
            _ => {
                if address_masked >= 0x100000 {
                    let base = (address_masked - 0x100000) as usize;
                    if base + 3 < self.memory.extended_ram.len() {
                        let value = self.memory.extended_ram[base] as u32
                            | ((self.memory.extended_ram[base + 1] as u32) << 8)
                            | ((self.memory.extended_ram[base + 2] as u32) << 16)
                            | ((self.memory.extended_ram[base + 3] as u32) << 24);
                        if T::ENABLED && self.tracer.collects_class(common::TraceEventClass::Access)
                        {
                            self.trace_dword_words(trace_kind, address_masked, value);
                        }
                        return value;
                    }
                }
                self.discard_bus_cycle_latch();
                let low = self.read_word_for_cpu::<FETCH>(address) as u32;
                let high = self.read_word_for_cpu::<FETCH>(address.wrapping_add(2)) as u32;
                low | (high << 16)
            }
        }
    }

    /// Emits the two 16-bit transactions used for a PC-98 doubleword access.
    #[cold]
    fn trace_dword_words(&mut self, kind: TraceAccessKind, address: u32, value: u32) {
        trace_access!(T, self, MAIN_MEMORY, (kind), address, Word, value as u16);
        trace_access!(
            T,
            self,
            MAIN_MEMORY,
            (kind),
            address.wrapping_add(2),
            Word,
            (value >> 16) as u16
        );
    }
}

#[cfg(test)]
mod tests {
    use common::{
        Bus, CpuMode, DriveActivity, LineDoubling, MachineModel, TraceAccess, TraceAccessKind,
        TraceAccessWidth, TraceContext, TraceEvent, TraceInterrupt, TraceInterruptAction,
        TraceSink,
    };
    use device::{
        beeper::{Beeper, ReloadBoundary},
        cdrom::CdImage,
        disk::{HddFormat, HddGeometry, HddImage, HddSizeType},
        i8251_keyboard::I8251Keyboard,
    };
    use step_synthesis::{Clock, Delay, LevelSource, Rate, StereoMixer};
    use test_support::sound::{sine_counts, sine_level_and_distortion};

    use super::{
        DOS310_STATE_TAG, DOS620_STATE_TAG, EXTENDED_RAM_START, HleDosVersion, NoTrace, Pc9801Bus,
        RAM_WINDOW_IDENTITY, hle_dos_version_from_state, hle_dos_version_state_tag,
    };
    use crate::scheduler::Event98;

    const GAINIT_WINDOW_BASE: u32 = 0xC0000;
    const GAINIT_WINDOW_BLOCK_SIZE: u32 = 0x1000;
    const GAINIT_WINDOW_BLOCK_COUNT: usize = 32;

    #[test]
    fn save_state_tag_names_each_dos_version_and_nothing_else() {
        for version in [HleDosVersion::Dos310, HleDosVersion::Dos620] {
            let tag = hle_dos_version_state_tag(version);
            assert_eq!(hle_dos_version_from_state(tag), Some(version));
        }
        assert_ne!(
            hle_dos_version_state_tag(HleDosVersion::Dos310),
            hle_dos_version_state_tag(HleDosVersion::Dos620)
        );
        let known_tags = [DOS310_STATE_TAG, DOS620_STATE_TAG];
        for tag in (0..=u8::MAX).filter(|tag| !known_tags.contains(tag)) {
            assert_eq!(hle_dos_version_from_state(tag), None, "{tag}");
        }
    }

    #[derive(Default)]
    struct AccessTrace {
        kinds: Vec<TraceAccessKind>,
        accesses: Vec<TraceAccess>,
        scheduled_contexts: Vec<TraceContext>,
        interrupts: Vec<TraceInterrupt>,
    }

    impl TraceSink for AccessTrace {
        fn trace(&mut self, context: TraceContext, event: TraceEvent<'_>) {
            match event {
                TraceEvent::Access(access) => {
                    self.kinds.push(access.kind);
                    self.accesses.push(access);
                }
                TraceEvent::Scheduled { .. } => self.scheduled_contexts.push(context),
                TraceEvent::Interrupt(interrupt) => self.interrupts.push(interrupt),
                _ => {}
            }
        }
    }

    #[test]
    fn opcode_fetch_is_distinct_from_data_read() {
        let mut bus = Pc9801Bus::new_with_trace_sink(
            MachineModel::PC9801VM,
            CpuMode::Low,
            48_000,
            AccessTrace::default(),
        );

        Bus::read_byte(&mut bus, 0);
        Bus::fetch_opcode_byte(&mut bus, 1);

        assert_eq!(
            bus.tracer().kinds,
            [TraceAccessKind::Read, TraceAccessKind::Fetch]
        );
    }

    #[test]
    fn wide_opcode_fetches_keep_pc98_bus_transaction_width() {
        let mut bus = Pc9801Bus::new_with_trace_sink(
            MachineModel::PC9801RA,
            CpuMode::High,
            48_000,
            AccessTrace::default(),
        );

        Bus::fetch_opcode_word(&mut bus, 0);
        Bus::fetch_opcode_dword(&mut bus, 4);

        assert_eq!(bus.tracer().accesses.len(), 3);
        assert_eq!(bus.tracer().accesses[0].kind, TraceAccessKind::Fetch);
        assert_eq!(bus.tracer().accesses[0].width, TraceAccessWidth::Word);
        assert!(
            bus.tracer().accesses[1..]
                .iter()
                .all(|access| access.kind == TraceAccessKind::Fetch)
        );
        assert!(
            bus.tracer().accesses[1..]
                .iter()
                .all(|access| access.width == TraceAccessWidth::Word)
        );
        assert_eq!(bus.tracer().accesses[1].address, 4);
        assert_eq!(bus.tracer().accesses[2].address, 6);
    }

    /// Confirms optimized doubleword traces use the address after A20 masking.
    #[test]
    fn a20_masked_dword_accesses_trace_bus_addresses() {
        let aliased_address = 0x30_0000;
        let bus_address = 0x20_0000;
        let value = 0x1234_ABCD;

        let mut bus = Pc9801Bus::new_with_trace_sink(
            MachineModel::PC9801RA,
            CpuMode::High,
            48_000,
            AccessTrace::default(),
        );

        Bus::write_dword(&mut bus, aliased_address, value);
        assert_eq!(Bus::read_dword(&mut bus, bus_address), value);
        assert_eq!(Bus::fetch_opcode_dword(&mut bus, aliased_address), value);

        assert_eq!(bus.tracer().accesses.len(), 6);
        for accesses in bus.tracer().accesses.as_chunks::<2>().0 {
            assert_eq!(accesses[0].address, u64::from(bus_address));
            assert_eq!(accesses[1].address, u64::from(bus_address + 2));
            assert!(
                accesses
                    .iter()
                    .all(|access| access.width == TraceAccessWidth::Word)
            );
        }
        assert_eq!(
            bus.tracer().kinds,
            [
                TraceAccessKind::Write,
                TraceAccessKind::Write,
                TraceAccessKind::Read,
                TraceAccessKind::Read,
                TraceAccessKind::Fetch,
                TraceAccessKind::Fetch,
            ]
        );
    }

    #[test]
    fn scheduler_context_has_explicit_source_and_clock() {
        let mut bus = Pc9801Bus::new_with_trace_sink(
            MachineModel::PC9801VM,
            CpuMode::Low,
            48_000,
            AccessTrace::default(),
        );
        bus.scheduler.schedule(Event98::GdcDrawingComplete, 17);
        bus.next_event_cycle = 17;

        Bus::set_current_cycle(&mut bus, 17);

        assert_eq!(bus.tracer().scheduled_contexts.len(), 1);
        assert_eq!(
            bus.tracer().scheduled_contexts[0],
            TraceContext::scheduler_main(17, Some(u64::from(bus.cpu_clock_hz())))
        );
    }

    #[test]
    fn keyboard_and_serial_irq_traces_only_include_transitions() {
        let mut bus = Pc9801Bus::new_with_trace_sink(
            MachineModel::PC9801VM,
            CpuMode::Low,
            48_000,
            AccessTrace::default(),
        );

        bus.push_keyboard_scancode(0x1C);
        bus.push_keyboard_scancode(0x9C);
        let transmission_cycles = I8251Keyboard::scancode_transmission_cycles(bus.cpu_clock_hz());
        Bus::set_current_cycle(&mut bus, transmission_cycles);
        bus.push_serial_byte(0x41);
        bus.push_serial_byte(0x42);
        bus.clear_pic_irq(1);
        bus.clear_pic_irq(1);
        bus.clear_pic_irq(4);
        bus.clear_pic_irq(4);

        let transitions: Vec<_> = bus
            .tracer()
            .interrupts
            .iter()
            .map(|interrupt| (interrupt.line, interrupt.action))
            .collect();
        assert_eq!(
            transitions,
            [
                (Some(1), TraceInterruptAction::Assert),
                (Some(4), TraceInterruptAction::Assert),
                (Some(1), TraceInterruptAction::Clear),
                (Some(4), TraceInterruptAction::Clear),
            ]
        );
    }

    fn gainit_window_block_occupied(
        block_index: usize,
        read_word: &mut impl FnMut(u32) -> u16,
    ) -> bool {
        let base = GAINIT_WINDOW_BASE + block_index as u32 * GAINIT_WINDOW_BLOCK_SIZE;
        for offset in (0..GAINIT_WINDOW_BLOCK_SIZE).step_by(2) {
            let address = base + offset;
            if read_word(address) != 0xFFFF {
                let mut stable = true;
                for _ in 0..31 {
                    if read_word(address) == 0xFFFF {
                        stable = false;
                        break;
                    }
                }
                if stable {
                    return true;
                }
            }
        }
        false
    }

    fn gainit_choose_window_segment(
        required_blocks: usize,
        mut read_word: impl FnMut(u32) -> u16,
    ) -> Option<u16> {
        assert!((1..=GAINIT_WINDOW_BLOCK_COUNT).contains(&required_blocks));
        let last_candidate = GAINIT_WINDOW_BLOCK_COUNT - required_blocks;
        let mut candidate_block = 0;

        while candidate_block <= last_candidate {
            let mut occupied = false;
            for block in candidate_block..candidate_block + required_blocks {
                if gainit_window_block_occupied(block, &mut read_word) {
                    occupied = true;
                    break;
                }
            }
            if !occupied {
                return Some(0xC000 + candidate_block as u16 * 0x0100);
            }
            candidate_block += 4;
        }

        None
    }

    fn gainit_choose_window_from_occupancy(
        occupied_blocks: &[bool; GAINIT_WINDOW_BLOCK_COUNT],
        required_blocks: usize,
    ) -> Option<u16> {
        gainit_choose_window_segment(required_blocks, |address| {
            let block = ((address - GAINIT_WINDOW_BASE) / GAINIT_WINDOW_BLOCK_SIZE) as usize;
            if occupied_blocks[block] {
                0x0000
            } else {
                0xFFFF
            }
        })
    }

    fn compose_halfwidth_font_address(
        video_mode: u8,
        attr_byte: u8,
        char_low: u8,
        glyph_y_16: u32,
    ) -> u32 {
        let font_select_8x16 = (video_mode & 0x08) != 0;
        let attr_semigraphics_mode = (video_mode & 0x01) != 0;
        let semigraphics = attr_semigraphics_mode && ((attr_byte & 0x10) != 0);

        if font_select_8x16 {
            let mut font_base = 0x80000 + u32::from(char_low) * 16 + glyph_y_16;
            if semigraphics {
                font_base += 0x1000;
            }
            font_base
        } else {
            let font_line = glyph_y_16 / 2;
            let mut font_base = 0x82000 + u32::from(char_low) * 16 + font_line;
            if semigraphics {
                font_base += 8;
            }
            font_base
        }
    }

    #[test]
    fn gainit_window_probe_selects_c000_on_clean_bus() {
        let mut bus = Pc9801Bus::<NoTrace>::new(MachineModel::PC9801VM, CpuMode::Low, 48000);

        assert_eq!(
            gainit_choose_window_segment(4, |address| bus.read_word(address)),
            Some(0xC000),
            "A clean expansion-ROM gap should let default GAINIT choose C000h"
        );
    }

    #[test]
    fn gainit_window_probe_skips_occupied_16k_candidate() {
        let mut occupied_blocks = [false; GAINIT_WINDOW_BLOCK_COUNT];
        occupied_blocks[..4].fill(true);

        assert_eq!(
            gainit_choose_window_from_occupancy(&occupied_blocks, 4),
            Some(0xC400),
            "GAINIT must skip the first 16 KB slot when any block in it is busy"
        );
    }

    #[test]
    fn gainit_window_probe_requires_contiguous_blocks_for_large_windows() {
        let mut occupied_blocks = [false; GAINIT_WINDOW_BLOCK_COUNT];
        occupied_blocks[8] = true;

        assert_eq!(
            gainit_choose_window_from_occupancy(&occupied_blocks, 16),
            Some(0xCC00),
            "Larger windows need one uninterrupted run of free 4 KB blocks"
        );
    }

    #[test]
    fn gainit_window_probe_returns_none_when_all_blocks_are_occupied() {
        let occupied_blocks = [true; GAINIT_WINDOW_BLOCK_COUNT];

        assert_eq!(
            gainit_choose_window_from_occupancy(&occupied_blocks, 4),
            None,
            "If no candidate range is free, GAINIT should fail instead of guessing"
        );
    }

    #[test]
    fn gainit_window_probe_treats_ems_page_frame_as_occupied() {
        let mut bus = Pc9801Bus::<NoTrace>::new(MachineModel::PC9801VM, CpuMode::Low, 48000);
        bus.memory.enable_ems_page_frame();

        assert_eq!(
            gainit_choose_window_segment(4, |address| bus.read_word(address)),
            Some(0xD000),
            "EMS page-frame RAM must block C000h-CFFFFh from being reused by GA."
        );
    }

    #[test]
    fn gainit_window_probe_treats_umb_region_as_occupied_for_128k_window() {
        let mut bus = Pc9801Bus::<NoTrace>::new(MachineModel::PC9801RA, CpuMode::Low, 48000);

        assert_eq!(
            gainit_choose_window_segment(32, |address| bus.read_word(address)),
            Some(0xC000)
        );

        bus.memory.enable_umb_region(None);

        assert_eq!(
            gainit_choose_window_segment(32, |address| bus.read_word(address)),
            None,
            "A 128 KB GA window cannot fit once UMB occupies C0000h-DFFFFh"
        );
    }

    #[test]
    fn umb_region_overrides_hle_expansion_rom_overlay_reads() {
        let mut bus = Pc9801Bus::<NoTrace>::new(MachineModel::PC9821AP, CpuMode::Low, 48000);
        let geometry = HddGeometry {
            cylinders: 1,
            heads: 1,
            sectors_per_track: 1,
            sector_size: 512,
        };
        let image = HddImage::from_raw(geometry, HddFormat::Hdi, vec![0; 512]);
        bus.insert_hdd(0, image, None);

        bus.write_byte(0xD8000, 0x5A);
        assert_ne!(
            bus.read_byte(0xD8000),
            0x5A,
            "Before UMBs are enabled, the IDE HLE ROM overlay owns D8000h."
        );

        bus.memory.enable_umb_region(None);
        bus.write_byte(0xD8000, 0xA5);

        assert_eq!(
            bus.read_byte(0xD8000),
            0xA5,
            "After UMBs are enabled, D8000h must read the RAM page DOS writes."
        );
    }

    #[test]
    fn render_display_frame_uses_active_display_page_for_graphics() {
        let mut bus = Pc9801Bus::<NoTrace>::new(MachineModel::PC9801VM, CpuMode::Low, 48000);

        // Enable global display (mode1 bit 7), 16-color/analog palette (mode2 bit 0),
        // and graphics display.
        bus.display_control.state.video_mode = 0x80;
        bus.display_control.state.mode2 |= 0x01;
        bus.gdc_slave.state.display_enabled = true;
        bus.gdc_slave.state.pitch = 40;
        bus.gdc_slave.state.scroll[0].line_count = 400;
        bus.gdc_slave.state.lines_per_row = 1;
        // palette[2] = red. With only the R plane bit set, graphics_color resolves
        // to (R<<1) = 2.
        bus.palette.state.analog[2] = [0x00, 0x0F, 0x00];

        // Page 0: top-left pixel reads bit 7 of R-plane, set to 1.
        bus.memory.state.graphics_vram[0x8000] = 0x80;

        bus.render_display_frame();
        let fb = bus.display_framebuffer();
        assert_eq!(&fb[0..4], &[0xFF, 0x00, 0x00, 0xFF], "page 0 red pixel");

        // Switch display page to 1 - top-left should now read page 1 R-plane, which is 0.
        bus.io_write_byte(0xA4, 0x01);
        bus.render_display_frame();
        let fb = bus.display_framebuffer();
        assert_eq!(&fb[0..4], &[0x00, 0x00, 0x00, 0xFF], "page 1 black pixel");
    }

    #[test]
    fn a_display_page_written_after_the_rise_of_vsync_shows_in_the_next_frame() {
        const RED: [u8; 4] = [0xFF, 0x00, 0x00, 0xFF];
        const BLACK: [u8; 4] = [0x00, 0x00, 0x00, 0xFF];

        let mut bus = Pc9801Bus::<NoTrace>::new(MachineModel::PC9801VM, CpuMode::Low, 48000);
        bus.display_control.state.video_mode = 0x80;
        bus.display_control.state.mode2 |= 0x01;
        bus.gdc_slave.state.display_enabled = true;
        bus.gdc_slave.state.pitch = 40;
        bus.gdc_slave.state.scroll[0].line_count = 400;
        bus.gdc_slave.state.lines_per_row = 1;
        bus.palette.state.analog[2] = [0x00, 0x0F, 0x00];
        bus.memory.state.graphics_vram[0x8000] = 0x80;

        let fire_cycle = |bus: &Pc9801Bus<NoTrace>, event: Event98| {
            bus.scheduler.state.fire_cycles[event as usize].expect("the event is scheduled")
        };
        let vsync_cycle = fire_cycle(&bus, Event98::GdcVsync);
        Bus::set_current_cycle(&mut bus, vsync_cycle);
        let interrupt_cycle = fire_cycle(&bus, Event98::GdcVsyncInterrupt);
        assert!(interrupt_cycle > vsync_cycle);

        bus.io_write_byte(0xA4, 0x01);
        Bus::set_current_cycle(&mut bus, interrupt_cycle);
        assert_eq!(
            &bus.display_framebuffer()[0..4],
            &RED,
            "frame of the old page"
        );

        let next_frame_cycle = fire_cycle(&bus, Event98::GdcDisplayStart);
        Bus::set_current_cycle(&mut bus, next_frame_cycle);
        let next_vsync_cycle = fire_cycle(&bus, Event98::GdcVsync);
        Bus::set_current_cycle(&mut bus, next_vsync_cycle);
        assert_eq!(
            &bus.display_framebuffer()[0..4],
            &BLACK,
            "frame of the new page"
        );
    }

    #[test]
    fn line_doubling_selects_gap_raster_and_survives_state_restore() {
        const RED: [u8; 4] = [0xFF, 0x00, 0x00, 0xFF];
        const BLACK: [u8; 4] = [0x00, 0x00, 0x00, 0xFF];
        const GAP_RASTER_OFFSET: usize = 640 * 4;

        let mut bus = Pc9801Bus::<NoTrace>::new(MachineModel::PC9801VM, CpuMode::Low, 48000);
        bus.display_control.state.video_mode = 0x80;
        bus.display_control.state.mode2 |= 0x01;
        bus.gdc_slave.state.display_enabled = true;
        bus.gdc_slave.state.pitch = 40;
        bus.gdc_slave.state.scroll[0].line_count = 400;
        bus.gdc_slave.state.lines_per_row = 2;
        bus.palette.state.analog[2] = [0x00, 0x0F, 0x00];
        bus.memory.state.graphics_vram[0x8000] = 0x80;

        let gap_raster_pixel = |bus: &mut Pc9801Bus<NoTrace>| -> [u8; 4] {
            bus.render_display_frame();
            let framebuffer = bus.display_framebuffer();
            assert_eq!(&framebuffer[0..4], &RED, "picture raster");
            framebuffer[GAP_RASTER_OFFSET..GAP_RASTER_OFFSET + 4]
                .try_into()
                .expect("four pixel bytes")
        };

        assert_eq!(gap_raster_pixel(&mut bus), RED, "auto with 08h");
        bus.io_write_byte(0x68, 0x09);
        assert_eq!(gap_raster_pixel(&mut bus), BLACK, "auto with 09h");
        bus.set_line_doubling(LineDoubling::On);
        assert_eq!(gap_raster_pixel(&mut bus), RED, "on with 09h");
        bus.io_write_byte(0x68, 0x08);
        bus.set_line_doubling(LineDoubling::Off);
        assert_eq!(gap_raster_pixel(&mut bus), BLACK, "off with 08h");

        let state = bus
            .capture_runtime_state()
            .expect("capture of the bus state");
        bus.set_line_doubling(LineDoubling::On);
        bus.restore_runtime_state(state)
            .expect("restore of the bus state");
        assert_eq!(bus.line_doubling, LineDoubling::On);
        assert_eq!(gap_raster_pixel(&mut bus), RED, "on after restore");
    }

    #[test]
    fn compose_halfwidth_font_address_follows_8x16_6x8_and_attr_bit0_contract() {
        let char_code = 0x34;
        let glyph_y = 13;
        let attr_with_bit4 = 0x10;
        let attr_without_bit4 = 0x00;

        // 8x16 mode, attr semigraphics disabled: bit4 is vertical-line attribute, not semigraphics.
        assert_eq!(
            compose_halfwidth_font_address(0x08, attr_with_bit4, char_code, glyph_y),
            0x80000 + 0x34 * 16 + 13
        );
        assert_eq!(
            compose_halfwidth_font_address(0x08, attr_without_bit4, char_code, glyph_y),
            0x80000 + 0x34 * 16 + 13
        );

        // 8x16 mode, attr semigraphics enabled: bit4 selects chargraph16 bank.
        assert_eq!(
            compose_halfwidth_font_address(0x09, attr_with_bit4, char_code, glyph_y),
            0x81000 + 0x34 * 16 + 13
        );
        assert_eq!(
            compose_halfwidth_font_address(0x09, attr_without_bit4, char_code, glyph_y),
            0x80000 + 0x34 * 16 + 13
        );

        // 6x8 mode halves glyph line index.
        assert_eq!(
            compose_halfwidth_font_address(0x00, attr_with_bit4, char_code, glyph_y),
            0x82000 + 0x34 * 16 + 6
        );
        assert_eq!(
            compose_halfwidth_font_address(0x01, attr_with_bit4, char_code, glyph_y),
            0x82000 + 0x34 * 16 + 8 + 6
        );
    }

    #[test]
    fn e_plane_read_takes_the_vram_wait_states() {
        let mut bus = Pc9801Bus::<NoTrace>::new(MachineModel::PC9801VM, CpuMode::Low, 48000);
        bus.set_graphics_extension_enabled(true);
        bus.io_write_byte(0x6A, 0x01);

        bus.drain_wait_cycles();
        let _ = bus.read_byte(0xE0000);
        assert_eq!(
            bus.drain_wait_cycles(),
            10,
            "an E-plane read takes the VRAM wait states"
        );
    }

    #[test]
    fn e_plane_write_takes_the_vram_wait_states() {
        let mut bus = Pc9801Bus::<NoTrace>::new(MachineModel::PC9801VM, CpuMode::Low, 48000);
        bus.set_graphics_extension_enabled(true);
        bus.io_write_byte(0x6A, 0x01);

        bus.drain_wait_cycles();
        bus.write_byte(0xE0000, 0x42);
        assert_eq!(
            bus.drain_wait_cycles(),
            8,
            "an E-plane write takes the VRAM wait states"
        );
    }

    #[test]
    fn access_page_selects_vram_bank_for_cpu_writes() {
        let mut bus = Pc9801Bus::<NoTrace>::new(MachineModel::PC9801VM, CpuMode::Low, 48000);

        // Write to page 0 (default).
        bus.write_byte(0xA8000, 0xAA);
        assert_eq!(bus.memory.state.graphics_vram[0], 0xAA);

        // Switch to page 1 via port 0xA6.
        bus.io_write_byte(0xA6, 0x01);
        bus.write_byte(0xA8000, 0xBB);

        // Page 0 unchanged, page 1 written.
        assert_eq!(bus.memory.state.graphics_vram[0], 0xAA);
        let page1_base = super::GRAPHICS_PAGE_SIZE_BYTES;
        assert_eq!(bus.memory.state.graphics_vram[page1_base], 0xBB);
    }

    #[test]
    fn access_page_selects_vram_bank_for_cpu_reads() {
        let mut bus = Pc9801Bus::<NoTrace>::new(MachineModel::PC9801VM, CpuMode::Low, 48000);

        let page1_base = super::GRAPHICS_PAGE_SIZE_BYTES;
        bus.memory.state.graphics_vram[0] = 0x11;
        bus.memory.state.graphics_vram[page1_base] = 0x22;

        assert_eq!(bus.read_byte(0xA8000), 0x11);

        bus.io_write_byte(0xA6, 0x01);
        assert_eq!(bus.read_byte(0xA8000), 0x22);

        bus.io_write_byte(0xA6, 0x00);
        assert_eq!(bus.read_byte(0xA8000), 0x11);
    }

    #[test]
    fn access_page_selects_e_plane_bank() {
        let mut bus = Pc9801Bus::<NoTrace>::new(MachineModel::PC9801VM, CpuMode::Low, 48000);
        bus.display_control.state.mode2 |= 0x01;
        bus.set_graphics_extension_enabled(true);

        let e_page1_base = super::E_PLANE_PAGE_SIZE_BYTES;
        bus.memory.state.e_plane_vram[0] = 0x33;
        bus.memory.state.e_plane_vram[e_page1_base] = 0x44;

        assert_eq!(bus.read_byte(0xE0000), 0x33);

        bus.io_write_byte(0xA6, 0x01);
        assert_eq!(bus.read_byte(0xE0000), 0x44);

        bus.write_byte(0xE0000, 0x55);
        assert_eq!(bus.memory.state.e_plane_vram[e_page1_base], 0x55);
        assert_eq!(bus.memory.state.e_plane_vram[0], 0x33);
    }

    #[test]
    fn ram_window_default_identity() {
        let bus = Pc9801Bus::<NoTrace>::new(MachineModel::PC9801RA, CpuMode::Low, 48000);
        assert_eq!(bus.ram_window, 0x08);
    }

    #[test]
    fn ram_window_remaps_to_extended_ram() {
        let mut bus = Pc9801Bus::<NoTrace>::new(MachineModel::PC9801RA, CpuMode::Low, 48000);
        // Set RAM window to 0x10 -> physical base 0x100000 (1 MB).
        bus.ram_window = 0x10;
        // Write via remapped window.
        bus.write_byte_with_access_page(0x80000, 0xAB);
        // Should land in extended RAM at offset 0.
        assert_eq!(bus.memory.state.extended_ram[0], 0xAB);
        // Read back via remapped window.
        assert_eq!(bus.read_byte_with_access_page(0x80000), 0xAB);
        // Original RAM at 0x80000 should be untouched.
        assert_eq!(bus.memory.state.ram[0x80000], 0x00);
    }

    /// Asserts that the reset fetch of the 80286 reads the ROM bytes at FFFF0 through FFFFF,
    /// with A20 masked and with A20 enabled.
    fn assert_reset_fetch_reads_the_bios_rom(bus: &mut Pc9801Bus<NoTrace>) {
        let expected: Vec<u16> = (0xFFFF0..0x100000)
            .step_by(2)
            .map(|address| bus.read_word(address))
            .collect();
        assert!(expected.iter().any(|&word| word != 0xFFFF));
        for a20_enabled in [false, true] {
            bus.a20_enabled = a20_enabled;
            let fetched: Vec<u16> = (0xFFFFF0..0x1000000)
                .step_by(2)
                .map(|address| bus.fetch_opcode_word(address))
                .collect();
            assert_eq!(fetched, expected, "A20 enabled {a20_enabled}");
        }
        bus.a20_enabled = false;
        assert_eq!(bus.read_word(0xEFFFF0), expected[0]);
    }

    #[test]
    fn vx_reset_fetch_reads_the_hle_bios() {
        let mut bus = Pc9801Bus::<NoTrace>::new(MachineModel::PC9801VX, CpuMode::High, 48000);
        assert_reset_fetch_reads_the_bios_rom(&mut bus);
    }

    #[test]
    fn vx_reset_fetch_reads_a_dual_bank_rom_set() {
        let mut bus = Pc9801Bus::<NoTrace>::new(MachineModel::PC9801VX, CpuMode::High, 48000);
        let mut image = vec![0u8; 0x30000];
        for (offset, byte) in image.iter_mut().enumerate() {
            *byte = (offset ^ (offset >> 8) ^ (offset >> 16)) as u8;
        }
        bus.load_bios_rom(&image);
        assert_reset_fetch_reads_the_bios_rom(&mut bus);
        assert_eq!(bus.read_byte(0xFFFFFF), image[0x17FFF]);
    }

    fn create_pc9821_bus() -> Pc9801Bus<NoTrace> {
        let mut bus = Pc9801Bus::<NoTrace>::new(MachineModel::PC9821AS, CpuMode::Low, 48000);
        bus.display_control.state.mode2 |= 0x01 | 0x08;
        bus.set_graphics_extension_enabled(true);
        bus
    }

    fn enable_pegc(bus: &mut Pc9801Bus<NoTrace>) {
        bus.io_write_byte(0x6A, 0x21);
    }

    fn disable_pegc(bus: &mut Pc9801Bus<NoTrace>) {
        bus.io_write_byte(0x6A, 0x20);
    }

    #[test]
    fn pegc_port_6a_0x21_enables_256_color() {
        let mut bus = create_pc9821_bus();
        assert!(!bus.pegc.is_256_color_active());
        enable_pegc(&mut bus);
        assert!(bus.pegc.is_256_color_active());
    }

    #[test]
    fn pegc_port_6a_0x20_disables_256_color() {
        let mut bus = create_pc9821_bus();
        enable_pegc(&mut bus);
        assert!(bus.pegc.is_256_color_active());
        disable_pegc(&mut bus);
        assert!(!bus.pegc.is_256_color_active());
    }

    #[test]
    fn pegc_port_6a_screen_mode() {
        let mut bus = create_pc9821_bus();
        bus.io_write_byte(0x6A, 0x69);
        assert_eq!(
            bus.pegc.state.screen_mode,
            device::pegc::PegcScreenMode::OneScreen
        );
        bus.io_write_byte(0x6A, 0x68);
        assert_eq!(
            bus.pegc.state.screen_mode,
            device::pegc::PegcScreenMode::TwoScreen
        );
    }

    #[test]
    fn pegc_port_6a_ignored_on_non_9821() {
        let mut bus = Pc9801Bus::<NoTrace>::new(MachineModel::PC9801RA, CpuMode::Low, 48000);
        bus.io_write_byte(0x6A, 0x21);
        assert!(!bus.pegc.is_256_color_active());
    }

    #[test]
    fn pegc_e0000_routes_to_mmio_when_active() {
        let mut bus = create_pc9821_bus();
        enable_pegc(&mut bus);

        bus.write_byte(0xE0004, 0x05);
        assert_eq!(bus.pegc.state.bank_a8, 0x05);
        assert_eq!(bus.read_byte(0xE0004), 0x05);
    }

    #[test]
    fn pegc_e0000_routes_to_e_plane_when_inactive() {
        let mut bus = create_pc9821_bus();

        bus.memory.state.e_plane_vram[0] = 0xAB;
        assert_eq!(bus.read_byte(0xE0000), 0xAB);

        enable_pegc(&mut bus);
        assert_ne!(bus.read_byte(0xE0000), 0xAB);

        disable_pegc(&mut bus);
        assert_eq!(bus.read_byte(0xE0000), 0xAB);
    }

    #[test]
    fn pegc_a8000_routes_to_pegc_vram_when_active() {
        let mut bus = create_pc9821_bus();
        enable_pegc(&mut bus);

        bus.write_byte(0xA8000, 0x42);
        assert_eq!(bus.memory.state.pegc_vram.as_ref().unwrap()[0], 0x42);
        assert_eq!(bus.read_byte(0xA8000), 0x42);
    }

    #[test]
    fn pegc_b0000_routes_to_pegc_vram_when_active() {
        let mut bus = create_pc9821_bus();
        enable_pegc(&mut bus);

        bus.pegc.state.bank_b0 = 1;
        bus.write_byte(0xB0000, 0x77);
        assert_eq!(bus.memory.state.pegc_vram.as_ref().unwrap()[0x8000], 0x77);
        assert_eq!(bus.read_byte(0xB0000), 0x77);
    }

    #[test]
    fn pegc_grcg_bypassed_when_active() {
        let mut bus = create_pc9821_bus();
        enable_pegc(&mut bus);

        bus.grcg.write_mode(0x80);
        bus.grcg.write_tile(0xFF);
        bus.grcg.write_tile(0xFF);
        bus.grcg.write_tile(0xFF);
        bus.grcg.write_tile(0xFF);

        bus.write_byte(0xA8000, 0x42);

        assert_eq!(bus.memory.state.pegc_vram.as_ref().unwrap()[0], 0x42);
        assert_eq!(bus.memory.state.graphics_vram[0], 0x00);
    }

    #[test]
    fn pegc_flat_access_f00000() {
        let mut bus = create_pc9821_bus();
        enable_pegc(&mut bus);
        bus.a20_enabled = true;

        bus.write_word(0xE0102, 0x0001);
        assert!(bus.pegc.is_upper_vram_enabled());

        bus.write_byte(0xF00000, 0xAA);
        assert_eq!(bus.memory.state.pegc_vram.as_ref().unwrap()[0], 0xAA);
        assert_eq!(bus.read_byte(0xF00000), 0xAA);

        bus.write_byte(0xF7FFFF, 0xBB);
        assert_eq!(bus.memory.state.pegc_vram.as_ref().unwrap()[0x7FFFF], 0xBB);
    }

    #[test]
    fn pegc_flat_access_disabled_by_default() {
        let mut bus = create_pc9821_bus();
        enable_pegc(&mut bus);
        bus.a20_enabled = true;

        bus.memory.state.pegc_vram.as_mut().unwrap()[0] = 0xCC;

        let value = bus.read_byte(0xF00000);
        assert_eq!(value, 0xFF);
    }

    #[test]
    fn pegc_palette_ports_route_to_pegc_when_active() {
        let mut bus = create_pc9821_bus();
        enable_pegc(&mut bus);

        bus.io_write_byte(0xA8, 100);
        bus.io_write_byte(0xAA, 0x11);
        bus.io_write_byte(0xAC, 0x22);
        bus.io_write_byte(0xAE, 0x33);

        assert_eq!(bus.pegc.state.palette_index, 100);
        assert_eq!(bus.pegc.state.palette_256[100], [0x11, 0x22, 0x33]);
    }

    #[test]
    fn pegc_palette_ports_route_to_analog_when_inactive() {
        let mut bus = create_pc9821_bus();

        bus.io_write_byte(0xA8, 5);
        bus.io_write_byte(0xAA, 0x0A);

        assert_eq!(bus.palette.state.index, 5);
        assert_eq!(bus.palette.state.analog[5][0], 0x0A);
    }

    #[test]
    fn pegc_b8000_falls_through_to_graphics_vram() {
        let mut bus = create_pc9821_bus();
        enable_pegc(&mut bus);

        let page_base = bus.access_page_index() * super::GRAPHICS_PAGE_SIZE_BYTES;
        bus.memory.state.graphics_vram[page_base + (0xB8000 - 0xA8000)] = 0xCD;

        assert_eq!(bus.read_byte(0xB8000), 0xCD);
    }

    #[test]
    fn pegc_b7fff_routes_to_pegc_vram() {
        let mut bus = create_pc9821_bus();
        enable_pegc(&mut bus);

        bus.write_byte(0xB7FFF, 0xAB);
        assert_eq!(bus.read_byte(0xB7FFF), 0xAB);

        let vram = bus.memory.state.pegc_vram.as_ref().unwrap();
        assert_eq!(vram[0x7FFF], 0xAB);
    }

    #[test]
    fn pegc_palette_read_256_color_mode() {
        let mut bus = create_pc9821_bus();
        enable_pegc(&mut bus);

        bus.io_write_byte(0xA8, 42);
        bus.io_write_byte(0xAA, 0x11);
        bus.io_write_byte(0xAC, 0x22);
        bus.io_write_byte(0xAE, 0x33);

        bus.io_write_byte(0xA8, 42);
        assert_eq!(bus.io_read_byte(0xA8), 42);
        assert_eq!(bus.io_read_byte(0xAA), 0x11);
        assert_eq!(bus.io_read_byte(0xAC), 0x22);
        assert_eq!(bus.io_read_byte(0xAE), 0x33);
    }

    #[test]
    fn pegc_palette_read_analog_mode() {
        let mut bus = create_pc9821_bus();

        bus.io_write_byte(0xA8, 5);
        bus.io_write_byte(0xAA, 0x0A);
        bus.io_write_byte(0xAC, 0x0B);
        bus.io_write_byte(0xAE, 0x0C);

        assert_eq!(bus.io_read_byte(0xA8), 5);
        assert_eq!(bus.io_read_byte(0xAA), 0x0A);
        assert_eq!(bus.io_read_byte(0xAC), 0x0B);
        assert_eq!(bus.io_read_byte(0xAE), 0x0C);
    }

    #[test]
    fn pegc_port_6a_0x21_blocked_without_mode2_bit3() {
        let mut bus = Pc9801Bus::<NoTrace>::new(MachineModel::PC9821AS, CpuMode::Low, 48000);
        bus.display_control.state.mode2 |= 0x01;
        bus.set_graphics_extension_enabled(true);
        bus.io_write_byte(0x6A, 0x21);
        assert!(!bus.pegc.is_256_color_active());
    }

    #[test]
    fn pegc_flat_access_fff00000_mirror() {
        let mut bus = create_pc9821_bus();
        enable_pegc(&mut bus);
        bus.a20_enabled = true;

        bus.write_word(0xE0102, 0x0001);
        assert!(bus.pegc.is_upper_vram_enabled());

        bus.write_byte(0xFFF00000, 0xDD);
        assert_eq!(bus.memory.state.pegc_vram.as_ref().unwrap()[0], 0xDD);
        assert_eq!(bus.read_byte(0xFFF00000), 0xDD);
        assert_eq!(bus.read_byte(0xF00000), 0xDD);
    }

    #[test]
    fn pegc_flat_access_disabled_returns_0xff() {
        let mut bus = create_pc9821_bus();
        enable_pegc(&mut bus);
        bus.a20_enabled = true;

        bus.memory.state.pegc_vram.as_mut().unwrap()[0] = 0xCC;
        assert_eq!(bus.read_byte(0xF00000), 0xFF);
        assert_eq!(bus.read_byte(0xFFF00000), 0xFF);
    }

    #[test]
    fn pegc_port_09a0_readback_256_color_status() {
        let mut bus = create_pc9821_bus();

        bus.io_write_byte(0x09A0, 0x0A);
        assert_eq!(bus.io_read_byte(0x09A0), 0);

        enable_pegc(&mut bus);
        bus.io_write_byte(0x09A0, 0x0A);
        assert_eq!(bus.io_read_byte(0x09A0), 1);

        disable_pegc(&mut bus);
        bus.io_write_byte(0x09A0, 0x0A);
        assert_eq!(bus.io_read_byte(0x09A0), 0);
    }

    #[test]
    fn pegc_port_09a0_readback_screen_mode() {
        let mut bus = create_pc9821_bus();

        bus.io_write_byte(0x09A0, 0x0D);
        assert_eq!(bus.io_read_byte(0x09A0), 0);

        bus.io_write_byte(0x6A, 0x69);
        bus.io_write_byte(0x09A0, 0x0D);
        assert_eq!(bus.io_read_byte(0x09A0), 1);

        bus.io_write_byte(0x6A, 0x68);
        bus.io_write_byte(0x09A0, 0x0D);
        assert_eq!(bus.io_read_byte(0x09A0), 0);
    }

    #[test]
    fn pegc_plane_mode_drawing_page_offset() {
        let mut bus = create_pc9821_bus();
        enable_pegc(&mut bus);
        bus.write_byte(0xE0100, 0x01);

        bus.pegc.state.rop_register = 0x0100;
        bus.pegc.state.write_mask = 0xFFFF;
        bus.pegc.state.block_length = 0x0FFF;
        bus.pegc.state.data_select = 1;

        bus.display_control.write_access_page(1);

        bus.write_word(0xA8000, 0xFFFF);

        let vram = bus.memory.state.pegc_vram.as_ref().unwrap();
        assert_ne!(
            vram[0x40000], 0,
            "page 1 at offset 0x40000 should be written"
        );
        assert_eq!(vram[0], 0, "page 0 at offset 0 should be untouched");
    }

    #[test]
    fn pegc_mmio_word_write_pattern_register() {
        let mut bus = create_pc9821_bus();
        enable_pegc(&mut bus);

        bus.write_word(0xE0120, 0xBEEF);

        assert_eq!(bus.pegc.state.pattern_data[0], 0xEF);
        assert_eq!(bus.pegc.state.pattern_data[1], 0xBE);
    }

    #[test]
    fn pegc_mmio_word_read_pattern_register() {
        let mut bus = create_pc9821_bus();
        enable_pegc(&mut bus);

        bus.pegc.state.pattern_data[0] = 0xEF;
        bus.pegc.state.pattern_data[1] = 0xBE;

        let value = bus.read_word(0xE0120);
        assert_eq!(value, 0xBEEF);
    }

    #[test]
    fn pegc_mmio_word_write_mode_register() {
        let mut bus = create_pc9821_bus();
        enable_pegc(&mut bus);

        bus.write_word(0xE0100, 0x0001);
        assert!(bus.pegc.is_plane_mode());

        bus.write_word(0xE0100, 0x0000);
        assert!(bus.pegc.is_packed_pixel_mode());
    }

    #[test]
    fn pegc_port_09a0_readback_vram_access_mode() {
        let mut bus = create_pc9821_bus();
        enable_pegc(&mut bus);

        bus.io_write_byte(0x09A0, 0x0B);
        assert_eq!(bus.io_read_byte(0x09A0), 1);

        bus.write_word(0xE0100, 0x0001);
        bus.io_write_byte(0x09A0, 0x0B);
        assert_eq!(bus.io_read_byte(0x09A0), 0);

        bus.write_word(0xE0100, 0x0000);
        bus.io_write_byte(0x09A0, 0x0B);
        assert_eq!(bus.io_read_byte(0x09A0), 1);
    }

    #[test]
    fn pegc_port_a4_blocked_in_one_screen_mode() {
        let mut bus = create_pc9821_bus();

        bus.io_write_byte(0xA4, 1);
        assert_eq!(bus.display_control.state.display_page, 1);

        bus.io_write_byte(0x6A, 0x69);
        bus.io_write_byte(0xA4, 0);
        assert_eq!(
            bus.display_control.state.display_page, 1,
            "write should be blocked in OneScreen mode"
        );

        bus.io_write_byte(0x6A, 0x68);
        bus.io_write_byte(0xA4, 0);
        assert_eq!(
            bus.display_control.state.display_page, 0,
            "write should succeed in TwoScreen mode"
        );
    }

    #[test]
    fn pegc_port_09a0_includes_gdc_clock2_bit() {
        let mut bus = create_pc9821_bus();
        enable_pegc(&mut bus);

        bus.io_write_byte(0x09A0, 0x0A);
        assert_eq!(bus.io_read_byte(0x09A0), 0x01, "PEGC active, no clock");

        bus.io_write_byte(0x6A, 0x85);
        bus.io_write_byte(0x09A0, 0x0A);
        assert_eq!(bus.io_read_byte(0x09A0), 0x03, "PEGC active + GDC CLOCK-2");

        bus.io_write_byte(0x6A, 0x84);
        bus.io_write_byte(0x09A0, 0x0A);
        assert_eq!(bus.io_read_byte(0x09A0), 0x01, "clock cleared, PEGC only");

        bus.io_write_byte(0x6A, 0x85);
        bus.io_write_byte(0x09A0, 0x04);
        let result = bus.io_read_byte(0x09A0);
        assert_eq!(
            result & 0x02,
            0x02,
            "GDC CLOCK-2 bit ORed into index 0x04 readback"
        );
    }

    /// A CPU memory access of the inlined path tests.
    #[derive(Debug, Clone, Copy)]
    enum CpuMemoryAccess {
        ReadByte,
        FetchByte,
        ReadWord,
        FetchWord,
        ReadDword,
        FetchDword,
        WriteByte,
        WriteWord,
        WriteDword,
    }

    const CPU_MEMORY_ACCESSES: [CpuMemoryAccess; 9] = [
        CpuMemoryAccess::WriteByte,
        CpuMemoryAccess::WriteWord,
        CpuMemoryAccess::WriteDword,
        CpuMemoryAccess::ReadByte,
        CpuMemoryAccess::FetchByte,
        CpuMemoryAccess::ReadWord,
        CpuMemoryAccess::FetchWord,
        CpuMemoryAccess::ReadDword,
        CpuMemoryAccess::FetchDword,
    ];

    /// Cycles between two accesses of the inlined path tests.
    const CPU_ACCESS_SPACING_CYCLES: u64 = 5;

    /// Runs `access` at `address` through the CPU entry points of the bus and returns the
    /// value of a read or zero for a write.
    fn run_inlined_access(
        bus: &mut Pc9801Bus<AccessTrace>,
        access: CpuMemoryAccess,
        address: u32,
        value: u32,
    ) -> u32 {
        match access {
            CpuMemoryAccess::ReadByte => u32::from(Bus::read_byte(bus, address)),
            CpuMemoryAccess::FetchByte => u32::from(Bus::fetch_opcode_byte(bus, address)),
            CpuMemoryAccess::ReadWord => u32::from(Bus::read_word(bus, address)),
            CpuMemoryAccess::FetchWord => u32::from(Bus::fetch_opcode_word(bus, address)),
            CpuMemoryAccess::ReadDword => Bus::read_dword(bus, address),
            CpuMemoryAccess::FetchDword => Bus::fetch_opcode_dword(bus, address),
            CpuMemoryAccess::WriteByte => {
                Bus::write_byte(bus, address, value as u8);
                0
            }
            CpuMemoryAccess::WriteWord => {
                Bus::write_word(bus, address, value as u16);
                0
            }
            CpuMemoryAccess::WriteDword => {
                Bus::write_dword(bus, address, value);
                0
            }
        }
    }

    /// Runs `access` at `address` through the full bus path and returns the value of a read
    /// or zero for a write.
    fn run_full_bus_access(
        bus: &mut Pc9801Bus<AccessTrace>,
        access: CpuMemoryAccess,
        address: u32,
        value: u32,
    ) -> u32 {
        match access {
            CpuMemoryAccess::ReadByte => {
                u32::from(bus.read_byte_for_cpu_from_bus::<false>(address))
            }
            CpuMemoryAccess::FetchByte => {
                u32::from(bus.read_byte_for_cpu_from_bus::<true>(address))
            }
            CpuMemoryAccess::ReadWord => {
                u32::from(bus.read_word_for_cpu_from_bus::<false>(address))
            }
            CpuMemoryAccess::FetchWord => {
                u32::from(bus.read_word_for_cpu_from_bus::<true>(address))
            }
            CpuMemoryAccess::ReadDword => bus.read_dword_for_cpu_from_bus::<false>(address),
            CpuMemoryAccess::FetchDword => bus.read_dword_for_cpu_from_bus::<true>(address),
            CpuMemoryAccess::WriteByte => {
                bus.write_byte_to_bus(address, value as u8);
                0
            }
            CpuMemoryAccess::WriteWord => {
                bus.write_word_to_bus(address, value as u16);
                0
            }
            CpuMemoryAccess::WriteDword => {
                bus.write_dword_to_bus(address, value);
                0
            }
        }
    }

    /// Creates a bus of `machine_model` for the inlined path tests. The PC-9821AP gets a
    /// GA-1280A for its flat aperture at F00000h.
    fn inlined_path_bus(machine_model: MachineModel, a20_enabled: bool) -> Pc9801Bus<AccessTrace> {
        let mut bus = Pc9801Bus::new_with_trace_sink(
            machine_model,
            CpuMode::High,
            48_000,
            AccessTrace::default(),
        );
        if machine_model == MachineModel::PC9821AP {
            bus.install_ga1280a();
        }
        bus.a20_enabled = a20_enabled;
        bus
    }

    /// Runs every CPU memory access at each of `addresses` on two buses of `machine_model`,
    /// once through the CPU entry points and once through the full bus path, with an empty
    /// bus cycle latch and after a display memory write. Asserts equal values, drained wait
    /// cycles, trace events and memory.
    fn assert_inlined_path_matches_full_bus_path(
        machine_model: MachineModel,
        a20_enabled: bool,
        addresses: &[u32],
    ) {
        let mut inlined = inlined_path_bus(machine_model, a20_enabled);
        let mut full = inlined_path_bus(machine_model, a20_enabled);
        let mut value = 0x1234_5678u32;
        for &address in addresses {
            for access in CPU_MEMORY_ACCESSES {
                for after_display_write in [false, true] {
                    value = value.wrapping_mul(0x0101_0101).wrapping_add(0x9E37_79B9);
                    let context = format!(
                        "{machine_model:?} A20 {a20_enabled} {access:?} at {address:08X}h, \
                         after display write {after_display_write}"
                    );
                    if after_display_write {
                        Bus::write_byte(&mut inlined, 0xA8000, value as u8);
                        Bus::write_byte(&mut full, 0xA8000, value as u8);
                    }
                    let inlined_value = run_inlined_access(&mut inlined, access, address, value);
                    let full_value = run_full_bus_access(&mut full, access, address, value);
                    assert_eq!(inlined_value, full_value, "value: {context}");
                    let inlined_waits = Bus::drain_wait_cycles(&mut inlined);
                    let full_waits = Bus::drain_wait_cycles(&mut full);
                    assert_eq!(inlined_waits, full_waits, "wait cycles: {context}");
                    let next_cycle = Bus::current_cycle(&inlined)
                        + CPU_ACCESS_SPACING_CYCLES
                        + inlined_waits as u64;
                    Bus::set_current_cycle(&mut inlined, next_cycle);
                    Bus::set_current_cycle(&mut full, next_cycle);
                    assert_eq!(
                        inlined.tracer().accesses,
                        full.tracer().accesses,
                        "trace: {context}"
                    );
                }
            }
        }
        assert!(
            inlined.memory.state.ram == full.memory.state.ram,
            "{machine_model:?} A20 {a20_enabled}: main memory differs"
        );
        assert!(
            inlined.memory.extended_ram == full.memory.extended_ram,
            "{machine_model:?} A20 {a20_enabled}: extended RAM differs"
        );
    }

    #[test]
    fn inlined_memory_accesses_match_the_full_bus_path_at_their_range_boundaries() {
        for machine_model in [
            MachineModel::PC9801VX,
            MachineModel::PC9801RA,
            MachineModel::PC9821AS,
            MachineModel::PC9821AP,
        ] {
            let extended_ram_end = EXTENDED_RAM_START
                + inlined_path_bus(machine_model, true)
                    .memory
                    .extended_ram
                    .len() as u32;
            let addresses: Vec<u32> = (0x7FFFC..=0x8_0000)
                .chain(0x9FFFC..=0xA_0003)
                .chain(0xFFFFC..=0x10_0003)
                .chain(0xEF_FFFC..=0xF0_0003)
                .chain(extended_ram_end - 4..=extended_ram_end + 1)
                .chain(0xFFFF_FFFC..=0xFFFF_FFFF)
                .collect();
            for a20_enabled in [true, false] {
                assert_inlined_path_matches_full_bus_path(machine_model, a20_enabled, &addresses);
            }
        }
    }

    #[test]
    fn a_remapped_ram_window_area_takes_the_full_bus_path() {
        let mut bus = inlined_path_bus(MachineModel::PC9821AP, true);
        bus.memory.state.ram[0x8_0000] = 0x33;
        bus.memory.state.ram[0x8_0001] = 0x44;
        bus.memory.extended_ram[0] = 0x5A;
        assert_eq!(Bus::read_byte(&mut bus, 0x8_0000), 0x33);
        bus.io_write_byte(0x0461, 0x10);
        assert_eq!(Bus::read_byte(&mut bus, 0x8_0000), 0x5A);
        Bus::write_byte(&mut bus, 0x8_0001, 0xA5);
        assert_eq!(bus.memory.extended_ram[1], 0xA5);
        bus.io_write_byte(0x0461, RAM_WINDOW_IDENTITY);
        assert_eq!(Bus::read_byte(&mut bus, 0x8_0000), 0x33);
        assert_eq!(Bus::read_byte(&mut bus, 0x8_0001), 0x44);
    }

    #[test]
    fn word_and_dword_accesses_at_the_top_of_the_address_space_take_the_full_bus_path() {
        for a20_enabled in [true, false] {
            assert_inlined_path_matches_full_bus_path(
                MachineModel::PC9821AP,
                a20_enabled,
                &[0xFFFF_FFFD, 0xFFFF_FFFE, 0xFFFF_FFFF],
            );
        }
    }

    #[test]
    fn an_empty_bus_cycle_takes_the_wait_cycles_of_the_full_drain() {
        for machine_model in [MachineModel::PC9821AS, MachineModel::PC9821AP] {
            for current_cycle in [0, 1, 3, 50, 200] {
                for io_recovery_until in [0, 2, 10, 100] {
                    for display_floor_until in [0, 40, 300] {
                        let mut bus = Pc9801Bus::new(machine_model, CpuMode::High, 48_000);
                        bus.current_cycle = current_cycle;
                        bus.io_recovery_until = io_recovery_until;
                        bus.display_floor_until = display_floor_until;
                        let context = format!(
                            "{machine_model:?} cycle {current_cycle}, recovery until \
                             {io_recovery_until}, floor until {display_floor_until}"
                        );
                        assert!(bus.bus_cycles_are_empty(), "{context}");
                        let empty_wait_cycles = bus.empty_bus_cycle_wait_cycles();
                        assert_eq!(
                            empty_wait_cycles,
                            bus.take_bus_busy_wait_cycles(0),
                            "{context}"
                        );
                        assert!(bus.bus_cycles_are_empty(), "{context}");
                        assert_eq!(bus.display_floor_until, display_floor_until, "{context}");
                        assert_eq!(bus.io_recovery_until, io_recovery_until, "{context}");
                    }
                }
            }
        }
    }

    #[test]
    fn sasi_bios_transfers_report_hard_disk_activity() {
        let mut bus = Pc9801Bus::<NoTrace>::new(MachineModel::PC9801VM, CpuMode::High, 48000);
        bus.insert_hdd(0, device::disk::blank_hdd_image(HddSizeType::Mb5), None);
        assert!(bus.take_drive_activity().is_idle());

        assert_eq!(bus.hle_sasi_read_to_memory(0, 256, 0, 0x20000), 0x00);
        assert_eq!(
            bus.take_drive_activity(),
            DriveActivity {
                hard_disk: true,
                ..DriveActivity::default()
            }
        );
        assert_eq!(bus.hle_sasi_write_from_memory(0, 256, 0, 0x20000), 0x00);
        assert!(bus.take_drive_activity().hard_disk);
        assert!(bus.take_drive_activity().is_idle());
    }

    #[test]
    fn ide_and_cdrom_transfers_report_their_drive_types() {
        let mut bus = Pc9801Bus::<NoTrace>::new(MachineModel::PC9821AS, CpuMode::High, 48000);
        bus.insert_hdd(0, device::disk::blank_hdd_image(HddSizeType::IdeMb40), None);
        let cue = "FILE \"test.bin\" BINARY\n  TRACK 01 MODE1/2048\n    INDEX 01 00:00:00\n";
        bus.insert_cdrom(CdImage::from_cue(cue, vec![0; 2048 * 20]).unwrap());
        let state = bus
            .capture_runtime_state()
            .expect("capture of the bus state");
        bus.restore_runtime_state(state)
            .expect("restore of the bus state");
        assert!(bus.take_drive_activity().is_idle());

        assert_eq!(bus.hle_ide_read_to_memory(0, 512, 0, 0x20000), 0x00);
        assert_eq!(
            bus.take_drive_activity(),
            DriveActivity {
                hard_disk: true,
                ..DriveActivity::default()
            }
        );
        assert!(bus.ide.read_cdrom_boot_sector().is_some());
        assert_eq!(
            bus.take_drive_activity(),
            DriveActivity {
                cdrom: true,
                ..DriveActivity::default()
            }
        );
        bus.flush_all_hdds().expect("flush succeeds");
        bus.eject_cdrom();
        assert!(bus.take_drive_activity().is_idle());
    }

    /// Plays 10000 uneven audio steps and checks that no output frame is lost.
    fn assert_frames_follow_the_elapsed_time(create_bus: impl Fn() -> Pc9801Bus) {
        const STEPS: u64 = 10_000;
        for buffer_frames in [7, 240] {
            let mut bus = create_bus();
            let clock_hz = bus.automation_timebase().0;
            let buffer_cycles = clock_hz * buffer_frames / 48_000;
            let mut output = vec![0.0f32; 2 * buffer_frames as usize];
            let mut cycle = 0;
            let mut values = 0;
            for step in 0..STEPS {
                cycle += match step % 5 {
                    0 => 0,
                    1 => 1,
                    2 => 2 * buffer_cycles + step % 97,
                    _ => buffer_cycles + step % 89,
                };
                bus.set_current_cycle(cycle);
                values += bus.generate_audio_samples(1.0, &mut output);
            }
            loop {
                let count = bus.generate_audio_samples(1.0, &mut output);
                values += count;
                if count < output.len() {
                    break;
                }
            }
            assert_eq!(values as u64 / 2, cycle * 48_000 / clock_hz);
        }
    }

    #[test]
    fn audio_frames_follow_the_elapsed_time_of_uneven_steps() {
        assert_frames_follow_the_elapsed_time(|| {
            Pc9801Bus::new(MachineModel::PC9801VM, CpuMode::High, 48_000)
        });
    }

    /// Reload value of the tone, about 1 kHz to 2 kHz.
    const TONE_RELOAD: u16 = 998;

    /// Starts the tone of the beeper.
    fn start_tone(bus: &mut Pc9801Bus) {
        let [low, high] = TONE_RELOAD.to_le_bytes();
        bus.io_write_byte(0x77, 0x76);
        bus.io_write_byte(0x73, low);
        bus.io_write_byte(0x73, high);
        bus.io_write_byte(0x37, 0x06);
    }

    /// Closes the gate of the beeper.
    fn stop_tone(bus: &mut Pc9801Bus) {
        bus.io_write_byte(0x37, 0x07);
    }

    #[test]
    fn beeper_changes_take_effect_at_their_cycle() {
        const START_CYCLE: u64 = 12_345;
        const STOP_CYCLE: u64 = 123_457;
        const END_CYCLE: u64 = 150_001;
        let mut bus = Pc9801Bus::new(MachineModel::PC9801VM, CpuMode::High, 48_000);
        let mut beeper = Beeper::new(bus.beeper.kind(), bus.cycle_clock, bus.clocks.pit_clock_hz);
        bus.set_current_cycle(START_CYCLE);
        start_tone(&mut bus);
        beeper.set_pit_reload(u32::from(TONE_RELOAD), START_CYCLE);
        beeper.set_buzzer_enabled(true, START_CYCLE);
        bus.set_current_cycle(STOP_CYCLE);
        stop_tone(&mut bus);
        beeper.set_buzzer_enabled(false, STOP_CYCLE);
        bus.set_current_cycle(END_CYCLE);

        let mut output = vec![0.0; 8_192];
        let count = bus.generate_audio_samples(0.5, &mut output);
        let mut mixer = StereoMixer::default();
        let mut expected = vec![0.0; 8_192];
        mixer.open_block(bus.cycle_clock.time(END_CYCLE));
        beeper.write(&mut mixer);
        assert_eq!(count, mixer.read(0.5, &mut expected));
        assert_eq!(output, expected);
        assert!(output.iter().any(|sample| *sample < -0.2));
    }

    #[test]
    fn beeper_count_without_a_control_word_waits_for_its_boundary() {
        const RELOAD_CYCLE: u64 = 40_000;
        const END_CYCLE: u64 = 150_001;
        const NEXT_RELOAD: u16 = 700;
        for (control, boundary) in [
            (0x74, ReloadBoundary::Period),
            (0x76, ReloadBoundary::HalfPeriod),
            (0x7C, ReloadBoundary::Period),
            (0x7E, ReloadBoundary::HalfPeriod),
        ] {
            let mut bus = Pc9801Bus::new(MachineModel::PC9801VM, CpuMode::High, 48_000);
            let mut beeper =
                Beeper::new(bus.beeper.kind(), bus.cycle_clock, bus.clocks.pit_clock_hz);
            start_tone(&mut bus);
            let [low, high] = TONE_RELOAD.to_le_bytes();
            bus.io_write_byte(0x77, control);
            bus.io_write_byte(0x73, low);
            bus.io_write_byte(0x73, high);
            beeper.set_pit_reload(u32::from(TONE_RELOAD), 0);
            beeper.set_buzzer_enabled(true, 0);
            bus.set_current_cycle(RELOAD_CYCLE);
            let [low, high] = NEXT_RELOAD.to_le_bytes();
            bus.io_write_byte(0x73, low);
            bus.io_write_byte(0x73, high);
            beeper.defer_pit_reload(u32::from(NEXT_RELOAD), boundary, RELOAD_CYCLE);
            bus.set_current_cycle(END_CYCLE);

            let mut output = vec![0.0; 8_192];
            let count = bus.generate_audio_samples(0.5, &mut output);
            let mut mixer = StereoMixer::default();
            let mut expected = vec![0.0; 8_192];
            mixer.open_block(bus.cycle_clock.time(END_CYCLE));
            beeper.write(&mut mixer);
            assert_eq!(count, mixer.read(0.5, &mut expected));
            assert_eq!(output, expected, "control word {control:#04X}");
        }
    }

    /// Opens the gate of the beeper after `writes` to I/O ports and returns the left channel of
    /// the sound.
    fn beeper_frames(writes: &[(u16, u8)], count: usize) -> Vec<f32> {
        let mut bus = Pc9801Bus::<NoTrace>::new(MachineModel::PC9801VM, CpuMode::High, 48_000);
        for &(port, value) in writes.iter().chain(&[(0x37, 0x06)]) {
            bus.io_write_byte(port, value);
        }
        let mut frames = Vec::new();
        while frames.len() < count {
            let cycles = u64::from(bus.clocks.cpu_clock_hz) / 100;
            bus.set_current_cycle(bus.current_cycle + cycles);
            let mut output = [0.0; 4_096];
            let values = bus.generate_audio_samples(1.0, &mut output);
            frames.extend(output[..values].iter().step_by(2));
        }
        frames
    }

    #[test]
    fn beeper_counts_have_the_period_of_the_timer() {
        for (control, count, period_ticks) in [
            (0x76, 0x0000, 65_536),
            (0x74, 0x0000, 65_536),
            (0x77, 0x0000, 10_000),
            (0x77, 0x4000, 4_000),
        ] {
            let [low, high] = u16::to_le_bytes(count);
            let writes = [(0x77, control), (0x73, low), (0x73, high)];
            // The sound has a delay of 47 frames.
            let quarter_frame =
                |quarter: u64| (quarter * period_ticks * 12_000 / 2_457_600) as usize + 47;
            let frames = beeper_frames(&writes, quarter_frame(12));
            for half in 0..6 {
                let expected = if half % 2 == 0 { 0.5 } else { -0.5 };
                let sample = frames[quarter_frame(2 * half + 1)];
                assert!(
                    (sample - expected).abs() < 0.05,
                    "control {control:#04X}, count {count:#06X}, half {half}: {sample}"
                );
            }
        }
    }

    #[test]
    fn beeper_with_a_count_of_one_is_silent() {
        let frames = beeper_frames(&[(0x77, 0x76), (0x73, 0x01), (0x73, 0x00)], 4_800);
        assert!(frames.iter().all(|sample| *sample == 0.0));
    }

    /// Frames of the settled part of a sound.
    const SETTLED_FRAMES: usize = 4_800;

    /// Frequency of the sine wave in a stream of counts. The settled part holds 44 periods.
    const SINE_HERTZ: f64 = 440.0;

    /// Steps the counter tick by tick. Every count starts a low pulse, and `falls_at_write` selects
    /// the start of the pulse at the write or at the next tick. A capacitor removes the mean level.
    fn stepped_pulses(
        counts: &[(u64, u8)],
        clocks: [Clock; 2],
        pit_clock_hz: u32,
        falls_at_write: bool,
        end: u64,
    ) -> Vec<f32> {
        let [cycle_clock, pit_clock] = clocks;
        // The time constant is 1024 steps of about 25 us with a whole number of ticks.
        let decay = 1.0 / f64::from(1_024 * (pit_clock_hz / 40_000));
        let mut mixer = StereoMixer::default();
        mixer.open_block(cycle_clock.time(end));
        let end_tick = pit_clock.ticks_before(cycle_clock.time(end));
        let mut source = LevelSource::new(pit_clock);
        let mut counts = counts.iter().peekable();
        let (mut input, mut charge, mut remaining) = (0.0, 0.0, 0);
        for tick in 0..end_tick {
            let mut is_loaded = false;
            while let Some((cycle, count)) = counts
                .next_if(|(cycle, _)| pit_clock.ticks_before(cycle_clock.time(*cycle)) <= tick)
            {
                (input, remaining, is_loaded) = (0.0, u32::from(*count), true);
                if falls_at_write {
                    source.set_clock(cycle_clock);
                    source.write_mono(&mut mixer, [1.0; 2], [(*cycle, -charge as f32)]);
                }
            }
            if !is_loaded && remaining > 0 {
                remaining -= 1;
                input = f64::from(remaining == 0);
            }
            source.set_clock(pit_clock);
            source.write_mono(&mut mixer, [1.0; 2], [(tick, (input - charge) as f32)]);
            charge += (input - charge) * decay;
        }
        let mut output = vec![0.0; 40_000];
        let count = mixer.read(1.0, &mut output);
        output[..count].iter().copied().step_by(2).collect()
    }

    #[test]
    fn stream_of_counts_in_mode_0_plays_a_sine_wave() {
        const AMPLITUDE: f64 = 60.0;
        let mut bus = Pc9801Bus::<NoTrace>::new(MachineModel::PC9801VM, CpuMode::High, 48_000);
        let pit_clock_hz = bus.clocks.pit_clock_hz;
        let counts = sine_counts(SINE_HERTZ, bus.clocks.cpu_clock_hz, 77.0, AMPLITUDE);
        bus.io_write_byte(0x77, 0x50);
        bus.io_write_byte(0x37, 0x06);
        let mut frames = Vec::new();
        let mut output = [0.0; 4_096];
        let mut play_until = |bus: &mut Pc9801Bus<NoTrace>, cycle| {
            bus.set_current_cycle(cycle);
            let count = bus.generate_audio_samples(1.0, &mut output);
            frames.extend(output[..count].iter().step_by(2));
        };
        for (index, &(cycle, count)) in counts.iter().enumerate() {
            if index % 160 == 7 {
                play_until(&mut bus, cycle);
            }
            bus.set_current_cycle(cycle);
            bus.io_write_byte(0x73, count);
        }
        let end = u64::from(bus.clocks.cpu_clock_hz) * 2 / 5;
        play_until(&mut bus, end);

        let pit_clock = Clock::new(Rate::from_hertz(pit_clock_hz));
        let expected = stepped_pulses(
            &counts,
            [bus.cycle_clock, pit_clock],
            pit_clock_hz,
            true,
            end,
        );
        assert_eq!(frames.len(), expected.len());
        for (frame, (sample, expected)) in frames.iter().zip(&expected).enumerate() {
            let error = (sample - expected).abs();
            assert!(error < 1e-3, "frame {frame}: {error}");
        }
        let settled = &frames[frames.len() - SETTLED_FRAMES..];
        let start = -(Delay::default().frames() as f64);
        let (level, distortion) = sine_level_and_distortion(settled, SINE_HERTZ, start);
        let expected_level = -AMPLITUDE * 16_000.0 / f64::from(pit_clock_hz);
        assert!((level / expected_level - 1.0).abs() < 0.01, "{level}");
        assert!(distortion < 0.05, "{distortion}");
    }

    #[test]
    fn first_byte_of_a_count_in_mode_0_sets_the_output_low() {
        let writes = [(0x77, 0x70), (0x73, 0x10), (0x73, 0x00)];
        // The high output decays with a time constant of 25.6 ms.
        let high = beeper_frames(&writes, 200)[150];
        assert!(high > 0.8, "{high}");
        let low = beeper_frames(&[&writes[..], &[(0x73, 0x10)]].concat(), 200);
        assert!(low.iter().all(|sample| *sample == 0.0));
    }

    #[test]
    fn control_word_stops_the_tone_of_the_beeper() {
        for control in [0x70, 0x72, 0x74, 0x76] {
            let mut bus = Pc9801Bus::<NoTrace>::new(MachineModel::PC9801VM, CpuMode::High, 48_000);
            start_tone(&mut bus);
            let mut output = [0.0; 4_096];
            for _ in 0..50 {
                bus.io_write_byte(0x77, control);
                bus.set_current_cycle(bus.current_cycle + 200_000);
                bus.generate_audio_samples(1.0, &mut output);
            }
            let count = bus.generate_audio_samples(1.0, &mut output);
            assert!(
                output[..count.max(1_000)]
                    .iter()
                    .all(|sample| *sample == 0.0)
            );
        }
    }

    #[test]
    fn restored_bus_continues_the_sound_bit_identically() {
        let play = |bus: &mut Pc9801Bus| {
            let mut frames = Vec::new();
            for step in 1..=20 {
                if step == 10 {
                    stop_tone(bus);
                }
                bus.set_current_cycle(100_000 + step * 20_000);
                let mut output = [0.0; 600];
                let count = bus.generate_audio_samples(1.0, &mut output);
                frames.extend_from_slice(&output[..count]);
            }
            frames
        };
        let mut bus = Pc9801Bus::new(MachineModel::PC9801VM, CpuMode::High, 48_000);
        start_tone(&mut bus);
        bus.set_current_cycle(50_000);
        bus.generate_audio_samples(1.0, &mut [0.0; 20]);
        bus.set_current_cycle(100_000);
        stop_tone(&mut bus);
        start_tone(&mut bus);
        let state = bus.capture_runtime_state().expect("the state is captured");
        let mut restored = Pc9801Bus::new(MachineModel::PC9801VM, CpuMode::High, 48_000);
        restored
            .restore_runtime_state(state)
            .expect("the state is restored");

        let expected = play(&mut bus);
        assert!(expected.iter().any(|sample| *sample != 0.0));
        assert_eq!(play(&mut restored), expected);
    }
}
