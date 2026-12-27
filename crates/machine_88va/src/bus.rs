//! PC-88VA2 system bus.
//!
//! Owns the memory map and all main-CPU peripherals, and dispatches the V30's
//! memory and I/O accesses. The VA decodes the full 16-bit I/O port address, so
//! the dispatch matches on the whole port value.

mod cgrom;
mod fdc;
mod fdc_dma;
mod fdc_execution;
mod floppy;
#[cfg(test)]
mod floppy_test_support;
mod init;
mod io_read;
mod io_write;
mod keyboard;
mod main_fdc;
mod sgp;
mod sound;
mod sub_io_read;
mod sub_io_write;

use common::{
    Bus, LineDoubling, NoTrace, SharedHostDateTimeSource, TraceAccessKind, TraceAccessWidth,
    TraceAddressSpace, TraceContext, TraceEvent, TraceInterruptAction, TraceInterruptKind,
    TracePresentation, TraceSink, trace_id,
};
use device::{
    cgrom_pc88va::CgromVa,
    floppy_drive::{FloppyDrive, disk_access::clock_cycles_to_nanoseconds},
    graphics_access_pc88va::GraphicsAccessVa,
    i8253_pit::I8253Pit,
    i8259a_pic::I8259aPic,
    keyboard_pc88va::KeyboardVa,
    mouse_pc88va::MouseVa,
    pc80s31k::{Pc80s31kMemory, Pc80s31kPpiLink},
    soundboard_ii::SoundboardII,
    system_port_pc88va::SysPortVa,
    tsp_pc88va::{FramePhase, HsyncMode, Sysp4Phase, TspMemEffect, TspState},
    upd765a_fdc::{
        FloppyController, Upd765aFdc,
        sequencer::{DRIVE_COUNT, FdcSequencer},
    },
    upd4990a_rtc::Upd4990aRtc,
    upd71071_dma::Upd71071Dma,
    video_pc88va::VideoVa,
};
use sgp::SgpState;
use software_renderer::va::{HsyncModeVa, RenderInputsVa, VaRenderer};
use step_synthesis::{Clock, StereoMixer, StereoMixerState};

use crate::{
    config::{ClockConfig, Pc88VaModel},
    memory::Pc88VaMemory,
    rom::LoadedRoms,
    scheduler::{Event88Va, Pc88VaScheduler},
};

const OPEN_BUS: u8 = 0xFF;

/// Joystick direction bits on OPN port A (register 0x0E), active low.
const JOYSTICK_UP: u8 = 0x01;
const JOYSTICK_DOWN: u8 = 0x02;
const JOYSTICK_LEFT: u8 = 0x04;
const JOYSTICK_RIGHT: u8 = 0x08;
/// Joystick trigger bits on OPN port B (register 0x0F), active low.
const JOYSTICK_TRIGGER1: u8 = 0x01;
const JOYSTICK_TRIGGER2: u8 = 0x02;

/// PIT input clock divisor relative to the main CPU clock. The 8253 base input
/// is `main_clock_hz / 4`; the uPD9002 selector (port 0xFFF0) divides further.
const PIT_BASE_DIVISOR: u32 = 4;

/// Slice clamp (main-clock units) while a PPI handshake is in flight: about one
/// sub-CPU instruction.
pub(crate) const SYNC_SLICE: u64 = 4;
/// Default fine interleave slice (main-clock units) when the link is idle.
pub(crate) const TIGHT_SLICE: u64 = 16;

/// Largest lead of the sub CPU over the V30 in a restored state, in sub T-states:
/// about 1 ms. The sub CPU runs up to the time of the V30 and passes it by less
/// than one instruction. It can lag by any time: a halted V30 skips to the next
/// event, and a trace yield can stop the machine before the sub CPU follows.
pub(crate) const MAX_SUB_CYCLE_LEAD: u64 = 4000;

save_state::runtime_state! {
/// Complete authoritative PC-88VA bus state.
#[derive(Clone)]
pub(crate) struct Pc88VaBusState {
    memory: crate::memory::Pc88VaMemoryState,
    scheduler: common::SchedulerState,
    pic: device::i8259a_pic::I8259aPicState,
    pit: device::i8253_pit::I8253PitState,
    rtc: device::upd4990a_rtc::Upd4990aState,
    system_port: device::system_port_pc88va::SysPortVa,
    tsp: device::tsp_pc88va::TspState,
    video: device::video_pc88va::VideoVa,
    graphics_access: device::graphics_access_pc88va::GraphicsAccessVa,
    sgp: device::sgp_pc88va::SgpState,
    soundboard: device::soundboard_ii::SoundboardIIState,
    mouse: device::mouse_pc88va::MouseVa,
    joystick_port_a: u8,
    joystick_port_b: u8,
    joystick_selected: bool,
    keyboard: device::keyboard_pc88va::KeyboardVa,
    cgrom: device::cgrom_pc88va::CgromVa,
    renderer: software_renderer::va::VaRendererRuntimeState,
    display_width: u32,
    display_height: u32,
    presented_frames: u64,
    mixer: StereoMixerState,
    sub_memory: device::pc80s31k::Pc80s31kMemoryState,
    current_cycle: u64,
    sub_cycle: u64,
    fdc: device::upd765a_fdc::Upd765aFdcState,
    fdc_sequencer: device::upd765a_fdc::sequencer::FdcSequencerState,
    fdc_mode_change_nanoseconds: u64,
    floppy: device::upd765a_fdc::FloppyControllerState,
    floppy_drives: [device::floppy_drive::FloppyDriveState; DRIVE_COUNT],
    ppi_link: device::pc80s31k::Pc80s31kPpiLinkState,
    drive_mode: u8,
    motor_on: u8,
    resynchronize_until: u64,
    fdc_dma_mode: bool,
    fdc_dma_enabled: bool,
    fdc_forced_ready: bool,
    fdc_irq_active: bool,
    dma: device::upd71071_dma::Upd71071State,
    timer3_control: u8,
}}

/// The PC-88VA2 system bus seen by the V30.
pub struct Pc88VaBus<T: TraceSink = NoTrace> {
    tracer: T,
    pub(crate) memory: Pc88VaMemory,
    pub(crate) clocks: ClockConfig,
    pub(crate) current_cycle: u64,
    pub(crate) next_event_cycle: u64,
    pub(crate) scheduler: Pc88VaScheduler,
    /// Master/slave 8259 PIC (master at 0x188/0x18A, slave at 0x184/0x186).
    pub(crate) pic: I8259aPic,
    /// 8253 interval timer (channels at 0x1A0/0x1A2/0x1A4, control at 0x1A6).
    pub(crate) pit: I8253Pit,
    /// uPD4990A real-time clock, strobed from sysport 0x010 and 0x040.
    pub(crate) rtc: Upd4990aRtc,
    /// System ports / calendar / DIP-switch state.
    pub(crate) sysport: SysPortVa,
    /// Text and Sprite Processor: display timing and the VSYNC loop.
    pub(crate) tsp: TspState,
    /// Video controller register file and palette.
    pub(crate) video: VideoVa,
    /// Graphics access controller: the CPU's GVRAM access path.
    pub(crate) gactrlva: GraphicsAccessVa,
    /// Super Graphic Processor (SGP): the blitter coprocessor.
    pub(crate) sgp: SgpState,
    /// Sound board 2: the YM2608 (OPNA) FM/SSG/ADPCM device.
    pub(crate) soundboard: SoundboardII,
    /// Bus mouse, read through the OPNA SSG I/O ports.
    pub(crate) mouse: MouseVa,
    /// Joystick direction lines for the OPN port A read (register 0x0E), active
    /// low: bit0 up, bit1 down, bit2 left, bit3 right; bits 7:4 = 1.
    pub(crate) joystick_port_a: u8,
    /// Joystick trigger lines for the OPN port B read (register 0x0F), active
    /// low: bit0 trigger1, bit1 trigger2; bits 7:2 = 1.
    pub(crate) joystick_port_b: u8,
    /// Selects the device on the shared mouse/joystick port (SSG 0x0E/0x0F): the
    /// joystick when set, the mouse when clear. The joystick is connected at power
    /// on. Each input connects its own device.
    pub(crate) joystick_selected: bool,
    /// HLE keyboard: a scancode FIFO raising master IRQ1.
    pub(crate) keyboard: KeyboardVa,
    /// Kanji / character-generator ROM access window.
    pub(crate) cgrom: CgromVa,
    /// CPU-side display renderer producing the RGBA framebuffer.
    pub(crate) renderer: VaRenderer,
    /// Treatment of the gap rasters of a 200-line picture on the 400-row
    /// surface. A presentation option outside the save state.
    pub(crate) line_doubling: LineDoubling,
    /// Valid framebuffer width from the last rendered frame.
    pub(crate) display_width: u32,
    /// Valid framebuffer height from the last rendered frame.
    pub(crate) display_height: u32,
    /// Number assigned to the next published frame.
    pub(crate) presented_frames: u64,
    /// Host BCD local-time source used by the RTC's TIME_READ command.
    pub(crate) host_date_time_source: SharedHostDateTimeSource,
    /// Clock of the current cycle.
    cycle_clock: Clock,
    /// Sum of the band limited sources. Its frame count applies to every source.
    mixer: StereoMixer,
    /// Floppy sub-CPU (PC80S31K) 64 KiB memory: ROM, init pattern, and RAM.
    pub(crate) sub_mem: Pc80s31kMemory,
    /// Sub-CPU T-state position, tracked separately from `current_cycle`.
    pub(crate) sub_cycle: u64,
    /// Right-shift converting elapsed main-clock units to sub-CPU T-states.
    pub(crate) sub_to_main_shift: u32,
    /// uPD765A floppy disk controller of the V30 and the sub CPU.
    pub(crate) fdc: Upd765aFdc,
    /// Seeks and execution phases of the FDC.
    fdc_sequencer: FdcSequencer,
    /// Sub-CPU cycle at which the next step of the sequencer is due in the
    /// intelligent mode, or `u64::MAX` while none is due.
    fdc_due_sub_cycle: u64,
    /// Drive time of the last mode change of the floppy interface.
    fdc_mode_change_nanoseconds: u64,
    /// Disks in the drives.
    pub(crate) floppy: FloppyController,
    /// Spindles and heads of the drives on the four unit selects.
    floppy_drives: [FloppyDrive; DRIVE_COUNT],
    /// Linked main and disk-side PPI mailbox.
    pub(crate) ppi_link: Pc80s31kPpiLink,
    /// Drive control latch: modes of the drives and clock of the FDC.
    pub(crate) drive_mode: u8,
    /// Motor control latch.
    pub(crate) motor_on: u8,
    /// Main-clock cycle until which the CPUs interleave tightly for a handshake.
    pub(crate) resync_until: u64,
    /// Mode of the floppy interface: the DMA mode connects the FDC and the drives
    /// to the V30 and the intelligent mode to the sub CPU.
    pub(crate) fdc_dma_mode: bool,
    /// Whether the byte requests of the FDC reach the DMA controller.
    fdc_dma_enabled: bool,
    /// Whether the V30 forces the ready signal of the drives in the DMA mode.
    fdc_forced_ready: bool,
    /// Level of the IRQ line of the FDC.
    fdc_irq_active: bool,
    /// uPD71071 DMA controller (channel 2 serves the main-CPU FDC path).
    pub(crate) dmac: Upd71071Dma,
    /// General-purpose timer 3 (TCU) control latch (port 0x1A8): bit 7 MINTEN
    /// enables the periodic slave IRQ 13, bits 0-1 select the 120/60/30/15 Hz rate.
    pub(crate) timer3_ctrl: u8,
    rom_bindings: Vec<save_state::ResourceBinding>,
}

impl Pc88VaBus<NoTrace> {
    /// Builds an untraced bus for a model from its validated ROM set.
    pub fn new(model: Pc88VaModel, roms: LoadedRoms, sample_rate: u32) -> Self {
        Self::new_with_trace_sink(model, roms, sample_rate, NoTrace)
    }
}

impl<T: TraceSink> Pc88VaBus<T> {
    /// Arms tight interleave after a PC80S31K mailbox handshake change.
    pub(crate) fn arm_ppi_resync(&mut self) {
        self.resync_until = self.current_cycle + SYNC_SLICE;
    }

    /// Builds a bus with an explicitly supplied trace sink.
    pub fn new_with_trace_sink(
        model: Pc88VaModel,
        roms: LoadedRoms,
        sample_rate: u32,
        tracer: T,
    ) -> Self {
        let rom_bindings = [
            ("rom-00", roms.rom00.as_slice()),
            ("rom-08", roms.rom08.as_slice()),
            ("rom-1", roms.rom1.as_slice()),
            ("font", roms.font.as_slice()),
            ("dictionary", roms.dictionary.as_slice()),
            ("subsystem", roms.subsys.as_slice()),
        ]
        .into_iter()
        .map(|(identifier, bytes)| save_state::ResourceBinding {
            identifier: save_state::ResourceBindingId::new(format!("rom:{identifier}"))
                .expect("static resource identifier"),
            identity: save_state::ResourceIdentity::from_bytes(bytes),
        })
        .collect();
        let clocks = ClockConfig {
            main_clock_hz: model.main_clock_hz(),
            sub_clock_hz: model.sub_clock_hz(),
            sample_rate,
        };
        let subsys = roms.subsys.clone();
        let mut bus =
            Self::from_parts_with_trace_sink(Pc88VaMemory::new(model, roms), clocks, tracer);
        bus.rom_bindings = rom_bindings;
        bus.load_disk_rom(&subsys);
        bus
    }

    /// Returns a reference to the trace sink.
    pub fn tracer(&self) -> &T {
        &self.tracer
    }

    /// Returns a mutable reference to the trace sink.
    pub fn tracer_mut(&mut self) -> &mut T {
        &mut self.tracer
    }

    /// The machine's clock configuration.
    pub fn clock_config(&self) -> ClockConfig {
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
        self.floppy.media_manifest()
    }

    pub(crate) fn capture_runtime_state(
        &self,
    ) -> Result<Pc88VaBusState, save_state::SaveStateError> {
        Ok(Pc88VaBusState {
            memory: self.memory.capture_state(),
            scheduler: self.scheduler.capture_state(),
            pic: self.pic.capture_state(),
            pit: self.pit.state.clone(),
            rtc: self.rtc.state.clone(),
            system_port: self.sysport.clone(),
            tsp: self.tsp.clone(),
            video: self.video.clone(),
            graphics_access: self.gactrlva.clone(),
            sgp: self.sgp.clone(),
            soundboard: self.soundboard.capture_state(),
            mouse: self.mouse.clone(),
            joystick_port_a: self.joystick_port_a,
            joystick_port_b: self.joystick_port_b,
            joystick_selected: self.joystick_selected,
            keyboard: self.keyboard.clone(),
            cgrom: self.cgrom.clone(),
            renderer: self.renderer.capture_state(),
            display_width: self.display_width,
            display_height: self.display_height,
            presented_frames: self.presented_frames,
            mixer: self.mixer.capture_state(),
            sub_memory: self.sub_mem.capture_state(),
            current_cycle: self.current_cycle,
            sub_cycle: self.sub_cycle,
            fdc: self.fdc.state.clone(),
            fdc_sequencer: self.fdc_sequencer.capture_state(),
            fdc_mode_change_nanoseconds: self.fdc_mode_change_nanoseconds,
            floppy: self.floppy.capture_state()?,
            floppy_drives: self
                .floppy_drives
                .each_ref()
                .map(FloppyDrive::capture_state),
            ppi_link: self.ppi_link.capture_state(),
            drive_mode: self.drive_mode,
            motor_on: self.motor_on,
            resynchronize_until: self.resync_until,
            fdc_dma_mode: self.fdc_dma_mode,
            fdc_dma_enabled: self.fdc_dma_enabled,
            fdc_forced_ready: self.fdc_forced_ready,
            fdc_irq_active: self.fdc_irq_active,
            dma: self.dmac.state.clone(),
            timer3_control: self.timer3_ctrl,
        })
    }

    pub(crate) fn restore_runtime_state(
        &mut self,
        state: Pc88VaBusState,
    ) -> Result<(), save_state::SaveStateError> {
        let latest_drive_time =
            clock_cycles_to_nanoseconds(state.current_cycle, self.clocks.main_clock_hz).max(
                clock_cycles_to_nanoseconds(state.sub_cycle, self.clocks.sub_clock_hz),
            );
        if state
            .sub_cycle
            .saturating_sub(state.current_cycle >> self.sub_to_main_shift)
            > MAX_SUB_CYCLE_LEAD
            || state.fdc_mode_change_nanoseconds > latest_drive_time
            || state.display_width > software_renderer::va::VA_SURFACE_WIDTH as u32
            || state.display_height > software_renderer::va::VA_SURFACE_HEIGHT as u32
            || state.dma.selected_channel >= 4
        {
            return Err(save_state::StateValidationError::new(
                "PC-88VA machine state invariant is invalid",
            )
            .into());
        }
        self.mixer.validate_state(&state.mixer)?;
        state.fdc.validate_runtime_state()?;
        FdcSequencer::validate_state(&state.fdc_sequencer, &self.fdc)?;
        for (drive, drive_state) in self.floppy_drives.iter().zip(&state.floppy_drives) {
            drive.validate_state(drive_state)?;
        }
        state.mouse.validate_runtime_state()?;
        state.tsp.validate_runtime_state()?;
        self.memory.restore_state(state.memory)?;
        self.scheduler.restore_state(state.scheduler)?;
        self.renderer.restore_state(state.renderer)?;
        self.pic.restore_state(state.pic)?;
        self.soundboard.restore_state(state.soundboard)?;
        self.sub_mem.restore_state(state.sub_memory)?;
        self.floppy.restore_state(state.floppy)?;
        self.pit.state = state.pit;
        self.rtc.state = state.rtc;
        self.sysport = state.system_port;
        self.tsp = state.tsp;
        self.video = state.video;
        self.gactrlva = state.graphics_access;
        self.sgp = state.sgp;
        self.mouse = state.mouse;
        self.joystick_port_a = state.joystick_port_a;
        self.joystick_port_b = state.joystick_port_b;
        self.joystick_selected = state.joystick_selected;
        self.keyboard = state.keyboard;
        self.cgrom = state.cgrom;
        self.display_width = state.display_width;
        self.display_height = state.display_height;
        self.presented_frames = state.presented_frames;
        self.mixer.restore_state(state.mixer)?;
        self.current_cycle = state.current_cycle;
        self.sub_cycle = state.sub_cycle;
        self.fdc.state = state.fdc;
        self.fdc_sequencer.restore_state(state.fdc_sequencer);
        self.fdc_mode_change_nanoseconds = state.fdc_mode_change_nanoseconds;
        for (drive, drive_state) in self.floppy_drives.iter_mut().zip(state.floppy_drives) {
            drive.restore_state(drive_state);
        }
        self.ppi_link.restore_state(state.ppi_link);
        self.drive_mode = state.drive_mode;
        self.motor_on = state.motor_on;
        self.resync_until = state.resynchronize_until;
        self.fdc_dma_mode = state.fdc_dma_mode;
        self.fdc_dma_enabled = state.fdc_dma_enabled;
        self.fdc_forced_ready = state.fdc_forced_ready;
        self.fdc_irq_active = state.fdc_irq_active;
        self.dmac.state = state.dma;
        self.timer3_ctrl = state.timer3_control;
        self.sync_floppy_events();
        Ok(())
    }

    /// Overrides the host local-time source (BCD), used by tests.
    pub(crate) fn set_host_date_time_source(&mut self, source: SharedHostDateTimeSource) {
        self.host_date_time_source = source;
    }

    /// Sets the treatment of the gap rasters of a 200-line picture on the
    /// 400-row surface.
    pub(crate) fn set_line_doubling(&mut self, line_doubling: LineDoubling) {
        self.line_doubling = line_doubling;
    }

    /// Turns the crossfade at the key-on of a sounding FM note on or off.
    pub(crate) fn set_fm_crossfade(&mut self, enabled: bool) {
        self.soundboard.set_fm_crossfade(enabled);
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
        (u64::from(self.clocks.main_clock_hz), 1)
    }

    /// Returns the stable automation model identifier.
    pub(crate) fn model_id(&self) -> &'static str {
        "pc88va2"
    }

    /// Generates and discards the audio up to the current cycle.
    pub(crate) fn drain_automation_audio(&mut self) {
        let mut scratch = [0.0f32; 480];
        while self.generate_audio_samples(1.0, &mut scratch) == scratch.len() {}
    }

    /// The cycle of the next scheduled event, if any.
    pub fn next_event_cycle(&self) -> Option<u64> {
        self.scheduler.next_event_cycle()
    }

    /// The current effective PIT input clock in Hz, after the uPD9002 divider.
    fn pit_clock_hz(&self) -> u32 {
        let base = self.clocks.main_clock_hz / PIT_BASE_DIVISOR;
        base >> (self.memory.upd9002_tcks() & 3)
    }

    /// Schedules timer 0's next terminal count from the current cycle.
    pub(crate) fn schedule_pit_timer0(&mut self) {
        let period = self
            .pit
            .timer0_period_cycles(self.clocks.main_clock_hz, self.pit_clock_hz());
        self.scheduler
            .schedule(Event88Va::PitTimer0, self.current_cycle + period);
    }

    pub(crate) fn update_next_event_cycle(&mut self) {
        self.next_event_cycle = self.scheduler.next_event_cycle().unwrap_or(u64::MAX);
    }

    /// Applies a write to the general-purpose timer 3 control port (0x1A8). When
    /// MINTEN (bit 7) is set the periodic IRQ 13 timer runs at 120/60/30/15 Hz
    /// (bits 0-1); clearing it stops the timer and drops the line.
    pub(crate) fn write_timer3_ctrl(&mut self, value: u8) {
        self.timer3_ctrl = value;
        if value & 0x80 != 0 {
            self.schedule_timer3();
        } else {
            self.scheduler.cancel(Event88Va::Timer3);
            self.pic.clear_irq(13);
        }
        self.update_next_event_cycle();
    }

    /// Schedules the next timer 3 tick from the current cycle at the rate
    /// selected by control bits 0-1 (120 Hz >> n).
    fn schedule_timer3(&mut self) {
        let divider = 1u32 << (self.timer3_ctrl & 0x03);
        let frequency = 120 / divider;
        let period = u64::from(self.clocks.main_clock_hz / frequency);
        self.scheduler
            .schedule(Event88Va::Timer3, self.current_cycle + period);
    }

    #[inline(never)]
    fn process_events(&mut self) {
        let due = self.scheduler.pop_due_events(self.current_cycle);
        for event in &due {
            if T::ENABLED {
                self.tracer.trace(
                    TraceContext::scheduler_main(
                        self.current_cycle,
                        Some(u64::from(self.clocks.main_clock_hz)),
                    ),
                    TraceEvent::Scheduled {
                        event: event.kind.trace_name(),
                        fire_tick: event.fire_cycle,
                    },
                );
            }
            match event.kind {
                Event88Va::PitTimer0 => {
                    if self.pit.advance_timer0(self.current_cycle) {
                        self.pic.set_irq(0);
                    }
                    self.schedule_pit_timer0();
                }
                Event88Va::TspFrame => self.on_tsp_frame(),
                Event88Va::Sysp4Vsync => self.on_sysp4_vsync(),
                Event88Va::SgpComplete => self.on_sgp_complete(),
                Event88Va::FdcExecution => self.handle_fdc_execution(),
                Event88Va::FloppyReady => self.on_floppy_ready(),
                Event88Va::OpnaTimerA => {
                    self.soundboard.timer_expired(0, self.current_cycle);
                    self.apply_sound_timers();
                }
                Event88Va::OpnaTimerB => {
                    self.soundboard.timer_expired(1, self.current_cycle);
                    self.apply_sound_timers();
                }
                Event88Va::Timer3 => {
                    if self.timer3_ctrl & 0x80 != 0 {
                        self.pic.set_irq(13);
                        self.schedule_timer3();
                    }
                }
                Event88Va::FloppyArrival => self.on_floppy_arrival(),
            }
        }
        self.update_next_event_cycle();
    }

    /// The horizontal sync mode implied by the current CRT configuration, used
    /// for the TSP timing derivation (interlace collapses onto the base rate).
    fn hsyncmode(&self) -> HsyncMode {
        if self.sysport.crt_mode_24khz() {
            HsyncMode::Khz24_8
        } else {
            HsyncMode::Khz15_98
        }
    }

    /// The renderer's horizontal sync mode, including the interlace variant
    /// selected by `grmode` bit 7 (matching `videova_hsyncmode`).
    fn renderer_hsyncmode(&self) -> HsyncModeVa {
        let interlace = self.video.grmode & 0x0080 != 0;
        if self.sysport.crt_mode_24khz() {
            if interlace {
                HsyncModeVa::Khz15_73
            } else {
                HsyncModeVa::Khz24_8
            }
        } else if interlace {
            HsyncModeVa::Khz15_73
        } else {
            HsyncModeVa::Khz15_98
        }
    }

    /// The composed RGBA framebuffer from the last rendered frame.
    pub fn display_framebuffer(&self) -> &[u8] {
        self.renderer.framebuffer()
    }

    /// The valid `(width, height)` of the composed framebuffer.
    pub fn display_dimensions(&self) -> (u32, u32) {
        (self.display_width, self.display_height)
    }

    /// Handles a write to the system-memory-bank port (`0x153`). A change to
    /// the GMSP bit resets the graphics controller; setting it additionally
    /// resets the SGP, matching `memctrlva_o153`.
    pub(crate) fn write_sysm_bank_io(&mut self, value: u8) {
        let changed = self.memory.gmsp_bit() ^ (value & 0x10);
        self.memory.io_write_byte(0x153, value);
        if changed != 0 {
            self.gactrlva.reset();
            if value & 0x10 != 0 {
                self.sgp_reset();
            }
        }
        self.gactrlva.set_single_plane(value & 0x10 != 0);
    }

    /// Resets the Super Graphic Processor, cancelling any pending completion.
    /// The GMSP transition path resets it here.
    fn sgp_reset(&mut self) {
        self.sgp.reset();
        self.scheduler.cancel(Event88Va::SgpComplete);
        self.update_next_event_cycle();
    }

    /// Applies a sprite-table write produced by a TSP command (CURDEF cursor
    /// enable or a SPRDEF stream byte) into text VRAM.
    fn apply_tsp_mem_effect(&mut self, effect: Option<TspMemEffect>) {
        let text_vram = self.memory.text_vram_mut();
        match effect {
            Some(TspMemEffect::SpriteEnable { offset, enable }) => {
                let index = usize::from(offset);
                if index + 1 < text_vram.len() {
                    let mut word =
                        u16::from(text_vram[index]) | (u16::from(text_vram[index + 1]) << 8);
                    if enable {
                        word |= 0x0200;
                    } else {
                        word &= !0x0200;
                    }
                    text_vram[index] = (word & 0xFF) as u8;
                    text_vram[index + 1] = (word >> 8) as u8;
                }
            }
            Some(TspMemEffect::WriteByte { offset, value }) => {
                let index = usize::from(offset);
                if index < text_vram.len() {
                    text_vram[index] = value;
                }
            }
            None => {}
        }
    }

    /// Renders one frame into the renderer's framebuffer at VSYNC.
    fn render_frame(&mut self) {
        let inputs = RenderInputsVa {
            text_vram: self.memory.text_vram(),
            text_table: usize::from(self.tsp.texttable),
            attr_offset: usize::from(self.tsp.attroffset),
            line_height: usize::from(self.tsp.lineheight),
            horizontal_line_position: usize::from(self.tsp.hlinepos),
            blink_counter2: self.tsp.blinkcnt2,
            text_magnify: self.tsp.textmg,
            screen_lines: usize::from(self.tsp.screenlines),
            sync_param0: self.tsp.sync_param0(),
            hsync_mode: self.renderer_hsyncmode(),
            line_doubling: self.line_doubling,
            sprite_table: usize::from(self.tsp.sprtable),
            sprite_enabled: self.tsp.spron,
            sprite_count_limit: self.tsp.hspn,
            sprite_magnify: self.tsp.mg,
            sprite_grouping: self.tsp.gr,
            cursor_sprite: self.tsp.curn,
            cursor_blink_enable: self.tsp.be,
            txtmode8: self.video.txtmode8,
            txtmode: self.video.txtmode,
            graphics_mode: self.video.grmode,
            graphics_resolution: self.video.grres,
            color_composition: self.video.colcomp,
            rgb_composition: self.video.rgbcomp,
            palette_mode: self.video.palmode,
            page_mask: self.video.pagemsk,
            backdrop_color: self.video.dropcol,
            transparent_text_sprite: self.video.xpar_txtspr,
            transparent_graphic0: self.video.xpar_g0,
            transparent_graphic1: self.video.xpar_g1,
            mask_mode: self.video.mskmode,
            mask_left: self.video.mskleft,
            mask_right: self.video.mskrit,
            mask_top: self.video.msktop,
            mask_bottom: self.video.mskbot,
            palette_blink_counter: self.video.blinkcnt,
            palette: &self.video.palette,
            graphics_vram: self.memory.graphics_vram(),
            framebuffers: self.video.framebuffer,
        };
        let (width, height) = self.renderer.render(&inputs);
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
                Some(u64::from(self.clocks.main_clock_hz)),
            ),
            TraceEvent::Presentation(TracePresentation {
                display: trace_id::display::MAIN,
                frame: self.presented_frames,
                width: self.display_width,
                height: self.display_height,
            }),
        );
    }

    /// Advances the TSP frame loop, toggling the display and VSYNC phases.
    fn on_tsp_frame(&mut self) {
        match self.tsp.frame_phase {
            FramePhase::DisplayStart => {
                let mode = self.hsyncmode();
                self.tsp.update_clock(self.clocks.main_clock_hz, mode);
                self.tsp.vsync = 0;
                self.tsp.frame_phase = FramePhase::Vsync;
                self.scheduler
                    .schedule(Event88Va::TspFrame, self.current_cycle + self.tsp.dispclock);
                // Re-arm the system-port-4 chain from its End step.
                self.tsp.sysp4_phase = Sysp4Phase::End;
                self.scheduler.schedule(
                    Event88Va::Sysp4Vsync,
                    self.current_cycle + self.tsp.sysp4vsyncextension,
                );
            }
            FramePhase::Vsync => {
                self.tsp.vsync = 0x40;
                // The picture holds every write of the display period and uses the
                // blink counters of this frame.
                self.render_frame();
                self.trace_presentation();
                self.tsp.tick_blink();
                self.video.tick_blink();
                self.tsp.frame_phase = FramePhase::DisplayStart;
                self.scheduler.schedule(
                    Event88Va::TspFrame,
                    self.current_cycle + self.tsp.vsyncclock,
                );
            }
        }
    }

    /// Advances the system-port-4 VSYNC window and raises the VSYNC IRQ.
    fn on_sysp4_vsync(&mut self) {
        match self.tsp.sysp4_phase {
            Sysp4Phase::End => {
                self.tsp.sysp4vsync = 0;
                self.pic.clear_irq(2);
                self.tsp.sysp4_phase = Sysp4Phase::Start;
                self.scheduler.schedule(
                    Event88Va::Sysp4Vsync,
                    self.current_cycle + self.tsp.sysp4dispclock,
                );
            }
            Sysp4Phase::Start => {
                self.tsp.sysp4vsync = 0x20;
                self.tsp.sysp4_phase = Sysp4Phase::Int;
                self.scheduler
                    .schedule(Event88Va::Sysp4Vsync, self.current_cycle + 6);
            }
            Sysp4Phase::Int => {
                self.pic.set_irq(2);
            }
        }
    }
}

impl<T: TraceSink> Pc88VaBus<T> {
    /// Loads the floppy sub-CPU ROM (8 KiB) into the sub-CPU memory.
    pub(crate) fn load_disk_rom(&mut self, data: &[u8]) {
        self.sub_mem.load_rom(data);
    }

    /// Reads one byte from the main-CPU memory decode without side effects, for
    /// inspection. The current banking state selects what is visible.
    pub fn peek_byte(&self, address: u32) -> u8 {
        self.memory.read_byte(address)
    }

    /// Writes one byte through the main-CPU memory decode, for mutation.
    pub fn poke_byte(&mut self, address: u32, value: u8) {
        self.memory.write_byte(address, value);
    }

    /// Sets the number of text lines at power-on in the memory switches.
    pub fn set_line_count(&mut self, line_count: common::LineCount) {
        self.memory.set_line_count(line_count);
    }

    /// The battery-backed memory with the memory switches.
    pub(crate) fn backup_ram(&self) -> &[u8] {
        self.memory.backup_ram()
    }

    /// Replaces the battery-backed memory. Ignores bytes of another length.
    pub(crate) fn restore_backup_ram(&mut self, bytes: &[u8]) {
        self.memory.restore_backup_ram(bytes);
    }

    /// Reads one byte from the sub-CPU (disk unit) memory without side effects.
    pub fn peek_sub_byte(&self, address: u16) -> u8 {
        self.sub_mem.read(address)
    }

    /// Writes one byte through the sub-CPU (disk unit) memory decode.
    pub fn poke_sub_byte(&mut self, address: u16, value: u8) {
        self.sub_mem.write(address, value);
    }

    /// Acknowledges the sub-CPU interrupt, returning the 0x00 ack byte and
    /// leaving the level-sensitive FDC line asserted until the FDC condition is
    /// cleared by software.
    pub(crate) fn acknowledge_sub_irq(&mut self) -> u8 {
        0x00
    }

    /// Advances the sub-CPU T-state position and runs the steps of the FDC that
    /// are due in the intelligent mode. The main-unit `current_cycle` alone
    /// drives scheduled events.
    #[inline(always)]
    pub(crate) fn set_sub_cycle(&mut self, cycle: u64) {
        self.sub_cycle = cycle;
        if cycle >= self.fdc_due_sub_cycle {
            self.handle_fdc_execution();
        }
    }

    /// Flushes any dirty mounted floppies back to their source files.
    pub(crate) fn flush_floppies(&mut self) -> Result<(), common::FlushError> {
        self.floppy.flush_all_drives()
    }

    /// Returns the drive types with a guest data transfer since the last call
    /// and clears them.
    pub(crate) fn take_drive_activity(&mut self) -> common::DriveActivity {
        common::DriveActivity {
            floppy: self.floppy.take_drive_access(),
            ..common::DriveActivity::default()
        }
    }
}

/// Floppy sub-CPU (PC80S31K) view over the bus: implements `common::Bus` with
/// the disk unit's memory and I/O maps. Built per run slice; never coexists with
/// the main-CPU access.
pub(crate) struct SubBusView<'a, T: TraceSink> {
    pub(crate) bus: &'a mut Pc88VaBus<T>,
}

impl<T: TraceSink> Bus for SubBusView<'_, T> {
    fn read_byte(&mut self, address: u32) -> u8 {
        let address = address as u16;
        let value = self.bus.sub_mem.read(address);
        if T::ENABLED {
            self.bus.tracer.trace(
                TraceContext::sub_cpu(
                    self.bus.current_cycle,
                    self.bus.sub_cycle,
                    Some(u64::from(self.bus.clocks.sub_clock_hz)),
                ),
                TraceEvent::access(
                    TraceAddressSpace::SUB_MEMORY,
                    TraceAccessKind::Read,
                    u64::from(address),
                    TraceAccessWidth::Byte,
                    Some(u64::from(value)),
                    true,
                ),
            );
        }
        value
    }

    fn write_byte(&mut self, address: u32, value: u8) {
        let address = address as u16;
        self.bus.sub_mem.write(address, value);
        if T::ENABLED {
            self.bus.tracer.trace(
                TraceContext::sub_cpu(
                    self.bus.current_cycle,
                    self.bus.sub_cycle,
                    Some(u64::from(self.bus.clocks.sub_clock_hz)),
                ),
                TraceEvent::access(
                    TraceAddressSpace::SUB_MEMORY,
                    TraceAccessKind::Write,
                    u64::from(address),
                    TraceAccessWidth::Byte,
                    Some(u64::from(value)),
                    true,
                ),
            );
        }
    }

    fn fetch_opcode_byte(&mut self, address: u32) -> u8 {
        let address = address as u16;
        let value = self.bus.sub_mem.read(address);
        if T::ENABLED {
            self.bus.tracer.trace(
                TraceContext::sub_cpu(
                    self.bus.current_cycle,
                    self.bus.sub_cycle,
                    Some(u64::from(self.bus.clocks.sub_clock_hz)),
                ),
                TraceEvent::access(
                    TraceAddressSpace::SUB_MEMORY,
                    TraceAccessKind::Fetch,
                    u64::from(address),
                    TraceAccessWidth::Byte,
                    Some(u64::from(value)),
                    true,
                ),
            );
        }
        value
    }

    fn io_read_byte(&mut self, port: u16) -> u8 {
        let (value, handled) = self.bus.sub_io_read(port);
        if T::ENABLED {
            self.bus.tracer.trace(
                TraceContext::sub_cpu(
                    self.bus.current_cycle,
                    self.bus.sub_cycle,
                    Some(u64::from(self.bus.clocks.sub_clock_hz)),
                ),
                TraceEvent::access(
                    TraceAddressSpace::SUB_IO,
                    TraceAccessKind::Read,
                    u64::from(port & 0xFF),
                    TraceAccessWidth::Byte,
                    Some(u64::from(value)),
                    handled,
                ),
            );
        }
        value
    }

    fn io_write_byte(&mut self, port: u16, value: u8) {
        let handled = self.bus.sub_io_write(port, value);
        if T::ENABLED {
            self.bus.tracer.trace(
                TraceContext::sub_cpu(
                    self.bus.current_cycle,
                    self.bus.sub_cycle,
                    Some(u64::from(self.bus.clocks.sub_clock_hz)),
                ),
                TraceEvent::access(
                    TraceAddressSpace::SUB_IO,
                    TraceAccessKind::Write,
                    u64::from(port & 0xFF),
                    TraceAccessWidth::Byte,
                    Some(u64::from(value)),
                    handled,
                ),
            );
        }
    }

    fn has_irq(&self) -> bool {
        self.bus.sub_irq_pending()
    }

    fn acknowledge_irq(&mut self) -> u8 {
        let vector = self.bus.acknowledge_sub_irq();
        if T::ENABLED {
            self.bus.tracer.trace(
                TraceContext::sub_cpu(
                    self.bus.current_cycle,
                    self.bus.sub_cycle,
                    Some(u64::from(self.bus.clocks.sub_clock_hz)),
                ),
                TraceEvent::maskable_interrupt(
                    trace_id::controller::PC88VA_SUB_FDC,
                    0,
                    TraceInterruptAction::Acknowledge,
                    Some(u32::from(vector)),
                ),
            );
        }
        vector
    }

    fn has_nmi(&self) -> bool {
        false
    }

    fn acknowledge_nmi(&mut self) {}

    // The sub CPU runs in its own clock domain, not the shared
    // main-unit `current_cycle` that drives the scheduler.
    #[allow(clippy::misnamed_getters)]
    fn current_cycle(&self) -> u64 {
        self.bus.sub_cycle
    }

    fn set_current_cycle(&mut self, cycle: u64) {
        self.bus.set_sub_cycle(cycle);
    }

    fn cpu_should_yield(&self) -> bool {
        T::ENABLED && self.bus.tracer.yield_requested()
    }
}

impl<T: TraceSink> Bus for Pc88VaBus<T> {
    fn read_byte(&mut self, address: u32) -> u8 {
        let value = if let Some(offset) = self.memory.graphics_window_offset(address) {
            self.gactrlva
                .gvram_read(self.memory.graphics_vram(), offset)
        } else {
            self.memory.read_byte(address)
        };
        if T::ENABLED {
            self.tracer.trace(
                TraceContext::main_cpu(
                    self.current_cycle,
                    Some(u64::from(self.clocks.main_clock_hz)),
                ),
                TraceEvent::access(
                    TraceAddressSpace::MAIN_MEMORY,
                    TraceAccessKind::Read,
                    u64::from(address),
                    TraceAccessWidth::Byte,
                    Some(u64::from(value)),
                    true,
                ),
            );
        }
        value
    }

    fn write_byte(&mut self, address: u32, value: u8) {
        if let Some(offset) = self.memory.graphics_window_offset(address) {
            self.gactrlva
                .gvram_write(self.memory.graphics_vram_mut(), offset, value);
        } else {
            self.memory.write_byte(address, value);
        }
        if T::ENABLED {
            self.tracer.trace(
                TraceContext::main_cpu(
                    self.current_cycle,
                    Some(u64::from(self.clocks.main_clock_hz)),
                ),
                TraceEvent::access(
                    TraceAddressSpace::MAIN_MEMORY,
                    TraceAccessKind::Write,
                    u64::from(address),
                    TraceAccessWidth::Byte,
                    Some(u64::from(value)),
                    true,
                ),
            );
        }
    }

    fn fetch_opcode_byte(&mut self, address: u32) -> u8 {
        let value = if let Some(offset) = self.memory.graphics_window_offset(address) {
            self.gactrlva
                .gvram_read(self.memory.graphics_vram(), offset)
        } else {
            self.memory.read_byte(address)
        };
        if T::ENABLED {
            self.tracer.trace(
                TraceContext::main_cpu(
                    self.current_cycle,
                    Some(u64::from(self.clocks.main_clock_hz)),
                ),
                TraceEvent::access(
                    TraceAddressSpace::MAIN_MEMORY,
                    TraceAccessKind::Fetch,
                    u64::from(address),
                    TraceAccessWidth::Byte,
                    Some(u64::from(value)),
                    true,
                ),
            );
        }
        value
    }

    fn io_read_byte(&mut self, port: u16) -> u8 {
        let (value, handled) = self.io_read(port);
        if T::ENABLED {
            self.tracer.trace(
                TraceContext::main_cpu(
                    self.current_cycle,
                    Some(u64::from(self.clocks.main_clock_hz)),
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
        let handled = self.io_write(port, value);
        if T::ENABLED {
            self.tracer.trace(
                TraceContext::main_cpu(
                    self.current_cycle,
                    Some(u64::from(self.clocks.main_clock_hz)),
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

    fn has_irq(&self) -> bool {
        self.pic.has_pending_irq()
    }

    fn acknowledge_irq(&mut self) -> u8 {
        let acknowledge = self.pic.acknowledge_with_line();
        if T::ENABLED {
            self.tracer.trace(
                TraceContext::main_cpu(
                    self.current_cycle,
                    Some(u64::from(self.clocks.main_clock_hz)),
                ),
                TraceEvent::interrupt(
                    trace_id::controller::PC88VA_PIC,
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

    fn cpu_should_yield(&self) -> bool {
        T::ENABLED && self.tracer.yield_requested()
    }
}

#[cfg(test)]
pub(crate) mod test_support {
    use common::{
        Bus, TraceAccessKind, TraceContext, TraceEvent, TraceInterrupt, TraceSink, trace_id,
        trace_source,
    };

    use super::{Pc88VaBus, SubBusView};
    use crate::{
        config::{ClockConfig, Pc88VaModel},
        memory::Pc88VaMemory,
        rom::LoadedRoms,
    };

    /// Minimal correctly-sized ROM set for device-level bus tests. The floppy
    /// and PPI paths do not need the real BIOS images, only valid sizes.
    fn stub_roms() -> LoadedRoms {
        LoadedRoms {
            rom00: vec![0u8; 0x8_0000],
            rom08: vec![0u8; 0x2_0000],
            rom1: vec![0u8; 0x2_0000],
            font: vec![0u8; 0x5_0000],
            dictionary: vec![0u8; 0x8_0000],
            subsys: vec![0u8; 0x2000],
        }
    }

    /// Builds a `Pc88VaBus` with stub ROMs for in-crate unit tests.
    pub(crate) fn test_bus() -> Pc88VaBus {
        let model = Pc88VaModel::PC88VA2;
        let clocks = ClockConfig {
            main_clock_hz: model.main_clock_hz(),
            sub_clock_hz: model.sub_clock_hz(),
            sample_rate: 48_000,
        };
        let memory = Pc88VaMemory::new(model, stub_roms());
        Pc88VaBus::from_parts(memory, clocks)
    }

    #[derive(Default)]
    struct InterruptTrace {
        events: Vec<(TraceContext, TraceInterrupt)>,
        accesses: Vec<common::TraceAccess>,
    }

    impl TraceSink for InterruptTrace {
        fn trace(&mut self, context: TraceContext, event: TraceEvent<'_>) {
            match event {
                TraceEvent::Interrupt(interrupt) => self.events.push((context, interrupt)),
                TraceEvent::Access(access) => self.accesses.push(access),
                _ => {}
            }
        }
    }

    #[test]
    fn pc80s31k_mailbox_crosses_data_ports() {
        let mut bus = test_bus();

        bus.io_write(0xFC, 0x5A);
        assert_eq!(bus.sub_io_read(0xFD).0, 0x5A);

        bus.sub_io_write(0xFC, 0xA5);
        assert_eq!(bus.io_read(0xFD).0, 0xA5);
    }

    #[test]
    fn pc80s31k_port_c_strobes_cross_nibbles_and_arm_resync() {
        let mut bus = test_bus();

        bus.current_cycle = 100;
        bus.io_write(0xFF, (4 << 1) | 1);
        assert_eq!(bus.sub_io_read(0xFE).0 & 0x0F, 0x01);
        assert_eq!(bus.resync_until, bus.current_cycle + super::SYNC_SLICE);

        bus.current_cycle = 200;
        bus.sub_io_write(0xFF, 0x01);
        assert_eq!(bus.io_read(0xFE).0 & 0xF0, 0x10);
        assert_eq!(bus.resync_until, bus.current_cycle + super::SYNC_SLICE);
    }

    #[test]
    fn main_and_sub_interrupt_acknowledgements_are_traced() {
        let model = Pc88VaModel::PC88VA2;
        let mut bus =
            Pc88VaBus::new_with_trace_sink(model, stub_roms(), 48_000, InterruptTrace::default());
        Bus::fetch_opcode_byte(&mut bus, 0);
        Bus::io_read_byte(&mut bus, 0xFFFF);
        {
            let mut sub = SubBusView { bus: &mut bus };
            Bus::io_read_byte(&mut sub, 0x01);
        }
        bus.pic.write_port2(0, 0);
        bus.pic.write_port2(1, 0);
        for line in 0..16 {
            bus.pic.clear_irq(line);
        }
        bus.pic.set_irq(12);
        Bus::acknowledge_irq(&mut bus);
        {
            let mut sub = SubBusView { bus: &mut bus };
            Bus::acknowledge_irq(&mut sub);
        }

        assert_eq!(bus.tracer().events.len(), 2);
        let (main_context, main_interrupt) = bus.tracer().events[0];
        assert_eq!(main_context.source, trace_source::CPU_MAIN);
        assert_eq!(main_interrupt.controller, trace_id::controller::PC88VA_PIC);
        assert_eq!(main_interrupt.line, Some(12));
        let (sub_context, sub_interrupt) = bus.tracer().events[1];
        assert_eq!(sub_context.source, trace_source::CPU_SUB);
        assert_eq!(
            sub_interrupt.controller,
            trace_id::controller::PC88VA_SUB_FDC
        );
        assert_eq!(sub_interrupt.line, Some(0));
        assert_eq!(sub_interrupt.vector, Some(0));
        assert_eq!(bus.tracer().accesses[0].kind, TraceAccessKind::Fetch);
        assert!(!bus.tracer().accesses[1].handled);
        assert!(!bus.tracer().accesses[2].handled);
    }
}

#[cfg(test)]
mod tests {
    use common::{Bus, LineDoubling};
    use software_renderer::va::va_color_to_rgba;

    use super::{MAX_SUB_CYCLE_LEAD, Pc88VaBus, test_support::test_bus};

    /// Sprite color of the picture raster (palette entry 1).
    const SPRITE_COLOR: u16 = 0xFC00;
    /// Backdrop color shown by a blank gap raster.
    const BACKDROP_COLOR: u16 = 0x001F;
    /// Byte offset of the sprite table in text VRAM.
    const SPRITE_TABLE: usize = 0x100;
    /// Byte offset of the sprite pattern in text VRAM.
    const SPRITE_PATTERN: usize = 0x200;
    /// DIP switch bit that selects the 24 kHz monitor.
    const DIPSW_24KHZ: u8 = 0x01;
    /// Text control port 1 bit that turns the text display off.
    const TEXT_DISPLAY_OFF: u8 = 0x80;
    /// Display mode bits that enable the video output (XVSP and SYNCEN).
    const VIDEO_OUTPUT_ENABLED: u16 = 0x3000;
    /// Palette screen composition with the sprite layer on screen 0.
    const SPRITE_ON_SCREEN0: u16 = 0x0009;
    /// Plane mask with the text/sprite boundary at color 15, so every color
    /// code goes to the sprite layer.
    const TEXT_SPRITE_BOUNDARY_15: u16 = 0xF000;

    /// Reads the RGBA pixel at `(x, y)` of a 640-dot framebuffer.
    fn pixel(framebuffer: &[u8], x: usize, y: usize) -> u32 {
        let base = (y * 640 + x) * 4;
        u32::from_le_bytes(
            framebuffer[base..base + 4]
                .try_into()
                .expect("four pixel bytes"),
        )
    }

    /// Builds a bus that shows one sprite dot at the top left of a 200-line picture.
    fn sprite_bus() -> super::Pc88VaBus {
        let mut bus = test_bus();
        bus.sysport.dipsw &= !DIPSW_24KHZ;
        bus.tsp.screenlines = 200;
        bus.tsp.sprtable = SPRITE_TABLE as u16;
        bus.tsp.spron = true;
        bus.video.txtmode = TEXT_DISPLAY_OFF;
        bus.video.grmode = VIDEO_OUTPUT_ENABLED;
        bus.video.colcomp = SPRITE_ON_SCREEN0;
        bus.video.pagemsk = TEXT_SPRITE_BOUNDARY_15;
        bus.video.dropcol = BACKDROP_COLOR;
        bus.video.xpar_txtspr = 0x0001;
        bus.video.palette[1] = SPRITE_COLOR;
        let text_vram = bus.memory.text_vram_mut();
        for (index, word) in [0x0200u16, 0x0000, (SPRITE_PATTERN / 2) as u16, 0x0000]
            .into_iter()
            .enumerate()
        {
            text_vram[SPRITE_TABLE + index * 2..][..2].copy_from_slice(&word.to_le_bytes());
        }
        text_vram[SPRITE_PATTERN] = 0x10;
        bus
    }

    #[test]
    fn write_during_the_display_period_shows_in_the_same_frame() {
        let mut bus = sprite_bus();
        bus.on_tsp_frame();
        assert_eq!(
            pixel(bus.display_framebuffer(), 0, 0),
            va_color_to_rgba(SPRITE_COLOR)
        );

        bus.on_tsp_frame();
        assert_eq!(bus.tsp.vsync, 0, "display period");
        bus.memory.text_vram_mut()[SPRITE_PATTERN] = 0x00;
        bus.on_tsp_frame();
        assert_eq!(
            pixel(bus.display_framebuffer(), 0, 0),
            va_color_to_rgba(BACKDROP_COLOR)
        );
    }

    #[test]
    fn line_doubling_selects_gap_raster_and_survives_state_restore() {
        let mut bus = sprite_bus();
        let sprite = va_color_to_rgba(SPRITE_COLOR);
        let backdrop = va_color_to_rgba(BACKDROP_COLOR);
        let gap_raster_pixel = |bus: &mut super::Pc88VaBus| -> u32 {
            bus.render_frame();
            assert_eq!(bus.display_dimensions(), (640, 400));
            let framebuffer = bus.display_framebuffer();
            assert_eq!(pixel(framebuffer, 0, 0), sprite, "picture raster");
            pixel(framebuffer, 0, 1)
        };

        assert_eq!(gap_raster_pixel(&mut bus), backdrop, "auto");
        bus.set_line_doubling(LineDoubling::On);
        assert_eq!(gap_raster_pixel(&mut bus), sprite, "on");
        bus.set_line_doubling(LineDoubling::Off);
        assert_eq!(gap_raster_pixel(&mut bus), backdrop, "off");

        let state = bus
            .capture_runtime_state()
            .expect("capture of the bus state");
        bus.set_line_doubling(LineDoubling::On);
        bus.restore_runtime_state(state)
            .expect("restore of the bus state");
        assert_eq!(bus.line_doubling, LineDoubling::On);
        assert_eq!(gap_raster_pixel(&mut bus), sprite, "on after restore");
    }

    /// The sub CPU may lag by the whole elapsed time of the V30. Its lead has a
    /// limit.
    #[test]
    fn state_restore_rejects_a_sub_cpu_far_ahead_of_the_v30() {
        let mut bus = test_bus();
        bus.current_cycle = 100_000;
        let main_time = 100_000 >> bus.sub_to_main_shift;
        let mut state = bus
            .capture_runtime_state()
            .expect("capture of the bus state");
        for (sub_cycle, accepted) in [
            (0, true),
            (main_time, true),
            (main_time + MAX_SUB_CYCLE_LEAD, true),
            (main_time + MAX_SUB_CYCLE_LEAD + 1, false),
        ] {
            state.sub_cycle = sub_cycle;
            assert_eq!(
                bus.restore_runtime_state(state.clone()).is_ok(),
                accepted,
                "{sub_cycle}"
            );
        }
    }

    /// Plays 10000 uneven audio steps and checks that no output frame is lost.
    fn assert_frames_follow_the_elapsed_time(create_bus: impl Fn() -> Pc88VaBus) {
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
        assert_frames_follow_the_elapsed_time(test_bus);
    }
}
