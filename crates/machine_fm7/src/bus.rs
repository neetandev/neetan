//! FM-7 system bus.

mod cassette;
mod fdc;
mod main_io;
mod sound;
mod sub_io;

use common::{
    BeeperKind, NoTrace, SharedHostDateTimeSource, TraceAccessKind, TraceAccessWidth,
    TraceAddressSpace, TraceContext, TraceEvent, TraceInterruptAction, TracePresentation,
    TraceSink, trace_id,
};
use device::{
    beeper::Beeper,
    cassette::CassetteDeck,
    kanji_rom_fm7::KanjiRom,
    keyboard_fm7::{
        Fm7Keyboard, KeycodeTableSet,
        encoder::{KeyboardEncoder, ScancodeMode},
    },
    mb61vh010_alu::{AluMemory, Mb61vh010Alu},
    mouse_fm7::MouseFm7,
    psg::Ay38910,
    soundboard_fm7::Fm7Opn,
    video_fm7::{SubMemory, VideoState},
    wd17xx_fdc::{WD17XX_PLATFORM_FM7, Wd17xxFdc},
};
use software_renderer::{Fm7Renderer, RenderInputsFm7};
use step_synthesis::{Clock, Rate, StereoMixer, StereoMixerState};

use crate::{
    config::{
        BEEPER_FREQUENCY_HZ, BEEPER_TICK_CLOCK_HZ, BootMode, ClockConfig, Fm7Model,
        JoystickPortDevice, PSG_CLOCK_HZ,
    },
    interrupt::MainInterrupts,
    memory::Fm7Memory,
    rom::LoadedRoms,
    scheduler::{EventFm7, Fm7Scheduler},
};

/// Width of the base FM-7 software-rendered surface.
const DISPLAY_WIDTH: u32 = 640;
/// Height of the base FM-7 software-rendered surface.
const DISPLAY_HEIGHT: u32 = 200;

/// First address of the sub CPU VRAM region (three planes, 16 KiB each).
const SUB_VRAM_START: u16 = 0x0000;
/// Last address of the sub CPU VRAM region.
const SUB_VRAM_END: u16 = 0xBFFF;
/// Shift selecting the VRAM plane from a sub CPU VRAM address.
const VRAM_PLANE_SHIFT: u16 = 14;
/// Mask selecting the VRAM plane index after shifting.
const VRAM_PLANE_MASK: u16 = 0x03;

/// Frame-rate numerator for the 59.94 Hz refresh.
const FRAME_RATE_NUMERATOR: u64 = 5994;
/// Frame-rate denominator for the 59.94 Hz refresh.
const FRAME_RATE_DENOMINATOR: u64 = 100;
/// Visible scanlines latched per frame.
const VISIBLE_SCANLINES: u16 = 200;
/// Total scanlines per frame, including vertical blanking. The per-line period
/// is derived from the exact 59.94 Hz frame period, approximating the measured
/// 63.5 us horizontal interval by about 0.3 percent.
const TOTAL_SCANLINES: u64 = 262;
/// Scanline on which the vertical sync pulse begins, one line after the last
/// visible line has been displayed.
const VSYNC_PULSE_START_LINE: u64 = 201;
/// Scanline on which the vertical sync pulse ends. The pulse lasts roughly
/// half a millisecond, or eight scanlines.
const VSYNC_PULSE_END_LINE: u64 = 209;
/// Displayed portion of one visible scanline, in tenths of a microsecond.
const HORIZONTAL_ACTIVE_TENTH_MICROS: u64 = 395;
/// Full scanline period, in tenths of a microsecond.
const HORIZONTAL_TOTAL_TENTH_MICROS: u64 = 635;

/// First address in the main CPU memory-mapped I/O page.
const MAIN_IO_START: u16 = 0xFD00;
/// Last address in the main CPU memory-mapped I/O page.
const MAIN_IO_END: u16 = 0xFDFF;
/// Low byte mask for ports in the main CPU I/O page.
const MAIN_IO_PORT_MASK: u16 = 0x00FF;
/// First address in the writable vector window.
const VECTOR_WAIT_START: u16 = 0xFFE0;
/// Last address in the forced reset-vector window.
const VECTOR_WAIT_END: u16 = 0xFFFF;

/// Timer IRQ period numerator in main-clock cycles.
const TIMER_IRQ_NUMERATOR: u64 = 10_000;
/// Timer IRQ period denominator in Hz.
const TIMER_IRQ_DENOMINATOR: u64 = 4_915_200;

/// Dummy acknowledge byte returned to the 6809 IRQ cycle.
const IRQ_ACKNOWLEDGE_BYTE: u8 = 0x00;

/// Open-bus value returned by inaccessible or unmapped reads.
const OPEN_BUS: u8 = 0xFF;

/// First address of the main-side shared-RAM window.
const SHARED_WINDOW_START: u16 = 0xFC80;
/// Last address of the main-side shared-RAM window.
const SHARED_WINDOW_END: u16 = 0xFCFF;
/// Index mask selecting one of the 128 shared-RAM bytes.
const SHARED_WINDOW_INDEX_MASK: u16 = 0x007F;

/// First address of the sub memory-mapped I/O region.
const SUB_IO_START: u16 = 0xD400;
/// Last address of the sub memory-mapped I/O region.
const SUB_IO_END: u16 = 0xD7FF;
/// `0xD430` write bit 7 masking the periodic sub display NMI (active low).
const SUB_MISC_NMI_MASK_BIT: u8 = 0x80;
/// `0xD430` write bit 6 selecting the displayed VRAM page.
const SUB_MISC_DISPLAY_PAGE_BIT: u8 = 0x40;
/// `0xD430` write bit 5 selecting the CPU/sub draw page.
const SUB_MISC_DRAW_PAGE_BIT: u8 = 0x20;
/// `0xD430` write bit 2 enabling fine display scroll.
const SUB_MISC_FINE_OFFSET_BIT: u8 = 0x04;
/// `0xD430` write bits 1-0 selecting the CG ROM window bank at `0xD800-0xDFFF`.
const SUB_MISC_CG_BANK_MASK: u8 = 0x03;
/// `0xD430` read base value: every bit floats high and the status bits below are
/// cleared when their condition is false.
const SUB_MISC_READ_BASE: u8 = 0xFF;
/// `0xD430` read bit 7 reporting the display is inside horizontal or vertical
/// blank; cleared while the beam is in the displayed portion.
const SUB_MISC_BLANK_BIT: u8 = 0x80;
/// `0xD430` read bit 4 reporting the ALU is idle; cleared while a hardware line
/// draw is in flight.
const SUB_MISC_ALU_IDLE_BIT: u8 = 0x10;
/// `0xD430` read bit 2 reporting the vertical sync pulse; cleared outside it.
const SUB_MISC_VSYNC_BIT: u8 = 0x04;

/// Period of the periodic display NMI delivered to the sub CPU, in microseconds.
const SUB_DISPLAY_NMI_PERIOD_MICROS: u64 = 20_000;
/// Period of the keyboard latch tick draining the keycode FIFO, in microseconds.
const KEYBOARD_LATCH_PERIOD_MICROS: u64 = 20_000;
/// Delay before the FM-77AV encoder re-raises ACK after accepting a byte, in
/// microseconds.
const ENCODER_ACK_DELAY_MICROS: u64 = 5;
/// Delay before the next response byte of the FM-77AV encoder arrives after a
/// read of the data register, in microseconds.
const ENCODER_RECEIVE_READY_DELAY_MICROS: u64 = 100;
/// Period of the FM-77AV encoder RTC one-second tick, in microseconds.
const RTC_SECOND_PERIOD_MICROS: u64 = 1_000_000;
/// Microseconds per millisecond, converting repeat timings to the delay helper.
const MICROS_PER_MILLI: u64 = 1_000;
/// Auto-disarm delay of a pending CLR read-modify-write, in microseconds (fast).
const BUSY_CLEAR_DISARM_MICROS_FAST: u64 = 2;
/// Auto-disarm delay of a pending CLR read-modify-write, in microseconds (slow).
const BUSY_CLEAR_DISARM_MICROS_SLOW: u64 = 4;
/// Delay before the busy flag is re-set after a CLR write, in microseconds (fast).
const BUSY_DELAYED_SET_MICROS_FAST: u64 = 3;
/// Delay before the busy flag is re-set after a CLR write, in microseconds (slow).
const BUSY_DELAYED_SET_MICROS_SLOW: u64 = 6;

/// Divisor applied to the sub clock while it contends with the main CPU for VRAM.
const VRAM_CONTENTION_DIVISOR: u32 = 3;

/// Main MMIO accesses per inserted wait cycle in the plain address mode.
const IO_WAIT_PERIOD_ACCESSES: u8 = 2;
/// Main MMIO accesses per inserted wait cycle during the long phase while the
/// MMR or the relocatable window translates addresses. The hardware alternates
/// a three-access and a two-access period, averaging one wait per 2.5 accesses.
const IO_WAIT_PERIOD_MMR_LONG_ACCESSES: u8 = 3;

save_state::runtime_state! {
/// Complete authoritative FM-7 family bus state.
#[derive(Clone)]
pub(crate) struct Fm7BusState {
    memory: crate::memory::Fm7MemoryState,
    interrupts: crate::interrupt::MainInterrupts,
    keyboard: device::keyboard_fm7::Fm7Keyboard,
    encoder: device::keyboard_fm7::encoder::KeyboardEncoder,
    scheduler: common::SchedulerState,
    current_cycle: u64,
    presented_frames: u64,
    mixer: StereoMixerState,
    wait_cycles: i64,
    clock_fast: bool,
    clock_reanchor_pending: bool,
    io_wait_counter: u8,
    io_wait_long_phase: bool,
    sub_memory: device::video_fm7::SubMemoryState,
    sub_cycle: u64,
    sub_clock_credit: u64,
    sub_clock_hz: u32,
    cycle_steal_enabled: bool,
    vram_access_flag: bool,
    sub_halt_requested: bool,
    sub_halted: bool,
    sub_busy: bool,
    busy_clear_pending: bool,
    cancel_request: bool,
    sub_nmi_pending: bool,
    sub_nmi_masked: bool,
    sub_beep_requested: bool,
    sub_reset_pending: bool,
    psg: device::psg::Ay38910State,
    psg_command: u8,
    psg_data_latch: u8,
    opn: Option<device::soundboard_fm7::Fm7OpnState>,
    opn_command: u8,
    opn_data_latch: u8,
    opn_address_latch: u8,
    opn_port_b: u8,
    mouse: device::mouse_fm7::MouseFm7,
    opn_mouse_enabled: bool,
    beeper: device::beeper::BeeperState,
    beeper_continuous_gate: bool,
    beeper_one_shot_active: bool,
    joystick_ports: [u8; 2],
    fdc: device::wd17xx_fdc::Wd17xxFdcState,
    fdc_side: u8,
    fdc_drive_select: u8,
    fdc_motor_on: bool,
    cassette: device::cassette::CassetteDeckState,
    kanji: device::kanji_rom_fm7::KanjiRomState,
    video: device::video_fm7::VideoState,
    alu: device::mb61vh010_alu::Mb61vh010Alu,
    renderer: software_renderer::fm7::Fm7RendererState,
    display_width: u32,
    display_height: u32,
    frame_number: u64,
    scanline: u16,
    frame_start_cycle: u64,
}}

/// FM-7 / FM-77AV system bus.
pub struct Fm7Bus<T: TraceSink = NoTrace> {
    model: Fm7Model,
    clocks: ClockConfig,
    boot_mode: BootMode,
    /// Device in joystick port 1 of the FM-77AV.
    joystick_port_device: JoystickPortDevice,
    memory: Fm7Memory,
    interrupts: MainInterrupts,
    keyboard: Fm7Keyboard,
    /// Key auto-repeat state, and the FM-77AV serial keyboard encoder with its
    /// embedded RTC.
    encoder: KeyboardEncoder,
    /// Event scheduler in main-clock cycles.
    pub(crate) scheduler: Fm7Scheduler,
    current_cycle: u64,
    wait_cycles: i64,
    clock_fast: bool,
    /// Set when the effective main clock changes, so the machine re-anchors the
    /// sub CPU cycle accumulator on the next slice.
    clock_reanchor_pending: bool,
    /// Main MMIO accesses accumulated toward the next inserted wait cycle.
    io_wait_counter: u8,
    /// Set while the wait period is in its three-access phase (MMR mode only).
    io_wait_long_phase: bool,
    sub_memory: SubMemory,
    sub_cycle: u64,
    sub_clock_credit: u64,
    sub_clock_hz: u32,
    cycle_steal_enabled: bool,
    vram_access_flag: bool,
    sub_halt_requested: bool,
    sub_halted: bool,
    sub_busy: bool,
    busy_clear_pending: bool,
    cancel_request: bool,
    sub_nmi_pending: bool,
    /// Whether the periodic sub display NMI is masked (FM-77AV `0xD430` bit 7).
    /// The FM-7 delivers the NMI unconditionally, so it stays clear there.
    sub_nmi_masked: bool,
    sub_beep_requested: bool,
    /// Set when `0xFD13` switches the sub-monitor bank, so the machine pulse-resets
    /// the sub CPU on the next slice.
    sub_reset_pending: bool,
    /// AY-3-8910 PSG driven through the `0xFD0D`/`0xFD0E` command latch (FM-7).
    psg: Ay38910,
    /// Current PSG latch command: 0 inactive, 1 read, 2 write data, 3 latch
    /// address (masked to two bits like the hardware command register).
    psg_command: u8,
    /// Last byte written to the PSG data port `0xFD0E`, acted on by the command.
    psg_data_latch: u8,
    /// YM2203 (OPN) replacing the PSG on the FM-77AV; `None` on the FM-7.
    opn: Option<Fm7Opn>,
    /// Current OPN latch command driving the `0xFD0D`/`0xFD0E` and `0xFD15`/`0xFD16`
    /// port protocol: 0 inactive, 1 read, 2 write data, 3 latch address, 4 read
    /// status, 9 read joystick.
    opn_command: u8,
    /// Last byte written to the OPN data port, acted on by the current command.
    opn_data_latch: u8,
    /// Mirror of the OPN register address latch, used to decode SSG port B
    /// writes for the mouse strobe.
    opn_address_latch: u8,
    /// Last value written to SSG port B: joystick column select, mouse strobe,
    /// and button gate lines.
    opn_port_b: u8,
    /// Joystick-port mouse read through the SSG parallel ports.
    mouse: MouseFm7,
    /// Whether the mouse interrupt path is enabled (`0xFD17` bit 2).
    opn_mouse_enabled: bool,
    /// Fixed 1200 Hz buzzer gated through `0xFD03` and the sub CPU beep request.
    beeper: Beeper,
    /// Whether the continuous buzzer gate (`0xFD03` bit 7) is held.
    beeper_continuous_gate: bool,
    /// Whether a one-shot buzzer pulse (`0xFD03` bit 6 or the sub request) is
    /// currently armed.
    beeper_one_shot_active: bool,
    /// Pads of joystick port 1 and 2 encoded for PSG parallel port A, active
    /// low.
    joystick_ports: [u8; 2],
    /// MB8877 floppy disk controller at `0xFD18-0xFD1F`.
    fdc: Wd17xxFdc<WD17XX_PLATFORM_FM7>,
    /// Selected head/side latched by `0xFD1C` (only bit 0 is meaningful).
    fdc_side: u8,
    /// Selected drive index latched by `0xFD1D` (two bits).
    fdc_drive_select: u8,
    /// Motor bit latched by `0xFD1D`.
    fdc_motor_on: bool,
    /// Cassette data recorder gated by `0xFD00` and sampled through `0xFD02`.
    cassette: CassetteDeck,
    /// JIS level-1 kanji ROM addressed through `0xFD20-0xFD23`.
    kanji: KanjiRom,
    video: VideoState,
    /// FM-77AV MB61VH010 graphics ALU; inert on the FM-7 (never enabled).
    alu: Mb61vh010Alu,
    renderer: Fm7Renderer,
    display_width: u32,
    display_height: u32,
    frame_number: u64,
    /// Number of frames presented within the current automation epoch.
    presented_frames: u64,
    /// Clock of the current cycle.
    cycle_clock: Clock,
    /// Sum of the band limited sources. Its frame count applies to every source.
    mixer: StereoMixer,
    scanline: u16,
    /// Cycle at which the current frame began, anchoring beam-position reads.
    frame_start_cycle: u64,
    rom_bindings: Vec<save_state::ResourceBinding>,
    tracer: T,
}

impl Fm7Bus<NoTrace> {
    /// Creates an untraced bus for `model`, booting according to `boot_mode`,
    /// with `joystick_port_device` in joystick port 1.
    pub fn new(
        model: Fm7Model,
        boot_mode: BootMode,
        joystick_port_device: JoystickPortDevice,
        sample_rate: u32,
    ) -> Self {
        Self::new_with_trace_sink(model, boot_mode, joystick_port_device, sample_rate, NoTrace)
    }
}

/// A borrowed view onto the sub CPU VRAM planes for the graphics ALU. It
/// resolves an in-plane byte offset and plane index to physical storage through
/// the display page/scroll decode and enforces the `0xFD37` per-plane access
/// mask so a blocked plane reads open bus and drops writes.
struct AluVramView<'a> {
    video: &'a VideoState,
    sub_memory: &'a mut SubMemory,
}

impl AluMemory for AluVramView<'_> {
    fn read_plane(&self, offset: u16, plane: u8) -> u8 {
        if !self.video.vram_read_allowed(plane) {
            return OPEN_BUS;
        }
        let index = self
            .video
            .translate_vram_address((u16::from(plane) << VRAM_PLANE_SHIFT) | offset);
        self.sub_memory.vram_byte(index)
    }

    fn write_plane(&mut self, offset: u16, plane: u8, value: u8) {
        if !self.video.vram_write_allowed(plane) {
            return;
        }
        let index = self
            .video
            .translate_vram_address((u16::from(plane) << VRAM_PLANE_SHIFT) | offset);
        self.sub_memory.set_vram_byte(index, value);
    }

    fn pixel_width(&self) -> u32 {
        self.video.pixel_width()
    }
}

impl<T: TraceSink> Fm7Bus<T> {
    /// Creates a traced bus for `model`, booting according to `boot_mode`,
    /// with `joystick_port_device` in joystick port 1.
    pub fn new_with_trace_sink(
        model: Fm7Model,
        boot_mode: BootMode,
        joystick_port_device: JoystickPortDevice,
        sample_rate: u32,
        tracer: T,
    ) -> Self {
        let clocks = ClockConfig {
            main_clock_hz: model.main_clock_hz(),
            sample_rate,
        };
        let cycle_clock = Clock::new(Rate::from_hertz(model.main_clock_hz()));
        let opn = model.has_opn().then(|| Fm7Opn::new(model.main_clock_hz()));
        let mixer = StereoMixer::default();
        let mut bus = Self {
            model,
            clocks,
            boot_mode,
            joystick_port_device,
            memory: Fm7Memory::empty(model, boot_mode),
            interrupts: MainInterrupts::new(),
            keyboard: Fm7Keyboard::new(),
            encoder: KeyboardEncoder::new(),
            scheduler: Fm7Scheduler::new(),
            current_cycle: 0,
            wait_cycles: 0,
            clock_fast: true,
            clock_reanchor_pending: false,
            io_wait_counter: 0,
            io_wait_long_phase: false,
            sub_memory: SubMemory::new(),
            sub_cycle: 0,
            sub_clock_credit: 0,
            sub_clock_hz: model.sub_clock_hz(),
            cycle_steal_enabled: model.cycle_steal_default(),
            vram_access_flag: false,
            sub_halt_requested: false,
            sub_halted: false,
            sub_busy: false,
            busy_clear_pending: false,
            cancel_request: false,
            sub_nmi_pending: false,
            sub_nmi_masked: false,
            sub_beep_requested: false,
            sub_reset_pending: false,
            psg: Ay38910::new(PSG_CLOCK_HZ, 1, cycle_clock),
            psg_command: 0,
            psg_data_latch: 0,
            opn,
            opn_command: 0,
            opn_data_latch: 0,
            opn_address_latch: 0,
            opn_port_b: 0,
            mouse: MouseFm7::new(),
            opn_mouse_enabled: false,
            beeper: Beeper::new(
                BeeperKind::Fixed {
                    hz: BEEPER_FREQUENCY_HZ,
                },
                cycle_clock,
                BEEPER_TICK_CLOCK_HZ,
            ),
            beeper_continuous_gate: false,
            beeper_one_shot_active: false,
            joystick_ports: [sound::JOYSTICK_IDLE; 2],
            fdc: fdc::new_fdc(model),
            fdc_side: 0,
            fdc_drive_select: 0,
            fdc_motor_on: false,
            cassette: CassetteDeck::new(),
            kanji: KanjiRom::new(),
            video: VideoState::new(),
            alu: Mb61vh010Alu::new(),
            renderer: Fm7Renderer::new(),
            display_width: DISPLAY_WIDTH,
            display_height: DISPLAY_HEIGHT,
            frame_number: 0,
            presented_frames: 0,
            cycle_clock,
            mixer,
            scanline: 0,
            frame_start_cycle: 0,
            rom_bindings: Vec::new(),
            tracer,
        };
        bus.schedule_timer();
        bus.schedule_sub_display_nmi();
        bus.schedule_keyboard_latch();
        bus.schedule_vblank();
        bus.schedule_scanline();
        if model.has_mmr() {
            bus.schedule_rtc_second();
        }
        bus
    }

    /// The machine model this bus is configured for.
    pub fn model(&self) -> Fm7Model {
        self.model
    }

    /// The configured boot mode.
    pub fn boot_mode(&self) -> BootMode {
        self.boot_mode
    }

    /// Whether a mouse is connected. Only the FM-77AV can read one.
    pub(crate) fn has_mouse(&self) -> bool {
        match self.joystick_port_device {
            JoystickPortDevice::Joystick => false,
            JoystickPortDevice::Mouse => self.model.has_opn(),
        }
    }

    /// The clock configuration.
    pub fn clocks(&self) -> ClockConfig {
        self.clocks
    }

    pub(crate) fn save_state_resources(
        &self,
    ) -> Result<save_state::ResourceManifest, save_state::StateValidationError> {
        save_state::ResourceManifest::new(self.rom_bindings.clone())
    }

    pub(crate) fn save_state_media(
        &self,
    ) -> Result<save_state::MediaManifest, save_state::StateValidationError> {
        let mut bindings = self.fdc.media_manifest()?.bindings().to_vec();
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

    pub(crate) fn capture_runtime_state(&self) -> Result<Fm7BusState, save_state::SaveStateError> {
        Ok(Fm7BusState {
            memory: self.memory.capture_state(),
            interrupts: self.interrupts.clone(),
            keyboard: self.keyboard.clone(),
            encoder: self.encoder.clone(),
            scheduler: self.scheduler.capture_state(),
            current_cycle: self.current_cycle,
            presented_frames: self.presented_frames,
            mixer: self.mixer.capture_state(),
            wait_cycles: self.wait_cycles,
            clock_fast: self.clock_fast,
            clock_reanchor_pending: self.clock_reanchor_pending,
            io_wait_counter: self.io_wait_counter,
            io_wait_long_phase: self.io_wait_long_phase,
            sub_memory: self.sub_memory.capture_state(),
            sub_cycle: self.sub_cycle,
            sub_clock_credit: self.sub_clock_credit,
            sub_clock_hz: self.sub_clock_hz,
            cycle_steal_enabled: self.cycle_steal_enabled,
            vram_access_flag: self.vram_access_flag,
            sub_halt_requested: self.sub_halt_requested,
            sub_halted: self.sub_halted,
            sub_busy: self.sub_busy,
            busy_clear_pending: self.busy_clear_pending,
            cancel_request: self.cancel_request,
            sub_nmi_pending: self.sub_nmi_pending,
            sub_nmi_masked: self.sub_nmi_masked,
            sub_beep_requested: self.sub_beep_requested,
            sub_reset_pending: self.sub_reset_pending,
            psg: self.psg.capture_state(),
            psg_command: self.psg_command,
            psg_data_latch: self.psg_data_latch,
            opn: self.opn.as_ref().map(Fm7Opn::capture_state),
            opn_command: self.opn_command,
            opn_data_latch: self.opn_data_latch,
            opn_address_latch: self.opn_address_latch,
            opn_port_b: self.opn_port_b,
            mouse: self.mouse.clone(),
            opn_mouse_enabled: self.opn_mouse_enabled,
            beeper: self.beeper.capture_state(),
            beeper_continuous_gate: self.beeper_continuous_gate,
            beeper_one_shot_active: self.beeper_one_shot_active,
            joystick_ports: self.joystick_ports,
            fdc: self.fdc.capture_state()?,
            fdc_side: self.fdc_side,
            fdc_drive_select: self.fdc_drive_select,
            fdc_motor_on: self.fdc_motor_on,
            cassette: self.cassette.capture_state(),
            kanji: self.kanji.capture_state(),
            video: self.video.clone(),
            alu: self.alu.clone(),
            renderer: self.renderer.capture_state(),
            display_width: self.display_width,
            display_height: self.display_height,
            frame_number: self.frame_number,
            scanline: self.scanline,
            frame_start_cycle: self.frame_start_cycle,
        })
    }

    pub(crate) fn restore_runtime_state(
        &mut self,
        state: Fm7BusState,
    ) -> Result<(), save_state::SaveStateError> {
        if state.io_wait_counter > IO_WAIT_PERIOD_MMR_LONG_ACCESSES
            || state.sub_clock_hz == 0
            || state.sub_clock_credit >= u64::from(self.clocks.main_clock_hz)
            || state.psg_command > 3
            || !matches!(state.opn_command, 0 | 1 | 2 | 3 | 4 | 9)
            || state.fdc_side > 1
            || state.fdc_drive_select > fdc::DRIVE_SELECT_MASK
            || state.scanline >= TOTAL_SCANLINES as u16
            || state.display_width != DISPLAY_WIDTH
            || state.display_height != DISPLAY_HEIGHT
        {
            return Err(save_state::StateValidationError::new(
                "FM-7 machine state invariant is invalid",
            )
            .into());
        }
        self.mixer.validate_state(&state.mixer)?;
        state.keyboard.validate_runtime_state()?;
        state.encoder.validate_runtime_state()?;
        match (&mut self.opn, state.opn) {
            (Some(sound), Some(state)) => sound.restore_state(state)?,
            (None, None) => {}
            _ => {
                return Err(save_state::StateValidationError::new(
                    "FM-7 sound configuration differs",
                )
                .into());
            }
        }
        self.memory.restore_state(state.memory)?;
        self.sub_memory.restore_state(state.sub_memory)?;
        self.scheduler.restore_state(state.scheduler)?;
        self.psg.restore_state(state.psg)?;
        self.beeper.restore_state(state.beeper)?;
        self.fdc.restore_state(state.fdc, state.current_cycle)?;
        self.cassette.restore_state(state.cassette)?;
        self.renderer.restore_state(state.renderer)?;
        self.interrupts = state.interrupts;
        self.keyboard = state.keyboard;
        self.encoder = state.encoder;
        self.current_cycle = state.current_cycle;
        self.presented_frames = state.presented_frames;
        self.mixer.restore_state(state.mixer)?;
        self.wait_cycles = state.wait_cycles;
        self.clock_fast = state.clock_fast;
        self.clock_reanchor_pending = state.clock_reanchor_pending;
        self.io_wait_counter = state.io_wait_counter;
        self.io_wait_long_phase = state.io_wait_long_phase;
        self.sub_cycle = state.sub_cycle;
        self.sub_clock_credit = state.sub_clock_credit;
        self.sub_clock_hz = state.sub_clock_hz;
        self.cycle_steal_enabled = state.cycle_steal_enabled;
        self.vram_access_flag = state.vram_access_flag;
        self.sub_halt_requested = state.sub_halt_requested;
        self.sub_halted = state.sub_halted;
        self.sub_busy = state.sub_busy;
        self.busy_clear_pending = state.busy_clear_pending;
        self.cancel_request = state.cancel_request;
        self.sub_nmi_pending = state.sub_nmi_pending;
        self.sub_nmi_masked = state.sub_nmi_masked;
        self.sub_beep_requested = state.sub_beep_requested;
        self.sub_reset_pending = state.sub_reset_pending;
        self.psg_command = state.psg_command;
        self.psg_data_latch = state.psg_data_latch;
        self.opn_command = state.opn_command;
        self.opn_data_latch = state.opn_data_latch;
        self.opn_address_latch = state.opn_address_latch;
        self.opn_port_b = state.opn_port_b;
        self.mouse = state.mouse;
        self.opn_mouse_enabled = state.opn_mouse_enabled;
        self.beeper_continuous_gate = state.beeper_continuous_gate;
        self.beeper_one_shot_active = state.beeper_one_shot_active;
        self.joystick_ports = state.joystick_ports;
        self.fdc_side = state.fdc_side;
        self.fdc_drive_select = state.fdc_drive_select;
        self.fdc_motor_on = state.fdc_motor_on;
        self.kanji.restore_state(state.kanji);
        self.video = state.video;
        self.alu = state.alu;
        self.display_width = state.display_width;
        self.display_height = state.display_height;
        self.frame_number = state.frame_number;
        self.scanline = state.scanline;
        self.frame_start_cycle = state.frame_start_cycle;
        self.follow_main_clock_in_fdc();
        Ok(())
    }

    /// Main CPU clock in Hz.
    ///
    /// On the FM-77AV the fast clock drops from 1.798 MHz to the MMR rate while
    /// MMR translation or the relocatable window is enabled; the FM-7 has no MMR
    /// and always uses its normal fast clock.
    pub fn cpu_clock_hz(&self) -> u32 {
        if self.clock_fast {
            if self.model.has_mmr() && self.memory.mmr_translation_active() {
                self.model.main_clock_mmr_hz()
            } else {
                self.clocks.main_clock_hz
            }
        } else {
            self.model.main_clock_slow_hz()
        }
    }

    /// The current monotonic cycle count.
    pub fn current_cycle(&self) -> u64 {
        self.current_cycle
    }

    /// Advances the monotonic cycle counter.
    pub fn set_current_cycle(&mut self, cycle: u64) {
        self.current_cycle = cycle;
    }

    /// The cycle of the next scheduled event, if any.
    pub fn next_event_cycle(&self) -> Option<u64> {
        self.scheduler.next_event_cycle()
    }

    /// Immutable access to the tracer.
    pub fn tracer(&self) -> &T {
        &self.tracer
    }

    /// Mutable access to the tracer.
    pub fn tracer_mut(&mut self) -> &mut T {
        &mut self.tracer
    }

    /// Installs the loaded ROM set into the main and sub memory maps.
    pub fn load_roms(&mut self, roms: &LoadedRoms) {
        debug_assert_eq!(roms.model, self.model);
        self.rom_bindings.clear();
        for (identifier, bytes) in [
            ("f-basic", Some(roms.fbasic.as_slice())),
            ("subsystem-c", Some(roms.subsys_c.as_slice())),
            ("kanji", roms.kanji.as_deref()),
            ("boot-basic", roms.boot_bas.as_deref()),
            ("boot-dos", roms.boot_dos.as_deref()),
            ("initiator", roms.initiate.as_deref()),
            ("subsystem-a", roms.subsys_a.as_deref()),
            ("subsystem-b", roms.subsys_b.as_deref()),
            ("subsystem-cg", roms.subsyscg.as_deref()),
        ] {
            if let Some(bytes) = bytes {
                self.rom_bindings.push(save_state::ResourceBinding {
                    identifier: save_state::ResourceBindingId::new(format!("rom:{identifier}"))
                        .expect("static resource identifier"),
                    identity: save_state::ResourceIdentity::from_bytes(bytes),
                });
            }
        }
        self.memory = Fm7Memory::new(roms, self.boot_mode);
        self.sub_memory.install_roms(
            &roms.subsys_c,
            roms.subsys_a.as_deref(),
            roms.subsys_b.as_deref(),
            roms.subsyscg.as_deref(),
        );
        self.kanji.install_rom(roms.kanji.as_deref());
    }

    /// Reads a main CPU byte and reports whether its address was decoded.
    ///
    /// The shared-RAM window is only readable while the sub CPU is halted;
    /// otherwise it floats to open bus.
    pub fn read_byte(&mut self, address: u16) -> (u8, bool) {
        self.charge_main_access_wait(address);
        match address {
            MAIN_IO_START..=MAIN_IO_END => self.main_io_read((address & MAIN_IO_PORT_MASK) as u8),
            SHARED_WINDOW_START..=SHARED_WINDOW_END => {
                let value = if self.sub_halted {
                    self.sub_memory
                        .shared_ram_byte((address & SHARED_WINDOW_INDEX_MASK) as u8)
                } else {
                    OPEN_BUS
                };
                (value, true)
            }
            _ => {
                let value = match self.memory.direct_vram_target(address) {
                    Some(sub_address) if self.sub_halted => self.read_sub_space_byte(sub_address).0,
                    Some(_) => OPEN_BUS,
                    None => self.memory.read(address),
                };
                (value, true)
            }
        }
    }

    /// Writes a main CPU byte and reports whether its address was decoded.
    ///
    /// The shared-RAM window is only writable while the sub CPU is halted;
    /// otherwise the write is dropped.
    pub fn write_byte(&mut self, address: u16, value: u8) -> bool {
        self.charge_main_access_wait(address);
        match address {
            MAIN_IO_START..=MAIN_IO_END => {
                self.main_io_write((address & MAIN_IO_PORT_MASK) as u8, value)
            }
            SHARED_WINDOW_START..=SHARED_WINDOW_END => {
                if self.sub_halted {
                    self.sub_memory
                        .set_shared_ram_byte((address & SHARED_WINDOW_INDEX_MASK) as u8, value);
                }
                true
            }
            _ => match self.memory.direct_vram_target(address) {
                Some(sub_address) if self.sub_halted => {
                    self.write_sub_space_byte(sub_address, value);
                    true
                }
                Some(_) => true,
                None => {
                    self.memory.write(address, value);
                    true
                }
            },
        }
    }

    /// Reads a byte through the memory map for tests and tooling.
    pub fn peek_byte(&self, address: u16) -> u8 {
        self.memory.read(address)
    }

    /// Writes a byte through the memory map for tests and tooling.
    pub fn poke_byte(&mut self, address: u16, value: u8) {
        self.memory.write(address, value);
    }

    /// Reads a byte from the sub-CPU memory without side effects, for
    /// inspection. This reads sub RAM, shared RAM, and ROM directly and never
    /// drives the ALU or sub I/O decode.
    pub fn peek_sub_byte(&self, address: u16) -> u8 {
        self.sub_memory.read(address)
    }

    /// Writes a byte through the sub-CPU memory decode, for mutation.
    pub fn poke_sub_byte(&mut self, address: u16, value: u8) {
        self.sub_memory.write(address, value);
    }

    /// Whether the FM-77AV ALU is present and enabled, so it intercepts VRAM
    /// accesses in place of the plain store.
    fn alu_enabled(&self) -> bool {
        self.model().has_alu() && self.alu.is_enabled()
    }

    /// Runs the enabled ALU over the sub CPU VRAM byte at `address`, driving the
    /// ALU with a view onto the VRAM planes and the multipage access mask.
    fn alu_access_vram(&mut self, address: u16) {
        let Self {
            alu,
            video,
            sub_memory,
            ..
        } = self;
        let mut memory = AluVramView { video, sub_memory };
        alu.access_vram(&mut memory, address);
    }

    /// Writes an ALU register on behalf of the sub I/O decode, arming the busy
    /// timer when the write triggered a hardware line draw.
    fn alu_register_write(&mut self, port: u8, value: u8) {
        let busy_micros = {
            let Self {
                alu,
                video,
                sub_memory,
                ..
            } = self;
            let mut memory = AluVramView { video, sub_memory };
            alu.write_register(&mut memory, port, value)
        };
        if busy_micros > 0 {
            self.schedule_alu_busy_clear(busy_micros);
        }
    }

    /// Reads the sub address space and reports whether it was decoded.
    pub(crate) fn read_sub_space_byte(&mut self, address: u16) -> (u8, bool) {
        match address {
            SUB_IO_START..=SUB_IO_END => {
                if self.sub_memory.hidden_ram_mapped(address) {
                    (self.sub_memory.read(address), true)
                } else {
                    self.sub_io_read((address & 0x00FF) as u8)
                }
            }
            SUB_VRAM_START..=SUB_VRAM_END => {
                if self.alu_enabled() {
                    self.alu_access_vram(address);
                }
                let plane = ((address >> VRAM_PLANE_SHIFT) & VRAM_PLANE_MASK) as u8;
                if self.video.vram_read_allowed(plane) {
                    let index = self.video.translate_vram_address(address);
                    (self.sub_memory.vram_byte(index), true)
                } else {
                    (OPEN_BUS, true)
                }
            }
            _ => (self.sub_memory.read(address), true),
        }
    }

    /// Writes the sub address space and reports whether it was decoded.
    pub(crate) fn write_sub_space_byte(&mut self, address: u16, value: u8) -> bool {
        match address {
            SUB_IO_START..=SUB_IO_END => {
                if self.sub_memory.hidden_ram_mapped(address) {
                    self.sub_memory.write(address, value);
                    true
                } else {
                    self.sub_io_write((address & 0x00FF) as u8, value)
                }
            }
            SUB_VRAM_START..=SUB_VRAM_END => {
                if self.alu_enabled() {
                    self.alu_access_vram(address);
                    return true;
                }
                let plane = ((address >> VRAM_PLANE_SHIFT) & VRAM_PLANE_MASK) as u8;
                if self.video.vram_write_allowed(plane) {
                    let index = self.video.translate_vram_address(address);
                    self.sub_memory.set_vram_byte(index, value);
                }
                true
            }
            _ => {
                self.sub_memory.write(address, value);
                true
            }
        }
    }

    /// Whether the F-BASIC ROM bank is mapped at `0x8000-0xFBFF`.
    pub fn basic_rom_mapped(&self) -> bool {
        self.memory.basic_rom_mapped()
    }

    /// Whether the FM-77AV initiator ROM overlay is currently active.
    pub fn initiator_enabled(&self) -> bool {
        self.memory.initiator_enabled()
    }

    /// Processes all scheduler events due at the current cycle.
    pub fn process_events(&mut self) {
        self.poll_sub_beep_request();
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
                EventFm7::TimerIrq => {
                    self.interrupts.set_timer_pending(
                        true,
                        TraceContext::main_cpu(
                            self.current_cycle,
                            Some(u64::from(self.cpu_clock_hz())),
                        ),
                        &mut self.tracer,
                    );
                    self.schedule_timer();
                }
                EventFm7::SubDisplayNmi => {
                    // The hardware does not deliver the periodic display NMI while
                    // the sub CPU is halted by the main CPU; the pulse is simply
                    // dropped rather than latched (a >40 ms halt would otherwise
                    // double-fire it).
                    if !self.sub_nmi_masked && !self.sub_halted {
                        self.sub_nmi_pending = true;
                    }
                    self.schedule_sub_display_nmi();
                }
                EventFm7::SubBusyClearDelay => {
                    self.sub_busy = true;
                }
                EventFm7::SubBusyDelayDisarm => {
                    self.busy_clear_pending = false;
                }
                EventFm7::KeyboardLatch => {
                    if self.keyboard.latch_next() {
                        self.interrupts.set_keyboard_pending(
                            true,
                            TraceContext::main_cpu(
                                self.current_cycle,
                                Some(u64::from(self.cpu_clock_hz())),
                            ),
                            &mut self.tracer,
                        );
                    }
                    self.schedule_keyboard_latch();
                }
                EventFm7::VBlank => {
                    self.present_latched_frame();
                    self.trace_presentation();
                    self.frame_number = self.frame_number.wrapping_add(1);
                    self.frame_start_cycle = event.fire_cycle;
                    self.video.commit_frame_palette();
                    self.video.commit_frame_analog_palette();
                    self.renderer.clear_latched_frame();
                    self.scanline = 0;
                    self.schedule_vblank();
                    self.schedule_scanline();
                }
                EventFm7::Scanline => {
                    self.advance_cassette();
                    if self.scanline < VISIBLE_SCANLINES {
                        self.latch_scanline(self.scanline);
                        self.scanline += 1;
                        if self.scanline < VISIBLE_SCANLINES {
                            self.schedule_scanline();
                        }
                    }
                }
                EventFm7::BeepOneShotOff => self.end_beep_one_shot(),
                EventFm7::FdcSeekComplete => self.on_fdc_seek_complete(self.current_cycle),
                EventFm7::OpnTimerA => self.on_opn_timer(0),
                EventFm7::OpnTimerB => self.on_opn_timer(1),
                EventFm7::AluBusyClear => self.clear_alu_busy(),
                EventFm7::EncoderAck => self.encoder.acknowledge(),
                EventFm7::EncoderReceiveReady => self.encoder.deliver_response(),
                EventFm7::KeyboardRepeat => self.on_keyboard_repeat(),
                EventFm7::RtcSecond => {
                    self.encoder.advance_one_second();
                    self.schedule_rtc_second();
                }
                EventFm7::MouseTimeout => self.on_mouse_timeout(),
                EventFm7::FloppyArrival => self.on_floppy_arrival(),
            }
        }
    }

    /// Whether an IRQ is pending for the main CPU.
    pub fn has_irq(&self) -> bool {
        self.interrupts.irq_line()
    }

    /// Acknowledges the main CPU IRQ line.
    pub fn acknowledge_irq(&mut self) -> u8 {
        IRQ_ACKNOWLEDGE_BYTE
    }

    /// Whether the main CPU FIRQ line is active.
    pub fn firq_active(&self) -> bool {
        self.interrupts.firq_line()
    }

    /// Injects a keyboard event. `code` carries the FM-7 physical scancode in its
    /// low seven bits with bit 7 set on release. The keycode reaches the read
    /// latch on the next keyboard latch tick; the BREAK key updates the main FIRQ
    /// immediately because it bypasses the keycode path. The FM-77AV encoder
    /// selects the reporting mode: raw scan mode enqueues physical make/break
    /// scancodes, the translated modes enqueue keycodes from their table set and
    /// auto-repeat a held key.
    pub fn push_keyboard_scancode(&mut self, code: u8) {
        let pressed = code & 0x80 == 0;
        let scancode = code & 0x7F;
        if self.model.has_mmr() && self.encoder.scancode_mode() == ScancodeMode::Scan {
            self.keyboard.push_scan(scancode, pressed);
        } else {
            let enqueued = self
                .keyboard
                .push(scancode, pressed, self.keycode_table_set());
            self.update_auto_repeat(scancode, pressed, enqueued);
        }
        self.interrupts.set_break(
            self.keyboard.break_pressed(),
            TraceContext::main_cpu(self.current_cycle, Some(u64::from(self.cpu_clock_hz()))),
            &mut self.tracer,
        );
    }

    /// Whether the sub CPU keyboard FIRQ line is asserted. The sub CPU handles the
    /// keyboard by default, so the FIRQ is the inverse of the main keyboard IRQ
    /// mask: it is delivered while the main CPU has not claimed the keyboard IRQ
    /// through `0xFD02` bit 0.
    pub fn sub_has_firq(&self) -> bool {
        self.keyboard.interrupt_asserted() && !self.interrupts.keyboard_irq_enabled()
    }

    /// Forces the timer pending latch for tests and simple device plumbing.
    pub fn set_timer_pending(&mut self, pending: bool) {
        self.interrupts.set_timer_pending(
            pending,
            TraceContext::main_cpu(self.current_cycle, Some(u64::from(self.cpu_clock_hz()))),
            &mut self.tracer,
        );
    }

    /// Acknowledges the timer pending latch.
    pub fn ack_timer(&mut self) {
        self.interrupts.ack_timer(
            TraceContext::main_cpu(self.current_cycle, Some(u64::from(self.cpu_clock_hz()))),
            &mut self.tracer,
        );
    }

    /// The timer IRQ period in active main-clock cycles.
    pub fn timer_irq_period_cycles(&self) -> u64 {
        (TIMER_IRQ_NUMERATOR * u64::from(self.cpu_clock_hz()) / TIMER_IRQ_DENOMINATOR).max(1)
    }

    /// The last rendered framebuffer.
    pub fn display_framebuffer(&self) -> &[u8] {
        self.renderer.framebuffer()
    }

    /// The framebuffer dimensions.
    pub fn display_dimensions(&self) -> (u32, u32) {
        (self.display_width, self.display_height)
    }

    /// The committed display start offset of the currently shown page.
    pub fn display_offset(&self) -> u16 {
        self.video.display_offset(self.video.display_page())
    }

    /// The main-clock cycles in one 59.94 Hz frame at the current CPU speed.
    pub fn frame_period_cycles(&self) -> u64 {
        (u64::from(self.cpu_clock_hz()) * FRAME_RATE_DENOMINATOR / FRAME_RATE_NUMERATOR).max(1)
    }

    /// The main-clock cycles between successive scanline latches.
    pub fn scanline_period_cycles(&self) -> u64 {
        (self.frame_period_cycles() / TOTAL_SCANLINES).max(1)
    }

    /// The scanline index the beam is on within the current frame.
    fn current_frame_line(&self) -> u64 {
        let position = self.current_cycle.saturating_sub(self.frame_start_cycle);
        position / self.scanline_period_cycles()
    }

    /// Whether the beam is inside the vertical sync pulse.
    pub(crate) fn vsync_active(&self) -> bool {
        (VSYNC_PULSE_START_LINE..VSYNC_PULSE_END_LINE).contains(&self.current_frame_line())
    }

    /// Whether the beam is inside the displayed portion of a visible scanline.
    pub(crate) fn display_active(&self) -> bool {
        let position = self.current_cycle.saturating_sub(self.frame_start_cycle);
        let period = self.scanline_period_cycles();
        if position / period >= u64::from(VISIBLE_SCANLINES) {
            return false;
        }
        let position_in_line = position % period;
        position_in_line * HORIZONTAL_TOTAL_TENTH_MICROS < period * HORIZONTAL_ACTIVE_TENTH_MICROS
    }

    /// Schedules the next frame-start (vertical blank) event.
    fn schedule_vblank(&mut self) {
        let period = self.frame_period_cycles();
        self.scheduler
            .schedule(EventFm7::VBlank, self.current_cycle + period);
    }

    /// Schedules the next scanline-latch event.
    fn schedule_scanline(&mut self) {
        let period = self.scanline_period_cycles();
        self.scheduler
            .schedule(EventFm7::Scanline, self.current_cycle + period);
    }

    /// Latches one visible scanline from the live VRAM and display registers,
    /// using the frame-latched palette snapshot.
    fn latch_scanline(&mut self, line: u16) {
        let display_page = self.video.display_page();
        let inputs = RenderInputsFm7 {
            planes: self.sub_memory.vram(),
            digital_palette: self.video.frame_digital_palette(),
            analog_palette: self.video.frame_analog_palette(),
            display_mask: self.video.display_mask(),
            display_offsets: [
                self.video.display_offset(false),
                self.video.display_offset(true),
            ],
            crt_enabled: self.video.crt_enabled(),
            mode320: self.video.mode320(),
            display_page,
        };
        self.renderer.latch_scanline(&inputs, usize::from(line));
    }

    /// Composites the latched scanlines and records the presented dimensions.
    fn present_latched_frame(&mut self) {
        let (width, height) = self.renderer.present_latched_frame();
        self.display_width = width;
        self.display_height = height;
    }

    fn trace_presentation(&mut self) {
        if !T::ENABLED {
            return;
        }
        self.presented_frames = self.presented_frames.saturating_add(1);
        self.tracer.trace(
            TraceContext::presentation_main(
                self.current_cycle,
                Some(u64::from(self.cpu_clock_hz())),
            ),
            TraceEvent::Presentation(TracePresentation {
                display: trace_id::display::MAIN,
                frame: self.presented_frames,
                width: self.display_width,
                height: self.display_height,
            }),
        );
    }

    /// Generates the audio up to the current cycle, returning the number of
    /// samples written.
    ///
    /// The sources write into the open block of the mixer.
    pub fn generate_audio_samples(&mut self, volume: f32, output: &mut [f32]) -> usize {
        self.mixer
            .open_block(self.cycle_clock.time(self.current_cycle));
        self.beeper.write(&mut self.mixer);
        match &mut self.opn {
            Some(opn) => opn.write(&mut self.mixer, 1.0),
            None => self.psg.write(&mut self.mixer),
        }
        self.apply_opn_timers();
        self.mixer.read(volume, output)
    }

    /// Converts elapsed main-clock cycles into the sub CPU cycles it owes,
    /// carrying the fractional remainder so the rational clock ratio holds exactly.
    pub(crate) fn sub_cycles_for_main_units(&mut self, main_units: u64) -> u64 {
        let main_hz = u128::from(self.cpu_clock_hz().max(1));
        let total = u128::from(self.sub_clock_credit)
            + u128::from(main_units) * u128::from(self.sub_clock_hz);
        let sub_cycles = total / main_hz;
        self.sub_clock_credit = (total % main_hz) as u64;
        u64::try_from(sub_cycles).unwrap_or(u64::MAX)
    }

    /// Whether the main CPU has requested the sub CPU to halt.
    pub(crate) fn sub_halt_active(&self) -> bool {
        self.sub_halt_requested
    }

    /// Sets the sub halt-acknowledge state. Entering halt also raises the busy
    /// flag, mirroring the sub CPU asserting its bus-available lines.
    pub(crate) fn set_sub_halted(&mut self, halted: bool) {
        self.sub_halted = halted;
        if halted {
            self.sub_busy = true;
        }
    }

    /// Whether a handshake that benefits from tight interleaving is in progress.
    pub(crate) fn handshake_active(&self) -> bool {
        self.sub_halt_requested || self.cancel_request
    }

    /// Advances the sub CPU's private cycle timestamp while it is idle.
    pub(crate) fn advance_sub_cycle(&mut self, cycles: u64) {
        self.sub_cycle = self.sub_cycle.saturating_add(cycles);
    }

    /// Whether the sub CPU IRQ line (CANCEL) is asserted.
    pub(crate) fn sub_has_irq(&self) -> bool {
        self.cancel_request
    }

    /// Acknowledges the sub CPU IRQ vector cycle. The CANCEL line itself is
    /// cleared by the sub reading its acknowledge port, not by this cycle.
    pub(crate) fn acknowledge_sub_irq(&mut self) -> u8 {
        IRQ_ACKNOWLEDGE_BYTE
    }

    /// Whether the sub CPU NMI line (periodic display NMI) is asserted.
    pub(crate) fn sub_has_nmi(&self) -> bool {
        self.sub_nmi_pending
    }

    /// Clears the sub CPU NMI line after the core services it.
    pub(crate) fn acknowledge_sub_nmi(&mut self) {
        self.sub_nmi_pending = false;
    }

    /// Clears the pending CANCEL request after the sub acknowledges it.
    pub(crate) fn acknowledge_cancel(&mut self) {
        self.cancel_request = false;
    }

    /// Raises the CANCEL request, asserting the sub CPU IRQ line.
    pub(crate) fn raise_cancel_request(&mut self) {
        self.cancel_request = true;
    }

    /// Records that the sub CPU has requested a beeper one-shot. The pending flag
    /// is drained at the next event boundary, which fires the shared one-shot.
    pub(crate) fn request_sub_beep(&mut self) {
        self.sub_beep_requested = true;
    }

    /// Raises the main ATTENTION FIRQ on behalf of the sub CPU.
    pub(crate) fn raise_sub_attention(&mut self) {
        self.interrupts.raise_sub_attention(
            TraceContext::main_cpu(self.current_cycle, Some(u64::from(self.cpu_clock_hz()))),
            &mut self.tracer,
        );
    }

    /// Writes the FM-77AV sub misc register (`0xD430`). Bit 7 masks the periodic
    /// sub display NMI (active low: set = masked); masking also clears any NMI
    /// already latched. Bit 6 selects the displayed VRAM page, bit 5 the CPU/sub
    /// draw page, bit 2 enables fine display scroll, and bits 1-0 select the CG
    /// ROM window bank.
    pub(crate) fn write_sub_misc_register(&mut self, value: u8) {
        self.sub_nmi_masked = value & SUB_MISC_NMI_MASK_BIT != 0;
        if self.sub_nmi_masked {
            self.sub_nmi_pending = false;
        }
        self.video
            .set_display_page(value & SUB_MISC_DISPLAY_PAGE_BIT != 0);
        self.video
            .set_active_page(value & SUB_MISC_DRAW_PAGE_BIT != 0);
        self.video
            .set_fine_offset_enabled(value & SUB_MISC_FINE_OFFSET_BIT != 0);
        self.sub_memory
            .set_cg_window_bank(value & SUB_MISC_CG_BANK_MASK);
    }

    /// Reads the FM-77AV sub misc register (`0xD430`): the horizontal-blank,
    /// vertical-sync and ALU-idle status the sub monitor polls for display
    /// timing. The ALU-idle bit is set while no hardware line draw is in flight,
    /// and the display is reported outside horizontal blank.
    pub(crate) fn read_sub_misc_register(&self) -> u8 {
        let mut value = SUB_MISC_READ_BASE;
        if self.display_active() {
            value &= !SUB_MISC_BLANK_BIT;
        }
        if self.alu.is_busy() {
            value &= !SUB_MISC_ALU_IDLE_BIT;
        }
        if !self.vsync_active() {
            value &= !SUB_MISC_VSYNC_BIT;
        }
        value
    }

    /// Selects the FM-77AV sub-monitor bank (`0xFD13`) and requests the pulse
    /// reset that re-vectors the sub CPU into the newly banked monitor.
    pub(crate) fn set_sub_monitor_bank(&mut self, bank: u8) {
        self.sub_memory.set_sub_monitor_bank(bank);
        self.sub_reset_pending = true;
    }

    /// Returns and clears a pending sub-monitor bank-switch reset request.
    pub(crate) fn take_sub_reset(&mut self) -> bool {
        core::mem::take(&mut self.sub_reset_pending)
    }

    /// The active FM-77AV sub-monitor bank.
    pub fn sub_monitor_bank(&self) -> u8 {
        self.sub_memory.sub_monitor_bank()
    }

    /// Sets or clears the VRAM access flag and recomputes the sub clock rate.
    pub(crate) fn set_vram_access_flag(&mut self, active: bool) {
        self.vram_access_flag = active;
        self.update_sub_clock();
    }

    /// Enables or disables sub-CPU cycle steal (`0xD405`, FM-77AV). With cycle
    /// steal on, the sub CPU no longer runs at a third of its clock while it
    /// touches VRAM.
    pub(crate) fn set_cycle_steal(&mut self, enabled: bool) {
        self.cycle_steal_enabled = enabled;
        self.update_sub_clock();
    }

    /// Clears the busy flag on a sub read of the busy port, ends a pending delayed
    /// set and arms the pending clear-window used to detect a read-modify-write
    /// CLR sequence.
    pub(crate) fn clear_sub_busy_on_read(&mut self) {
        self.sub_busy = false;
        self.scheduler.cancel(EventFm7::SubBusyClearDelay);
        self.busy_clear_pending = true;
        let delay = self.busy_clear_disarm_cycles();
        self.scheduler
            .schedule(EventFm7::SubBusyDelayDisarm, self.current_cycle + delay);
    }

    /// Sets the busy flag on a sub write of the busy port. When the write closes a
    /// CLR read-modify-write, the busy flag stays cleared and is re-set only after
    /// a short delay.
    pub(crate) fn set_sub_busy_on_write(&mut self) {
        if self.busy_clear_pending {
            self.busy_clear_pending = false;
            self.sub_busy = false;
            self.scheduler.cancel(EventFm7::SubBusyDelayDisarm);
            let delay = self.busy_delayed_set_cycles();
            self.scheduler
                .schedule(EventFm7::SubBusyClearDelay, self.current_cycle + delay);
        } else {
            self.sub_busy = true;
        }
    }

    /// Whether the sub CPU is currently halt-acknowledged.
    pub fn is_sub_halted(&self) -> bool {
        self.sub_halted
    }

    /// The current sub busy flag state, mirrored to main `0xFD04`/`0xFD05` bit 7.
    pub fn sub_busy(&self) -> bool {
        self.sub_busy
    }

    /// The sub CPU's private cycle count.
    pub fn sub_cycle(&self) -> u64 {
        self.sub_cycle
    }

    /// Whether the sub CPU has requested a beeper one-shot since the last check.
    pub fn sub_beep_requested(&self) -> bool {
        self.sub_beep_requested
    }

    /// Reads a byte from the sub address space without side effects, for tests.
    pub fn sub_peek_byte(&self, address: u16) -> u8 {
        self.sub_memory.read(address)
    }

    /// Writes a byte anywhere in the sub address space, ROM included, for tests.
    pub fn sub_poke_byte(&mut self, address: u16, value: u8) {
        self.sub_memory.force_write(address, value);
    }

    /// Writes the FM-77AV MMR control register (`0xFD93`), re-anchoring the sub
    /// clock accumulator when the enable bits change the effective main clock.
    pub(crate) fn write_mmr_control(&mut self, value: u8) {
        let before = self.cpu_clock_hz();
        self.memory.write_mmr_control(value);
        if self.cpu_clock_hz() != before {
            self.note_main_clock_change();
        }
    }

    /// Records a main-clock change: the sub credit remainder is expressed in the
    /// old main-clock units, so it is dropped and the machine is asked to
    /// re-anchor its sub cycle target on the next slice. The floppy controller
    /// takes the new clock.
    fn note_main_clock_change(&mut self) {
        self.sub_clock_credit = 0;
        self.clock_reanchor_pending = true;
        self.follow_main_clock_in_fdc();
    }

    /// Returns and clears the pending main-clock re-anchor request.
    pub(crate) fn take_clock_reanchor(&mut self) -> bool {
        core::mem::take(&mut self.clock_reanchor_pending)
    }

    /// Recomputes the effective sub clock, dividing it while the sub contends for
    /// VRAM without cycle steal, and re-anchors the accumulator on any change.
    fn update_sub_clock(&mut self) {
        let base = if self.clock_fast {
            self.model.sub_clock_hz()
        } else {
            self.model.sub_clock_slow_hz()
        };
        let effective = if !self.cycle_steal_enabled && self.vram_access_flag {
            (base / VRAM_CONTENTION_DIVISOR).max(1)
        } else {
            base
        };
        if effective != self.sub_clock_hz {
            self.sub_clock_hz = effective;
            self.sub_clock_credit = 0;
        }
    }

    /// The CLR clear-window auto-disarm delay in main-clock cycles.
    fn busy_clear_disarm_cycles(&self) -> u64 {
        let micros = if self.clock_fast {
            BUSY_CLEAR_DISARM_MICROS_FAST
        } else {
            BUSY_CLEAR_DISARM_MICROS_SLOW
        };
        self.micros_to_main_cycles(micros)
    }

    /// The delayed busy re-set delay in main-clock cycles.
    fn busy_delayed_set_cycles(&self) -> u64 {
        let micros = if self.clock_fast {
            BUSY_DELAYED_SET_MICROS_FAST
        } else {
            BUSY_DELAYED_SET_MICROS_SLOW
        };
        self.micros_to_main_cycles(micros)
    }

    /// Converts a microsecond delay into main-clock cycles, never below one cycle.
    fn micros_to_main_cycles(&self, micros: u64) -> u64 {
        (micros * u64::from(self.cpu_clock_hz()) / 1_000_000).max(1)
    }

    /// Arms the ALU busy-clear event `micros` microseconds out, replacing any
    /// previously pending clear.
    fn schedule_alu_busy_clear(&mut self, micros: u64) {
        let delay = self.micros_to_main_cycles(micros);
        self.scheduler.cancel(EventFm7::AluBusyClear);
        self.scheduler
            .schedule(EventFm7::AluBusyClear, self.current_cycle + delay);
    }

    /// Clears the ALU busy flag once a hardware line draw completes.
    fn clear_alu_busy(&mut self) {
        self.alu.clear_busy();
    }

    /// Schedules the next periodic sub display NMI event.
    fn schedule_sub_display_nmi(&mut self) {
        let period = self.micros_to_main_cycles(SUB_DISPLAY_NMI_PERIOD_MICROS);
        self.scheduler
            .schedule(EventFm7::SubDisplayNmi, self.current_cycle + period);
    }

    /// Schedules the next keyboard latch tick that drains the keycode FIFO.
    fn schedule_keyboard_latch(&mut self) {
        let period = self.micros_to_main_cycles(KEYBOARD_LATCH_PERIOD_MICROS);
        self.scheduler
            .schedule(EventFm7::KeyboardLatch, self.current_cycle + period);
    }

    /// Schedules the FM-77AV encoder ACK to be re-raised after its handshake
    /// delay, replacing any previously pending re-raise.
    fn schedule_encoder_ack(&mut self) {
        let delay = self.micros_to_main_cycles(ENCODER_ACK_DELAY_MICROS);
        self.scheduler
            .schedule(EventFm7::EncoderAck, self.current_cycle + delay);
    }

    /// Schedules the arrival of the next FM-77AV encoder response byte.
    fn schedule_encoder_receive_ready(&mut self) {
        let delay = self.micros_to_main_cycles(ENCODER_RECEIVE_READY_DELAY_MICROS);
        self.scheduler
            .schedule(EventFm7::EncoderReceiveReady, self.current_cycle + delay);
    }

    /// Schedules the next FM-77AV RTC one-second tick.
    fn schedule_rtc_second(&mut self) {
        let period = self.micros_to_main_cycles(RTC_SECOND_PERIOD_MICROS);
        self.scheduler
            .schedule(EventFm7::RtcSecond, self.current_cycle + period);
    }

    /// Arms the key auto-repeat timer `delay_ms` milliseconds out, replacing
    /// any previously pending repeat.
    fn schedule_keyboard_repeat(&mut self, delay_ms: u64) {
        let delay = self.micros_to_main_cycles(delay_ms * MICROS_PER_MILLI);
        self.scheduler
            .schedule(EventFm7::KeyboardRepeat, self.current_cycle + delay);
    }

    /// Reads the FM-77AV keyboard-encoder data register (`0xD431`), draining one
    /// response byte and scheduling the arrival of the next one.
    pub(crate) fn encoder_read_data(&mut self) -> u8 {
        let value = self.encoder.read_data();
        if self.encoder.has_pending_response() {
            self.schedule_encoder_receive_ready();
        }
        value
    }

    /// Reads the FM-77AV keyboard-encoder status register (`0xD432`).
    pub(crate) fn encoder_read_status(&self) -> u8 {
        self.encoder.read_status()
    }

    /// Writes the FM-77AV keyboard-encoder data register (`0xD431`), feeding the
    /// byte to the encoder and scheduling its follow-up handshake and any RTC
    /// re-anchor the command requires.
    pub(crate) fn encoder_write_data(&mut self, value: u8) {
        let action = self.encoder.write_data(value);
        if action.schedule_ack {
            self.scheduler.cancel(EventFm7::EncoderReceiveReady);
            self.schedule_encoder_ack();
        }
        if action.reanchor_rtc {
            self.schedule_rtc_second();
        }
    }

    /// Sets the FM-77AV INSERT LED, driven by the sub `0xD40D` register.
    pub(crate) fn set_insert_led(&mut self, on: bool) {
        self.encoder.set_insert_led(on);
    }

    /// The FM-77AV keyboard LED status: bit 0 INSERT, bit 1 KANA, bit 2 CAPS.
    pub fn keyboard_led_status(&self) -> u8 {
        self.encoder.led_status()
    }

    /// The translated keycode table set the current encoder mode selects. The
    /// base FM-7 has no encoder and always uses the standard set.
    fn keycode_table_set(&self) -> KeycodeTableSet {
        if self.model.has_mmr() && self.encoder.scancode_mode() == ScancodeMode::Fm16Beta {
            KeycodeTableSet::Fm16Beta
        } else {
            KeycodeTableSet::Standard
        }
    }

    /// Generates one auto-repeat keystroke and re-arms the repeat timer.
    fn on_keyboard_repeat(&mut self) {
        if let Some(scancode) = self.encoder.repeat_scancode() {
            self.keyboard
                .enqueue_keycode(scancode, self.keycode_table_set());
            let interval = self.encoder.repeat_interval_ms();
            self.schedule_keyboard_repeat(interval);
        }
    }

    /// Updates the auto-repeat for a key event of a translated mode. `enqueued`
    /// tells whether the event enqueued a keycode.
    fn update_auto_repeat(&mut self, scancode: u8, pressed: bool, enqueued: bool) {
        if enqueued {
            if self.encoder.start_repeat(scancode) {
                self.schedule_keyboard_repeat(self.encoder.repeat_delay_ms());
            }
        } else if pressed && let Some(enabled) = self.keyboard.repeat_setting(scancode) {
            self.encoder.set_repeat_enabled(enabled);
        } else if Fm7Keyboard::is_mode_key(scancode)
            || (!pressed && self.encoder.repeat_scancode() == Some(scancode))
        {
            self.encoder.stop_repeat();
        }
    }

    /// Sets and immediately seeds the FM-77AV encoder RTC from the host time provider.
    pub(crate) fn set_host_date_time_source(&mut self, source: SharedHostDateTimeSource) {
        let time = source.now();
        self.encoder.seed_from_host(
            time.year,
            time.month,
            time.day,
            time.day_of_week,
            time.hour,
            time.minute,
            time.second,
        );
    }

    /// Turns the crossfade at the key-on of a sounding FM note on or off.
    pub(crate) fn set_fm_crossfade(&mut self, enabled: bool) {
        if let Some(opn) = self.opn.as_mut() {
            opn.set_fm_crossfade(enabled);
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
            Fm7Model::Fm7 => "fm7",
            Fm7Model::Fm77Av => "fm77av",
        }
    }

    /// Generates and discards the audio up to the current cycle.
    pub(crate) fn drain_automation_audio(&mut self) {
        let mut scratch = [0.0f32; 480];
        while self.generate_audio_samples(1.0, &mut scratch) == scratch.len() {}
    }

    /// Schedules the next periodic timer IRQ event.
    fn schedule_timer(&mut self) {
        self.scheduler.schedule(
            EventFm7::TimerIrq,
            self.current_cycle + self.timer_irq_period_cycles(),
        );
    }

    /// Applies the averaged main-bus wait-state model for I/O-like accesses.
    ///
    /// In fast mode one wait cycle is inserted every second MMIO access. While
    /// the MMR or the relocatable window translates addresses the period
    /// alternates between three and two accesses, averaging one wait per 2.5
    /// accesses. Slow mode inserts no I/O waits.
    fn charge_main_access_wait(&mut self, address: u16) {
        if !self.clock_fast || !charges_io_wait(address) {
            return;
        }
        let period = if self.memory.mmr_translation_active() && self.io_wait_long_phase {
            IO_WAIT_PERIOD_MMR_LONG_ACCESSES
        } else {
            IO_WAIT_PERIOD_ACCESSES
        };
        self.io_wait_counter += 1;
        if self.io_wait_counter >= period {
            self.wait_cycles += 1;
            self.io_wait_counter = 0;
            self.io_wait_long_phase = !self.io_wait_long_phase;
        }
    }
}

/// Ephemeral `common::Bus` adapter for the main 6809.
pub struct MainBusView<'a, T: TraceSink = NoTrace> {
    /// Shared FM-7 bus.
    pub bus: &'a mut Fm7Bus<T>,
}

impl<T: TraceSink> common::Bus for MainBusView<'_, T> {
    fn read_byte(&mut self, address: u32) -> u8 {
        let address = address as u16;
        let (value, handled) = self.bus.read_byte(address);
        if T::ENABLED {
            self.bus.tracer.trace(
                TraceContext::main_cpu(
                    self.bus.current_cycle,
                    Some(u64::from(self.bus.cpu_clock_hz())),
                ),
                TraceEvent::access(
                    TraceAddressSpace::MAIN_MEMORY,
                    TraceAccessKind::Read,
                    u64::from(address),
                    TraceAccessWidth::Byte,
                    Some(u64::from(value)),
                    handled,
                ),
            );
        }
        value
    }

    fn write_byte(&mut self, address: u32, value: u8) {
        let address = address as u16;
        let handled = self.bus.write_byte(address, value);
        if T::ENABLED {
            self.bus.tracer.trace(
                TraceContext::main_cpu(
                    self.bus.current_cycle,
                    Some(u64::from(self.bus.cpu_clock_hz())),
                ),
                TraceEvent::access(
                    TraceAddressSpace::MAIN_MEMORY,
                    TraceAccessKind::Write,
                    u64::from(address),
                    TraceAccessWidth::Byte,
                    Some(u64::from(value)),
                    handled,
                ),
            );
        }
    }

    fn fetch_opcode_byte(&mut self, address: u32) -> u8 {
        let address = address as u16;
        let (value, handled) = self.bus.read_byte(address);
        if T::ENABLED {
            self.bus.tracer.trace(
                TraceContext::main_cpu(
                    self.bus.current_cycle,
                    Some(u64::from(self.bus.cpu_clock_hz())),
                ),
                TraceEvent::access(
                    TraceAddressSpace::MAIN_MEMORY,
                    TraceAccessKind::Fetch,
                    u64::from(address),
                    TraceAccessWidth::Byte,
                    Some(u64::from(value)),
                    handled,
                ),
            );
        }
        value
    }

    fn io_read_byte(&mut self, port: u16) -> u8 {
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
                    Some(u64::from(OPEN_BUS)),
                    false,
                ),
            );
        }
        0xFF
    }

    fn io_write_byte(&mut self, port: u16, value: u8) {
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
                    false,
                ),
            );
        }
    }

    fn drain_wait_cycles(&mut self) -> i64 {
        core::mem::take(&mut self.bus.wait_cycles)
    }

    fn has_irq(&self) -> bool {
        self.bus.has_irq()
    }

    fn acknowledge_irq(&mut self) -> u8 {
        let value = self.bus.acknowledge_irq();
        if T::ENABLED {
            self.bus.tracer.trace(
                TraceContext::main_cpu(
                    self.bus.current_cycle,
                    Some(u64::from(self.bus.cpu_clock_hz())),
                ),
                TraceEvent::maskable_interrupt(
                    trace_id::controller::FM7_MAIN_IRQ,
                    0,
                    TraceInterruptAction::Acknowledge,
                    None,
                ),
            );
        }
        value
    }

    fn has_nmi(&self) -> bool {
        false
    }

    fn acknowledge_nmi(&mut self) {}

    fn acknowledge_firq(&mut self) {
        if T::ENABLED {
            self.bus.tracer.trace(
                TraceContext::main_cpu(
                    self.bus.current_cycle,
                    Some(u64::from(self.bus.cpu_clock_hz())),
                ),
                TraceEvent::maskable_interrupt(
                    trace_id::controller::FM7_MAIN_FIRQ,
                    0,
                    TraceInterruptAction::Acknowledge,
                    None,
                ),
            );
        }
    }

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

/// Ephemeral `common::Bus` adapter for the display sub 6809.
///
/// The sub CPU runs in its own clock domain (`sub_cycle`) so it never perturbs the
/// scheduler timebase driven by the main CPU.
pub struct SubBusView<'a, T: TraceSink = NoTrace> {
    /// Shared FM-7 bus.
    pub bus: &'a mut Fm7Bus<T>,
}

impl<T: TraceSink> common::Bus for SubBusView<'_, T> {
    fn read_byte(&mut self, address: u32) -> u8 {
        let address = address as u16;
        let (value, handled) = self.bus.read_sub_space_byte(address);
        if T::ENABLED {
            self.bus.tracer.trace(
                TraceContext::sub_cpu(
                    self.bus.current_cycle,
                    self.bus.sub_cycle,
                    Some(u64::from(self.bus.sub_clock_hz)),
                ),
                TraceEvent::access(
                    TraceAddressSpace::SUB_MEMORY,
                    TraceAccessKind::Read,
                    u64::from(address),
                    TraceAccessWidth::Byte,
                    Some(u64::from(value)),
                    handled,
                ),
            );
        }
        value
    }

    fn write_byte(&mut self, address: u32, value: u8) {
        let address = address as u16;
        let handled = self.bus.write_sub_space_byte(address, value);
        if T::ENABLED {
            self.bus.tracer.trace(
                TraceContext::sub_cpu(
                    self.bus.current_cycle,
                    self.bus.sub_cycle,
                    Some(u64::from(self.bus.sub_clock_hz)),
                ),
                TraceEvent::access(
                    TraceAddressSpace::SUB_MEMORY,
                    TraceAccessKind::Write,
                    u64::from(address),
                    TraceAccessWidth::Byte,
                    Some(u64::from(value)),
                    handled,
                ),
            );
        }
    }

    fn fetch_opcode_byte(&mut self, address: u32) -> u8 {
        let address = address as u16;
        let (value, handled) = self.bus.read_sub_space_byte(address);
        if T::ENABLED {
            self.bus.tracer.trace(
                TraceContext::sub_cpu(
                    self.bus.current_cycle,
                    self.bus.sub_cycle,
                    Some(u64::from(self.bus.sub_clock_hz)),
                ),
                TraceEvent::access(
                    TraceAddressSpace::SUB_MEMORY,
                    TraceAccessKind::Fetch,
                    u64::from(address),
                    TraceAccessWidth::Byte,
                    Some(u64::from(value)),
                    handled,
                ),
            );
        }
        value
    }

    fn io_read_byte(&mut self, port: u16) -> u8 {
        if T::ENABLED {
            self.bus.tracer.trace(
                TraceContext::sub_cpu(
                    self.bus.current_cycle,
                    self.bus.sub_cycle,
                    Some(u64::from(self.bus.sub_clock_hz)),
                ),
                TraceEvent::access(
                    TraceAddressSpace::SUB_IO,
                    TraceAccessKind::Read,
                    u64::from(port),
                    TraceAccessWidth::Byte,
                    Some(u64::from(OPEN_BUS)),
                    false,
                ),
            );
        }
        OPEN_BUS
    }

    fn io_write_byte(&mut self, port: u16, value: u8) {
        if T::ENABLED {
            self.bus.tracer.trace(
                TraceContext::sub_cpu(
                    self.bus.current_cycle,
                    self.bus.sub_cycle,
                    Some(u64::from(self.bus.sub_clock_hz)),
                ),
                TraceEvent::access(
                    TraceAddressSpace::SUB_IO,
                    TraceAccessKind::Write,
                    u64::from(port),
                    TraceAccessWidth::Byte,
                    Some(u64::from(value)),
                    false,
                ),
            );
        }
    }

    fn has_irq(&self) -> bool {
        self.bus.sub_has_irq()
    }

    fn acknowledge_irq(&mut self) -> u8 {
        let value = self.bus.acknowledge_sub_irq();
        if T::ENABLED {
            self.bus.tracer.trace(
                TraceContext::sub_cpu(
                    self.bus.current_cycle,
                    self.bus.sub_cycle,
                    Some(u64::from(self.bus.sub_clock_hz)),
                ),
                TraceEvent::maskable_interrupt(
                    trace_id::controller::FM7_SUB_IRQ,
                    0,
                    TraceInterruptAction::Acknowledge,
                    None,
                ),
            );
        }
        value
    }

    fn has_nmi(&self) -> bool {
        self.bus.sub_has_nmi()
    }

    fn acknowledge_nmi(&mut self) {
        self.bus.acknowledge_sub_nmi();
        if T::ENABLED {
            self.bus.tracer.trace(
                TraceContext::sub_cpu(
                    self.bus.current_cycle,
                    self.bus.sub_cycle,
                    Some(u64::from(self.bus.sub_clock_hz)),
                ),
                TraceEvent::interrupt(
                    trace_id::controller::FM7_SUB_NMI,
                    common::TraceInterruptKind::NonMaskable,
                    None,
                    TraceInterruptAction::Acknowledge,
                    None,
                ),
            );
        }
    }

    fn acknowledge_firq(&mut self) {
        if T::ENABLED {
            self.bus.tracer.trace(
                TraceContext::sub_cpu(
                    self.bus.current_cycle,
                    self.bus.sub_cycle,
                    Some(u64::from(self.bus.sub_clock_hz)),
                ),
                TraceEvent::maskable_interrupt(
                    trace_id::controller::FM7_SUB_FIRQ,
                    0,
                    TraceInterruptAction::Acknowledge,
                    None,
                ),
            );
        }
    }

    #[allow(clippy::misnamed_getters)]
    fn current_cycle(&self) -> u64 {
        self.bus.sub_cycle
    }

    fn set_current_cycle(&mut self, cycle: u64) {
        self.bus.sub_cycle = cycle;
    }

    fn cpu_should_yield(&self) -> bool {
        T::ENABLED && self.bus.tracer.yield_requested()
    }
}

/// Whether an access receives the averaged I/O wait-state charge.
fn charges_io_wait(address: u16) -> bool {
    matches!(address, MAIN_IO_START..=MAIN_IO_END | VECTOR_WAIT_START..=VECTOR_WAIT_END)
}

#[cfg(test)]
mod tests {
    use common::{Bus, TraceAccess};
    use device::opn_fm::{OpnChip, Ym2203};
    use step_synthesis::Delay;
    use test_support::{
        fm::{OPN_HOLD, OPN_MUTE, OPN_TONE, OPN_UNMUTE},
        sound::{
            SquareWave, assert_common_delay, gate_error, rise_frame, square_wave_delay, step_delay,
            stream_edge,
        },
    };

    use super::*;

    #[derive(Default)]
    struct AccessTrace {
        accesses: Vec<TraceAccess>,
    }

    impl TraceSink for AccessTrace {
        fn trace(&mut self, _context: TraceContext, event: TraceEvent<'_>) {
            if let TraceEvent::Access(access) = event {
                self.accesses.push(access);
            }
        }
    }

    /// Confirms unused main and sub CPU ports retain their open-bus values.
    #[test]
    fn unused_cpu_ports_trace_open_bus_values() {
        let mut bus = Fm7Bus::new_with_trace_sink(
            Fm7Model::Fm7,
            BootMode::Basic,
            JoystickPortDevice::Joystick,
            48_000,
            AccessTrace::default(),
        );

        let main_value = Bus::io_read_byte(&mut MainBusView { bus: &mut bus }, 0x1234);
        let sub_value = Bus::io_read_byte(&mut SubBusView { bus: &mut bus }, 0x5678);

        assert_eq!(main_value, OPEN_BUS);
        assert_eq!(sub_value, OPEN_BUS);
        assert_eq!(bus.tracer().accesses.len(), 2);
        assert_eq!(bus.tracer().accesses[0].space, TraceAddressSpace::MAIN_IO);
        assert_eq!(bus.tracer().accesses[1].space, TraceAddressSpace::SUB_IO);
        assert!(bus.tracer().accesses.iter().all(|access| {
            access.kind == TraceAccessKind::Read
                && access.width == TraceAccessWidth::Byte
                && access.value == Some(u64::from(OPEN_BUS))
                && !access.handled
        }));
    }

    /// Plays 10000 uneven audio steps and checks that no output frame is lost.
    fn assert_frames_follow_the_elapsed_time(create_bus: impl Fn() -> Fm7Bus) {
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
            Fm7Bus::new(
                Fm7Model::Fm7,
                BootMode::Basic,
                JoystickPortDevice::Joystick,
                48_000,
            )
        });
        assert_frames_follow_the_elapsed_time(|| {
            Fm7Bus::new(
                Fm7Model::Fm77Av,
                BootMode::Basic,
                JoystickPortDevice::Joystick,
                48_000,
            )
        });
    }

    /// Starts the tone of the beeper.
    fn start_tone(bus: &mut Fm7Bus) {
        bus.write_beeper_control(0x80);
    }

    /// Closes the gate of the beeper.
    fn stop_tone(bus: &mut Fm7Bus) {
        bus.write_beeper_control(0x00);
    }

    #[test]
    fn beeper_changes_take_effect_at_their_cycle() {
        const START_CYCLE: u64 = 12_345;
        const STOP_CYCLE: u64 = 123_457;
        const END_CYCLE: u64 = 150_001;
        let mut bus = Fm7Bus::new(
            Fm7Model::Fm7,
            BootMode::Basic,
            JoystickPortDevice::Joystick,
            48_000,
        );
        let mut beeper = Beeper::new(bus.beeper.kind(), bus.cycle_clock, BEEPER_TICK_CLOCK_HZ);
        bus.set_current_cycle(START_CYCLE);
        start_tone(&mut bus);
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
    fn restored_bus_continues_the_sound_bit_identically() {
        let play = |bus: &mut Fm7Bus| {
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
        let mut bus = Fm7Bus::new(
            Fm7Model::Fm7,
            BootMode::Basic,
            JoystickPortDevice::Joystick,
            48_000,
        );
        start_tone(&mut bus);
        bus.set_current_cycle(50_000);
        bus.generate_audio_samples(1.0, &mut [0.0; 20]);
        bus.set_current_cycle(100_000);
        stop_tone(&mut bus);
        start_tone(&mut bus);
        let state = bus.capture_runtime_state().expect("the state is captured");
        let mut restored = Fm7Bus::new(
            Fm7Model::Fm7,
            BootMode::Basic,
            JoystickPortDevice::Joystick,
            48_000,
        );
        restored
            .restore_runtime_state(state)
            .expect("the state is restored");

        let expected = play(&mut bus);
        assert!(expected.iter().any(|sample| *sample != 0.0));
        assert_eq!(play(&mut restored), expected);
    }

    /// Confirms a restore accepts the select of an unfitted drive and rejects a value above the
    /// register mask.
    #[test]
    fn restore_accepts_every_value_of_the_drive_select_register() {
        const DRIVE_MOTOR_REGISTER: u16 = 0xFD1D;
        let new_bus = || {
            Fm7Bus::new(
                Fm7Model::Fm77Av,
                BootMode::Basic,
                JoystickPortDevice::Joystick,
                48_000,
            )
        };
        let mut bus = new_bus();
        bus.write_byte(DRIVE_MOTOR_REGISTER, 0x03);

        let state = bus.capture_runtime_state().expect("the state is captured");
        let mut restored = new_bus();
        restored
            .restore_runtime_state(state)
            .expect("the state is restored");
        assert_eq!(restored.fdc_drive_select, 3);
        assert_eq!(restored.fdc.drive_number(), 3);
        assert_eq!(
            restored.read_byte(DRIVE_MOTOR_REGISTER),
            bus.read_byte(DRIVE_MOTOR_REGISTER)
        );

        let mut state = bus.capture_runtime_state().expect("the state is captured");
        state.fdc_drive_select = fdc::DRIVE_SELECT_MASK + 1;
        assert!(new_bus().restore_runtime_state(state).is_err());
    }

    /// Confirms the OPN frames of many short steps cover the whole elapsed time.
    #[test]
    fn opn_audio_frames_follow_the_elapsed_time() {
        const SAMPLE_RATE: u64 = 48_000;
        const STEPS: u64 = 12_000;
        let mut bus = Fm7Bus::new(
            Fm7Model::Fm77Av,
            BootMode::Basic,
            JoystickPortDevice::Joystick,
            SAMPLE_RATE as u32,
        );
        let cpu_clock_hz = u64::from(bus.clocks.main_clock_hz);
        let step_cycles = cpu_clock_hz / 200 - 1;
        let mut output = [0.0f32; 1_024];
        let frames: u64 = (1..=STEPS)
            .map(|step| {
                bus.set_current_cycle(step * step_cycles);
                bus.generate_audio_samples(1.0, &mut output) as u64 / 2
            })
            .sum();
        assert_eq!(frames, STEPS * step_cycles * SAMPLE_RATE / cpu_clock_hz);
    }

    fn write_psg(bus: &mut Fm7Bus, register: u8, value: u8) {
        for (command, data) in [(3, register), (2, value)] {
            bus.write_psg_command(0);
            bus.write_psg_data(data);
            bus.write_psg_command(command);
        }
    }

    #[test]
    fn psg_register_write_steps_at_its_exact_cycle() {
        const CHANNEL_LEVEL: f64 = 1.0 / 3.0;
        for cycle in [1_001u64, 7_777, 12_345] {
            let mut bus = Fm7Bus::new(
                Fm7Model::Fm7,
                BootMode::Basic,
                JoystickPortDevice::Joystick,
                48_000,
            );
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

    /// Input clock of the YM2203 in Hz.
    const OPN_INPUT_CLOCK_HZ: u64 = 1_228_800;

    /// Input clocks of one FM sample with the prescaler of the power-on state.
    const OPN_SAMPLE_CLOCKS: u64 = 36;

    /// Change of the sound at a cycle.
    #[derive(Clone, Copy)]
    enum SoundChange {
        /// Writes of PSG or OPN registers.
        Registers(&'static [(u8, u8)]),
        /// Opens the gate of the beeper.
        Beeper,
    }

    /// Level of the high part of the beeper tone. The low part has the negative level.
    const BEEPER_LEVEL: f64 = 0.5;

    /// Applies the changes at their cycles and returns the left side of the sound up to `end`. The
    /// host reads the sound every 5 ms.
    fn play_changes(bus: &mut Fm7Bus, changes: &[(u64, SoundChange)], end: u64) -> Vec<f32> {
        let block_cycles = u64::from(bus.clocks.main_clock_hz) / 200;
        let mut left = Vec::new();
        let mut read = |bus: &mut Fm7Bus, cycle: u64| {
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
                SoundChange::Beeper => start_tone(bus),
            }
        }
        read(bus, end);
        left
    }

    #[test]
    fn all_sources_have_the_common_delay() {
        let delay = Delay::default().frames();
        let main_clock_hz = Fm7Model::Fm7.main_clock_hz();
        assert_eq!(Fm7Model::Fm77Av.main_clock_hz(), main_clock_hz);
        let frame = |cycle: u64| cycle as f64 * 48_000.0 / f64::from(main_clock_hz);
        let millisecond = u64::from(main_clock_hz) / 1_000;

        let period = u64::from(BEEPER_TICK_CLOCK_HZ / BEEPER_FREQUENCY_HZ);
        let wave = SquareWave {
            tick_hertz: f64::from(BEEPER_TICK_CLOCK_HZ),
            period_ticks: period,
            high_ticks: period.div_ceil(2),
            level: BEEPER_LEVEL,
        };
        // The beeper oscillates from cycle 0 on. Its gate opens in a high part or, for the
        // comparison, in the low part before.
        let rise = 40 * millisecond / period * period;
        let beeper_gates = [rise + period / 4 + 7, rise - period / 4 + 3];
        let psg_start = 20 * millisecond + 7;
        let play = |beeper_gate: u64| {
            let changes = [
                (0, SoundChange::Registers(&[(0x07, 0x3F)])),
                (psg_start, SoundChange::Registers(&[(0x08, 0x0F)])),
                (30 * millisecond, SoundChange::Registers(&[(0x08, 0x00)])),
                (beeper_gate, SoundChange::Beeper),
            ];
            let mut bus = Fm7Bus::new(
                Fm7Model::Fm7,
                BootMode::Basic,
                JoystickPortDevice::Joystick,
                48_000,
            );
            play_changes(&mut bus, &changes, 500 * millisecond)
        };
        let left = play(beeper_gates[0]);
        let early = play(beeper_gates[1]);
        let mut delays = vec![
            ("PSG", step_delay(&left, frame(psg_start), delay)),
            (
                "beeper",
                square_wave_delay(
                    &left,
                    wave.tick_hertz,
                    wave.period_ticks,
                    wave.high_ticks,
                    delay,
                ),
            ),
            (
                "beeper gate",
                delay as f64 + gate_error(&left, &early, wave, beeper_gates[1], beeper_gates[0]),
            ),
        ];

        let mut bus = Fm7Bus::new(
            Fm7Model::Fm77Av,
            BootMode::Basic,
            JoystickPortDevice::Joystick,
            48_000,
        );
        let [fm_start, ssg_start] = [40 * millisecond + 5, 60 * millisecond + 11];
        let changes = [
            (0, SoundChange::Registers(&OPN_TONE)),
            (0, SoundChange::Registers(&[(0x07, 0x3F)])),
            (20 * millisecond, SoundChange::Registers(&OPN_HOLD)),
            (fm_start, SoundChange::Registers(&OPN_UNMUTE)),
            (50 * millisecond, SoundChange::Registers(&OPN_MUTE)),
            (ssg_start, SoundChange::Registers(&[(0x08, 0x0F)])),
            (70 * millisecond, SoundChange::Registers(&[(0x08, 0x00)])),
        ];
        let left = play_changes(&mut bus, &changes, 100 * millisecond);
        let fm_edge = stream_edge(
            fm_start,
            u64::from(main_clock_hz),
            u64::from(<Ym2203 as OpnChip>::FIRST_SAMPLE_CLOCKS),
            OPN_SAMPLE_CLOCKS,
            OPN_INPUT_CLOCK_HZ,
        );
        delays.extend([
            ("FM", step_delay(&left, fm_edge, delay)),
            ("AV SSG", step_delay(&left, frame(ssg_start), delay)),
        ]);
        assert_common_delay(&delays, delay);
    }

    #[test]
    fn restored_bus_continues_the_psg_bit_identically() {
        let play = |bus: &mut Fm7Bus| {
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
        let mut bus = Fm7Bus::new(
            Fm7Model::Fm7,
            BootMode::Basic,
            JoystickPortDevice::Joystick,
            48_000,
        );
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
        let mut restored = Fm7Bus::new(
            Fm7Model::Fm7,
            BootMode::Basic,
            JoystickPortDevice::Joystick,
            48_000,
        );
        restored
            .restore_runtime_state(state)
            .expect("the state is restored");

        let expected = play(&mut bus);
        assert!(expected.iter().any(|sample| *sample > 0.1));
        assert_eq!(play(&mut restored), expected);
    }
}
