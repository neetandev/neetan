//! X68000 24-bit address decoder, memory, and motherboard registers.

mod adpcm;
mod dmac;
mod fdc;
mod fdc_execution;
mod floppy;
#[cfg(test)]
mod floppy_test_support;
mod gvram;
mod midi;
mod ppi;
mod printer;
mod read;
mod scc;
mod sound;
mod storage;
mod system_port;
mod video;
mod write;

use common::{
    Bus, CpuMode, JoystickState, M68000AccessSize, M68000BusAccess, M68000BusError,
    M68000CycleKind, M68000FunctionCode, NoTrace, SharedHostDateTimeSource, TraceAccessKind,
    TraceAccessWidth, TraceAddressSpace, TraceContext, TraceEvent, TraceInterruptAction, TraceSink,
    trace_id,
};
use device::{
    crtc_x68k::CrtcX68k,
    fdd_x68k::FddX68k,
    floppy::MountedFloppy,
    floppy_drive::{FloppyDrive, FloppyDriveState},
    hd63450_dmac::Hd63450Dmac,
    i8255::I8255,
    keyboard_x68k::{KEYBOARD_X68K_TICKS_PER_SECOND, KeyboardX68k},
    mc68901_mfp::{MC68901_CLOCK_HZ, Mc68901Mfp},
    mouse_x68k::MouseX68k,
    msm6258::Msm6258,
    opn_fm::{OpnFm, Ym2151},
    rp5c15_rtc::{RP5C15_CLOCK_HZ, Rp5c15Rtc},
    sasi::X68kSasiHdc,
    scsi::Mb89352Spc,
    sprite_x68k::SpriteX68k,
    upd765a_fdc::{
        Upd765aFdc,
        sequencer::{DRIVE_COUNT, FdcSequencer, FdcSequencerState, SequencerTiming},
    },
    video_controller_x68k::VideoControllerX68k,
    ym3802::{YM3802_CLKM_HZ, Ym3802},
    z8530::Z8530,
};
use software_renderer::x68k::X68kRenderer;
use step_synthesis::{Clock, Rate, StereoMixer, StereoMixerState};

use crate::{
    InterruptSource, IocSource, LoadedRoms, X68kModel,
    bus::{
        dmac::DMAC_CLOCK_HZ,
        floppy::{FLOPPY_DRIVE_MODEL, stopped_floppy_drives},
        scc::SCC_CLOCK_HZ,
        sound::OPM_CLOCK_HZ,
    },
    clock::{cycle_to_tick, tick_to_cycle},
    interrupt::InterruptRouter,
    scheduler::{EventX68k, X68kScheduler},
    sram::Sram,
};

/// Mask applied to every MC68000 address.
const ADDRESS_MASK: u32 = 0x00FF_FFFF;
/// One mebibyte in bytes.
const MEBIBYTE: usize = 1 << 20;
/// Maximum main RAM size supported by the X68000 memory map.
pub const X68K_MAX_MAIN_RAM_SIZE: usize = 12 * MEBIBYTE;
/// Default main RAM size used by Neetan's X68000 machines.
pub const X68K_DEFAULT_MAIN_RAM_SIZE: usize = X68K_MAX_MAIN_RAM_SIZE;
/// Number of 16-bit graphics VRAM words backing all page windows.
const GVRAM_WORDS: usize = 0x4_0000;
/// Size of the text VRAM address window.
const TVRAM_SIZE: usize = 0x08_0000;
/// Size of the character-generator ROM.
const CGROM_SIZE: usize = 0x0C_0000;
/// Size of the mapped IPL ROM.
const IPL_SIZE: usize = 0x02_0000;
/// Size of the SUPER/XVI internal-SCSI ROM window.
const SCSI_WINDOW_SIZE: usize = 0x02_0000;

/// Decoded X68000 address region.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum X68kRegion {
    /// Main RAM.
    MainRam,
    /// Graphics VRAM.
    GraphicVram,
    /// Text VRAM.
    TextVram,
    /// X68000 CRTC registers and operation port.
    Crtc,
    /// Graphics and text palette RAM.
    Palette,
    /// X68000 video-controller registers.
    VideoController,
    /// Motorola MC68901 MFP.
    Mfp,
    /// Ricoh RP5C15 RTC.
    Rtc,
    /// Standard main-RAM supervisor-area register.
    StandardSupervisorArea,
    /// Mirrored system-port register block.
    SystemPort,
    /// Interrupt I/O controller registers.
    Ioc,
    /// Enhanced main-RAM supervisor-area registers.
    EnhancedSupervisorArea,
    /// HD63450 DMA controller registers.
    Dmac,
    /// uPD72065 FDC and drive-control registers.
    Fdc,
    /// CYNTHIA sprite controller and pattern RAM.
    Sprite,
    /// i8255 PPI for joysticks and ADPCM control.
    Ppi,
    /// Z8530 serial communications controller.
    Scc,
    /// Parallel printer interface.
    Printer,
    /// SASI or internal SCSI disk controller window.
    StorageController,
    /// YM2151 OPM register and status ports.
    Opm,
    /// MSM6258 ADPCM command, status, and data ports.
    Adpcm,
    /// CZ-6BM1 MIDI card register window.
    Midi,
    /// Reserved built-in I/O space that raises bus errors.
    BuiltinDevice,
    /// User expansion I/O space.
    UserIo,
    /// Battery-backed SRAM.
    Sram,
    /// Unmapped address hole.
    Unmapped,
    /// Character-generator ROM.
    Cgrom,
    /// Lower half of the 256 KB IPL ROM area. It holds the internal SCSI boot
    /// ROM, or a mirror of the IPL ROM on a model without one.
    LowerIplRom,
    /// IPL ROM.
    IplRom,
}

impl X68kBus<NoTrace> {
    /// Builds an untraced bus from a validated model-specific ROM set.
    pub fn new(
        model: X68kModel,
        cpu_mode: CpuMode,
        roms: LoadedRoms,
        sample_rate: u32,
    ) -> Result<Self, String> {
        Self::new_with_trace_sink(model, cpu_mode, roms, sample_rate, NoTrace)
    }

    /// Builds an untraced bus with an explicit main-RAM size.
    pub fn with_main_ram_size(
        model: X68kModel,
        cpu_mode: CpuMode,
        roms: LoadedRoms,
        sample_rate: u32,
        main_ram_size: usize,
    ) -> Result<Self, String> {
        Self::with_main_ram_size_and_trace_sink(
            model,
            cpu_mode,
            roms,
            sample_rate,
            main_ram_size,
            NoTrace,
        )
    }
}

/// Number of CPU main-RAM accesses that share one DRAM refresh wait cycle.
const CPU_RAM_ACCESSES_PER_REFRESH_CYCLE: u8 = 8;

#[cfg(feature = "mt32")]
type X68kMt32State = device::mt32::MuntActorState;
#[cfg(not(feature = "mt32"))]
save_state::runtime_state! {
/// Empty MT-32 state used when MT-32 support is not compiled in.
#[derive(Clone)]
struct X68kMt32State {}
}

#[cfg(feature = "sc55")]
type X68kSc55State = device::sc55::Sc55ActorState;
#[cfg(not(feature = "sc55"))]
save_state::runtime_state! {
/// Empty SC-55 state used when SC-55 support is not compiled in.
#[derive(Clone)]
struct X68kSc55State {}
}

save_state::runtime_state! {
/// Complete authoritative X68000 bus state.
#[derive(Clone)]
pub(crate) struct X68kBusState {
    ram: Box<[u8]>,
    graphic_vram: Box<[u16]>,
    text_vram: Box<[u8]>,
    sram: crate::sram::SramState,
    sram_write_enabled: bool,
    standard_supervisor_area: u8,
    enhanced_supervisor_area: [u8; 5],
    contrast: u8,
    monitor_control: u8,
    color_latch: u8,
    key_control: u8,
    shutdown_sequence: u8,
    shutdown_requested: bool,
    interrupts: InterruptRouter,
    crtc: CrtcX68k,
    video_controller: VideoControllerX68k,
    sprite: SpriteX68k,
    ppi: device::i8255::I8255State,
    joystick_bits: [u16; 2],
    scc: Z8530,
    mouse: MouseX68k,
    printer_data: u8,
    printer_strobe: u8,
    mfp: Mc68901Mfp,
    rtc: Rp5c15Rtc,
    keyboard: KeyboardX68k,
    dmac: Hd63450Dmac,
    fdc: device::upd765a_fdc::Upd765aFdcState,
    fdc_sequencer: FdcSequencerState,
    floppy_drives: [FloppyDriveState; DRIVE_COUNT],
    floppy_media: save_state::MediaManifest,
    fdd: FddX68k,
    hdc: device::sasi::X68kSasiHdcState,
    spc: device::scsi::Mb89352SpcState,
    spc_irq_line: bool,
    opm: device::opn_fm::Ym2151RuntimeState,
    adpcm: Msm6258,
    midi_card: Option<Ym3802>,
    mt32: Option<X68kMt32State>,
    sc55: Option<X68kSc55State>,
    renderer: software_renderer::x68k::X68kRendererState,
    scheduler: common::SchedulerState,
    crtc_last_cycle: u64,
    crtc_remainder: u64,
    wait_cycles: i64,
    cpu_refresh_access_count: u8,
    dmac_stall_remainder: u64,
    dmac_wait_clocks: u64,
    dmac_refresh_access_count: u8,
    current_cycle: u64,
    presented_frames: u64,
    mixer: StereoMixerState,
}}

/// Returns the CPU wait penalty of one bus access to the region, in whole
/// CPU cycles. Main RAM carries only the shared DRAM refresh cycle counted
/// separately; regions that never complete an access and the expansion MIDI
/// window carry no penalty.
const fn cpu_access_wait_cycles(region: X68kRegion) -> u64 {
    match region {
        X68kRegion::MainRam => 0,
        X68kRegion::VideoController
        | X68kRegion::Crtc
        | X68kRegion::Printer
        | X68kRegion::SystemPort
        | X68kRegion::Sprite
        | X68kRegion::Sram
        | X68kRegion::Cgrom
        | X68kRegion::LowerIplRom
        | X68kRegion::IplRom
        | X68kRegion::StandardSupervisorArea
        | X68kRegion::EnhancedSupervisorArea
        | X68kRegion::GraphicVram => 1,
        X68kRegion::Rtc
        | X68kRegion::Opm
        | X68kRegion::Adpcm
        | X68kRegion::Fdc
        | X68kRegion::StorageController
        | X68kRegion::Ppi
        | X68kRegion::Ioc
        | X68kRegion::TextVram => 2,
        X68kRegion::Palette => 3,
        X68kRegion::Mfp => 4,
        X68kRegion::Scc => 6,
        X68kRegion::Dmac => 15,
        X68kRegion::Midi
        | X68kRegion::BuiltinDevice
        | X68kRegion::UserIo
        | X68kRegion::Unmapped => 0,
    }
}

fn joystick_to_bits(state: JoystickState) -> u16 {
    u16::from(state.up)
        | u16::from(state.down) << 1
        | u16::from(state.left) << 2
        | u16::from(state.right) << 3
        | u16::from(state.trigger1) << 4
        | u16::from(state.trigger2) << 5
        | u16::from(state.button_c) << 6
        | u16::from(state.button_x) << 7
        | u16::from(state.button_y) << 8
        | u16::from(state.button_z) << 9
        | u16::from(state.run) << 10
        | u16::from(state.select) << 11
}

fn joystick_from_bits(bits: u16) -> JoystickState {
    JoystickState {
        up: bits & 1 != 0,
        down: bits & 2 != 0,
        left: bits & 4 != 0,
        right: bits & 8 != 0,
        trigger1: bits & 0x10 != 0,
        trigger2: bits & 0x20 != 0,
        button_c: bits & 0x40 != 0,
        button_x: bits & 0x80 != 0,
        button_y: bits & 0x100 != 0,
        button_z: bits & 0x200 != 0,
        run: bits & 0x400 != 0,
        select: bits & 0x800 != 0,
    }
}

/// X68000 system bus and motherboard state.
pub struct X68kBus<T: TraceSink = NoTrace> {
    model: X68kModel,
    cpu_mode: CpuMode,
    ram: Box<[u8]>,
    graphic_vram: Box<[u16]>,
    text_vram: Box<[u8]>,
    cgrom: Vec<u8>,
    ipl: Vec<u8>,
    internal_scsi: Option<Box<[u8]>>,
    sram: Sram,
    sram_write_enabled: bool,
    standard_supervisor_area: u8,
    enhanced_supervisor_area: [u8; 5],
    contrast: u8,
    monitor_control: u8,
    color_latch: u8,
    key_control: u8,
    shutdown_sequence: u8,
    shutdown_requested: bool,
    interrupts: InterruptRouter,
    crtc: CrtcX68k,
    video_controller: VideoControllerX68k,
    sprite: SpriteX68k,
    ppi: I8255,
    joystick_ports: [JoystickState; 2],
    scc: Z8530,
    mouse: MouseX68k,
    printer_data: u8,
    printer_strobe: u8,
    mfp: Mc68901Mfp,
    rtc: Rp5c15Rtc,
    keyboard: KeyboardX68k,
    dmac: Hd63450Dmac,
    fdc: Upd765aFdc,
    fdc_sequencer: FdcSequencer,
    floppy_drives: [FloppyDrive; DRIVE_COUNT],
    fdd: FddX68k,
    hdc: X68kSasiHdc,
    spc: Mb89352Spc,
    spc_irq_line: bool,
    /// Disks in the drives, present or on their way.
    mounted_floppies: [Option<MountedFloppy>; DRIVE_COUNT],
    /// The failed writes of the disks that the guest ejected.
    guest_eject_result: Result<(), common::FlushError>,
    /// Sticky flag of a floppy sector or track data transfer.
    floppy_access: common::DriveAccessFlag,
    opm: OpnFm<Ym2151>,
    adpcm: Msm6258,
    midi_card: Option<Ym3802>,
    #[cfg(feature = "mt32")]
    mt32: Option<device::mt32::Mt32>,
    #[cfg(feature = "sc55")]
    sc55: Option<device::sc55::Sc55>,
    renderer: X68kRenderer,
    scheduler: X68kScheduler,
    sample_rate: u32,
    cpu_clock_hz: u64,
    crtc_last_cycle: u64,
    crtc_remainder: u64,
    wait_cycles: i64,
    cpu_refresh_access_count: u8,
    dmac_stall_remainder: u64,
    dmac_wait_clocks: u64,
    dmac_refresh_access_count: u8,
    host_date_time_source: SharedHostDateTimeSource,
    current_cycle: u64,
    presented_frames: u64,
    /// Clock of the current cycle.
    cycle_clock: Clock,
    /// Sum of the band limited sources. Its frame count applies to every source.
    mixer: StereoMixer,
    tracer: T,
}

impl<T: TraceSink> X68kBus<T> {
    /// Builds a traced bus from a validated model-specific ROM set.
    pub fn new_with_trace_sink(
        model: X68kModel,
        cpu_mode: CpuMode,
        roms: LoadedRoms,
        sample_rate: u32,
        tracer: T,
    ) -> Result<Self, String> {
        Self::with_main_ram_size_and_trace_sink(
            model,
            cpu_mode,
            roms,
            sample_rate,
            X68K_DEFAULT_MAIN_RAM_SIZE,
            tracer,
        )
    }

    /// Builds a traced bus with an explicit main-RAM size.
    pub fn with_main_ram_size_and_trace_sink(
        model: X68kModel,
        cpu_mode: CpuMode,
        roms: LoadedRoms,
        sample_rate: u32,
        main_ram_size: usize,
        tracer: T,
    ) -> Result<Self, String> {
        validate_main_ram_size(main_ram_size)?;
        if roms.model != model {
            return Err(format!(
                "ROM set for {} cannot initialize {model}",
                roms.model
            ));
        }
        if roms.cgrom.len() != CGROM_SIZE || roms.ipl.len() != IPL_SIZE {
            return Err("invalid X68000 CGROM or IPL size".into());
        }
        if model.has_internal_scsi() != roms.internal_scsi.is_some() {
            return Err(format!("incorrect internal SCSI ROM presence for {model}"));
        }
        let internal_scsi = if let Some(scsi) = roms.internal_scsi {
            if scsi.len() != 0x2000 {
                return Err("invalid X68000 internal SCSI ROM size".into());
            }
            let mut window = vec![0xFF; SCSI_WINDOW_SIZE].into_boxed_slice();
            window[..scsi.len()].copy_from_slice(&scsi);
            Some(window)
        } else {
            None
        };
        let cpu_clock_hz = u64::from(model.cpu_clock_hz(cpu_mode));
        let cycle_clock = Clock::new(Rate::from_hertz(model.cpu_clock_hz(cpu_mode)));
        let mixer = StereoMixer::default();
        let mut bus = Self {
            model,
            cpu_mode,
            ram: vec![0; main_ram_size].into_boxed_slice(),
            graphic_vram: vec![0; GVRAM_WORDS].into_boxed_slice(),
            text_vram: vec![0; TVRAM_SIZE].into_boxed_slice(),
            cgrom: roms.cgrom,
            ipl: roms.ipl,
            internal_scsi,
            sram: Sram::new(model, main_ram_size),
            sram_write_enabled: false,
            standard_supervisor_area: 0,
            enhanced_supervisor_area: [0; 5],
            contrast: 0,
            monitor_control: 0,
            color_latch: 0,
            key_control: 0x08,
            shutdown_sequence: 0,
            shutdown_requested: false,
            interrupts: InterruptRouter::default(),
            crtc: CrtcX68k::new(),
            video_controller: VideoControllerX68k::new(),
            sprite: SpriteX68k::new(),
            ppi: x68k_ppi(),
            joystick_ports: [JoystickState::default(); 2],
            scc: Z8530::new(),
            mouse: MouseX68k::new(),
            printer_data: 0,
            printer_strobe: 1,
            mfp: Mc68901Mfp::new(),
            rtc: Rp5c15Rtc::new(),
            keyboard: KeyboardX68k::new(),
            dmac: Hd63450Dmac::new(),
            fdc: Upd765aFdc::new_upd72065(),
            fdc_sequencer: FdcSequencer::new(SequencerTiming::upd765a(&FLOPPY_DRIVE_MODEL)),
            floppy_drives: stopped_floppy_drives(),
            fdd: FddX68k::new(),
            hdc: X68kSasiHdc::new(cpu_clock_hz),
            spc: Mb89352Spc::new(cpu_clock_hz),
            spc_irq_line: false,
            mounted_floppies: [None, None, None, None],
            guest_eject_result: Ok(()),
            floppy_access: common::DriveAccessFlag::new(),
            opm: OpnFm::new(model.cpu_clock_hz(cpu_mode), OPM_CLOCK_HZ),
            adpcm: Msm6258::new(cycle_clock),
            midi_card: None,
            #[cfg(feature = "mt32")]
            mt32: None,
            #[cfg(feature = "sc55")]
            sc55: None,
            renderer: X68kRenderer::new(),
            scheduler: X68kScheduler::new(),
            sample_rate,
            cpu_clock_hz,
            crtc_last_cycle: 0,
            crtc_remainder: 0,
            wait_cycles: 0,
            cpu_refresh_access_count: 0,
            dmac_stall_remainder: 0,
            dmac_wait_clocks: 0,
            dmac_refresh_access_count: 0,
            host_date_time_source: common::default_host_date_time_source(),
            current_cycle: 0,
            presented_frames: 0,
            cycle_clock,
            mixer,
            tracer,
        };
        bus.initialize_device_pins();
        bus.schedule_events();
        Ok(bus)
    }

    /// Returns stable identities for all installed ROM resources.
    pub(crate) fn save_state_resources(
        &self,
    ) -> Result<save_state::ResourceManifest, save_state::StateValidationError> {
        let mut bindings = vec![
            save_state::ResourceBinding {
                identifier: save_state::ResourceBindingId::new("x68k-cgrom")?,
                identity: save_state::ResourceIdentity::from_bytes(&self.cgrom),
            },
            save_state::ResourceBinding {
                identifier: save_state::ResourceBindingId::new("x68k-ipl")?,
                identity: save_state::ResourceIdentity::from_bytes(&self.ipl),
            },
        ];
        if let Some(internal_scsi) = &self.internal_scsi {
            bindings.push(save_state::ResourceBinding {
                identifier: save_state::ResourceBindingId::new("x68k-scsi-rom")?,
                identity: save_state::ResourceIdentity::from_bytes(internal_scsi),
            });
        }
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

    /// Returns stable identities for all mounted storage media.
    pub(crate) fn save_state_media(
        &self,
    ) -> Result<save_state::MediaManifest, save_state::StateValidationError> {
        let mut bindings = Vec::new();
        bindings.extend_from_slice(self.floppy_media_manifest()?.bindings());
        bindings.extend_from_slice(self.hdc.media_manifest()?.bindings());
        bindings.extend_from_slice(self.spc.media_manifest()?.bindings());
        save_state::MediaManifest::new(bindings)
    }

    /// Captures the complete X68000 bus at a machine safe point.
    pub(crate) fn capture_runtime_state(
        &mut self,
    ) -> Result<X68kBusState, save_state::SaveStateError> {
        Ok(X68kBusState {
            ram: self.ram.clone(),
            graphic_vram: self.graphic_vram.clone(),
            text_vram: self.text_vram.clone(),
            sram: self.sram.capture_state(),
            sram_write_enabled: self.sram_write_enabled,
            standard_supervisor_area: self.standard_supervisor_area,
            enhanced_supervisor_area: self.enhanced_supervisor_area,
            contrast: self.contrast,
            monitor_control: self.monitor_control,
            color_latch: self.color_latch,
            key_control: self.key_control,
            shutdown_sequence: self.shutdown_sequence,
            shutdown_requested: self.shutdown_requested,
            interrupts: self.interrupts.clone(),
            crtc: self.crtc.capture_state(),
            video_controller: self.video_controller.capture_state(),
            sprite: self.sprite.capture_state(),
            ppi: self.ppi.state.clone(),
            joystick_bits: self.joystick_ports.map(joystick_to_bits),
            scc: self.scc.capture_state(),
            mouse: self.mouse.capture_state(),
            printer_data: self.printer_data,
            printer_strobe: self.printer_strobe,
            mfp: self.mfp.capture_state(),
            rtc: self.rtc.capture_state(),
            keyboard: self.keyboard.capture_state(),
            dmac: self.dmac.capture_state(),
            fdc: self.fdc.state.clone(),
            fdc_sequencer: self.fdc_sequencer.capture_state(),
            floppy_drives: self
                .floppy_drives
                .each_ref()
                .map(FloppyDrive::capture_state),
            floppy_media: self.floppy_media_manifest()?,
            fdd: self.fdd.capture_state(),
            hdc: self.hdc.capture_state()?,
            spc: self.spc.capture_state()?,
            spc_irq_line: self.spc_irq_line,
            opm: self.opm.capture_state(),
            adpcm: self.adpcm.clone(),
            midi_card: self.midi_card.as_ref().map(Ym3802::capture_state),
            #[cfg(feature = "mt32")]
            mt32: self
                .mt32
                .as_mut()
                .map(device::mt32::Mt32::capture_state)
                .transpose()
                .map_err(|error| save_state::SaveStateError::WorkerFailure(error.to_string()))?,
            #[cfg(not(feature = "mt32"))]
            mt32: None,
            #[cfg(feature = "sc55")]
            sc55: self
                .sc55
                .as_mut()
                .map(device::sc55::Sc55::capture_state)
                .transpose()
                .map_err(|error| save_state::SaveStateError::WorkerFailure(error.to_string()))?,
            #[cfg(not(feature = "sc55"))]
            sc55: None,
            renderer: self.renderer.capture_state(),
            scheduler: self.scheduler.capture_state(),
            crtc_last_cycle: self.crtc_last_cycle,
            crtc_remainder: self.crtc_remainder,
            wait_cycles: self.wait_cycles,
            cpu_refresh_access_count: self.cpu_refresh_access_count,
            dmac_stall_remainder: self.dmac_stall_remainder,
            dmac_wait_clocks: self.dmac_wait_clocks,
            dmac_refresh_access_count: self.dmac_refresh_access_count,
            current_cycle: self.current_cycle,
            presented_frames: self.presented_frames,
            mixer: self.mixer.capture_state(),
        })
    }

    /// Restores the complete X68000 bus while retaining host resources.
    pub(crate) fn restore_runtime_state(
        &mut self,
        state: X68kBusState,
    ) -> Result<(), save_state::SaveStateError> {
        #[cfg(feature = "mt32")]
        let mt32_configuration_differs = state.mt32.is_some() != self.mt32.is_some();
        #[cfg(not(feature = "mt32"))]
        let mt32_configuration_differs = false;
        #[cfg(feature = "sc55")]
        let sc55_configuration_differs = state.sc55.is_some() != self.sc55.is_some();
        #[cfg(not(feature = "sc55"))]
        let sc55_configuration_differs = false;
        if mt32_configuration_differs
            || sc55_configuration_differs
            || state.midi_card.is_some() != self.midi_card.is_some()
            || state.ram.len() != self.ram.len()
            || state.graphic_vram.len() != self.graphic_vram.len()
            || state.text_vram.len() != self.text_vram.len()
            || state.cpu_refresh_access_count >= CPU_RAM_ACCESSES_PER_REFRESH_CYCLE
        {
            return Err(save_state::StateValidationError::new(
                "X68000 hardware or memory configuration differs",
            )
            .into());
        }
        self.adpcm.validate_state(&state.adpcm)?;
        let adpcm_event = state
            .scheduler
            .fire_cycles
            .get(EventX68k::Adpcm as usize)
            .copied()
            .flatten();
        if adpcm_event != state.adpcm.next_byte_cycle() {
            return Err(save_state::StateValidationError::new(
                "X68000 ADPCM event and playback differ",
            )
            .into());
        }
        self.mixer.validate_state(&state.mixer)?;
        state.fdc.validate_runtime_state()?;
        FdcSequencer::validate_state(&state.fdc_sequencer, &self.fdc)?;
        for (drive, drive_state) in self.floppy_drives.iter().zip(&state.floppy_drives) {
            drive.validate_state(drive_state)?;
        }
        state
            .floppy_media
            .verify_current(&self.floppy_media_manifest()?)?;
        state.fdd.validate_state(
            self.mounted_floppies
                .each_ref()
                .map(|mounted| mounted.is_some()),
        )?;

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
            self.scheduler.restore_state(state.scheduler)?;
            self.keyboard.restore_state(state.keyboard)?;
            self.hdc.restore_state(state.hdc)?;
            self.spc.restore_state(state.spc)?;
            self.opm.restore_state(state.opm)?;
            self.adpcm.restore_state(state.adpcm)?;
            self.renderer.restore_state(state.renderer)?;
            if let (Some(card), Some(card_state)) = (&mut self.midi_card, state.midi_card) {
                card.restore_state(card_state)?;
            }

            self.ram = state.ram;
            self.graphic_vram = state.graphic_vram;
            self.text_vram = state.text_vram;
            self.sram.restore_state(state.sram);
            self.sram_write_enabled = state.sram_write_enabled;
            self.standard_supervisor_area = state.standard_supervisor_area;
            self.enhanced_supervisor_area = state.enhanced_supervisor_area;
            self.contrast = state.contrast;
            self.monitor_control = state.monitor_control;
            self.color_latch = state.color_latch;
            self.key_control = state.key_control;
            self.shutdown_sequence = state.shutdown_sequence;
            self.shutdown_requested = state.shutdown_requested;
            self.interrupts = state.interrupts;
            self.crtc.restore_state(state.crtc);
            self.video_controller.restore_state(state.video_controller);
            self.sprite.restore_state(state.sprite)?;
            self.ppi.state = state.ppi;
            self.joystick_ports = state.joystick_bits.map(joystick_from_bits);
            self.scc.restore_state(state.scc);
            self.mouse.restore_state(state.mouse);
            self.printer_data = state.printer_data;
            self.printer_strobe = state.printer_strobe;
            self.mfp.restore_state(state.mfp);
            self.rtc.restore_state(state.rtc);
            self.dmac.restore_state(state.dmac);
            self.fdc.state = state.fdc;
            self.fdc_sequencer.restore_state(state.fdc_sequencer);
            for (drive, drive_state) in self.floppy_drives.iter_mut().zip(state.floppy_drives) {
                drive.restore_state(drive_state);
            }
            self.fdd.restore_state(state.fdd);
            self.spc_irq_line = state.spc_irq_line;
            self.crtc_last_cycle = state.crtc_last_cycle;
            self.crtc_remainder = state.crtc_remainder;
            self.wait_cycles = state.wait_cycles;
            self.cpu_refresh_access_count = state.cpu_refresh_access_count;
            self.dmac_stall_remainder = state.dmac_stall_remainder;
            self.dmac_wait_clocks = state.dmac_wait_clocks;
            self.dmac_refresh_access_count = state.dmac_refresh_access_count;
            self.current_cycle = state.current_cycle;
            // The motor event depends on the time at which it was armed. The
            // saved scheduler holds it.
            self.schedule_fdc_execution();
            self.sync_floppy_arrival_event();
            self.presented_frames = state.presented_frames;
            self.mixer.restore_state(state.mixer)?;
            Ok(())
        })();

        #[cfg(any(feature = "mt32", feature = "sc55"))]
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
        #[cfg(not(any(feature = "mt32", feature = "sc55")))]
        restore_result?;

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

    fn floppy_media_manifest(
        &self,
    ) -> Result<save_state::MediaManifest, save_state::StateValidationError> {
        let mut bindings = Vec::new();
        for (drive_index, mounted) in self.mounted_floppies.iter().enumerate() {
            let Some(mounted) = mounted else {
                continue;
            };
            bindings.push(save_state::MediaBinding {
                identifier: save_state::MediaBindingId::new(format!("x68k-floppy-{drive_index}"))?,
                slot: save_state::MediaSlot::new(save_state::MediaKind::Floppy, drive_index as u32),
                source_path: mounted.source_path().cloned(),
                media_type: mounted.image().format_name().to_owned(),
                identity: mounted.identity(),
                geometry: None,
                write_protected: mounted.image().write_protected,
                backend_generation: None,
            });
        }
        save_state::MediaManifest::new(bindings)
    }

    /// Returns the selected model.
    pub const fn model(&self) -> X68kModel {
        self.model
    }

    /// Returns the installed main-RAM size in bytes.
    pub fn main_ram_size(&self) -> usize {
        self.ram.len()
    }

    /// A shared reference to the bus-activity tracer.
    pub fn tracer(&self) -> &T {
        &self.tracer
    }

    /// A mutable reference to the bus-activity tracer.
    pub fn tracer_mut(&mut self) -> &mut T {
        &mut self.tracer
    }

    /// Schedules one immediate CRTC event for trace-boundary tests.
    #[cfg(test)]
    pub(crate) fn schedule_trace_test_event(&mut self) {
        self.scheduler
            .schedule(EventX68k::Crtc, self.current_cycle + 1);
    }

    /// Adds CPU cycles that the DMAC takes from the CPU.
    #[cfg(test)]
    pub(crate) fn add_test_wait_cycles(&mut self, cycles: i64) {
        self.wait_cycles += cycles;
    }

    /// Classifies a 24-bit address without performing an access.
    pub const fn decode_region(address: u32) -> X68kRegion {
        let address = address & ADDRESS_MASK;
        match address {
            0x000000..=0xBFFFFF => X68kRegion::MainRam,
            0xC00000..=0xDFFFFF => X68kRegion::GraphicVram,
            0xE00000..=0xE7FFFF => X68kRegion::TextVram,
            0xE80000..=0xE81FFF => X68kRegion::Crtc,
            0xE82000..=0xE823FF => X68kRegion::Palette,
            0xE82400..=0xE83FFF => X68kRegion::VideoController,
            0xE86000..=0xE87FFF => X68kRegion::StandardSupervisorArea,
            0xE88000..=0xE89FFF => X68kRegion::Mfp,
            0xE8A000..=0xE8BFFF => X68kRegion::Rtc,
            0xE8C000..=0xE8DFFF => X68kRegion::Printer,
            0xE84000..=0xE85FFF => X68kRegion::Dmac,
            0xE8E000..=0xE8FFFF => X68kRegion::SystemPort,
            0xE90000..=0xE91FFF => X68kRegion::Opm,
            0xE92000..=0xE93FFF => X68kRegion::Adpcm,
            0xE94000..=0xE95FFF => X68kRegion::Fdc,
            0xE96000..=0xE97FFF => X68kRegion::StorageController,
            0xE9C000..=0xE9C003 => X68kRegion::Ioc,
            0xE9A000..=0xE9BFFF => X68kRegion::Ppi,
            0xE98000..=0xE99FFF => X68kRegion::Scc,
            0xEAFA00..=0xEAFA0F => X68kRegion::Midi,
            0xEAFF80..=0xEAFF89 => X68kRegion::EnhancedSupervisorArea,
            0xEB0000..=0xEBFFFF => X68kRegion::Sprite,
            0xE9C004..=0xEAFFFF => X68kRegion::BuiltinDevice,
            0xEC0000..=0xECFFFF => X68kRegion::UserIo,
            0xED0000..=0xED3FFF => X68kRegion::Sram,
            0xED4000..=0xEFFFFF => X68kRegion::Unmapped,
            0xF00000..=0xFBFFFF => X68kRegion::Cgrom,
            0xFC0000..=0xFDFFFF => X68kRegion::LowerIplRom,
            0xFE0000..=0xFFFFFF => X68kRegion::IplRom,
            _ => X68kRegion::Unmapped,
        }
    }

    /// Returns a main-RAM byte for diagnostics and tests.
    pub fn ram_byte(&self, address: u32) -> Option<u8> {
        self.ram.get(address as usize).copied()
    }

    /// Reads one byte of memory without device side effects, for inspection.
    /// RAM, text VRAM, and the ROM windows read from their backing store; every
    /// device-register and unmapped region reads as open bus.
    pub fn peek_byte(&self, address: u32) -> u8 {
        const OPEN_BUS: u8 = 0xFF;
        let address = address & ADDRESS_MASK;
        match Self::decode_region(address) {
            X68kRegion::MainRam => self.ram.get(address as usize).copied().unwrap_or(OPEN_BUS),
            X68kRegion::TextVram => self
                .text_vram
                .get((address - 0xE00000) as usize)
                .copied()
                .unwrap_or(OPEN_BUS),
            X68kRegion::Cgrom => self
                .cgrom
                .get((address - 0xF00000) as usize)
                .copied()
                .unwrap_or(OPEN_BUS),
            X68kRegion::LowerIplRom => self.lower_ipl_rom_byte(address),
            X68kRegion::IplRom => self
                .ipl
                .get((address - 0xFE0000) as usize)
                .copied()
                .unwrap_or(OPEN_BUS),
            _ => OPEN_BUS,
        }
    }

    /// Reads one byte of the lower IPL ROM area. On a model without the
    /// internal SCSI ROM the 128 KB IPL ROM repeats in that area.
    fn lower_ipl_rom_byte(&self, address: u32) -> u8 {
        let offset = (address - 0xFC0000) as usize;
        match &self.internal_scsi {
            Some(rom) => rom[offset],
            None => self.ipl[offset],
        }
    }

    /// Writes one byte through the memory decode without device side effects,
    /// for mutation. Writes to RAM and text VRAM land; writes to ROM windows,
    /// device registers, and unmapped regions are dropped.
    pub fn poke_byte(&mut self, address: u32, value: u8) {
        let address = address & ADDRESS_MASK;
        match Self::decode_region(address) {
            X68kRegion::MainRam => {
                if let Some(slot) = self.ram.get_mut(address as usize) {
                    *slot = value;
                }
            }
            X68kRegion::TextVram => {
                if let Some(slot) = self.text_vram.get_mut((address - 0xE00000) as usize) {
                    *slot = value;
                }
            }
            _ => {}
        }
    }

    /// Returns the current in-memory SRAM image.
    pub fn sram_data(&self) -> &[u8] {
        self.sram.data()
    }

    /// Returns text VRAM for diagnostics and reference-ROM tests.
    pub fn text_vram_data(&self) -> &[u8] {
        &self.text_vram
    }

    /// Returns the packed graphics VRAM words for diagnostics and tests.
    pub fn graphic_vram_data(&self) -> &[u16] {
        &self.graphic_vram
    }

    /// Returns the completed video frame.
    pub fn display_framebuffer(&self) -> &[u8] {
        self.renderer.framebuffer()
    }

    /// Returns the completed video-frame dimensions.
    pub fn display_dimensions(&self) -> (u32, u32) {
        self.renderer.dimensions()
    }

    /// Returns the drive types with a guest data transfer since the last call
    /// and clears them.
    pub fn take_drive_activity(&mut self) -> common::DriveActivity {
        self.spc.take_drive_activity()
            | common::DriveActivity {
                floppy: self.floppy_access.take(),
                hard_disk: self.hdc.take_drive_access(),
                ..common::DriveActivity::default()
            }
    }

    /// Installs the local-calendar source used for the first RTC access.
    pub(crate) fn set_host_date_time_source(&mut self, source: SharedHostDateTimeSource) {
        self.host_date_time_source = source;
    }

    /// Turns the crossfade at the key-on of a sounding FM note on or off.
    pub(crate) fn set_fm_crossfade(&mut self, enabled: bool) {
        self.opm.set_crossfade(enabled);
    }

    /// Returns the number of frames presented within the current epoch.
    pub(crate) fn presented_frames(&self) -> u64 {
        self.presented_frames
    }

    /// Returns the fixed audio output rate in Hz.
    pub(crate) fn audio_sample_rate(&self) -> u32 {
        self.sample_rate
    }

    /// Returns the primary scheduling-tick rate as `(numerator, denominator)`.
    pub(crate) fn automation_timebase(&self) -> (u64, u64) {
        (self.cpu_clock_hz, 1)
    }

    /// Returns the stable automation model identifier.
    pub(crate) fn model_id(&self) -> &'static str {
        match self.model {
            X68kModel::X68000 => "x68000",
            X68kModel::X68000Super => "x68000super",
            X68kModel::X68000Xvi => "x68000xvi",
        }
    }

    /// Generates and discards the audio up to the current cycle.
    pub(crate) fn drain_automation_audio(&mut self) {
        let mut scratch = [0.0f32; 480];
        while self.generate_audio_samples(1.0, &mut scratch) == scratch.len() {}
    }

    /// Updates a physical X68000 key from a make or break code.
    pub fn push_keyboard_scancode(&mut self, value: u8) {
        self.synchronize_devices();
        let tick = cycle_to_tick(
            self.current_cycle,
            KEYBOARD_X68K_TICKS_PER_SECOND,
            self.cpu_clock_hz,
        );
        self.keyboard
            .set_key_state(value & 0x7F, value & 0x80 == 0, tick);
        self.shuttle_keyboard_serial();
        self.schedule_events();
    }

    /// Advances the current cycle over idle CPU time to `cycle` and reduces
    /// the pending wait cycles by the idle time, down to zero. The DMAC holds
    /// the bus during the idle time without a CPU that waits for it.
    pub fn advance_idle_to(&mut self, cycle: u64) {
        let idle_cycles = cycle.saturating_sub(self.current_cycle);
        let idle_cycles = i64::try_from(idle_cycles).unwrap_or(i64::MAX);
        self.wait_cycles = self.wait_cycles.max(0).saturating_sub(idle_cycles).max(0);
        self.current_cycle = self.current_cycle.max(cycle);
    }

    /// Returns the next scheduled motherboard event cycle.
    pub fn next_event_cycle(&self) -> Option<u64> {
        self.scheduler.next_event_cycle()
    }

    /// Processes all peripheral events due at the current cycle.
    pub fn process_due_events(&mut self) {
        let due = self.scheduler.pop_due_events(self.current_cycle);
        if due.is_empty() {
            return;
        }
        self.synchronize_devices();
        for event in due.iter() {
            if T::ENABLED {
                self.tracer.trace(
                    TraceContext::scheduler_main(self.current_cycle, Some(self.cpu_clock_hz)),
                    TraceEvent::Scheduled {
                        event: event.kind.trace_name(),
                        fire_tick: event.fire_cycle,
                    },
                );
            }
            match event.kind {
                EventX68k::Crtc
                | EventX68k::Mfp
                | EventX68k::Rtc
                | EventX68k::Keyboard
                | EventX68k::Dmac
                | EventX68k::Midi
                | EventX68k::SccMouse => {}
                EventX68k::Fdc => self.handle_fdc_execution(),
                EventX68k::FloppyMotor => self.on_floppy_motor(),
                EventX68k::FloppyArrival => self.on_floppy_arrival(),
                EventX68k::Hdc => self.on_storage_hdc_due(),
                EventX68k::Spc => self.on_storage_spc_due(),
                EventX68k::OpmTimerA => self.on_opm_timer_expired(0, event.fire_cycle),
                EventX68k::OpmTimerB => self.on_opm_timer_expired(1, event.fire_cycle),
                EventX68k::Adpcm => self.on_adpcm_byte_tick(),
            }
        }
        self.pump_dmac();
    }

    /// Returns whether the shutdown register sequence completed.
    pub const fn shutdown_requested(&self) -> bool {
        self.shutdown_requested
    }

    /// Asserts a vectored motherboard interrupt input.
    pub fn assert_interrupt(&mut self, source: InterruptSource, vector: u8) {
        self.interrupts.assert(source, vector);
    }

    /// Clears a motherboard interrupt input.
    pub fn clear_interrupt(&mut self, source: InterruptSource) {
        self.interrupts.clear(source);
    }

    /// Latches an IOC interrupt edge.
    pub fn signal_ioc_interrupt(&mut self, source: IocSource) {
        self.interrupts.ioc.signal(source);
    }

    /// Clears a latched IOC interrupt request.
    pub fn clear_ioc_interrupt(&mut self, source: IocSource) {
        self.interrupts.ioc.clear(source);
    }

    /// Resets motherboard state.
    fn reset_devices(&mut self) {
        self.sram_write_enabled = false;
        self.standard_supervisor_area = 0;
        self.enhanced_supervisor_area = [0; 5];
        self.contrast = 0;
        self.monitor_control = 0;
        self.color_latch = 0;
        self.key_control = 0x08;
        self.shutdown_sequence = 0;
        self.shutdown_requested = false;
        self.interrupts.reset();
        self.crtc.reset();
        self.video_controller.reset();
        self.sprite.reset();
        self.ppi = x68k_ppi();
        self.joystick_ports = [JoystickState::default(); 2];
        self.scc.reset();
        self.mouse = MouseX68k::new();
        self.printer_data = 0;
        self.printer_strobe = 1;
        self.mfp.reset();
        self.rtc.reset();
        self.keyboard.reset();
        self.dmac.reset();
        self.reset_floppy();
        self.hdc.write_reset(0);
        self.spc.hard_reset();
        self.spc_irq_line = false;
        self.opm.reset(self.current_cycle);
        self.adpcm.reset(self.current_cycle);
        if let Some(chip) = self.midi_card.as_mut() {
            chip.reset();
        }
        self.crtc_last_cycle = self.current_cycle;
        self.crtc_remainder = 0;
        self.cpu_refresh_access_count = 0;
        self.dmac_stall_remainder = 0;
        self.dmac_wait_clocks = 0;
        self.dmac_refresh_access_count = 0;
        self.scheduler = X68kScheduler::new();
        self.initialize_device_pins();
        self.schedule_events();
        self.sync_floppy_events();
    }

    /// Charges the region wait of one successful CPU bus access, counting
    /// the DRAM refresh cycle shared by every eight main-RAM accesses.
    fn charge_cpu_access_wait(&mut self, region: X68kRegion) {
        self.wait_cycles += cpu_access_wait_cycles(region) as i64;
        if region == X68kRegion::MainRam {
            self.cpu_refresh_access_count += 1;
            if self.cpu_refresh_access_count == CPU_RAM_ACCESSES_PER_REFRESH_CYCLE {
                self.cpu_refresh_access_count = 0;
                self.wait_cycles += 1;
            }
        }
    }

    /// Validates and decodes one bus transaction.
    fn check_access(&self, access: M68000BusAccess) -> Result<(u32, X68kRegion), M68000BusError> {
        let address = access.address & ADDRESS_MASK;
        if access.size == M68000AccessSize::Word && address & 1 != 0 {
            return Err(M68000BusError);
        }
        let end = address + u32::from(access.size == M68000AccessSize::Word);
        let region = Self::decode_region(address);
        if Self::decode_region(end) != region {
            return Err(M68000BusError);
        }
        if is_user(access.function_code) && self.is_supervisor_only(address, end, region) {
            return Err(M68000BusError);
        }
        if region == X68kRegion::MainRam && end as usize >= self.ram.len() {
            return Err(M68000BusError);
        }
        match region {
            X68kRegion::BuiltinDevice | X68kRegion::UserIo | X68kRegion::Unmapped => {
                Err(M68000BusError)
            }
            X68kRegion::Sprite if self.sprite_window_blocked(address) => Err(M68000BusError),
            X68kRegion::Midi if self.midi_card.is_none() => Err(M68000BusError),
            _ => Ok((address, region)),
        }
    }

    /// Checks whether the sprite window rejects an access under CRTC R20.
    ///
    /// The screen-timing registers and the hole above them stay reachable
    /// even while the sprite RAM itself is inaccessible.
    fn sprite_window_blocked(&self, address: u32) -> bool {
        if self.crtc.sprite_area_accessible() {
            return false;
        }
        !matches!(address, 0xEB0800..=0xEB083F | 0xEB4000..=0xEB7FFF)
    }

    /// Checks whether a region requires supervisor access.
    fn is_supervisor_only(&self, start: u32, end: u32, region: X68kRegion) -> bool {
        match region {
            X68kRegion::MainRam => {
                self.ram_address_protected(start) || self.ram_address_protected(end)
            }
            X68kRegion::GraphicVram
            | X68kRegion::TextVram
            | X68kRegion::Crtc
            | X68kRegion::Palette
            | X68kRegion::VideoController
            | X68kRegion::StandardSupervisorArea
            | X68kRegion::Mfp
            | X68kRegion::Rtc
            | X68kRegion::SystemPort
            | X68kRegion::Ioc
            | X68kRegion::EnhancedSupervisorArea
            | X68kRegion::Dmac
            | X68kRegion::Fdc
            | X68kRegion::Sprite
            | X68kRegion::Ppi
            | X68kRegion::Scc
            | X68kRegion::Printer
            | X68kRegion::StorageController
            | X68kRegion::Opm
            | X68kRegion::Adpcm
            | X68kRegion::Midi
            | X68kRegion::BuiltinDevice
            | X68kRegion::Sram
            | X68kRegion::Cgrom
            | X68kRegion::LowerIplRom
            | X68kRegion::IplRom => true,
            X68kRegion::UserIo | X68kRegion::Unmapped => false,
        }
    }

    /// Checks main-RAM supervisor protection.
    fn ram_address_protected(&self, address: u32) -> bool {
        let standard_limit = (u32::from(self.standard_supervisor_area) + 1) * 0x2000;
        if address < standard_limit {
            return true;
        }
        if !(0x200000..0xC00000).contains(&address) {
            return false;
        }
        let relative = address - 0x200000;
        let register = (relative / 0x200000) as usize;
        let bit = ((relative % 0x200000) / 0x40000) as u8;
        self.enhanced_supervisor_area[register] & (1 << bit) != 0
    }

    /// Advances all phase-2 devices to the current CPU cycle.
    fn synchronize_devices(&mut self) {
        self.catch_up_video();
        let elapsed_cycles = self.current_cycle.saturating_sub(self.crtc_last_cycle);
        if elapsed_cycles != 0 {
            let oscillator_hz = u64::from(self.crtc.oscillator_hz());
            let total = u128::from(elapsed_cycles) * u128::from(oscillator_hz)
                + u128::from(self.crtc_remainder);
            let ticks = (total / u128::from(self.cpu_clock_hz)) as u64;
            self.crtc_remainder = (total % u128::from(self.cpu_clock_hz)) as u64;
            self.crtc_last_cycle = self.current_cycle;
            let transitions = self.crtc.advance_oscillator_ticks(ticks);
            for _ in 0..transitions.raster_copies {
                self.execute_raster_copy();
            }
            if transitions.frame_started {
                self.publish_video_frame();
            }
            if transitions.vertical_display_started {
                if self.crtc.high_speed_clear_active() {
                    self.crtc.complete_high_speed_clear();
                }
                if self.crtc.high_speed_clear_requested() {
                    self.crtc.begin_high_speed_clear();
                    self.execute_high_speed_clear();
                }
            }
        }
        let mfp_tick = cycle_to_tick(self.current_cycle, MC68901_CLOCK_HZ, self.cpu_clock_hz);
        let rtc_tick = cycle_to_tick(self.current_cycle, RP5C15_CLOCK_HZ, self.cpu_clock_hz);
        let keyboard_tick = cycle_to_tick(
            self.current_cycle,
            KEYBOARD_X68K_TICKS_PER_SECOND,
            self.cpu_clock_hz,
        );
        self.mfp.advance_to(mfp_tick);
        self.rtc.advance_to(rtc_tick);
        self.keyboard.advance_to(keyboard_tick);
        let scc_tick = cycle_to_tick(self.current_cycle, SCC_CLOCK_HZ, self.cpu_clock_hz);
        self.scc.advance_to(scc_tick);
        if let Some(chip) = self.midi_card.as_mut() {
            let midi_tick = cycle_to_tick(self.current_cycle, YM3802_CLKM_HZ, self.cpu_clock_hz);
            chip.advance_to(midi_tick);
        }
        self.update_device_pins();
        self.shuttle_keyboard_serial();
        self.catch_up_video();
        self.schedule_events();
    }

    /// Transfers completed serial bytes between the MFP and keyboard.
    fn shuttle_keyboard_serial(&mut self) {
        let keyboard_tick = cycle_to_tick(
            self.current_cycle,
            KEYBOARD_X68K_TICKS_PER_SECOND,
            self.cpu_clock_hz,
        );
        if let Some(command) = self.mfp.take_transmitted_byte() {
            self.keyboard.write_command(command, keyboard_tick);
        }
        if self.mfp.receiver_idle()
            && let Some(value) = self.keyboard.take_output_byte()
        {
            let mfp_tick = cycle_to_tick(self.current_cycle, MC68901_CLOCK_HZ, self.cpu_clock_hz);
            let _ = self.mfp.begin_receive_byte(value, mfp_tick);
        }
    }

    /// Seeds the RTC from the host calendar exactly once.
    fn seed_rtc(&mut self) {
        if self.rtc.seeded() {
            return;
        }
        let mut calendar = self.host_date_time_source.now().to_bcd_bytes();
        let year = bcd_to_binary(calendar[0]);
        calendar[0] = binary_to_bcd(if year >= 80 { year - 80 } else { year + 20 });
        self.rtc.seed_from_calendar_bcd(calendar);
    }

    /// Establishes fixed motherboard input levels after reset.
    fn initialize_device_pins(&mut self) {
        let tick = cycle_to_tick(self.current_cycle, MC68901_CLOCK_HZ, self.cpu_clock_hz);
        for (bit, level) in [(1, true), (2, false), (5, true)] {
            self.mfp.set_gpip_input(bit, level, tick);
        }
        self.update_device_pins();
    }

    /// Propagates CRTC, RTC, and OPM output pins into the MFP.
    fn update_device_pins(&mut self) {
        let tick = cycle_to_tick(self.current_cycle, MC68901_CLOCK_HZ, self.cpu_clock_hz);
        let signals = self.crtc.signals();
        self.mfp.set_gpip_input(0, self.rtc.alarm_level(), tick);
        self.mfp.set_gpip_input(3, !self.opm.irq_asserted(), tick);
        self.mfp.set_gpip_input(4, signals.vertical_display, tick);
        self.mfp.set_gpip_input(6, signals.raster_interrupt, tick);
        self.mfp.set_gpip_input(7, signals.horizontal_sync, tick);
    }

    /// Rebuilds the machine event deadlines from each device.
    fn schedule_events(&mut self) {
        let schedule_absolute = |scheduler: &mut X68kScheduler,
                                 kind,
                                 deadline,
                                 frequency,
                                 cpu_clock_hz,
                                 current_cycle| {
            if let Some(deadline) = deadline {
                let cycle = tick_to_cycle(deadline, frequency, cpu_clock_hz);
                scheduler.schedule(kind, cycle.max(current_cycle + 1));
            } else {
                scheduler.cancel(kind);
            }
        };
        if let Some(ticks) = self.crtc.ticks_until_transition() {
            let numerator = u128::from(ticks) * u128::from(self.cpu_clock_hz);
            let cycles = numerator.div_ceil(u128::from(self.crtc.oscillator_hz())) as u64;
            self.scheduler
                .schedule(EventX68k::Crtc, self.current_cycle + cycles.max(1));
        } else {
            self.scheduler.cancel(EventX68k::Crtc);
        }
        schedule_absolute(
            &mut self.scheduler,
            EventX68k::Mfp,
            self.mfp.next_event_tick(),
            MC68901_CLOCK_HZ,
            self.cpu_clock_hz,
            self.current_cycle,
        );
        schedule_absolute(
            &mut self.scheduler,
            EventX68k::Rtc,
            self.rtc.next_event_tick(),
            RP5C15_CLOCK_HZ,
            self.cpu_clock_hz,
            self.current_cycle,
        );
        schedule_absolute(
            &mut self.scheduler,
            EventX68k::Keyboard,
            self.keyboard.next_event_tick(),
            KEYBOARD_X68K_TICKS_PER_SECOND,
            self.cpu_clock_hz,
            self.current_cycle,
        );
        schedule_absolute(
            &mut self.scheduler,
            EventX68k::Dmac,
            self.dmac.next_work_clock(),
            DMAC_CLOCK_HZ,
            self.cpu_clock_hz,
            self.current_cycle,
        );
        schedule_absolute(
            &mut self.scheduler,
            EventX68k::SccMouse,
            self.scc.next_event_tick(),
            SCC_CLOCK_HZ,
            self.cpu_clock_hz,
            self.current_cycle,
        );
        schedule_absolute(
            &mut self.scheduler,
            EventX68k::Midi,
            self.midi_card.as_ref().and_then(Ym3802::next_event_tick),
            YM3802_CLKM_HZ,
            self.cpu_clock_hz,
            self.current_cycle,
        );
        if let Some(cycle) = self.hdc.next_event_cycle() {
            self.scheduler
                .schedule(EventX68k::Hdc, cycle.max(self.current_cycle + 1));
        } else {
            self.scheduler.cancel(EventX68k::Hdc);
        }
        if let Some(cycle) = self.spc.next_event_cycle() {
            self.scheduler
                .schedule(EventX68k::Spc, cycle.max(self.current_cycle + 1));
        } else {
            self.scheduler.cancel(EventX68k::Spc);
        }
    }
}

/// Checks for a user-mode function code.
fn is_user(function_code: M68000FunctionCode) -> bool {
    matches!(
        function_code,
        M68000FunctionCode::UserData | M68000FunctionCode::UserProgram
    )
}

/// Checks for any register region.
fn is_register_region(region: X68kRegion) -> bool {
    matches!(
        region,
        X68kRegion::Crtc
            | X68kRegion::Palette
            | X68kRegion::VideoController
            | X68kRegion::Sprite
            | X68kRegion::StandardSupervisorArea
            | X68kRegion::Mfp
            | X68kRegion::Rtc
            | X68kRegion::SystemPort
            | X68kRegion::Ioc
            | X68kRegion::Ppi
            | X68kRegion::Scc
            | X68kRegion::Printer
            | X68kRegion::StorageController
            | X68kRegion::Opm
            | X68kRegion::Adpcm
            | X68kRegion::Midi
            | X68kRegion::EnhancedSupervisorArea
    )
}

/// Checks for a native 16-bit register region.
fn is_word_device_region(region: X68kRegion) -> bool {
    matches!(
        region,
        X68kRegion::Crtc | X68kRegion::Palette | X68kRegion::VideoController | X68kRegion::Sprite
    )
}

/// Checks for a register connected to the lower byte lane.
fn is_lower_lane_register_region(region: X68kRegion) -> bool {
    matches!(
        region,
        X68kRegion::StandardSupervisorArea
            | X68kRegion::Mfp
            | X68kRegion::Rtc
            | X68kRegion::SystemPort
            | X68kRegion::Ioc
            | X68kRegion::Ppi
            | X68kRegion::Scc
            | X68kRegion::Printer
            | X68kRegion::StorageController
            | X68kRegion::Opm
            | X68kRegion::Adpcm
            | X68kRegion::Midi
            | X68kRegion::EnhancedSupervisorArea
    )
}

/// Builds the motherboard PPI with both joystick ports idle.
fn x68k_ppi() -> I8255 {
    let mut ppi = I8255::new();
    ppi.set_port_a(0xFF);
    ppi.set_port_b(0xFF);
    ppi
}

/// Maps an enhanced-area register address to its index.
fn enhanced_register_index(address: u32) -> Option<usize> {
    match address {
        0xEAFF81 => Some(0),
        0xEAFF83 => Some(1),
        0xEAFF85 => Some(2),
        0xEAFF87 => Some(3),
        0xEAFF89 => Some(4),
        _ => None,
    }
}

fn bcd_to_binary(value: u8) -> u8 {
    (value >> 4) * 10 + (value & 0x0F)
}

fn binary_to_bcd(value: u8) -> u8 {
    ((value / 10) << 4) | (value % 10)
}

impl<T: TraceSink> Bus for X68kBus<T> {
    /// Reads through the legacy supervisor bridge.
    fn read_byte(&mut self, address: u32) -> u8 {
        let bus_address = address & ADDRESS_MASK;
        let result = self.read_checked(M68000BusAccess {
            address,
            size: M68000AccessSize::Byte,
            function_code: M68000FunctionCode::SupervisorData,
            cycle_kind: M68000CycleKind::Normal,
        });
        if T::ENABLED {
            self.tracer.trace(
                TraceContext::main_cpu(self.current_cycle, Some(self.cpu_clock_hz)),
                TraceEvent::access(
                    TraceAddressSpace::MAIN_MEMORY,
                    TraceAccessKind::Read,
                    u64::from(bus_address),
                    TraceAccessWidth::Byte,
                    result.as_ref().ok().copied().map(u64::from),
                    result.is_ok(),
                ),
            );
        }
        result.unwrap_or(0xFF) as u8
    }

    /// Writes through the legacy supervisor bridge.
    fn write_byte(&mut self, address: u32, value: u8) {
        let bus_address = address & ADDRESS_MASK;
        let handled = self
            .write_checked(
                M68000BusAccess {
                    address,
                    size: M68000AccessSize::Byte,
                    function_code: M68000FunctionCode::SupervisorData,
                    cycle_kind: M68000CycleKind::Normal,
                },
                u16::from(value),
            )
            .is_ok();
        if T::ENABLED {
            self.tracer.trace(
                TraceContext::main_cpu(self.current_cycle, Some(self.cpu_clock_hz)),
                TraceEvent::access(
                    TraceAddressSpace::MAIN_MEMORY,
                    TraceAccessKind::Write,
                    u64::from(bus_address),
                    TraceAccessWidth::Byte,
                    Some(u64::from(value)),
                    handled,
                ),
            );
        }
    }

    /// Returns open bus for unused port I/O.
    fn io_read_byte(&mut self, port: u16) -> u8 {
        if T::ENABLED {
            self.tracer.trace(
                TraceContext::main_cpu(self.current_cycle, Some(self.cpu_clock_hz)),
                TraceEvent::access(
                    TraceAddressSpace::MAIN_IO,
                    TraceAccessKind::Read,
                    u64::from(port),
                    TraceAccessWidth::Byte,
                    Some(0xFF),
                    false,
                ),
            );
        }
        0xFF
    }

    /// Ignores unused port I/O writes.
    fn io_write_byte(&mut self, port: u16, value: u8) {
        if T::ENABLED {
            self.tracer.trace(
                TraceContext::main_cpu(self.current_cycle, Some(self.cpu_clock_hz)),
                TraceEvent::access(
                    TraceAddressSpace::MAIN_IO,
                    TraceAccessKind::Write,
                    u64::from(port),
                    TraceAccessWidth::Byte,
                    Some(u64::from(value)),
                    false,
                ),
            );
        }
    }

    /// Reports no x86-style IRQ.
    fn has_irq(&self) -> bool {
        false
    }

    /// Returns no x86-style IRQ vector.
    fn acknowledge_irq(&mut self) -> u8 {
        0
    }

    /// Reports no x86-style NMI.
    fn has_nmi(&self) -> bool {
        false
    }

    /// Acknowledges no x86-style NMI.
    fn acknowledge_nmi(&mut self) {}

    /// Returns the highest MC68000 interrupt level.
    fn m68000_interrupt_level(&self) -> u8 {
        self.interrupts
            .level()
            .max(if self.mfp.irq_asserted() { 6 } else { 0 })
            .max(if self.scc.irq_asserted() { 5 } else { 0 })
            .max(
                if self.midi_card.as_ref().is_some_and(Ym3802::irq_asserted) {
                    4
                } else {
                    0
                },
            )
            .max(if self.dmac.irq_asserted() { 3 } else { 0 })
    }

    /// Acknowledges an MC68000 interrupt.
    fn m68000_acknowledge_interrupt(&mut self, level: u8) -> u8 {
        if level == 6
            && self.mfp.irq_asserted()
            && let Some(vector) = self.mfp.acknowledge_interrupt()
        {
            if T::ENABLED {
                self.tracer.trace(
                    TraceContext::main_cpu(self.current_cycle, Some(self.cpu_clock_hz)),
                    TraceEvent::maskable_interrupt(
                        trace_id::controller::X68K_MFP,
                        u16::from(level),
                        TraceInterruptAction::Acknowledge,
                        Some(u32::from(vector)),
                    ),
                );
            }
            return vector;
        }
        if level == 5
            && self.scc.irq_asserted()
            && let Some(vector) = self.scc.acknowledge_interrupt()
        {
            if T::ENABLED {
                self.tracer.trace(
                    TraceContext::main_cpu(self.current_cycle, Some(self.cpu_clock_hz)),
                    TraceEvent::maskable_interrupt(
                        trace_id::controller::X68K_SCC,
                        u16::from(level),
                        TraceInterruptAction::Acknowledge,
                        Some(u32::from(vector)),
                    ),
                );
            }
            return vector;
        }
        if level == 4
            && let Some(chip) = self.midi_card.as_mut()
            && chip.irq_asserted()
            && let Some(vector) = chip.acknowledge_interrupt()
        {
            if T::ENABLED {
                self.tracer.trace(
                    TraceContext::main_cpu(self.current_cycle, Some(self.cpu_clock_hz)),
                    TraceEvent::maskable_interrupt(
                        trace_id::controller::X68K_MIDI,
                        u16::from(level),
                        TraceInterruptAction::Acknowledge,
                        Some(u32::from(vector)),
                    ),
                );
            }
            return vector;
        }
        if level == 3
            && self.dmac.irq_asserted()
            && let Some(vector) = self.dmac.acknowledge_interrupt()
        {
            if T::ENABLED {
                self.tracer.trace(
                    TraceContext::main_cpu(self.current_cycle, Some(self.cpu_clock_hz)),
                    TraceEvent::maskable_interrupt(
                        trace_id::controller::X68K_DMAC,
                        u16::from(level),
                        TraceInterruptAction::Acknowledge,
                        Some(u32::from(vector)),
                    ),
                );
            }
            return vector;
        }
        let vector = self.interrupts.acknowledge(level);
        if T::ENABLED {
            self.tracer.trace(
                TraceContext::main_cpu(self.current_cycle, Some(self.cpu_clock_hz)),
                TraceEvent::maskable_interrupt(
                    trace_id::controller::X68K_IOC,
                    u16::from(level),
                    TraceInterruptAction::Acknowledge,
                    Some(u32::from(vector)),
                ),
            );
        }
        vector
    }

    /// Resets motherboard state on RESET assertion.
    fn m68000_reset_line(&mut self, asserted: bool) {
        if asserted {
            self.reset_devices();
        }
    }

    /// Performs a typed MC68000 read.
    fn m68000_read(&mut self, access: M68000BusAccess) -> Result<u16, M68000BusError> {
        if access.function_code == M68000FunctionCode::CpuSpace {
            let level = ((access.address >> 1) & 7) as u8;
            return Ok(u16::from(self.m68000_acknowledge_interrupt(level)));
        }
        let width = match access.size {
            M68000AccessSize::Byte => TraceAccessWidth::Byte,
            M68000AccessSize::Word => TraceAccessWidth::Word,
        };
        let kind = if matches!(
            access.function_code,
            M68000FunctionCode::UserProgram | M68000FunctionCode::SupervisorProgram
        ) {
            TraceAccessKind::Fetch
        } else {
            TraceAccessKind::Read
        };
        let bus_address = access.address & ADDRESS_MASK;
        match self.read_checked(access) {
            Ok(value) => {
                self.charge_cpu_access_wait(Self::decode_region(access.address));
                if T::ENABLED {
                    self.tracer.trace(
                        TraceContext::main_cpu(self.current_cycle, Some(self.cpu_clock_hz)),
                        TraceEvent::access(
                            TraceAddressSpace::MAIN_MEMORY,
                            kind,
                            u64::from(bus_address),
                            width,
                            Some(u64::from(value)),
                            true,
                        ),
                    );
                }
                Ok(value)
            }
            Err(error) => {
                if T::ENABLED {
                    self.tracer.trace(
                        TraceContext::main_cpu(self.current_cycle, Some(self.cpu_clock_hz)),
                        TraceEvent::access(
                            TraceAddressSpace::MAIN_MEMORY,
                            kind,
                            u64::from(bus_address),
                            width,
                            None,
                            false,
                        ),
                    );
                }
                Err(error)
            }
        }
    }

    /// Performs a typed MC68000 write.
    fn m68000_write(&mut self, access: M68000BusAccess, value: u16) -> Result<(), M68000BusError> {
        let width = match access.size {
            M68000AccessSize::Byte => TraceAccessWidth::Byte,
            M68000AccessSize::Word => TraceAccessWidth::Word,
        };
        let bus_address = access.address & ADDRESS_MASK;
        match self.write_checked(access, value) {
            Ok(()) => {
                self.charge_cpu_access_wait(Self::decode_region(access.address));
                if T::ENABLED {
                    self.tracer.trace(
                        TraceContext::main_cpu(self.current_cycle, Some(self.cpu_clock_hz)),
                        TraceEvent::access(
                            TraceAddressSpace::MAIN_MEMORY,
                            TraceAccessKind::Write,
                            u64::from(bus_address),
                            width,
                            Some(u64::from(value)),
                            true,
                        ),
                    );
                }
                Ok(())
            }
            Err(error) => {
                if T::ENABLED {
                    self.tracer.trace(
                        TraceContext::main_cpu(self.current_cycle, Some(self.cpu_clock_hz)),
                        TraceEvent::access(
                            TraceAddressSpace::MAIN_MEMORY,
                            TraceAccessKind::Write,
                            u64::from(bus_address),
                            width,
                            Some(u64::from(value)),
                            false,
                        ),
                    );
                }
                Err(error)
            }
        }
    }

    /// Returns the current CPU cycle.
    fn current_cycle(&self) -> u64 {
        self.current_cycle
    }

    /// Sets the current CPU cycle.
    fn set_current_cycle(&mut self, cycle: u64) {
        self.current_cycle = cycle;
    }

    /// Drains CPU cycles stolen by DMAC bus mastery.
    fn drain_wait_cycles(&mut self) -> i64 {
        std::mem::take(&mut self.wait_cycles)
    }

    fn cpu_should_yield(&self) -> bool {
        T::ENABLED && self.tracer.yield_requested()
    }
}

/// Validates an X68000 main-RAM size in bytes.
fn validate_main_ram_size(main_ram_size: usize) -> Result<(), String> {
    let megabytes = main_ram_size / MEBIBYTE;
    let valid = main_ram_size.is_multiple_of(MEBIBYTE)
        && (megabytes == 1
            || (2..=X68K_MAX_MAIN_RAM_SIZE / MEBIBYTE).contains(&megabytes)
                && megabytes.is_multiple_of(2));
    if valid {
        Ok(())
    } else {
        Err(format!(
            "invalid X68000 main RAM size {main_ram_size}; expected 1, 2, 4, 6, 8, 10 or 12 MiB"
        ))
    }
}

#[cfg(test)]
pub(crate) mod test_support {
    use common::{
        Bus, CpuMode, M68000AccessSize, M68000BusAccess, M68000CycleKind, M68000FunctionCode,
    };

    use super::{CGROM_SIZE, IPL_SIZE, X68kBus};
    use crate::{LoadedRoms, X68kModel};

    /// Builds a synthetic ROM set for bus tests.
    pub(crate) fn test_roms(model: X68kModel) -> LoadedRoms {
        let mut ipl = vec![0; IPL_SIZE];
        ipl[0x10000..0x10008].copy_from_slice(&[0, 0xC0, 0, 0, 0, 0xFE, 0, 8]);
        LoadedRoms {
            model,
            cgrom: vec![0xCC; CGROM_SIZE],
            ipl,
            internal_scsi: model.has_internal_scsi().then(|| vec![0x5A; 0x2000]),
            uses_compatibility_scsi: model == X68kModel::X68000Xvi,
        }
    }

    /// Audio sample rate used by bus tests.
    pub(crate) const TEST_SAMPLE_RATE: u32 = 48_000;

    /// Builds a bus from the synthetic ROM set.
    pub(crate) fn bus(model: X68kModel) -> X68kBus {
        X68kBus::new(model, CpuMode::High, test_roms(model), TEST_SAMPLE_RATE).unwrap()
    }

    /// Builds a machine from a synthetic or customized ROM set.
    pub(crate) fn machine(
        model: X68kModel,
        cpu_mode: CpuMode,
        roms: LoadedRoms,
    ) -> crate::X68kMachine {
        let bus = X68kBus::new(model, cpu_mode, roms, TEST_SAMPLE_RATE).unwrap();
        crate::X68kMachine::from_bus(model, cpu_mode, bus)
    }

    /// Builds a normal-cycle bus access.
    pub(crate) fn access(
        address: u32,
        size: M68000AccessSize,
        function_code: M68000FunctionCode,
    ) -> M68000BusAccess {
        M68000BusAccess {
            address,
            size,
            function_code,
            cycle_kind: M68000CycleKind::Normal,
        }
    }

    /// Programs a small display of the given character columns and rasters.
    pub(crate) fn tiny_display(bus: &mut X68kBus, width_characters: u16, height_rasters: u16) {
        let program = [
            width_characters + 6,
            0,
            0,
            width_characters,
            height_rasters + 2,
            0,
            0,
            height_rasters,
            0,
            height_rasters + 3,
        ];
        for (index, value) in program.into_iter().enumerate() {
            bus.crtc.write_register(index, value);
        }
        bus.contrast = 15;
    }

    /// Advances the bus in small cycle steps until the beam reaches a raster.
    pub(crate) fn advance_to_raster(bus: &mut X68kBus, raster: u16) {
        for _ in 0..1_000_000 {
            if bus.crtc.beam_position().raster == raster {
                return;
            }
            let next_cycle = bus.current_cycle + 20;
            bus.set_current_cycle(next_cycle);
            bus.synchronize_devices();
        }
        panic!("the beam never reached raster {raster}");
    }

    /// Advances the bus until the current frame completes and publishes.
    pub(crate) fn complete_frame(bus: &mut X68kBus) {
        let target = bus.crtc.frame_count() + 1;
        for _ in 0..1_000_000 {
            if bus.crtc.frame_count() >= target {
                return;
            }
            let next_cycle = bus.current_cycle + 20;
            bus.set_current_cycle(next_cycle);
            bus.synchronize_devices();
        }
        panic!("the frame never completed");
    }

    /// Writes one supervisor word through the validated bus path.
    pub(crate) fn write_word(bus: &mut X68kBus, address: u32, value: u16) {
        bus.m68000_write(
            access(
                address,
                M68000AccessSize::Word,
                M68000FunctionCode::SupervisorData,
            ),
            value,
        )
        .unwrap();
    }

    /// Reads one supervisor word through the validated bus path.
    pub(crate) fn read_word(bus: &mut X68kBus, address: u32) -> u16 {
        bus.m68000_read(access(
            address,
            M68000AccessSize::Word,
            M68000FunctionCode::SupervisorData,
        ))
        .unwrap()
    }
}

#[cfg(test)]
mod tests {
    use common::{Bus, HostDateTime, Machine as _, TraceContext, TraceEvent, TraceSink};

    use super::{
        test_support::{TEST_SAMPLE_RATE, access, bus, test_roms},
        *,
    };

    #[derive(Default)]
    struct ScheduledTrace {
        events: Vec<(TraceContext, &'static str)>,
    }

    impl TraceSink for ScheduledTrace {
        fn trace(&mut self, context: TraceContext, event: TraceEvent<'_>) {
            if let TraceEvent::Scheduled { event, .. } = event {
                self.events.push((context, event));
            }
        }
    }

    #[derive(Default)]
    struct AccessTrace {
        accesses: Vec<common::TraceAccess>,
    }

    impl TraceSink for AccessTrace {
        fn trace(&mut self, _context: TraceContext, event: TraceEvent<'_>) {
            if let TraceEvent::Access(access) = event {
                self.accesses.push(access);
            }
        }
    }

    #[test]
    fn scheduler_context_has_explicit_source_and_clock() {
        let model = X68kModel::X68000;
        let mut bus = X68kBus::new_with_trace_sink(
            model,
            CpuMode::High,
            test_roms(model),
            TEST_SAMPLE_RATE,
            ScheduledTrace::default(),
        )
        .unwrap();
        bus.scheduler.schedule(EventX68k::Keyboard, 11);
        Bus::set_current_cycle(&mut bus, 11);

        bus.process_due_events();

        let (context, _) = bus
            .tracer()
            .events
            .iter()
            .find(|(_, event)| *event == trace_id::scheduled::x68k::KEYBOARD)
            .copied()
            .unwrap();
        assert_eq!(
            context,
            TraceContext::scheduler_main(11, Some(bus.cpu_clock_hz))
        );
    }

    #[test]
    fn failed_bus_cycles_are_traced_as_unhandled() {
        let model = X68kModel::X68000;
        let mut bus = X68kBus::new_with_trace_sink(
            model,
            CpuMode::High,
            test_roms(model),
            TEST_SAMPLE_RATE,
            AccessTrace::default(),
        )
        .unwrap();
        let read = access(
            0x01E88000,
            M68000AccessSize::Byte,
            M68000FunctionCode::UserData,
        );
        let write = access(
            0x01E88000,
            M68000AccessSize::Byte,
            M68000FunctionCode::UserData,
        );

        assert!(bus.m68000_read(read).is_err());
        assert!(bus.m68000_write(write, 0x5A).is_err());
        assert_eq!(bus.tracer().accesses.len(), 2);
        assert_eq!(bus.tracer().accesses[0].address, 0xE88000);
        assert_eq!(bus.tracer().accesses[0].value, None);
        assert!(!bus.tracer().accesses[0].handled);
        assert_eq!(bus.tracer().accesses[1].address, 0xE88000);
        assert_eq!(bus.tracer().accesses[1].value, Some(0x5A));
        assert!(!bus.tracer().accesses[1].handled);
    }

    /// Confirms legacy bridge traces use the address after the 24-bit mask.
    #[test]
    fn legacy_memory_bridge_traces_24_bit_bus_addresses() {
        let model = X68kModel::X68000;
        let mut bus = X68kBus::new_with_trace_sink(
            model,
            CpuMode::High,
            test_roms(model),
            TEST_SAMPLE_RATE,
            AccessTrace::default(),
        )
        .unwrap();

        Bus::write_byte(&mut bus, 0x0100_0000, 0x5A);
        assert_eq!(Bus::read_byte(&mut bus, 0x0100_0000), 0x5A);

        assert_eq!(bus.tracer().accesses.len(), 2);
        assert!(
            bus.tracer()
                .accesses
                .iter()
                .all(|access| access.address == 0 && access.handled)
        );
    }

    /// Confirms a completed unused-port read retains its open-bus value.
    #[test]
    fn unused_port_read_traces_open_bus_value() {
        let model = X68kModel::X68000;
        let mut bus = X68kBus::new_with_trace_sink(
            model,
            CpuMode::High,
            test_roms(model),
            TEST_SAMPLE_RATE,
            AccessTrace::default(),
        )
        .unwrap();

        assert_eq!(Bus::io_read_byte(&mut bus, 0x1234), 0xFF);

        assert_eq!(bus.tracer().accesses.len(), 1);
        assert_eq!(bus.tracer().accesses[0].value, Some(0xFF));
        assert!(!bus.tracer().accesses[0].handled);
    }

    #[test]
    fn decoder_covers_every_boundary() {
        assert_eq!(
            X68kBus::<NoTrace>::decode_region(0xBFFFFB),
            X68kRegion::MainRam
        );
        assert_eq!(
            X68kBus::<NoTrace>::decode_region(0xBFFFFF),
            X68kRegion::MainRam
        );
        assert_eq!(
            X68kBus::<NoTrace>::decode_region(0xC00000),
            X68kRegion::GraphicVram
        );
        assert_eq!(
            X68kBus::<NoTrace>::decode_region(0xE80000),
            X68kRegion::Crtc
        );
        assert_eq!(
            X68kBus::<NoTrace>::decode_region(0xE82000),
            X68kRegion::Palette
        );
        assert_eq!(
            X68kBus::<NoTrace>::decode_region(0xE82400),
            X68kRegion::VideoController
        );
        assert_eq!(X68kBus::<NoTrace>::decode_region(0xE88000), X68kRegion::Mfp);
        assert_eq!(X68kBus::<NoTrace>::decode_region(0xE8A000), X68kRegion::Rtc);
        assert_eq!(X68kBus::<NoTrace>::decode_region(0xE9A000), X68kRegion::Ppi);
        assert_eq!(X68kBus::<NoTrace>::decode_region(0xE9BFFF), X68kRegion::Ppi);
        assert_eq!(
            X68kBus::<NoTrace>::decode_region(0xEAFFFF),
            X68kRegion::BuiltinDevice
        );
        assert_eq!(
            X68kBus::<NoTrace>::decode_region(0xEB0000),
            X68kRegion::Sprite
        );
        assert_eq!(
            X68kBus::<NoTrace>::decode_region(0xEBFFFF),
            X68kRegion::Sprite
        );
        assert_eq!(
            X68kBus::<NoTrace>::decode_region(0xEC0000),
            X68kRegion::UserIo
        );
        assert_eq!(
            X68kBus::<NoTrace>::decode_region(0xED3FFF),
            X68kRegion::Sram
        );
        assert_eq!(
            X68kBus::<NoTrace>::decode_region(0xED4000),
            X68kRegion::Unmapped
        );
        assert_eq!(
            X68kBus::<NoTrace>::decode_region(0xFFFFFF),
            X68kRegion::IplRom
        );
        assert_eq!(
            X68kBus::<NoTrace>::decode_region(0x1_000000),
            X68kRegion::MainRam
        );
    }

    #[test]
    fn explicit_main_ram_size_seeds_sram_and_bounds_ram_access() {
        let mut bus = X68kBus::<NoTrace>::with_main_ram_size(
            X68kModel::X68000,
            CpuMode::High,
            test_roms(X68kModel::X68000),
            TEST_SAMPLE_RATE,
            4 * MEBIBYTE,
        )
        .unwrap();
        let supervisor = M68000FunctionCode::SupervisorData;

        assert_eq!(bus.main_ram_size(), 4 * MEBIBYTE);
        assert_eq!(&bus.sram_data()[0x08..0x0C], &(4_u32 << 20).to_be_bytes());
        assert!(
            bus.m68000_write(access(0x3F_FFFF, M68000AccessSize::Byte, supervisor), 0x5A,)
                .is_ok()
        );
        assert!(
            bus.m68000_read(access(0x40_0000, M68000AccessSize::Byte, supervisor))
                .is_err()
        );
    }

    #[test]
    fn invalid_main_ram_sizes_are_rejected() {
        for size in [0, 3 * MEBIBYTE, 5 * MEBIBYTE, 13 * MEBIBYTE, MEBIBYTE + 512] {
            assert!(
                X68kBus::<NoTrace>::with_main_ram_size(
                    X68kModel::X68000,
                    CpuMode::High,
                    test_roms(X68kModel::X68000),
                    TEST_SAMPLE_RATE,
                    size,
                )
                .is_err(),
                "{size} should not be accepted"
            );
        }
    }

    #[test]
    fn ppi_accepts_ipl_initialization_and_reports_idle_joysticks() {
        let mut bus = bus(X68kModel::X68000);
        let supervisor = M68000FunctionCode::SupervisorData;
        bus.m68000_write(access(0xE9A007, M68000AccessSize::Byte, supervisor), 0x92)
            .unwrap();
        assert_eq!(
            bus.m68000_read(access(0xE9A001, M68000AccessSize::Byte, supervisor)),
            Ok(0xFF)
        );
        assert_eq!(
            bus.m68000_read(access(0xE9A003, M68000AccessSize::Byte, supervisor)),
            Ok(0xFF)
        );
        bus.m68000_write(access(0xE9A005, M68000AccessSize::Byte, supervisor), 0x37)
            .unwrap();
        assert_eq!(
            bus.m68000_read(access(0xE9A004, M68000AccessSize::Word, supervisor)),
            Ok(0xFF37)
        );
        assert_eq!(
            bus.m68000_read(access(0xE9A009, M68000AccessSize::Byte, supervisor)),
            Ok(0xFF)
        );
    }

    #[test]
    fn sprite_window_reaches_the_controller_and_masks_apply() {
        let mut bus = bus(X68kModel::X68000);
        let supervisor = M68000FunctionCode::SupervisorData;
        bus.m68000_write(access(0xEB0004, M68000AccessSize::Word, supervisor), 0xFFFF)
            .unwrap();
        assert_eq!(
            bus.m68000_read(access(0xEB0004, M68000AccessSize::Word, supervisor)),
            Ok(0xCFFF)
        );
        bus.m68000_write(access(0xEB8000, M68000AccessSize::Word, supervisor), 0x1234)
            .unwrap();
        bus.m68000_write(access(0xEB8001, M68000AccessSize::Byte, supervisor), 0x009A)
            .unwrap();
        assert_eq!(
            bus.m68000_read(access(0xEB8000, M68000AccessSize::Word, supervisor)),
            Ok(0x9A9A)
        );
        assert_eq!(
            bus.m68000_read(access(0xEB0400, M68000AccessSize::Word, supervisor)),
            Ok(0xFFFF)
        );
        assert!(
            bus.m68000_read(access(
                0xEB0000,
                M68000AccessSize::Word,
                M68000FunctionCode::UserData
            ))
            .is_err()
        );
    }

    #[test]
    fn sprite_window_gates_on_the_crtc_memory_mode() {
        let mut bus = bus(X68kModel::X68000);
        let supervisor = M68000FunctionCode::SupervisorData;
        bus.crtc.write_register(20, 0x0016);
        assert!(
            bus.m68000_read(access(0xEB0000, M68000AccessSize::Word, supervisor))
                .is_err()
        );
        assert!(
            bus.m68000_read(access(0xEB8000, M68000AccessSize::Word, supervisor))
                .is_err()
        );
        assert!(
            bus.m68000_read(access(0xEB0840, M68000AccessSize::Word, supervisor))
                .is_err()
        );
        bus.m68000_write(access(0xEB0800, M68000AccessSize::Word, supervisor), 0x0123)
            .unwrap();
        assert_eq!(
            bus.m68000_read(access(0xEB0800, M68000AccessSize::Word, supervisor)),
            Ok(0x0123)
        );
        assert_eq!(
            bus.m68000_read(access(0xEB4000, M68000AccessSize::Word, supervisor)),
            Ok(0xFFFF)
        );
        bus.crtc.write_register(20, 0x0004);
        bus.m68000_write(access(0xEB0000, M68000AccessSize::Word, supervisor), 0x0055)
            .unwrap();
        assert_eq!(
            bus.m68000_read(access(0xEB0000, M68000AccessSize::Word, supervisor)),
            Ok(0x0055)
        );
    }

    #[test]
    fn reset_vectors_use_ipl_but_normal_zero_is_ram() {
        let mut bus = bus(X68kModel::X68000);
        for (address, expected) in [(0, 0x00C0), (2, 0), (4, 0x00FE), (6, 8)] {
            let mut vector_access = access(
                address,
                M68000AccessSize::Word,
                M68000FunctionCode::SupervisorProgram,
            );
            vector_access.cycle_kind = M68000CycleKind::ResetVector;
            assert_eq!(bus.m68000_read(vector_access), Ok(expected));
        }
        assert_eq!(
            bus.m68000_read(access(
                0,
                M68000AccessSize::Word,
                M68000FunctionCode::SupervisorData
            )),
            Ok(0)
        );
    }

    #[test]
    fn standard_and_enhanced_protection_use_function_codes() {
        let mut bus = bus(X68kModel::X68000);
        let user = M68000FunctionCode::UserData;
        let supervisor = M68000FunctionCode::SupervisorData;
        assert!(
            bus.m68000_read(access(0, M68000AccessSize::Byte, user))
                .is_err()
        );
        assert_eq!(
            bus.m68000_read(access(0, M68000AccessSize::Byte, supervisor)),
            Ok(0)
        );
        bus.m68000_write(access(0xEAFF81, M68000AccessSize::Byte, supervisor), 1)
            .unwrap();
        assert!(
            bus.m68000_read(access(0x200000, M68000AccessSize::Byte, user))
                .is_err()
        );
        assert_eq!(
            bus.m68000_read(access(0x240000, M68000AccessSize::Byte, user)),
            Ok(0)
        );
        assert!(
            bus.m68000_read(access(0xEAFF81, M68000AccessSize::Byte, supervisor))
                .is_err()
        );
    }

    #[test]
    fn original_model_mirrors_the_ipl_rom_in_the_lower_window() {
        let mut roms = test_roms(X68kModel::X68000);
        for (offset, byte) in roms.ipl.iter_mut().enumerate() {
            *byte = (offset ^ offset >> 8 ^ offset >> 16) as u8;
        }
        let mut original =
            X68kBus::new(X68kModel::X68000, CpuMode::High, roms, TEST_SAMPLE_RATE).unwrap();
        let mut super_model = bus(X68kModel::X68000Super);
        let supervisor = M68000FunctionCode::SupervisorData;
        for offset in [0x0000, 0x1234, 0x10004, 0x1FFFE] {
            let lower = access(0xFC0000 + offset, M68000AccessSize::Word, supervisor);
            let upper = access(0xFE0000 + offset, M68000AccessSize::Word, supervisor);
            let byte = |index: u32| (index ^ index >> 8 ^ index >> 16) as u8;
            let expected = u16::from_be_bytes([byte(offset), byte(offset + 1)]);
            assert_eq!(original.m68000_read(lower), Ok(expected));
            assert_eq!(original.m68000_read(upper), Ok(expected));
            assert_eq!(original.peek_byte(0xFC0001 + offset), byte(offset + 1));
        }
        let read = access(0xFC0000, M68000AccessSize::Byte, supervisor);
        assert_eq!(super_model.m68000_read(read), Ok(0x5A));
        let fill = access(0xFC2000, M68000AccessSize::Byte, supervisor);
        assert_eq!(super_model.m68000_read(fill), Ok(0xFF));
    }

    #[test]
    fn every_enhanced_mask_controls_its_two_megabyte_block() {
        let mut bus = bus(X68kModel::X68000Super);
        for (index, register) in [0xEAFF81, 0xEAFF83, 0xEAFF85, 0xEAFF87, 0xEAFF89]
            .into_iter()
            .enumerate()
        {
            bus.m68000_write(
                access(
                    register,
                    M68000AccessSize::Byte,
                    M68000FunctionCode::SupervisorData,
                ),
                0x80,
            )
            .unwrap();
            let protected_address = 0x200000 + index as u32 * 0x200000 + 7 * 0x40000;
            assert!(
                bus.m68000_read(access(
                    protected_address,
                    M68000AccessSize::Byte,
                    M68000FunctionCode::UserData,
                ))
                .is_err()
            );
        }
    }

    #[test]
    fn cpu_space_acknowledges_the_highest_routed_interrupt() {
        let mut bus = bus(X68kModel::X68000);
        bus.assert_interrupt(InterruptSource::Dmac, 0x44);
        bus.assert_interrupt(InterruptSource::Mfp, 0x46);
        assert_eq!(bus.m68000_interrupt_level(), 6);
        assert_eq!(bus.m68000_acknowledge_interrupt(6), 0x46);
        assert_eq!(bus.m68000_interrupt_level(), 3);
        assert_eq!(bus.m68000_acknowledge_interrupt(6), 0x18);
    }

    #[test]
    fn phase_two_register_lanes_and_mirrors_match_the_board() {
        let mut bus = bus(X68kModel::X68000);
        let supervisor = M68000FunctionCode::SupervisorData;
        // R00 keeps the low byte with its hard-wired bit 0 set.
        bus.m68000_write(access(0xE80000, M68000AccessSize::Word, supervisor), 0x1234)
            .unwrap();
        assert_eq!(
            bus.m68000_read(access(0xE80800, M68000AccessSize::Word, supervisor)),
            Ok(0x0035)
        );
        bus.m68000_write(access(0xE82202, M68000AccessSize::Word, supervisor), 0xABCD)
            .unwrap();
        assert_eq!(
            bus.m68000_read(access(0xE82202, M68000AccessSize::Word, supervisor)),
            Ok(0xABCD)
        );
        assert!(
            bus.m68000_read(access(0xE88000, M68000AccessSize::Byte, supervisor))
                .is_err()
        );
        bus.m68000_write(access(0xE88017, M68000AccessSize::Byte, supervisor), 0x40)
            .unwrap();
        assert_eq!(
            bus.m68000_read(access(0xE88057, M68000AccessSize::Byte, supervisor)),
            Ok(0x40)
        );
        assert!(
            bus.m68000_read(access(0xE88031, M68000AccessSize::Byte, supervisor))
                .is_err()
        );
    }

    #[test]
    fn rtc_seeds_once_as_years_since_1980() {
        fn calendar() -> HostDateTime {
            HostDateTime {
                year: 2026,
                month: 7,
                day: 10,
                day_of_week: 5,
                hour: 12,
                minute: 34,
                second: 56,
            }
        }

        let bus = bus(X68kModel::X68000);
        let mut machine = crate::X68kMachine::from_bus(X68kModel::X68000, CpuMode::High, bus);
        machine
            .set_host_date_time_source(std::sync::Arc::new(common::FixedHostDateTime(calendar())));
        let supervisor = M68000FunctionCode::SupervisorData;
        assert_eq!(
            machine
                .bus
                .m68000_read(access(0xE8A017, M68000AccessSize::Byte, supervisor)),
            Ok(6)
        );
        assert_eq!(
            machine
                .bus
                .m68000_read(access(0xE8A057, M68000AccessSize::Byte, supervisor)),
            Ok(6)
        );
        assert!(
            machine
                .bus
                .m68000_read(access(0xE8A016, M68000AccessSize::Byte, supervisor))
                .is_err()
        );
    }

    #[test]
    fn mfp_interrupts_route_at_level_six() {
        let mut bus = bus(X68kModel::X68000);
        let supervisor = M68000FunctionCode::SupervisorData;
        for (address, value) in [
            (0xE88007, 0x20),
            (0xE88013, 0x20),
            (0xE88017, 0x40),
            (0xE8801F, 1),
            (0xE88019, 1),
        ] {
            bus.m68000_write(access(address, M68000AccessSize::Byte, supervisor), value)
                .unwrap();
        }
        bus.set_current_cycle(20);
        bus.synchronize_devices();
        assert_eq!(bus.m68000_interrupt_level(), 6);
        assert_eq!(bus.m68000_acknowledge_interrupt(6), 0x4D);
        assert_eq!(bus.m68000_interrupt_level(), 0);
    }

    #[test]
    fn keyboard_bytes_cross_the_mfp_usart() {
        let mut bus = bus(X68kModel::X68000);
        let supervisor = M68000FunctionCode::SupervisorData;
        for (address, value) in [
            (0xE88021, 13),
            (0xE8802B, 1),
            (0xE8802D, 1),
            (0xE8E007, 8),
            (0xE8802F, 0x49),
        ] {
            bus.m68000_write(access(address, M68000AccessSize::Byte, supervisor), value)
                .unwrap();
        }
        bus.set_current_cycle(20_000);
        bus.synchronize_devices();
        bus.push_keyboard_scancode(0x1E);
        bus.set_current_cycle(40_000);
        bus.synchronize_devices();
        assert_ne!(
            bus.m68000_read(access(0xE8802B, M68000AccessSize::Byte, supervisor))
                .unwrap()
                & 0x80,
            0
        );
        assert_eq!(
            bus.m68000_read(access(0xE8802F, M68000AccessSize::Byte, supervisor)),
            Ok(0x1E)
        );
    }

    #[test]
    fn mfp_accesses_wait_four_cycles_each() {
        let mut bus = bus(X68kModel::X68000);
        let supervisor = M68000FunctionCode::SupervisorData;
        assert_eq!(bus.drain_wait_cycles(), 0);
        for _ in 0..10 {
            bus.m68000_read(access(0xE88001, M68000AccessSize::Byte, supervisor))
                .unwrap();
        }
        assert_eq!(bus.drain_wait_cycles(), 40);
    }

    #[test]
    fn main_ram_word_accesses_wait_one_refresh_cycle_per_eight() {
        let mut bus = bus(X68kModel::X68000);
        let supervisor = M68000FunctionCode::SupervisorData;
        for index in 0..8u32 {
            bus.m68000_read(access(index * 2, M68000AccessSize::Word, supervisor))
                .unwrap();
        }
        assert_eq!(bus.drain_wait_cycles(), 1);
        for index in 0..8u32 {
            bus.m68000_write(access(index * 2, M68000AccessSize::Word, supervisor), 0)
                .unwrap();
        }
        assert_eq!(bus.drain_wait_cycles(), 1);
    }

    #[test]
    fn region_waits_match_the_measured_penalty_table() {
        assert_eq!(cpu_access_wait_cycles(X68kRegion::MainRam), 0);
        assert_eq!(cpu_access_wait_cycles(X68kRegion::VideoController), 1);
        assert_eq!(cpu_access_wait_cycles(X68kRegion::Crtc), 1);
        assert_eq!(cpu_access_wait_cycles(X68kRegion::Sram), 1);
        assert_eq!(cpu_access_wait_cycles(X68kRegion::IplRom), 1);
        assert_eq!(cpu_access_wait_cycles(X68kRegion::GraphicVram), 1);
        assert_eq!(cpu_access_wait_cycles(X68kRegion::Opm), 2);
        assert_eq!(cpu_access_wait_cycles(X68kRegion::Ioc), 2);
        assert_eq!(cpu_access_wait_cycles(X68kRegion::TextVram), 2);
        assert_eq!(cpu_access_wait_cycles(X68kRegion::Palette), 3);
        assert_eq!(cpu_access_wait_cycles(X68kRegion::Mfp), 4);
        assert_eq!(cpu_access_wait_cycles(X68kRegion::Scc), 6);
        assert_eq!(cpu_access_wait_cycles(X68kRegion::Dmac), 15);
        assert_eq!(cpu_access_wait_cycles(X68kRegion::Midi), 0);
    }

    #[test]
    fn interrupt_acknowledge_and_legacy_bridge_stay_wait_free() {
        let model = X68kModel::X68000;
        let mut bus = X68kBus::new_with_trace_sink(
            model,
            CpuMode::High,
            test_roms(model),
            TEST_SAMPLE_RATE,
            AccessTrace::default(),
        )
        .unwrap();
        bus.m68000_read(access(
            0x0E,
            M68000AccessSize::Word,
            M68000FunctionCode::CpuSpace,
        ))
        .unwrap();
        Bus::read_byte(&mut bus, 0xE88001);
        Bus::write_byte(&mut bus, 0x001000, 0x12);
        assert_eq!(bus.drain_wait_cycles(), 0);
        assert_eq!(bus.tracer().accesses.len(), 2);
        assert_eq!(bus.tracer().accesses[0].kind, TraceAccessKind::Read);
        assert_eq!(bus.tracer().accesses[0].address, 0xE88001);
        assert!(bus.tracer().accesses[0].handled);
        assert_eq!(bus.tracer().accesses[1].kind, TraceAccessKind::Write);
        assert_eq!(bus.tracer().accesses[1].address, 0x001000);
        assert!(bus.tracer().accesses[1].handled);
    }

    #[test]
    fn failed_accesses_charge_no_wait() {
        let mut bus = bus(X68kModel::X68000);
        let supervisor = M68000FunctionCode::SupervisorData;
        bus.m68000_read(access(0xED4000, M68000AccessSize::Byte, supervisor))
            .unwrap_err();
        bus.m68000_write(access(0xED4000, M68000AccessSize::Byte, supervisor), 0xFF)
            .unwrap_err();
        assert_eq!(bus.drain_wait_cycles(), 0);
    }

    /// Cycle at which the idle advance tests start.
    const IDLE_START_CYCLE: u64 = 1_000;

    /// Pending DMAC wait cycles of the idle advance tests.
    const PENDING_WAIT_CYCLES: i64 = 40;

    /// Returns the cycle up to which the DMAC holds the bus.
    fn bus_release_cycle(bus: &X68kBus) -> u64 {
        bus.current_cycle() + bus.wait_cycles.max(0) as u64
    }

    #[test]
    fn idle_advance_reduces_the_pending_wait_cycles() {
        for (idle_cycles, remaining_wait) in [(0, 40), (15, 25), (40, 0), (100, 0)] {
            let mut bus = bus(X68kModel::X68000);
            Bus::set_current_cycle(&mut bus, IDLE_START_CYCLE);
            bus.add_test_wait_cycles(PENDING_WAIT_CYCLES);
            let release_before = bus_release_cycle(&bus);
            bus.advance_idle_to(IDLE_START_CYCLE + idle_cycles);
            assert!(release_before <= bus_release_cycle(&bus));
            assert_eq!(bus.current_cycle(), IDLE_START_CYCLE + idle_cycles);
            assert_eq!(bus.drain_wait_cycles(), remaining_wait);
        }
    }

    #[test]
    fn idle_advance_clears_a_negative_wait_count() {
        let mut bus = bus(X68kModel::X68000);
        Bus::set_current_cycle(&mut bus, IDLE_START_CYCLE);
        bus.add_test_wait_cycles(-5);
        let release_before = bus_release_cycle(&bus);
        bus.advance_idle_to(IDLE_START_CYCLE + 10);
        assert!(release_before <= bus_release_cycle(&bus));
        assert_eq!(bus.drain_wait_cycles(), 0);
    }

    #[test]
    fn idle_advance_never_rewinds_the_current_cycle() {
        let mut bus = bus(X68kModel::X68000);
        Bus::set_current_cycle(&mut bus, IDLE_START_CYCLE);
        bus.add_test_wait_cycles(PENDING_WAIT_CYCLES);
        bus.advance_idle_to(IDLE_START_CYCLE - 10);
        assert_eq!(bus.current_cycle(), IDLE_START_CYCLE);
        assert_eq!(bus.drain_wait_cycles(), PENDING_WAIT_CYCLES);
    }

    /// A CPU that wakes up drains the wait cycles left after the idle time.
    /// A wake-up at the start of the DMAC transfer waits for all of it, one in
    /// the middle for the rest and one after its end for nothing.
    #[test]
    fn wake_up_waits_for_the_rest_of_the_transfer() {
        for (wake_offset, wake_wait) in [
            (0, PENDING_WAIT_CYCLES),
            (PENDING_WAIT_CYCLES / 2, PENDING_WAIT_CYCLES / 2),
            (PENDING_WAIT_CYCLES + 1, 0),
        ] {
            let mut bus = bus(X68kModel::X68000);
            Bus::set_current_cycle(&mut bus, IDLE_START_CYCLE);
            bus.add_test_wait_cycles(PENDING_WAIT_CYCLES);
            bus.advance_idle_to(IDLE_START_CYCLE + wake_offset as u64);
            assert_eq!(bus.drain_wait_cycles(), wake_wait);
        }
    }

    /// The top word of the 12 MiB main-RAM area is ordinary RAM when installed,
    /// not an always-faulting aperture. Dai Makaimura's OPM driver writes there.
    #[test]
    fn top_of_main_ram_is_backed_when_installed() {
        let mut bus = bus(X68kModel::X68000);
        test_support::write_word(&mut bus, 0xBFFFFE, 0x1234);
        assert_eq!(test_support::read_word(&mut bus, 0xBFFFFE), 0x1234);
    }

    /// With less than 12 MiB installed the same address is unpopulated and still
    /// bus-errors, matching the expansion-ROM-pointer probe on real hardware.
    #[test]
    fn top_of_main_ram_faults_when_absent() {
        let mut bus: X68kBus = X68kBus::with_main_ram_size(
            X68kModel::X68000,
            CpuMode::High,
            test_roms(X68kModel::X68000),
            TEST_SAMPLE_RATE,
            2 * MEBIBYTE,
        )
        .unwrap();
        let supervisor = M68000FunctionCode::SupervisorData;
        bus.m68000_read(access(0xBFFFFE, M68000AccessSize::Word, supervisor))
            .unwrap_err();
        bus.m68000_write(access(0xBFFFFE, M68000AccessSize::Word, supervisor), 0)
            .unwrap_err();
    }

    /// Plays 10000 uneven audio steps and checks that no output frame is lost.
    fn assert_frames_follow_the_elapsed_time(create_bus: impl Fn() -> X68kBus) {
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
        assert_frames_follow_the_elapsed_time(|| bus(X68kModel::X68000));
    }
}
