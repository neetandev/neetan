//! PC-6000 system bus.

mod fdc;
mod fdc_execution;
mod floppy;
#[cfg(test)]
mod floppy_test_support;
mod io_read;
mod io_write;
mod ppi_link;
mod sector_buffer;

use common::{
    JoystickState, NoTrace, TraceAccessKind, TraceAccessWidth, TraceAddressSpace, TraceContext,
    TraceEvent, TraceInterruptAction, TraceInterruptKind, TracePresentation, TraceSink, trace_id,
};
use device::{
    cassette::{CassetteDeck, CassetteError, CassetteRead, parse_tape},
    floppy_drive::FloppyDrive,
    i8251_serial::I8251Serial,
    opn_fm::{FmTimerAction, OpnFm, Ym2203},
    psg::Ay38910,
    subcontroller_pc6000::SubHle,
    upd765a_fdc::{
        FloppyController, Upd765aFdc,
        sequencer::{DRIVE_COUNT, FdcSequencer, SequencerTiming},
    },
    upd7752::{self, Upd7752, Upd7752State},
};
use floppy::{MOTOR_LATCH_ALL_OFF, floppy_drive_model, stopped_floppy_drives};
use ppi_link::{PpiEffect, PpiLink};
use sector_buffer::SectorBuffer;
use software_renderer::{
    PC60_MK2_HEIGHT, PC60_MK2_WIDTH, Pc60RenderModel, RenderInputs60, RenderInputsSr, render_pc60,
    render_sr,
};
use step_synthesis::{Clock, Rate, StereoMixer, StereoMixerState};

use crate::{
    config::{ClockConfig, Pc6000Model},
    interrupt::{InterruptController, IrqSource},
    memory::{BankWindow, Pc6000Memory},
    rom::LoadedRoms,
    scheduler::{Event60, Pc6000Scheduler},
};

/// Open-bus value returned by unmapped I/O reads.
const OPEN_BUS: u8 = 0xFF;

/// PC-6001 base display resolution.
const DISPLAY_WIDTH: u32 = 256;
const DISPLAY_HEIGHT: u32 = 192;
/// PC-6001mkII display resolution.
const MK2_DISPLAY_WIDTH: u32 = PC60_MK2_WIDTH as u32;
const MK2_DISPLAY_HEIGHT: u32 = PC60_MK2_HEIGHT as u32;
const BYTES_PER_PIXEL: usize = 4;

/// AY-3-8910 input clock (main crystal divided by four).
const AY_INPUT_CLOCK_HZ: u32 = 1_996_800;

/// YM2203 input clock on the SR generation (main crystal divided by two).
const OPN_INPUT_CLOCK_HZ: u32 = 3_993_600;

/// Mixing level for the uPD7752 voice relative to the PSG/FM output.
const VOICE_MIX_LEVEL: f32 = 0.4;

/// Index of the parallel port B of the PSG.
const PSG_PORT_B: u8 = 1;
/// Port B bit selecting the joystick read through port A: high for joystick 1
/// and low for joystick 2.
const PORT_B_JOYSTICK_SELECT: u8 = 0x40;

/// The PSG/FM device: the discrete AY-3-8910 on the earlier machines, or the
/// YM2203 (OPN) on the SR generation, whose SSG answers the same PSG ports.
enum SoundChip {
    Ay(Box<Ay38910>),
    Opn(Box<OpnFm<Ym2203>>),
}

save_state::runtime_state! {
/// Complete authoritative PC-6000 family bus state.
#[derive(Clone)]
pub(crate) struct Pc6000BusState {
    memory: crate::memory::Pc6000MemoryState,
    scheduler: common::SchedulerState,
    interrupt: crate::interrupt::InterruptController,
    ppi: crate::bus::ppi_link::PpiLinkState,
    sub: device::subcontroller_pc6000::SubHle,
    sound_ay: Option<device::psg::Ay38910State>,
    sound_opn: Option<device::opn_fm::Ym2203RuntimeState>,
    voice: Upd7752State,
    serial: device::i8251_serial::I8251SerialState,
    cassette: device::cassette::CassetteDeckState,
    cassette_active: bool,
    fdc: device::upd765a_fdc::Upd765aFdcState,
    fdc_sequencer: device::upd765a_fdc::sequencer::FdcSequencerState,
    floppy: device::upd765a_fdc::FloppyControllerState,
    floppy_drives: [device::floppy_drive::FloppyDriveState; DRIVE_COUNT],
    floppy_motor_latch: u8,
    fdc_external_selected: bool,
    sector_buffer: crate::bus::sector_buffer::SectorBuffer,
    memory_wait_cycles: i64,
    bus_request_active: bool,
    scanline: u16,
    current_cycle: u64,
    timer_enabled: bool,
    timer_irq_masked: bool,
    timer_hz_divider: u64,
    joystick_inputs: [u8; 2],
    system_latch: u8,
    background_color_bank: u8,
    extended_vram_bank: u8,
    extended_graphics_bitmap: bool,
    extended_graphics_two_bpp: bool,
    extended_graphics_text: bool,
    sr_text_mode: bool,
    sr_text_rows: u8,
    sr_width_80: bool,
    sr_compatibility: bool,
    sr_scroll_x: u16,
    sr_scroll_y: u8,
    sr_bitmap_x_offset: u8,
    sr_bitmap_y_offset: u8,
    presented_frames: u64,
    mixer: StereoMixerState,
}}

impl Pc6000Bus<NoTrace> {
    /// Creates an untraced bus for `model` at the given audio sample rate.
    pub fn new(model: Pc6000Model, sample_rate: u32) -> Self {
        Self::new_with_trace_sink(model, sample_rate, NoTrace)
    }
}

/// Timer base divider of the mkII timer, also used by the SR compatible mode.
const TIMER_BASE_DIVIDER: u64 = 4;
/// Timer base divider of the native SR mode.
const TIMER_BASE_DIVIDER_SR: u64 = 0x80;
/// Timer base frequency numerator: 487.5 Hz scaled by two to stay integral.
const TIMER_BASE_FREQ_X2: u64 = 975;
/// Power-on timer rate divider.
const TIMER_DEFAULT_HZ_DIV: u64 = 3;
/// Power-on timer rate divider of the SR models.
const TIMER_DEFAULT_HZ_DIV_SR: u64 = 0x7F;

/// Vertical retrace / frame rate.
const VRTC_HZ: u64 = 60;
/// Scanlines per frame (including blanking).
const LINES_PER_FRAME: u64 = 262;
/// Active display lines that steal the bus from the CPU.
const ACTIVE_DISPLAY_LINES: u16 = 192;
/// Fraction of each active scanline the video circuit holds the bus: the CPU is
/// stalled for `BUSREQ_NUMERATOR / BUSREQ_DENOMINATOR` of the line period.
const BUSREQ_NUMERATOR: u64 = 296;
const BUSREQ_DENOMINATOR: u64 = 455;

/// Memory wait states (in main-clock cycles) added per access.
const MEMORY_WAIT_CYCLES: i64 = 1;
/// Below this address a memory access incurs a wait state.
const MEMORY_WAIT_LIMIT: u32 = 0x8000;
/// I/O ports in this 16-port block (0xA0-0xAF, the PSG/FM) incur a wait state.
const IO_WAIT_BLOCK: u16 = 0xA0;
/// Keyboard scan rate.
const KEY_SCAN_HZ: u64 = 250;
/// Cassette byte delivery rate (1200 baud over a twelve-bit frame).
const CASSETTE_BYTE_HZ: u64 = 100;

/// Delay between a query of the game keys and its answer, in microseconds.
const GAME_KEY_REPLY_MICROSECONDS: u64 = 3_000;
/// Delay before an answer tries an occupied latch again, in microseconds.
const GAME_KEY_RETRY_MICROSECONDS: u64 = 100;

/// Sub-controller command that switches between alphanumeric and kana keys.
const SUB_COMMAND_TOGGLE_KANA: u8 = 0x04;
/// Sub-controller command that switches between hiragana and katakana keys.
const SUB_COMMAND_TOGGLE_KATAKANA: u8 = 0x05;
/// Sub-controller command that queries the state of the game keys.
const SUB_COMMAND_GAME_KEYS: u8 = 0x06;
/// Sub-controller command that starts the cassette transport.
const SUB_COMMAND_CASSETTE_PLAY: u8 = 0x19;
/// Sub-controller command that stops the cassette transport.
const SUB_COMMAND_CASSETTE_STOP: u8 = 0x1A;

/// System-latch bit that drives the cassette motor (PLAY when set).
const SYSTEM_LATCH_CASSETTE_MOTOR: u8 = 0x08;
/// Sub-CPU vector raised when a cassette data byte is ready.
const CASSETTE_DATA_VECTOR: u8 = 0x08;
/// Sub-CPU vector raised at the end of the tape.
const CASSETTE_END_VECTOR: u8 = 0x12;

/// Video RAM base addresses selected by system-latch bits [2:1].
const VIDEO_RAM_BASES: [u16; 4] = [0xC000, 0xE000, 0x8000, 0xA000];

/// mkII video base offsets into work RAM, selected by the combined VRAM bank
/// and system-latch bits.
const MK2_VIDEO_BASE_OFFSETS: [u16; 8] = [
    0x8000, 0xC000, 0xC000, 0xE000, 0x0000, 0x8000, 0x4000, 0xA000,
];

/// PC-6000 system bus.
pub struct Pc6000Bus<T: TraceSink = NoTrace> {
    model: Pc6000Model,
    clocks: ClockConfig,
    memory: Pc6000Memory,
    /// Event scheduler.
    pub(crate) scheduler: Pc6000Scheduler,
    interrupt: InterruptController,
    ppi: PpiLink,
    sub: SubHle,
    sound: SoundChip,
    voice: Upd7752,
    /// SR serial port (ports 0x80-0x81); always TX-ready so polling never hangs.
    serial: I8251Serial,
    cassette: CassetteDeck,
    cassette_active: bool,
    /// Built-in non-intelligent uPD765A, driven directly by the main CPU.
    fdc: Upd765aFdc,
    /// Seeks and execution phases of the built-in FDC.
    fdc_sequencer: FdcSequencer,
    /// Disks in the drives of the built-in FDC.
    floppy: FloppyController,
    /// Spindles and heads of the drives on the four unit selects.
    floppy_drives: [FloppyDrive; DRIVE_COUNT],
    /// Motor latch of the drives (port 0xD6).
    floppy_motor_latch: u8,
    /// Port 0xB1 bit 2: the external intelligent unit is selected. The external
    /// path is unimplemented, so the built-in FDC only answers while this is clear.
    fdc_external_selected: bool,
    /// Buffer RAM of the DMA transfers of the built-in FDC.
    sector_buffer: SectorBuffer,
    /// Memory/I/O wait cycles accrued since the CPU last drained them.
    memory_wait_cycles: i64,
    /// Whether the video circuit currently holds the bus (CPU stalled).
    busreq_active: bool,
    /// Current scanline counter (0..LINES_PER_FRAME).
    scanline: u16,
    /// Main-clock cycles per scanline.
    line_period: u64,
    /// Main-clock cycles the bus is held per active scanline.
    busreq_window: u64,
    current_cycle: u64,
    timer_enabled: bool,
    timer_irq_masked: bool,
    timer_hz_div: u64,
    /// Active-low direction and button bits of joystick 1 and 2.
    joystick_inputs: [u8; 2],
    system_latch: u8,
    bgcol_bank: u8,
    ex_vram_bank: u8,
    exgfx_bitmap: bool,
    exgfx_2bpp: bool,
    exgfx_text: bool,
    sr_text_mode: bool,
    sr_text_rows: u8,
    sr_width80: bool,
    sr_compat: bool,
    sr_scroll_x: u16,
    sr_scroll_y: u8,
    sr_bitmap_x_offset: u8,
    sr_bitmap_y_offset: u8,
    rom_bindings: Vec<save_state::ResourceBinding>,
    framebuffer: Vec<u8>,
    presented_frames: u64,
    /// Clock of the current cycle.
    cycle_clock: Clock,
    /// Sum of the band limited sources. Its frame count applies to every source.
    mixer: StereoMixer,
    /// Bus-activity tracer (a no-op by default).
    tracer: T,
}

impl<T: TraceSink> Pc6000Bus<T> {
    /// Creates a traced bus for `model` at the given audio sample rate.
    pub fn new_with_trace_sink(model: Pc6000Model, sample_rate: u32, tracer: T) -> Self {
        let clocks = ClockConfig {
            main_clock_hz: model.main_clock_hz(),
            sample_rate,
        };
        let cycle_clock = Clock::new(Rate::from_hertz(model.main_clock_hz()));
        let sound = if model.has_fm() {
            SoundChip::Opn(Box::new(OpnFm::new(
                model.main_clock_hz(),
                OPN_INPUT_CLOCK_HZ,
            )))
        } else {
            SoundChip::Ay(Box::new(Ay38910::new(AY_INPUT_CLOCK_HZ, 1, cycle_clock)))
        };
        let (width, height) = display_dimensions(model);
        let mixer = StereoMixer::default();
        let mut bus = Self {
            model,
            clocks,
            memory: Pc6000Memory::new(model),
            scheduler: Pc6000Scheduler::new(),
            interrupt: InterruptController::new(model.is_sr()),
            ppi: PpiLink::new(),
            sub: SubHle::new(model.has_extended_keyboard()),
            sound,
            voice: Upd7752::new(cycle_clock),
            serial: I8251Serial::new(),
            cassette: CassetteDeck::new(),
            cassette_active: false,
            fdc: Upd765aFdc::new(),
            fdc_sequencer: FdcSequencer::new(SequencerTiming::upd765a(&floppy_drive_model(model))),
            floppy: FloppyController::new(),
            floppy_drives: stopped_floppy_drives(model),
            floppy_motor_latch: MOTOR_LATCH_ALL_OFF,
            fdc_external_selected: false,
            sector_buffer: SectorBuffer::new(),
            memory_wait_cycles: 0,
            busreq_active: false,
            scanline: 0,
            line_period: (u64::from(model.main_clock_hz()) / VRTC_HZ / LINES_PER_FRAME).max(1),
            busreq_window: u64::from(model.main_clock_hz()) / VRTC_HZ / LINES_PER_FRAME
                * BUSREQ_NUMERATOR
                / BUSREQ_DENOMINATOR,
            current_cycle: 0,
            timer_enabled: false,
            timer_irq_masked: false,
            timer_hz_div: if model.is_sr() {
                TIMER_DEFAULT_HZ_DIV_SR
            } else {
                TIMER_DEFAULT_HZ_DIV
            },
            joystick_inputs: [0x3F; 2],
            system_latch: 0,
            bgcol_bank: 0,
            ex_vram_bank: 0,
            exgfx_bitmap: false,
            exgfx_2bpp: false,
            exgfx_text: false,
            sr_text_mode: true,
            sr_text_rows: 20,
            sr_width80: false,
            sr_compat: false,
            sr_scroll_x: 0,
            sr_scroll_y: 0,
            sr_bitmap_x_offset: 0,
            sr_bitmap_y_offset: 0,
            rom_bindings: Vec::new(),
            framebuffer: vec![0; width as usize * height as usize * BYTES_PER_PIXEL],
            presented_frames: 0,
            cycle_clock,
            mixer,
            tracer,
        };
        bus.schedule_frame();
        bus.schedule_key_scan();
        bus.scheduler.schedule(Event60::Scanline, bus.line_period);
        bus
    }

    /// Applies a loaded ROM set. The base CG and BASIC ROM are required; the
    /// extended CG, voice and kanji ROMs are loaded into the banked map when the
    /// model provides them.
    pub fn load_roms(&mut self, roms: &LoadedRoms) {
        self.rom_bindings.clear();
        for (identifier, bytes) in [
            ("basic", roms.basic.as_deref()),
            ("system-1", roms.system_rom1.as_deref()),
            ("system-2", roms.system_rom2.as_deref()),
            ("sub", roms.sub_rom.as_deref()),
            ("cg-base", roms.cg_base.as_deref()),
            ("cg-extended", roms.cg_ext.as_deref()),
            ("cg-sr", roms.cg_sr.as_deref()),
            ("kanji", roms.kanji.as_deref()),
            ("voice", roms.voice.as_deref()),
        ] {
            if let Some(bytes) = bytes {
                self.rom_bindings.push(save_state::ResourceBinding {
                    identifier: save_state::ResourceBindingId::new(format!("rom:{identifier}"))
                        .expect("static resource identifier"),
                    identity: save_state::ResourceIdentity::from_bytes(bytes),
                });
            }
        }
        if self.model.is_sr() {
            let half1 = roms.system_rom1.as_deref().unwrap_or(&[]);
            let half2 = roms.system_rom2.as_deref().unwrap_or(&[]);
            self.memory.load_sr_system_rom(half1, half2);
            if let Some(cg) = roms.cg_sr.as_deref() {
                self.memory.load_cgrom(cg);
            }
            if let Some(cg) = roms.cg_base.as_deref() {
                self.memory.load_sr_compat_cgrom(cg);
            }
            if let Some(ext) = roms.cg_ext.as_deref() {
                self.memory.load_ext_cgrom(ext);
            }
            if let Some(voice) = roms.voice.as_deref() {
                self.memory.load_voice_rom(voice);
            }
            if let Some(kanji) = roms.kanji.as_deref() {
                self.memory.load_kanji_rom(kanji);
            }
            return;
        }
        self.memory.load_basic_rom(roms.boot_rom());
        self.memory.load_cgrom(roms.font_rom());
        if let Some(ext) = roms.cg_ext.as_deref() {
            self.memory.load_ext_cgrom(ext);
        }
        if let Some(voice) = roms.voice.as_deref() {
            self.memory.load_voice_rom(voice);
        }
        if let Some(kanji) = roms.kanji.as_deref() {
            self.memory.load_kanji_rom(kanji);
        }
    }

    /// Loads a cartridge image into the cartridge slot.
    pub fn load_cartridge(&mut self, image: &[u8]) {
        self.memory.load_cartridge(image);
        self.rom_bindings
            .retain(|binding| binding.identifier.as_str() != "cartridge:0");
        if !image.is_empty() {
            self.rom_bindings.push(save_state::ResourceBinding {
                identifier: save_state::ResourceBindingId::new("cartridge:0")
                    .expect("static resource identifier"),
                identity: save_state::ResourceIdentity::from_bytes(image),
            });
        }
    }

    /// Parses a cassette image (chosen by file extension) and loads it into the
    /// deck, leaving it stopped. The guest drives the motor via the system latch.
    pub fn insert_cassette(&mut self, extension: &str, image: &[u8]) -> Result<(), CassetteError> {
        let tape = parse_tape(extension, image)?;
        self.cassette.insert(tape);
        Ok(())
    }

    /// Parses and loads a cassette image with its configured source path.
    pub fn insert_cassette_from_path(
        &mut self,
        extension: &str,
        image: &[u8],
        path: &std::path::Path,
    ) -> Result<(), CassetteError> {
        let tape = parse_tape(extension, image)?;
        self.cassette.insert_from_path(tape, path);
        Ok(())
    }

    /// Stops and removes the loaded cassette.
    pub fn eject_cassette(&mut self) {
        self.cassette.eject();
        self.cassette_active = false;
        self.sub.release_cassette_byte();
        self.scheduler.cancel(Event60::CassetteByte);
    }

    /// Flushes any dirty mounted floppies back to their source files.
    pub fn flush_floppies(&mut self) -> Result<(), common::FlushError> {
        self.floppy.flush_all_drives()
    }

    /// Returns the drive types with a guest data transfer since the last call
    /// and clears them.
    pub fn take_drive_activity(&mut self) -> common::DriveActivity {
        common::DriveActivity {
            floppy: self.floppy.take_drive_access(),
            ..common::DriveActivity::default()
        }
    }

    /// The configured machine model.
    pub fn model(&self) -> Pc6000Model {
        self.model
    }

    pub(crate) fn save_state_resources(
        &self,
    ) -> Result<save_state::ResourceManifest, save_state::StateValidationError> {
        save_state::ResourceManifest::new(self.rom_bindings.clone())
    }

    pub(crate) fn save_state_media(
        &self,
    ) -> Result<save_state::MediaManifest, save_state::StateValidationError> {
        let mut bindings = self.floppy.media_manifest()?.bindings().to_vec();
        if let Some(identity) = self.cassette.media_identity() {
            bindings.push(save_state::MediaBinding {
                identifier: save_state::MediaBindingId::new("cassette-0")?,
                slot: save_state::MediaSlot::new(save_state::MediaKind::Cassette, 0),
                source_path: self.cassette.media_source_path().cloned(),
                media_type: "cassette".to_owned(),
                identity,
                geometry: None,
                write_protected: true,
                backend_generation: None,
            });
        }
        save_state::MediaManifest::new(bindings)
    }

    pub(crate) fn capture_runtime_state(
        &self,
    ) -> Result<Pc6000BusState, save_state::SaveStateError> {
        let (sound_ay, sound_opn) = match &self.sound {
            SoundChip::Ay(sound) => (Some(sound.capture_state()), None),
            SoundChip::Opn(sound) => (None, Some(sound.capture_state())),
        };
        Ok(Pc6000BusState {
            memory: self.memory.capture_state(),
            scheduler: self.scheduler.capture_state(),
            interrupt: self.interrupt.clone(),
            ppi: self.ppi.capture_state(),
            sub: self.sub.clone(),
            sound_ay,
            sound_opn,
            voice: self.voice.capture_state(),
            serial: self.serial.state.clone(),
            cassette: self.cassette.capture_state(),
            cassette_active: self.cassette_active,
            fdc: self.fdc.state.clone(),
            fdc_sequencer: self.fdc_sequencer.capture_state(),
            floppy: self.floppy.capture_state()?,
            floppy_drives: self
                .floppy_drives
                .each_ref()
                .map(FloppyDrive::capture_state),
            floppy_motor_latch: self.floppy_motor_latch,
            fdc_external_selected: self.fdc_external_selected,
            sector_buffer: self.sector_buffer.clone(),
            memory_wait_cycles: self.memory_wait_cycles,
            bus_request_active: self.busreq_active,
            scanline: self.scanline,
            current_cycle: self.current_cycle,
            timer_enabled: self.timer_enabled,
            timer_irq_masked: self.timer_irq_masked,
            timer_hz_divider: self.timer_hz_div,
            joystick_inputs: self.joystick_inputs,
            system_latch: self.system_latch,
            background_color_bank: self.bgcol_bank,
            extended_vram_bank: self.ex_vram_bank,
            extended_graphics_bitmap: self.exgfx_bitmap,
            extended_graphics_two_bpp: self.exgfx_2bpp,
            extended_graphics_text: self.exgfx_text,
            sr_text_mode: self.sr_text_mode,
            sr_text_rows: self.sr_text_rows,
            sr_width_80: self.sr_width80,
            sr_compatibility: self.sr_compat,
            sr_scroll_x: self.sr_scroll_x,
            sr_scroll_y: self.sr_scroll_y,
            sr_bitmap_x_offset: self.sr_bitmap_x_offset,
            sr_bitmap_y_offset: self.sr_bitmap_y_offset,
            presented_frames: self.presented_frames,
            mixer: self.mixer.capture_state(),
        })
    }

    pub(crate) fn restore_runtime_state(
        &mut self,
        state: Pc6000BusState,
    ) -> Result<(), save_state::SaveStateError> {
        if state.scanline >= LINES_PER_FRAME as u16
            || !matches!(state.sr_text_rows, 20 | 25)
            || state.background_color_bank > 7
        {
            return Err(
                save_state::StateValidationError::new("PC-6000 timing state is invalid").into(),
            );
        }
        self.mixer.validate_state(&state.mixer)?;
        self.voice.validate_state(&state.voice)?;
        state.fdc.validate_runtime_state()?;
        FdcSequencer::validate_state(&state.fdc_sequencer, &self.fdc)?;
        for (drive, drive_state) in self.floppy_drives.iter().zip(&state.floppy_drives) {
            drive.validate_state(drive_state)?;
        }
        state.interrupt.validate_runtime_state()?;
        match (&mut self.sound, state.sound_ay, state.sound_opn) {
            (SoundChip::Ay(sound), Some(state), None) => sound.restore_state(state)?,
            (SoundChip::Opn(sound), None, Some(state)) => sound.restore_state(state)?,
            _ => {
                return Err(save_state::StateValidationError::new(
                    "PC-6000 sound configuration differs",
                )
                .into());
            }
        }
        self.voice.restore_state(state.voice)?;
        self.memory.restore_state(state.memory)?;
        self.floppy.restore_state(state.floppy)?;
        self.cassette.restore_state(state.cassette)?;
        self.scheduler.restore_state(state.scheduler)?;
        self.interrupt = state.interrupt;
        self.ppi.restore_state(state.ppi);
        self.sub = state.sub;
        self.serial.state = state.serial;
        self.cassette_active = state.cassette_active;
        self.fdc.state = state.fdc;
        self.fdc_sequencer.restore_state(state.fdc_sequencer);
        for (drive, drive_state) in self.floppy_drives.iter_mut().zip(state.floppy_drives) {
            drive.restore_state(drive_state);
        }
        self.floppy_motor_latch = state.floppy_motor_latch;
        self.fdc_external_selected = state.fdc_external_selected;
        self.sector_buffer = state.sector_buffer;
        self.memory_wait_cycles = state.memory_wait_cycles;
        self.busreq_active = state.bus_request_active;
        self.scanline = state.scanline;
        self.current_cycle = state.current_cycle;
        self.timer_enabled = state.timer_enabled;
        self.timer_irq_masked = state.timer_irq_masked;
        self.timer_hz_div = state.timer_hz_divider;
        self.joystick_inputs = state.joystick_inputs;
        self.system_latch = state.system_latch;
        self.bgcol_bank = state.background_color_bank;
        self.ex_vram_bank = state.extended_vram_bank;
        self.exgfx_bitmap = state.extended_graphics_bitmap;
        self.exgfx_2bpp = state.extended_graphics_two_bpp;
        self.exgfx_text = state.extended_graphics_text;
        self.sr_text_mode = state.sr_text_mode;
        self.sr_text_rows = state.sr_text_rows;
        self.sr_width80 = state.sr_width_80;
        self.sr_compat = state.sr_compatibility;
        self.sr_scroll_x = state.sr_scroll_x;
        self.sr_scroll_y = state.sr_scroll_y;
        self.sr_bitmap_x_offset = state.sr_bitmap_x_offset;
        self.sr_bitmap_y_offset = state.sr_bitmap_y_offset;
        self.presented_frames = state.presented_frames;
        self.mixer.restore_state(state.mixer)?;
        self.schedule_fdc_execution();
        self.sync_floppy_arrival_event();
        self.render_frame();
        Ok(())
    }

    /// Main CPU clock frequency in Hz.
    pub fn cpu_clock_hz(&self) -> u32 {
        self.clocks.main_clock_hz
    }

    /// Turns the crossfade at the key-on of a sounding FM note on or off.
    pub(crate) fn set_fm_crossfade(&mut self, enabled: bool) {
        if let SoundChip::Opn(opn) = &mut self.sound {
            opn.set_crossfade(enabled);
        }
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
        match self.model {
            Pc6000Model::Pc6001 => "pc6001",
            Pc6000Model::Pc6001Mk2 => "pc6001mk2",
            Pc6000Model::Pc6601 => "pc6601",
            Pc6000Model::Pc6001Mk2Sr => "pc6001mk2sr",
            Pc6000Model::Pc6601Sr => "pc6601sr",
        }
    }

    /// Generates and discards the audio up to the current cycle.
    pub(crate) fn drain_automation_audio(&mut self) {
        let mut scratch = [0.0f32; 480];
        while self.generate_audio_samples(1.0, &mut scratch) == scratch.len() {}
    }

    /// The current monotonic cycle count (main-clock units).
    pub fn current_cycle(&self) -> u64 {
        self.current_cycle
    }

    /// A shared reference to the bus-activity tracer.
    pub fn tracer(&self) -> &T {
        &self.tracer
    }

    /// A mutable reference to the bus-activity tracer.
    pub fn tracer_mut(&mut self) -> &mut T {
        &mut self.tracer
    }

    /// Advances the monotonic cycle counter.
    pub fn set_current_cycle(&mut self, cycle: u64) {
        self.current_cycle = cycle;
    }

    /// The cycle of the next scheduled event, if any.
    pub fn next_event_cycle(&self) -> Option<u64> {
        self.scheduler.next_event_cycle()
    }

    /// Reads a byte through the active memory map (for tests and tooling).
    pub fn peek_byte(&self, address: u16) -> u8 {
        self.memory.read(address)
    }

    /// Writes a byte through the active memory map (for tests and tooling).
    pub fn poke_byte(&mut self, address: u16, value: u8) {
        self.memory.write(address, value);
    }

    /// The last rendered framebuffer.
    pub fn display_framebuffer(&self) -> &[u8] {
        &self.framebuffer
    }

    /// The framebuffer dimensions.
    pub fn display_dimensions(&self) -> (u32, u32) {
        display_dimensions(self.model)
    }

    /// Injects a host keyboard event: a key position, with bit 7 set for a
    /// release. The sub-controller reports no key while the tape plays.
    pub fn push_keyboard_scancode(&mut self, code: u8) {
        self.sub.push_scancode(code, !self.cassette_active);
    }

    /// Updates the joystick at `index`, 0 or 1, read through the PSG port A.
    pub fn set_joystick(&mut self, index: usize, state: JoystickState) {
        // Active-low: a pressed direction or button clears its bit.
        let mut value = 0x3Fu8;
        let mut clear = |pressed: bool, bit: u8| {
            if pressed {
                value &= !(1 << bit);
            }
        };
        clear(state.up, 0);
        clear(state.down, 1);
        clear(state.left, 2);
        clear(state.right, 3);
        clear(state.trigger1, 4);
        clear(state.trigger2, 5);
        if let Some(input) = self.joystick_inputs.get_mut(index) {
            *input = value;
        }
    }

    /// Generates the audio up to the current cycle, returning the number of
    /// `f32` values written.
    ///
    /// The sources write into the open block of the mixer.
    pub fn generate_audio_samples(&mut self, volume: f32, output: &mut [f32]) -> usize {
        self.mixer
            .open_block(self.cycle_clock.time(self.current_cycle));
        match &mut self.sound {
            SoundChip::Ay(ay) => ay.write(&mut self.mixer),
            SoundChip::Opn(opn) => opn.write(&mut self.mixer, 1.0),
        }
        self.voice.write_sound(&mut self.mixer, VOICE_MIX_LEVEL);
        let count = self.mixer.read(volume, output);
        self.apply_fm_timers();
        count
    }

    /// Reads a PSG/FM port (0xA0-0xA3).
    pub(super) fn psg_read(&mut self, port: u16) -> u8 {
        let joystick = self.joystick_port_a();
        let current_cycle = self.current_cycle;
        match &mut self.sound {
            SoundChip::Ay(ay) => {
                if port & 0x03 == 0x02 {
                    ay.set_port_a_input(joystick);
                    ay.data_r()
                } else {
                    OPEN_BUS
                }
            }
            SoundChip::Opn(opn) => {
                opn.set_io_input(0, joystick);
                // 0xA0/0xA3 read the YM2203 status register (bit 7 BUSY); 0xA1/0xA2
                // read the selected register's data. The SR firmware's vertical
                // retrace handler polls the BUSY bit on 0xA3 before touching the
                // SSG, so 0xA3 must answer with status, not data.
                match port & 0x03 {
                    0 | 3 => opn.read_status(current_cycle),
                    _ => opn.read_data(current_cycle),
                }
            }
        }
    }

    /// Writes a PSG/FM port (0xA0-0xA3).
    pub(super) fn psg_write(&mut self, port: u16, value: u8) {
        let current_cycle = self.current_cycle;
        match &mut self.sound {
            SoundChip::Ay(ay) => match port & 0x03 {
                0 => ay.address_w(value),
                1 => ay.data_w(value, current_cycle),
                _ => {}
            },
            SoundChip::Opn(opn) => match port & 0x03 {
                0 => opn.write_address(value, current_cycle),
                1 => opn.write_data(value, current_cycle),
                _ => {}
            },
        }
        self.apply_fm_timers();
    }

    /// Drains the YM2203 FM timer requests onto the scheduler. The YM2203 /IRQ
    /// pin is not wired to the CPU on the PC-6001, so its timer overflow is only
    /// observable through the status register, never as an interrupt; the
    /// overflow flag is drained here so the chip state stays consistent.
    fn apply_fm_timers(&mut self) {
        let actions = {
            let SoundChip::Opn(opn) = &mut self.sound else {
                return;
            };
            let mut actions = [None::<FmTimerAction>, None];
            for (slot, action) in actions.iter_mut().zip(opn.drain_timers().iter()) {
                *slot = Some(*action);
            }
            let _ = opn.take_irq_change();
            actions
        };
        for action in actions.into_iter().flatten() {
            match action {
                FmTimerAction::Schedule {
                    timer_id,
                    fire_cycle,
                } => self
                    .scheduler
                    .schedule(fm_timer_event(timer_id), fire_cycle),
                FmTimerAction::Cancel { timer_id } => {
                    self.scheduler.cancel(fm_timer_event(timer_id))
                }
            }
        }
    }

    /// Writes a uPD7752 voice register and refreshes its interrupt line. The
    /// chip raises the voice interrupt while it is busy in external-message mode
    /// and waiting for the next parameter byte; the SR voice driver feeds frames
    /// from that interrupt rather than blocking.
    fn voice_write(&mut self, offset: u8, value: u8) {
        self.voice.write(offset, value, self.current_cycle);
        self.after_voice_change();
    }

    /// Paces the uPD7752 data-request line after a register write. When the chip
    /// finishes a frame it drops the request until that frame has played; this
    /// schedules the re-request for the correct playback delay and refreshes the
    /// voice interrupt so the SR driver is called back exactly when a new frame
    /// is due.
    fn after_voice_change(&mut self) {
        if let Some(samples) = self.voice.pending_request_samples() {
            let delay = u64::from(self.clocks.main_clock_hz) * u64::from(samples)
                / u64::from(upd7752::SYNTHESIS_RATE_HZ);
            self.scheduler
                .schedule(Event60::VoiceRequest, self.current_cycle + delay);
        }
        self.update_voice_irq();
    }

    /// Raises or clears the voice interrupt from the uPD7752 request line. Only
    /// the SR generation drives the synthesizer from this interrupt; the earlier
    /// machines feed it with a blocking polled loop and leave the voice interrupt
    /// masked, so a raise there would vector into a handler the polled driver
    /// never set up.
    fn update_voice_irq(&mut self) {
        if !self.model.is_sr() {
            return;
        }
        if self.voice.wants_data() {
            self.interrupt.raise(IrqSource::Voice);
        } else {
            self.interrupt.clear(IrqSource::Voice);
        }
    }

    /// Notifies the YM2203 that an FM timer has expired.
    fn fm_timer_expired(&mut self, timer_id: u32) {
        let current_cycle = self.current_cycle;
        if let SoundChip::Opn(opn) = &mut self.sound {
            opn.timer_expired(timer_id, current_cycle);
        }
        self.apply_fm_timers();
    }

    /// Processes any scheduler events due at the current cycle.
    pub fn process_events(&mut self) {
        let due = self.scheduler.pop_due_events(self.current_cycle);
        for event in due.iter() {
            if T::ENABLED {
                self.tracer.trace(
                    TraceContext::scheduler_main(
                        self.current_cycle,
                        Some(u64::from(self.cpu_clock_hz())),
                    ),
                    TraceEvent::Scheduled {
                        event: event.kind.trace_name(),
                        fire_tick: event.fire_cycle,
                    },
                );
            }
            match event.kind {
                Event60::TimerIrq => {
                    if self.timer_enabled && !self.timer_irq_masked && !self.cassette_active {
                        self.interrupt.raise(IrqSource::Timer);
                    }
                    self.schedule_timer();
                }
                Event60::Vrtc => {
                    if self.model.is_sr() && !self.sr_compat {
                        self.interrupt.raise(IrqSource::Vrtc);
                    }
                    self.render_frame();
                    self.trace_presentation();
                    self.schedule_frame();
                }
                Event60::KeyScan => {
                    // The cassette byte and the keyboard share the port A latch,
                    // so the host only scans keys while the tape is stopped.
                    if !self.cassette_active
                        && let Some(vector) = self.sub.scan()
                    {
                        self.interrupt.set_sub_vector(vector);
                    }
                    self.schedule_key_scan();
                }
                Event60::GameKeyReply => self.deliver_game_keys(),
                Event60::CassetteByte => self.deliver_cassette_byte(),
                Event60::FdcExecution => self.handle_fdc_execution(),
                Event60::FmTimerA => self.fm_timer_expired(0),
                Event60::FmTimerB => self.fm_timer_expired(1),
                Event60::Scanline => self.on_scanline(),
                Event60::BusReqEnd => self.busreq_active = false,
                Event60::VoiceRequest => {
                    self.voice.arm_request();
                    self.update_voice_irq();
                }
                Event60::FloppyArrival => self.on_floppy_arrival(),
            }
        }
    }

    /// Advances the scanline counter, asserting the VRAM bus-request stall for
    /// the active-display portion of each line while the CRT is enabled.
    fn on_scanline(&mut self) {
        let line = self.scanline;
        self.scanline = (self.scanline + 1) % LINES_PER_FRAME as u16;
        if line < ACTIVE_DISPLAY_LINES && self.ppi.crt_enabled() && self.busreq_window > 0 {
            self.busreq_active = true;
            self.scheduler
                .schedule(Event60::BusReqEnd, self.current_cycle + self.busreq_window);
        }
        self.scheduler
            .schedule(Event60::Scanline, self.current_cycle + self.line_period);
    }

    /// Whether the CPU is currently held off the bus by the video circuit.
    pub fn cpu_stalled(&self) -> bool {
        self.busreq_active
    }

    /// Releases the video bus-request, returning the bus to the CPU.
    fn release_busreq(&mut self) {
        self.busreq_active = false;
        self.scheduler.cancel(Event60::BusReqEnd);
    }

    /// Whether an interrupt is pending for the CPU.
    pub fn has_irq(&self) -> bool {
        self.interrupt.has_pending()
    }

    /// Acknowledges the highest-priority pending interrupt and reports its source.
    pub fn acknowledge_irq(&mut self) -> crate::interrupt::InterruptAcknowledge {
        self.interrupt.acknowledge()
    }

    fn trace_presentation(&mut self) {
        if !T::ENABLED {
            return;
        }
        let (width, height) = display_dimensions(self.model);
        self.presented_frames = self.presented_frames.saturating_add(1);
        self.tracer.trace(
            TraceContext::presentation_main(
                self.current_cycle,
                Some(u64::from(self.cpu_clock_hz())),
            ),
            TraceEvent::Presentation(TracePresentation {
                display: trace_id::display::MAIN,
                frame: self.presented_frames,
                width,
                height,
            }),
        );
    }

    fn render_frame(&mut self) {
        match self.model {
            Pc6000Model::Pc6001 => self.render_legacy_frame(Pc60RenderModel::Base),
            Pc6000Model::Pc6001Mk2 | Pc6000Model::Pc6601 => {
                self.render_legacy_frame(Pc60RenderModel::Mk2)
            }
            Pc6000Model::Pc6001Mk2Sr | Pc6000Model::Pc6601Sr => self.render_sr_frame(),
        }
    }

    /// Renders a base PC-6001 or mkII frame (also the SR mkII-compatibility path).
    fn render_legacy_frame(&mut self, model: Pc60RenderModel) {
        if self.model.is_sr() && self.sr_compat {
            let Some(sr) = self.memory.sr() else {
                return;
            };
            let inputs = RenderInputs60 {
                model,
                vram: sr.legacy_video_window(),
                cgrom: sr.compat_cgrom(),
                exgfx_bitmap: self.exgfx_bitmap,
                exgfx_2bpp: self.exgfx_2bpp,
                exgfx_text: self.exgfx_text,
                bgcol_bank: self.bgcol_bank,
            };
            render_pc60(&inputs, &mut self.framebuffer);
            return;
        }
        let inputs = RenderInputs60 {
            model,
            vram: self.memory.video_ram(),
            cgrom: self.memory.cgrom(),
            exgfx_bitmap: self.exgfx_bitmap,
            exgfx_2bpp: self.exgfx_2bpp,
            exgfx_text: self.exgfx_text,
            bgcol_bank: self.bgcol_bank,
        };
        render_pc60(&inputs, &mut self.framebuffer);
    }

    /// Renders a native SR frame, or routes through the legacy renderer when the
    /// mkII-compatibility bit is set.
    fn render_sr_frame(&mut self) {
        if self.sr_compat {
            self.render_legacy_frame(Pc60RenderModel::Mk2);
            return;
        }
        let Some(sr) = self.memory.sr() else {
            return;
        };
        let inputs = RenderInputsSr {
            vram: sr.text_window(),
            cgrom: sr.cgrom(),
            gvram: sr.gvram(),
            text_mode: self.sr_text_mode,
            text_rows: self.sr_text_rows,
            width80: self.sr_width80,
            scroll_x: self.sr_scroll_x,
            scroll_y: self.sr_scroll_y,
        };
        render_sr(&inputs, &mut self.framebuffer);
    }

    /// Applies the SR video mode register (port 0xC8). A running timer finishes
    /// its period and uses the rate of the new mode from the next tick on.
    fn set_sr_mode_register(&mut self, value: u8) {
        self.sr_text_mode = value & 0x08 != 0;
        self.sr_text_rows = if value & 0x04 != 0 { 20 } else { 25 };
        self.sr_compat = value & 0x01 != 0;
        if let Some(sr) = self.memory.sr_mut() {
            sr.set_bitmap_mode(!self.sr_text_mode);
            if self.sr_compat {
                sr.apply_compat_write_bank();
            }
        }
        if self.sr_compat {
            self.interrupt.clear(IrqSource::Voice);
            self.interrupt.clear(IrqSource::Vrtc);
            self.recompute_mk2_video_base();
        }
    }

    /// Sets the SR scroll registers (ports 0xCA-0xCC).
    fn set_sr_scroll(&mut self, port: u16, value: u8) {
        match port & 0xFF {
            0xCA => self.sr_scroll_x = (self.sr_scroll_x & 0xFF00) | u16::from(value),
            0xCB => self.sr_scroll_x = (self.sr_scroll_x & 0x00FF) | (u16::from(value) << 8),
            _ => self.sr_scroll_y = value,
        }
    }

    /// Sets an SR bitmap offset register (ports 0xCE/0xCF) and forwards both to
    /// the graphics VRAM overlay.
    fn set_sr_bitmap_offset(&mut self, port: u16, value: u8) {
        match port & 0xFF {
            0xCE => self.sr_bitmap_y_offset = value,
            _ => self.sr_bitmap_x_offset = value,
        }
        if let Some(sr) = self.memory.sr_mut() {
            sr.set_bitmap_offsets(self.sr_bitmap_x_offset, self.sr_bitmap_y_offset);
        }
    }

    /// Cycles between two timer ticks at the current rate and mode.
    fn timer_period(&self) -> u64 {
        let clock = u64::from(self.clocks.main_clock_hz);
        // period = clock / (487.5 * base / (hz_div + 1))
        let base_divider = if self.model.is_sr() && !self.sr_compat {
            TIMER_BASE_DIVIDER_SR
        } else {
            TIMER_BASE_DIVIDER
        };
        let denominator = TIMER_BASE_FREQ_X2 * base_divider;
        (clock * 2 * (self.timer_hz_div + 1) / denominator).max(1)
    }

    fn frame_period(&self) -> u64 {
        (u64::from(self.clocks.main_clock_hz) / VRTC_HZ).max(1)
    }

    fn key_scan_period(&self) -> u64 {
        (u64::from(self.clocks.main_clock_hz) / KEY_SCAN_HZ).max(1)
    }

    fn cassette_byte_period(&self) -> u64 {
        (u64::from(self.clocks.main_clock_hz) / CASSETTE_BYTE_HZ).max(1)
    }

    /// Schedules the next cassette byte after the leader of its block.
    fn schedule_cassette_byte(&mut self) {
        let leader_cycles = u64::from(self.cassette.leader_milliseconds())
            * u64::from(self.clocks.main_clock_hz)
            / 1000;
        let fire = self.current_cycle + leader_cycles + self.cassette_byte_period();
        self.scheduler.schedule(Event60::CassetteByte, fire);
    }

    /// Delivers the next cassette byte to the sub-CPU latch and raises the
    /// data-ready interrupt, or signals end of tape and stops the transport.
    fn deliver_cassette_byte(&mut self) {
        match self.cassette.read_byte() {
            CassetteRead::Byte(byte) => {
                self.sub.set_cassette_byte(byte);
                self.interrupt.set_sub_vector(CASSETTE_DATA_VECTOR);
                self.schedule_cassette_byte();
            }
            CassetteRead::EndOfTape => {
                self.interrupt.set_sub_vector(CASSETTE_END_VECTOR);
                self.cassette_active = false;
                self.sub.release_cassette_byte();
                self.cassette.set_motor(false);
            }
        }
    }

    /// Latches the state of the game keys and raises the joystick interrupt,
    /// or tries again later when the latch holds an unread byte.
    fn deliver_game_keys(&mut self) {
        if self.sub.latch_game_keys() {
            self.interrupt.raise(IrqSource::Joystick);
        } else {
            self.schedule_game_key_reply(GAME_KEY_RETRY_MICROSECONDS);
        }
    }

    fn schedule_game_key_reply(&mut self, microseconds: u64) {
        let delay = u64::from(self.clocks.main_clock_hz) * microseconds / 1_000_000;
        self.scheduler
            .schedule(Event60::GameKeyReply, self.current_cycle + delay);
    }

    fn schedule_timer(&mut self) {
        if self.timer_enabled {
            let fire = self.current_cycle + self.timer_period();
            self.scheduler.schedule(Event60::TimerIrq, fire);
        } else {
            self.scheduler.cancel(Event60::TimerIrq);
        }
    }

    fn schedule_frame(&mut self) {
        let fire = self.current_cycle + self.frame_period();
        self.scheduler.schedule(Event60::Vrtc, fire);
    }

    fn schedule_key_scan(&mut self) {
        let fire = self.current_cycle + self.key_scan_period();
        self.scheduler.schedule(Event60::KeyScan, fire);
    }

    fn system_latch_write(&mut self, data: u8) {
        self.system_latch = data;
        match self.model {
            Pc6000Model::Pc6001 => {
                let base = VIDEO_RAM_BASES[((data >> 1) & 0x03) as usize];
                self.memory.set_video_ram_base(base);
            }
            Pc6000Model::Pc6001Mk2
            | Pc6000Model::Pc6601
            | Pc6000Model::Pc6001Mk2Sr
            | Pc6000Model::Pc6601Sr => self.recompute_mk2_video_base(),
        }

        let enable = data & 1 == 0;
        if enable != self.timer_enabled {
            self.timer_enabled = enable;
            self.schedule_timer();
        }

        self.set_cassette_motor(data & SYSTEM_LATCH_CASSETTE_MOTOR != 0);
    }

    /// Recomputes the mkII video base from the VRAM bank and system-latch bits.
    fn recompute_mk2_video_base(&mut self) {
        let vram_bank = (self.ex_vram_bank & 0x06) | ((self.system_latch & 0x06) << 4);
        let index = (((vram_bank & 0x60) >> 4) | ((vram_bank & 0x02) >> 1)) as usize;
        let offset = MK2_VIDEO_BASE_OFFSETS[index] as usize;
        if let Some(banked) = self.memory.banked_mut() {
            banked.set_video_base(offset);
        } else if let Some(sr) = self.memory.sr_mut() {
            sr.set_legacy_video_base(offset);
        }
    }

    /// Applies the mkII video mode register (port 0xC1): selects the extended
    /// modes, the character-generator half exposed by the gfx bank, and the
    /// VRAM bank.
    fn set_video_mode_register(&mut self, value: u8) {
        self.ex_vram_bank = value;
        self.exgfx_text = value & 0x02 == 0;
        self.exgfx_bitmap = value & 0x08 != 0;
        self.exgfx_2bpp = value & 0x06 == 0;
        let cgrom_bank_addr = if value & 0x02 != 0 { 0x0000 } else { 0x2000 };
        if let Some(banked) = self.memory.banked_mut() {
            banked.set_cgrom_bank_addr(cgrom_bank_addr);
        } else if let Some(sr) = self.memory.sr_mut() {
            sr.set_compat_cgrom_bank_addr(cgrom_bank_addr);
        }
        self.recompute_mk2_video_base();
    }

    /// Sets the timer divider (mkII port 0xF6) and reschedules the next tick.
    fn set_timer_divider(&mut self, value: u8) {
        self.timer_hz_div = u64::from(value);
        self.schedule_timer();
    }

    /// Drives the cassette motor from the system latch. A stop-to-play edge
    /// starts byte delivery; a play-to-stop edge halts it.
    fn set_cassette_motor(&mut self, on: bool) {
        if on == self.cassette_active {
            return;
        }
        self.cassette_active = on;
        self.cassette.set_motor(on);
        if on {
            self.schedule_cassette_byte();
        } else {
            self.scheduler.cancel(Event60::CassetteByte);
            self.sub.release_cassette_byte();
        }
    }

    /// Whether PSG port B selects joystick 2. An input port B is pulled high
    /// and selects joystick 1.
    fn second_joystick_selected(&self) -> bool {
        let (is_output, output) = match &self.sound {
            SoundChip::Ay(ay) => (ay.port_b_is_output(), ay.port_b_output()),
            SoundChip::Opn(opn) => (
                opn.chip().io_port_is_output(PSG_PORT_B),
                opn.chip().io_output(PSG_PORT_B),
            ),
        };
        is_output && output & PORT_B_JOYSTICK_SELECT == 0
    }

    /// Joystick byte read through PSG port A: direction/button bits of the
    /// selected joystick plus the horizontal and vertical sync flags
    /// (active-low).
    fn joystick_port_a(&self) -> u8 {
        let phase = self.current_cycle % self.frame_period();
        let vblank = phase * 100 >= self.frame_period() * 73;
        let input = self.joystick_inputs[usize::from(self.second_joystick_selected())];
        let mut value = input | 0x40;
        if vblank {
            value &= 0x7F;
        } else {
            value |= 0x80;
        }
        value
    }

    fn apply_ppi_effect(&mut self, effect: PpiEffect) {
        match effect {
            PpiEffect::SetBank(window) => self.apply_bank_window(window),
            PpiEffect::SubCommand(SUB_COMMAND_TOGGLE_KANA)
                if self.model.has_extended_keyboard() =>
            {
                self.sub.toggle_kana();
            }
            PpiEffect::SubCommand(SUB_COMMAND_TOGGLE_KATAKANA)
                if self.model.has_extended_keyboard() =>
            {
                self.sub.toggle_katakana();
            }
            PpiEffect::SubCommand(SUB_COMMAND_GAME_KEYS) => {
                if !self.scheduler.is_scheduled(Event60::GameKeyReply) {
                    self.schedule_game_key_reply(GAME_KEY_REPLY_MICROSECONDS);
                }
            }
            PpiEffect::SubCommand(SUB_COMMAND_CASSETTE_PLAY) => self.set_cassette_motor(true),
            PpiEffect::SubCommand(SUB_COMMAND_CASSETTE_STOP) => self.set_cassette_motor(false),
            PpiEffect::SubCommand(_) | PpiEffect::None => {}
        }
    }

    /// Applies a bank-window control word. On the base machine it swaps the
    /// 0x6000 window between the cartridge and the character generator; on the
    /// banked machines it toggles the character-generator gfx bank.
    fn apply_bank_window(&mut self, window: BankWindow) {
        match self.model {
            Pc6000Model::Pc6001 => {
                if window == BankWindow::CartridgeUpper && !self.memory.has_cartridge() {
                    return;
                }
                self.memory.set_bank_window(window);
            }
            Pc6000Model::Pc6001Mk2
            | Pc6000Model::Pc6601
            | Pc6000Model::Pc6001Mk2Sr
            | Pc6000Model::Pc6601Sr => {
                if let Some(banked) = self.memory.banked_mut() {
                    banked.set_gfx_bank(window == BankWindow::CharacterGenerator);
                } else if self.sr_compat
                    && let Some(sr) = self.memory.sr_mut()
                {
                    sr.set_compat_gfx_bank(window == BankWindow::CharacterGenerator);
                }
            }
        }
    }
}

/// Maps a YM2203 timer id (0 = A, 1 = B) to its scheduler event.
fn fm_timer_event(timer_id: u8) -> Event60 {
    if timer_id == 0 {
        Event60::FmTimerA
    } else {
        Event60::FmTimerB
    }
}

/// The framebuffer dimensions for a model.
fn display_dimensions(model: Pc6000Model) -> (u32, u32) {
    match model {
        Pc6000Model::Pc6001 => (DISPLAY_WIDTH, DISPLAY_HEIGHT),
        Pc6000Model::Pc6001Mk2
        | Pc6000Model::Pc6601
        | Pc6000Model::Pc6001Mk2Sr
        | Pc6000Model::Pc6601Sr => (MK2_DISPLAY_WIDTH, MK2_DISPLAY_HEIGHT),
    }
}

/// Wait cycles for a data memory access: the low ROM/RAM region is one cycle
/// slower than the upper half.
fn memory_wait(address: u32) -> i64 {
    if address & 0xFFFF < MEMORY_WAIT_LIMIT {
        MEMORY_WAIT_CYCLES
    } else {
        0
    }
}

/// Wait cycles for an I/O access: the PSG/FM port block costs one extra cycle.
fn io_wait(port: u16) -> i64 {
    if port & 0xF0 == IO_WAIT_BLOCK {
        MEMORY_WAIT_CYCLES
    } else {
        0
    }
}

/// Ephemeral `common::Bus` adapter for the main Z80.
pub struct MainBusView<'a, T: TraceSink = NoTrace> {
    pub bus: &'a mut Pc6000Bus<T>,
}

impl<T: TraceSink> common::Bus for MainBusView<'_, T> {
    fn read_byte(&mut self, address: u32) -> u8 {
        self.bus.memory_wait_cycles += memory_wait(address);
        let bus_address = address as u16;
        let value = self.bus.memory.read(bus_address);
        if T::ENABLED {
            self.bus.tracer.trace(
                TraceContext::main_cpu(
                    self.bus.current_cycle,
                    Some(u64::from(self.bus.cpu_clock_hz())),
                ),
                TraceEvent::access(
                    TraceAddressSpace::MAIN_MEMORY,
                    TraceAccessKind::Read,
                    u64::from(bus_address),
                    TraceAccessWidth::Byte,
                    Some(u64::from(value)),
                    true,
                ),
            );
        }
        value
    }

    fn write_byte(&mut self, address: u32, value: u8) {
        self.bus.memory_wait_cycles += memory_wait(address);
        let bus_address = address as u16;
        self.bus.memory.write(bus_address, value);
        if T::ENABLED {
            self.bus.tracer.trace(
                TraceContext::main_cpu(
                    self.bus.current_cycle,
                    Some(u64::from(self.bus.cpu_clock_hz())),
                ),
                TraceEvent::access(
                    TraceAddressSpace::MAIN_MEMORY,
                    TraceAccessKind::Write,
                    u64::from(bus_address),
                    TraceAccessWidth::Byte,
                    Some(u64::from(value)),
                    true,
                ),
            );
        }
    }

    fn fetch_opcode_byte(&mut self, address: u32) -> u8 {
        // An M1 opcode fetch always costs one wait state, independent of the
        // address (it replaces the data-access wait rather than adding to it).
        self.bus.memory_wait_cycles += MEMORY_WAIT_CYCLES;
        let value = self.bus.memory.read(address as u16);
        if T::ENABLED {
            self.bus.tracer.trace(
                TraceContext::main_cpu(
                    self.bus.current_cycle,
                    Some(u64::from(self.bus.cpu_clock_hz())),
                ),
                TraceEvent::access(
                    TraceAddressSpace::MAIN_MEMORY,
                    TraceAccessKind::Fetch,
                    u64::from(address as u16),
                    TraceAccessWidth::Byte,
                    Some(u64::from(value)),
                    true,
                ),
            );
        }
        value
    }

    fn io_read_byte(&mut self, port: u16) -> u8 {
        self.bus.memory_wait_cycles += io_wait(port);
        let (value, handled) = self.bus.io_read(port);
        if T::ENABLED {
            self.bus.tracer.trace(
                TraceContext::main_cpu(
                    self.bus.current_cycle,
                    Some(u64::from(self.bus.cpu_clock_hz())),
                ),
                TraceEvent::access(
                    TraceAddressSpace::MAIN_IO,
                    TraceAccessKind::Read,
                    u64::from(port),
                    TraceAccessWidth::Byte,
                    Some(u64::from(value)),
                    handled,
                ),
            );
        }
        value
    }

    fn io_write_byte(&mut self, port: u16, value: u8) {
        self.bus.memory_wait_cycles += io_wait(port);
        let handled = self.bus.io_write(port, value);
        if T::ENABLED {
            self.bus.tracer.trace(
                TraceContext::main_cpu(
                    self.bus.current_cycle,
                    Some(u64::from(self.bus.cpu_clock_hz())),
                ),
                TraceEvent::access(
                    TraceAddressSpace::MAIN_IO,
                    TraceAccessKind::Write,
                    u64::from(port),
                    TraceAccessWidth::Byte,
                    Some(u64::from(value)),
                    handled,
                ),
            );
        }
    }

    fn drain_wait_cycles(&mut self) -> i64 {
        core::mem::take(&mut self.bus.memory_wait_cycles)
    }

    fn has_irq(&self) -> bool {
        self.bus.has_irq()
    }

    fn acknowledge_irq(&mut self) -> u8 {
        let acknowledge = self.bus.acknowledge_irq();
        if T::ENABLED {
            self.bus.tracer.trace(
                TraceContext::main_cpu(
                    self.bus.current_cycle,
                    Some(u64::from(self.bus.cpu_clock_hz())),
                ),
                TraceEvent::interrupt(
                    trace_id::controller::PC60_IRQ,
                    TraceInterruptKind::Maskable,
                    acknowledge.source.map(|source| source as u16),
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
        self.bus.current_cycle
    }

    fn set_current_cycle(&mut self, cycle: u64) {
        self.bus.current_cycle = cycle;
    }

    fn cpu_should_yield(&self) -> bool {
        T::ENABLED && self.bus.tracer.yield_requested()
    }
}

#[cfg(test)]
mod tests {
    use device::opn_fm::OpnChip;
    use step_synthesis::{Delay, SampleSource};
    use test_support::{
        fm::{OPN_HOLD, OPN_MUTE, OPN_TONE, OPN_UNMUTE},
        sound::{assert_common_delay, rise_frame, step_delay, stream_edge, time_shift},
    };

    use super::*;
    use crate::config::Pc6000Model;

    #[derive(Default)]
    struct RecordingTrace {
        accesses: Vec<common::TraceAccess>,
        interrupts: Vec<common::TraceInterrupt>,
    }

    impl TraceSink for RecordingTrace {
        fn trace(&mut self, _context: TraceContext, event: TraceEvent<'_>) {
            match event {
                TraceEvent::Access(access) => self.accesses.push(access),
                TraceEvent::Interrupt(interrupt) => self.interrupts.push(interrupt),
                _ => {}
            }
        }
    }

    /// System-latch byte that enables the cassette motor while keeping the timer
    /// disabled (bit 0 set), to isolate cassette interrupts.
    const MOTOR_ON_TIMER_OFF: u8 = SYSTEM_LATCH_CASSETTE_MOTOR | 0x01;
    /// Vector of the answer to a query of the game keys.
    const GAME_KEY_VECTOR: u8 = 0x16;

    fn fire_next_event(bus: &mut Pc6000Bus) -> Option<u8> {
        let next = bus
            .scheduler
            .next_event_cycle()
            .expect("an event is scheduled");
        bus.set_current_cycle(next);
        bus.process_events();
        bus.has_irq().then(|| bus.acknowledge_irq().vector)
    }

    /// Ticks of the 487.5 Hz timer in two seconds.
    const TIMER_TICKS_IN_TWO_SECONDS: usize = 975;

    /// Creates a bus whose scheduler holds no periodic event.
    fn bus_without_periodic_events(model: Pc6000Model) -> Pc6000Bus {
        let mut bus = Pc6000Bus::new(model, 48_000);
        bus.scheduler.cancel(Event60::Vrtc);
        bus.scheduler.cancel(Event60::KeyScan);
        bus.scheduler.cancel(Event60::Scanline);
        bus
    }

    /// Runs the scheduled events of two seconds and counts the timer interrupts.
    fn timer_ticks_in_two_seconds(bus: &mut Pc6000Bus) -> usize {
        let end = bus.current_cycle + 2 * u64::from(bus.clocks.main_clock_hz);
        let mut ticks = 0;
        while let Some(next) = bus
            .scheduler
            .next_event_cycle()
            .filter(|&cycle| cycle <= end)
        {
            bus.set_current_cycle(next);
            bus.process_events();
            while bus.has_irq() {
                assert_eq!(bus.acknowledge_irq().source, Some(IrqSource::Timer));
                ticks += 1;
            }
        }
        bus.set_current_cycle(end);
        ticks
    }

    /// Verifies that the port 0xF3 mask holds back a timer request that waits for the CPU.
    #[test]
    fn timer_mask_holds_back_a_waiting_request() {
        for model in [
            Pc6000Model::Pc6001Mk2,
            Pc6000Model::Pc6601,
            Pc6000Model::Pc6001Mk2Sr,
            Pc6000Model::Pc6601Sr,
        ] {
            let mut bus = bus_without_periodic_events(model);
            bus.interrupt.raise(IrqSource::Timer);
            bus.io_write(0xF3, 0xC3);
            assert!(bus.has_irq(), "{model}");
            bus.io_write(0xF3, 0xC7);
            assert!(!bus.has_irq(), "{model}");
        }
    }

    #[test]
    fn timer_runs_at_the_base_rate_after_power_on() {
        for model in [
            Pc6000Model::Pc6001,
            Pc6000Model::Pc6001Mk2,
            Pc6000Model::Pc6601,
            Pc6000Model::Pc6001Mk2Sr,
            Pc6000Model::Pc6601Sr,
        ] {
            let mut bus = bus_without_periodic_events(model);
            bus.io_write(0xB0, 0x00);
            assert_eq!(
                timer_ticks_in_two_seconds(&mut bus),
                TIMER_TICKS_IN_TWO_SECONDS,
                "{model}"
            );
        }
    }

    #[test]
    fn running_timer_takes_the_rate_of_a_new_sr_mode_at_the_next_tick() {
        let mut bus = bus_without_periodic_events(Pc6000Model::Pc6001Mk2Sr);
        bus.io_write(0xC8, 0x01);
        bus.io_write(0xF6, 0x03);
        bus.io_write(0xB0, 0x00);
        assert_eq!(
            timer_ticks_in_two_seconds(&mut bus),
            TIMER_TICKS_IN_TWO_SECONDS
        );

        let next_tick = bus.scheduler.next_event_cycle();
        bus.io_write(0xC8, 0x00);
        assert_eq!(bus.scheduler.next_event_cycle(), next_tick);

        // The divider 3 gives 32 times the base rate in the native SR mode.
        let native_ticks = 32 * TIMER_TICKS_IN_TWO_SECONDS;
        let ticks = timer_ticks_in_two_seconds(&mut bus);
        assert!(
            ticks.abs_diff(native_ticks) < native_ticks / 100,
            "{ticks} ticks"
        );
    }

    #[test]
    fn sr_timer_ignores_the_ports_beside_the_system_latch() {
        for model in [Pc6000Model::Pc6001Mk2Sr, Pc6000Model::Pc6601Sr] {
            let mut bus = bus_without_periodic_events(model);
            bus.io_write(0xB0, 0x00);
            for port in 0xB1..=0xB7 {
                bus.io_write(port, 0xFF);
            }
            assert!(bus.timer_enabled, "{model}");
            assert!(!bus.cassette_active, "{model}");
        }
    }

    #[test]
    fn cassette_delivers_bytes_then_end_of_tape() {
        let mut bus: Pc6000Bus = Pc6000Bus::new(Pc6000Model::Pc6001, 48_000);
        // Isolate the cassette path from the frame, key-scan and scanline events.
        bus.scheduler.cancel(Event60::Vrtc);
        bus.scheduler.cancel(Event60::KeyScan);
        bus.scheduler.cancel(Event60::Scanline);
        bus.insert_cassette("p6", &[0xA1, 0xB2])
            .expect("tape parses");

        bus.system_latch_write(MOTOR_ON_TIMER_OFF);

        assert_eq!(fire_next_event(&mut bus), Some(CASSETTE_DATA_VECTOR));
        assert_eq!(bus.sub.latch(), 0xA1);
        assert_eq!(fire_next_event(&mut bus), Some(CASSETTE_DATA_VECTOR));
        assert_eq!(bus.sub.latch(), 0xB2);
        assert_eq!(fire_next_event(&mut bus), Some(CASSETTE_END_VECTOR));

        assert!(!bus.cassette_active);
        assert_eq!(bus.scheduler.next_event_cycle(), None);
    }

    #[test]
    fn data_after_a_file_header_follows_the_leader() {
        let mut bus: Pc6000Bus = Pc6000Bus::new(Pc6000Model::Pc6001, 48_000);
        bus.scheduler.cancel(Event60::Vrtc);
        bus.scheduler.cancel(Event60::KeyScan);
        bus.scheduler.cancel(Event60::Scanline);
        let mut image = vec![0xD3; 10];
        image.extend_from_slice(b"GAME\0\0\x55");
        bus.insert_cassette("cas", &image).expect("tape parses");
        bus.system_latch_write(MOTOR_ON_TIMER_OFF);

        for _ in 0..16 {
            assert_eq!(fire_next_event(&mut bus), Some(CASSETTE_DATA_VECTOR));
        }
        let header_end = bus.current_cycle;
        let gap = u64::from(bus.clocks.main_clock_hz) + bus.cassette_byte_period();
        assert_eq!(bus.scheduler.next_event_cycle(), Some(header_end + gap));

        // A restart of the motor inside the leader runs the whole leader again.
        bus.set_current_cycle(header_end + gap / 2);
        bus.system_latch_write(0x01);
        bus.system_latch_write(MOTOR_ON_TIMER_OFF);
        assert_eq!(
            bus.scheduler.next_event_cycle(),
            Some(header_end + gap / 2 + gap)
        );
        assert_eq!(fire_next_event(&mut bus), Some(CASSETTE_DATA_VECTOR));
        assert_eq!(bus.sub.latch(), 0x55);
    }

    #[test]
    fn cassette_play_stop_commands_drive_transport() {
        let mut bus: Pc6000Bus = Pc6000Bus::new(Pc6000Model::Pc6001, 48_000);
        bus.scheduler.cancel(Event60::Vrtc);
        bus.scheduler.cancel(Event60::KeyScan);
        bus.scheduler.cancel(Event60::Scanline);
        bus.insert_cassette("p6", &[0x10, 0x20])
            .expect("tape parses");

        bus.io_write(0x90, SUB_COMMAND_CASSETTE_PLAY);
        assert_eq!(fire_next_event(&mut bus), Some(CASSETTE_DATA_VECTOR));
        assert_eq!(bus.sub.latch(), 0x10);

        bus.io_write(0x90, SUB_COMMAND_CASSETTE_STOP);
        assert!(!bus.cassette_active);
        assert_eq!(bus.scheduler.next_event_cycle(), None);

        bus.io_write(0x90, SUB_COMMAND_CASSETTE_PLAY);
        assert_eq!(fire_next_event(&mut bus), Some(CASSETTE_DATA_VECTOR));
        assert_eq!(bus.sub.latch(), 0x20);
    }

    #[test]
    fn key_scan_is_suppressed_while_the_tape_plays() {
        let mut bus: Pc6000Bus = Pc6000Bus::new(Pc6000Model::Pc6001, 48_000);
        bus.scheduler.cancel(Event60::Vrtc);
        bus.insert_cassette("p6", &[0x55]).expect("tape parses");
        bus.system_latch_write(MOTOR_ON_TIMER_OFF);
        // Isolate the key-scan path from cassette delivery.
        bus.scheduler.cancel(Event60::CassetteByte);

        // Hold the key for one second, longer than the delay of the key repeat.
        bus.push_keyboard_scancode(0x0A);
        while bus.current_cycle() < u64::from(bus.cpu_clock_hz()) {
            assert_eq!(fire_next_event(&mut bus), None);
        }
        assert_eq!(bus.sub.latch(), 0x00);
    }

    /// Fires events until an interrupt arrives and returns its vector.
    fn next_irq_vector(bus: &mut Pc6000Bus) -> u8 {
        loop {
            if let Some(vector) = fire_next_event(bus) {
                return vector;
            }
        }
    }

    #[test]
    fn a_game_key_answer_waits_for_the_read_of_a_tape_byte() {
        let mut bus: Pc6000Bus = Pc6000Bus::new(Pc6000Model::Pc6001, 48_000);
        bus.scheduler.cancel(Event60::Vrtc);
        bus.insert_cassette("p6", &[0xA1]).expect("tape parses");
        bus.system_latch_write(MOTOR_ON_TIMER_OFF);
        assert_eq!(next_irq_vector(&mut bus), CASSETTE_DATA_VECTOR);

        bus.io_write(0x90, SUB_COMMAND_GAME_KEYS);
        let end = bus.current_cycle() + u64::from(bus.cpu_clock_hz()) / 200;
        while bus.current_cycle() < end {
            assert_eq!(fire_next_event(&mut bus), None);
        }
        assert_eq!(bus.io_read(0x90).0, 0xA1);
        assert_eq!(next_irq_vector(&mut bus), GAME_KEY_VECTOR);
        assert_eq!(bus.io_read(0x90).0, 0x00);
    }

    #[test]
    fn an_unread_last_tape_byte_blocks_no_key_after_the_tape() {
        const KEY_A: u8 = 0x0A;
        const NORMAL_KEY_VECTOR: u8 = 0x02;
        for queries_game_keys in [false, true] {
            let mut bus: Pc6000Bus = Pc6000Bus::new(Pc6000Model::Pc6001, 48_000);
            bus.scheduler.cancel(Event60::Vrtc);
            bus.insert_cassette("p6", &[0xA1]).expect("tape parses");
            bus.system_latch_write(MOTOR_ON_TIMER_OFF);
            assert_eq!(next_irq_vector(&mut bus), CASSETTE_DATA_VECTOR);
            assert_eq!(next_irq_vector(&mut bus), CASSETTE_END_VECTOR);

            let expected = if queries_game_keys {
                bus.io_write(0x90, SUB_COMMAND_GAME_KEYS);
                (GAME_KEY_VECTOR, 0x00)
            } else {
                bus.push_keyboard_scancode(KEY_A);
                (NORMAL_KEY_VECTOR, b'a')
            };
            assert_eq!(next_irq_vector(&mut bus), expected.0);
            assert_eq!(bus.io_read(0x90).0, expected.1);
        }
    }

    #[test]
    fn stopping_the_motor_cancels_delivery() {
        let mut bus: Pc6000Bus = Pc6000Bus::new(Pc6000Model::Pc6001, 48_000);
        bus.scheduler.cancel(Event60::Vrtc);
        bus.scheduler.cancel(Event60::KeyScan);
        bus.scheduler.cancel(Event60::Scanline);
        bus.insert_cassette("p6", &[0x10, 0x20])
            .expect("tape parses");

        bus.system_latch_write(MOTOR_ON_TIMER_OFF);
        assert!(bus.scheduler.next_event_cycle().is_some());

        bus.system_latch_write(0x01);
        assert!(!bus.cassette_active);
        assert_eq!(bus.scheduler.next_event_cycle(), None);
    }

    #[test]
    fn m1_fetch_always_costs_one_wait_state() {
        use common::Bus;
        let mut bus: Pc6000Bus = Pc6000Bus::new(Pc6000Model::Pc6001, 48_000);
        let mut view = MainBusView { bus: &mut bus };
        // The wait applies regardless of the fetch address (low or high).
        let _ = view.fetch_opcode_byte(0x0000);
        assert_eq!(view.drain_wait_cycles(), 1);
        let _ = view.fetch_opcode_byte(0xC000);
        assert_eq!(view.drain_wait_cycles(), 1);
    }

    #[test]
    fn memory_access_below_0x8000_costs_one_wait_state() {
        use common::Bus;
        let mut bus: Pc6000Bus = Pc6000Bus::new(Pc6000Model::Pc6001, 48_000);
        let mut view = MainBusView { bus: &mut bus };
        let _ = view.read_byte(0x1234);
        assert_eq!(view.drain_wait_cycles(), 1);
        view.write_byte(0x4000, 0x00);
        assert_eq!(view.drain_wait_cycles(), 1);
        // The upper half is wait-free.
        let _ = view.read_byte(0x8000);
        view.write_byte(0xC000, 0x00);
        assert_eq!(view.drain_wait_cycles(), 0);
    }

    #[test]
    fn psg_io_block_costs_one_wait_state() {
        use common::Bus;
        let mut bus: Pc6000Bus = Pc6000Bus::new(Pc6000Model::Pc6001, 48_000);
        let mut view = MainBusView { bus: &mut bus };
        view.io_write_byte(0xA0, 0x00);
        assert_eq!(view.drain_wait_cycles(), 1);
        let _ = view.io_read_byte(0xA2);
        assert_eq!(view.drain_wait_cycles(), 1);
        // Other I/O ports are wait-free.
        let _ = view.io_read_byte(0xC1);
        assert_eq!(view.drain_wait_cycles(), 0);
    }

    #[test]
    fn traces_use_live_io_decode_and_interrupt_source() {
        use common::Bus;

        let mut bus =
            Pc6000Bus::new_with_trace_sink(Pc6000Model::Pc6001, 48_000, RecordingTrace::default());
        {
            let mut view = MainBusView { bus: &mut bus };
            Bus::io_read_byte(&mut view, 0x90);
            Bus::io_read_byte(&mut view, 0xC1);
        }
        bus.interrupt.raise(IrqSource::Joystick);
        {
            let mut view = MainBusView { bus: &mut bus };
            Bus::acknowledge_irq(&mut view);
        }

        assert!(bus.tracer().accesses[0].handled);
        assert!(!bus.tracer().accesses[1].handled);
        assert_eq!(
            bus.tracer().interrupts[0].line,
            Some(IrqSource::Joystick as u16)
        );
    }

    #[test]
    fn memory_trace_addresses_apply_the_z80_address_mask() {
        use common::Bus;

        let mut bus =
            Pc6000Bus::new_with_trace_sink(Pc6000Model::Pc6001, 48_000, RecordingTrace::default());
        {
            let mut view = MainBusView { bus: &mut bus };
            Bus::read_byte(&mut view, 0x1_1234);
            Bus::write_byte(&mut view, 0x1_5678, 0xA5);
            Bus::fetch_opcode_byte(&mut view, 0x1_9ABC);
        }

        assert_eq!(bus.tracer().accesses[0].address, 0x1234);
        assert_eq!(bus.tracer().accesses[1].address, 0x5678);
        assert_eq!(bus.tracer().accesses[2].address, 0x9ABC);
    }

    #[test]
    fn active_scanline_asserts_busreq_until_crt_is_blanked() {
        let mut bus: Pc6000Bus = Pc6000Bus::new(Pc6000Model::Pc6001, 48_000);
        // Firing the first scanline grabs the bus for the display.
        bus.set_current_cycle(bus.line_period);
        bus.process_events();
        assert!(bus.cpu_stalled());

        // Blanking the CRT (PPI port C bit 1 reset) releases the bus at once.
        bus.io_write(0x93, 0x02);
        assert!(!bus.cpu_stalled());

        // A subsequent scanline does not re-assert the stall while blanked.
        let next = bus.current_cycle + bus.line_period;
        bus.set_current_cycle(next);
        bus.process_events();
        assert!(!bus.cpu_stalled());
    }

    /// Plays 10000 uneven audio steps and checks that no output frame is lost.
    fn assert_frames_follow_the_elapsed_time(create_bus: impl Fn() -> Pc6000Bus) {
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
        assert_frames_follow_the_elapsed_time(|| Pc6000Bus::new(Pc6000Model::Pc6001, 48_000));
        assert_frames_follow_the_elapsed_time(|| Pc6000Bus::new(Pc6000Model::Pc6001Mk2Sr, 48_000));
    }

    #[test]
    fn state_restore_accepts_a_timer_divider_of_zero() {
        let mut bus: Pc6000Bus = Pc6000Bus::new(Pc6000Model::Pc6001Mk2, 48_000);
        bus.io_write(0xF6, 0);
        let state = bus
            .capture_runtime_state()
            .expect("capture of the bus state");

        let mut restored: Pc6000Bus = Pc6000Bus::new(Pc6000Model::Pc6001Mk2, 48_000);
        assert_ne!(restored.timer_hz_div, 0);
        restored
            .restore_runtime_state(state)
            .expect("a timer divider of zero restores");
        assert_eq!(restored.timer_hz_div, 0);
        assert_eq!(restored.timer_period(), bus.timer_period());
    }

    fn write_psg(bus: &mut Pc6000Bus, register: u8, value: u8) {
        bus.io_write(0xA0, register);
        bus.io_write(0xA1, value);
    }

    #[test]
    fn psg_register_write_steps_at_its_exact_cycle() {
        const CHANNEL_LEVEL: f64 = 1.0 / 3.0;
        for cycle in [1_001u64, 7_777, 12_345] {
            let mut bus = Pc6000Bus::new(Pc6000Model::Pc6001, 48_000);
            bus.set_current_cycle(cycle);
            write_psg(&mut bus, 7, 0x3F);
            write_psg(&mut bus, 8, 0x0F);
            bus.set_current_cycle(40_000);
            let mut output = [0.0; 4_096];
            let count = bus.generate_audio_samples(1.0, &mut output);
            let left: Vec<f32> = output[..count].iter().step_by(2).copied().collect();
            let expected = cycle as f64 * 48_000.0 / f64::from(bus.clocks.main_clock_hz);
            let error = rise_frame(&left, CHANNEL_LEVEL, Delay::default().frames()) - expected;
            assert!(error.abs() < 1e-3, "{error} frames");
        }
    }

    /// Mode of the voice with frames of 80 samples.
    const VOICE_MODE: u8 = 0x02;

    /// Voiced parameter frame with the amplitude 0 and doubled filter steps. The frequencies of
    /// the five filter stages start at 126, 64, 121, 111 and 96 and change by -10, -8, 0, 0 and 24
    /// over the frame. The first impulse comes after [`VOICE_PITCH_PERIOD`] silent samples. From
    /// the sample after it on, every stage selects feedback taps below the full scale. A tap of a
    /// history of -1 then truncates to 0, and the voice plays its excitation unchanged: an impulse
    /// of -1 at every [`VOICE_PITCH_PERIOD`] samples.
    const VOICE_FRAME: [u8; 7] = [0x0D, 0xD8, 0xE0, 0x00, 0x00, 0x60, 0x00];

    /// Samples between the impulses of the voice: the default pitch of 30 and one more.
    const VOICE_PITCH_PERIOD: usize = 31;

    /// Samples of the voice: one frame and its continuation of the same length.
    const VOICE_SAMPLES: usize = 160;

    /// Full scale of the voice samples.
    const VOICE_FULL_SCALE: f32 = 8_192.0;

    /// Change of the sound at a cycle.
    #[derive(Clone, Copy)]
    enum SoundChange {
        /// Writes of PSG or FM registers.
        Registers(&'static [(u8, u8)]),
        /// Mode and command of the voice and one parameter frame.
        Voice,
    }

    /// Applies the changes at their cycles and returns the left side of the sound up to `end`. The
    /// host reads the sound every 5 ms.
    fn play_changes(bus: &mut Pc6000Bus, changes: &[(u64, SoundChange)], end: u64) -> Vec<f32> {
        let block_cycles = u64::from(bus.clocks.main_clock_hz) / 200;
        let mut left = Vec::new();
        let mut read = |bus: &mut Pc6000Bus, cycle: u64| {
            bus.set_current_cycle(cycle);
            let mut output = [0.0; 4_096];
            let count = bus.generate_audio_samples(1.0, &mut output);
            left.extend(output[..count].iter().step_by(2));
        };
        let mut next_read = block_cycles;
        for &(cycle, change) in changes.iter().chain(&[(end, SoundChange::Registers(&[]))]) {
            while next_read <= cycle {
                read(bus, next_read);
                next_read += block_cycles;
            }
            bus.set_current_cycle(cycle);
            match change {
                SoundChange::Registers(writes) => {
                    for &(register, value) in writes {
                        write_psg(bus, register, value);
                    }
                }
                SoundChange::Voice => {
                    bus.io_write(0xE2, VOICE_MODE);
                    bus.io_write(0xE3, 0xFE);
                    for byte in VOICE_FRAME {
                        bus.io_write(0xE0, byte);
                    }
                }
            }
        }
        read(bus, end);
        left
    }

    /// Delay of the voice that starts at `cycle`. The reference holds the impulses of the voice
    /// with the first sample at `cycle`.
    fn voice_delay(bus: &Pc6000Bus, left: &[f32], cycle: u64) -> f64 {
        let samples: Vec<f32> = (0..VOICE_SAMPLES)
            .map(|sample| {
                if sample > 0 && sample % VOICE_PITCH_PERIOD == 0 {
                    -1.0
                } else {
                    0.0
                }
            })
            .collect();
        let mut mixer = StereoMixer::default();
        mixer.open_block(bus.cycle_clock.time(bus.current_cycle));
        SampleSource::new(upd7752::SYNTHESIS_RATE, bus.cycle_clock.time(cycle)).write_mono(
            &mut mixer,
            [VOICE_MIX_LEVEL / VOICE_FULL_SCALE; 2],
            &samples,
        );
        let mut output = vec![0.0; 2 * left.len()];
        assert_eq!(mixer.read(1.0, &mut output), output.len());
        let reference: Vec<f32> = output.iter().step_by(2).copied().collect();
        let start = (cycle * 48_000 / u64::from(bus.clocks.main_clock_hz)) as usize;
        Delay::default().frames() as f64 + time_shift(&left[start..], &reference[start..])
    }

    #[test]
    fn all_sources_have_the_common_delay() {
        let delay = Delay::default().frames();
        let frame = |bus: &Pc6000Bus, cycle: u64| {
            cycle as f64 * 48_000.0 / f64::from(bus.clocks.main_clock_hz)
        };

        let mut bus = Pc6000Bus::new(Pc6000Model::Pc6001Mk2, 48_000);
        let millisecond = u64::from(bus.clocks.main_clock_hz) / 1_000;
        let [psg_start, voice_start] = [20 * millisecond + 7, 40 * millisecond + 3];
        let changes = [
            (0, SoundChange::Registers(&[(0x07, 0x3F)])),
            (psg_start, SoundChange::Registers(&[(0x08, 0x0F)])),
            (30 * millisecond, SoundChange::Registers(&[(0x08, 0x00)])),
            (voice_start, SoundChange::Voice),
        ];
        let left = play_changes(&mut bus, &changes, 100 * millisecond);
        let mut delays = vec![
            ("PSG", step_delay(&left, frame(&bus, psg_start), delay)),
            ("voice", voice_delay(&bus, &left, voice_start)),
        ];

        let mut bus = Pc6000Bus::new(Pc6000Model::Pc6001Mk2Sr, 48_000);
        let millisecond = u64::from(bus.clocks.main_clock_hz) / 1_000;
        let [fm_start, ssg_start, voice_start] = [
            40 * millisecond + 5,
            60 * millisecond + 11,
            80 * millisecond + 3,
        ];
        let changes = [
            (0, SoundChange::Registers(&OPN_TONE)),
            (0, SoundChange::Registers(&[(0x07, 0x3F)])),
            (20 * millisecond, SoundChange::Registers(&OPN_HOLD)),
            (fm_start, SoundChange::Registers(&OPN_UNMUTE)),
            (50 * millisecond, SoundChange::Registers(&OPN_MUTE)),
            (ssg_start, SoundChange::Registers(&[(0x08, 0x0F)])),
            (70 * millisecond, SoundChange::Registers(&[(0x08, 0x00)])),
            (voice_start, SoundChange::Voice),
        ];
        let left = play_changes(&mut bus, &changes, 140 * millisecond);
        let fm_edge = stream_edge(
            fm_start,
            u64::from(bus.clocks.main_clock_hz),
            u64::from(<Ym2203 as OpnChip>::FIRST_SAMPLE_CLOCKS),
            u64::from(Ym2203::new().sample_clocks()),
            u64::from(OPN_INPUT_CLOCK_HZ),
        );
        delays.extend([
            ("FM", step_delay(&left, fm_edge, delay)),
            ("SR SSG", step_delay(&left, frame(&bus, ssg_start), delay)),
            ("SR voice", voice_delay(&bus, &left, voice_start)),
        ]);
        assert_common_delay(&delays, delay);
    }

    #[test]
    fn restored_bus_continues_the_psg_bit_identically() {
        let play = |bus: &mut Pc6000Bus| {
            let mut frames = Vec::new();
            for step in 1..=20 {
                if step == 10 {
                    write_psg(bus, 8, 0x1F);
                }
                bus.set_current_cycle(100_000 + step * 20_000);
                let mut output = [0.0; 600];
                let count = bus.generate_audio_samples(1.0, &mut output);
                frames.extend_from_slice(&output[..count]);
            }
            frames
        };
        let mut bus = Pc6000Bus::new(Pc6000Model::Pc6001, 48_000);
        for (register, value) in [
            (0, 0x35),
            (6, 3),
            (7, 0x2E),
            (8, 12),
            (10, 9),
            (11, 90),
            (13, 14),
        ] {
            write_psg(&mut bus, register, value);
        }
        bus.set_current_cycle(50_000);
        bus.generate_audio_samples(1.0, &mut [0.0; 20]);
        bus.set_current_cycle(100_000);
        write_psg(&mut bus, 0, 0x41);
        let state = bus.capture_runtime_state().expect("the state is captured");
        let mut restored = Pc6000Bus::new(Pc6000Model::Pc6001, 48_000);
        restored
            .restore_runtime_state(state)
            .expect("the state is restored");

        let expected = play(&mut bus);
        assert!(expected.iter().any(|sample| *sample > 0.1));
        assert_eq!(play(&mut restored), expected);
    }
}
