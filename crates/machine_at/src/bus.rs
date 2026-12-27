//! PC/AT system bus: owns memory and chipset devices, dispatches I/O, and
//! drives the event scheduler.

mod atapi;
mod bios;
mod fdc;
mod floppy;
mod hdd;
mod init;
mod io_read;
mod io_write;
mod keyboard;
mod serial;
mod sound;

pub(crate) use bios::video_param::write_video_parameter_tables;
use common::{
    Bus, NoTrace, SharedHostDateTimeSource, TraceAccessKind, TraceAccessWidth, TraceAddressSpace,
    TraceContext, TraceEvent, TraceInterruptAction, TraceInterruptKind, TracePresentation,
    TraceSink, default_host_date_time_source, trace_id,
};
use device::{
    at_dma::AtDma,
    beeper::Beeper,
    cs4031::Cs4031,
    gameport::GamePort,
    i8042_kbc::I8042Kbc,
    i8253_pit::I8253Pit,
    i8259a_pic::{I8259aPic, I8259aPicState},
    ide::{AtAtapiController, AtIdeController},
    ins8250_uart::Ins8250Uart,
    mc146818_rtc::Mc146818Rtc,
    mouse_serial::SerialMouse,
    mpu401::Mpu401,
    sound_blaster_16::{SB16_PLATFORM_ISA_AT, SoundBlaster16},
    upd765a_fdc::AtFloppyController,
    vga::{RetraceStatus, Vga, VgaRenderMode as DeviceVgaRenderMode},
};
use software_renderer::{
    RenderInputsVga, VGA_FALLBACK_HEIGHT, VGA_FALLBACK_WIDTH, VgaRenderMode, VgaRenderer,
};
use step_synthesis::{Clock, Rate, StereoMixer, StereoMixerState};

use crate::{
    cmos::initial_cmos,
    config::{AtModel, ClockConfig, PIT_CLOCK_HZ},
    memory::{AtMemory, UMA_BASE, VGA_WINDOW_BASE},
    rom::LoadedRoms,
    scheduler::{AtScheduler, EventAt},
};

/// IRQ line: PIT channel 0 timer tick.
const IRQ_TIMER: u8 = 0;
/// IRQ line: keyboard.
const IRQ_KEYBOARD: u8 = 1;
/// IRQ line: COM1 serial port.
const IRQ_COM1: u8 = 4;
/// IRQ line: floppy disk controller.
const IRQ_FDC: u8 = 6;
/// IRQ line: RTC periodic/alarm/update.
const IRQ_RTC: u8 = 8;
/// IRQ line: MPU-401 MIDI interface.
const IRQ_MPU: u8 = 9;
/// IRQ line: FPU error (FERR#).
const IRQ_FPU: u8 = 13;
/// IRQ line: IDE primary channel.
const IRQ_IDE_PRIMARY: u8 = 14;
/// IRQ line: IDE secondary channel (ATAPI CD-ROM).
const IRQ_IDE_SECONDARY: u8 = 15;

/// 8042 output-buffer delivery interval in microseconds.
const KBC_DELIVER_MICROS: u64 = 250;

/// Value returned by an open-bus read.
pub(crate) const OPEN_BUS_BYTE: u8 = 0xFF;

/// Number of 64-bit words needed to hold one bit per 16-bit I/O port.
const PORT_BITMAP_WORDS: usize = 1024;

#[cfg(feature = "mt32")]
type AtMt32State = device::mt32::MuntActorState;
#[cfg(not(feature = "mt32"))]
save_state::runtime_state! {
/// Empty MT-32 state used when MT-32 support is not compiled in.
#[derive(Clone)]
struct AtMt32State {}
}

#[cfg(feature = "sc55")]
type AtSc55State = device::sc55::Sc55ActorState;
#[cfg(not(feature = "sc55"))]
save_state::runtime_state! {
/// Empty SC-55 state used when SC-55 support is not compiled in.
#[derive(Clone)]
struct AtSc55State {}
}

save_state::runtime_state! {
/// Complete authoritative PC/AT bus state.
#[derive(Clone)]
pub(crate) struct AtBusState {
    memory: crate::memory::AtMemoryState,
    current_cycle: u64,
    scheduler: crate::scheduler::AtSchedulerState,
    chipset: device::cs4031::Cs4031State,
    pic: device::i8259a_pic::I8259aPicState,
    pit: device::i8253_pit::I8253PitState,
    dma: device::at_dma::AtDmaState,
    fdc: device::upd765a_fdc::AtFloppyControllerState,
    fdc_irq_active: bool,
    ide: device::ide::AtIdeControllerState,
    ide_secondary: device::ide::AtAtapiControllerState,
    rtc: device::mc146818_rtc::Mc146818RtcState,
    kbc: device::i8042_kbc::I8042KbcState,
    vga: device::vga::Vga,
    renderer: software_renderer::vga::VgaRendererRuntimeState,
    display_width: u32,
    display_height: u32,
    presented_frames: u64,
    mixer: StereoMixerState,
    last_vsync_start_cycle: u64,
    beeper: device::beeper::BeeperState,
    sound_blaster_16: device::sound_blaster_16::SoundBlaster16RuntimeState,
    mpu401: device::mpu401::Mpu401State,
    uart_com1: device::ins8250_uart::Ins8250UartState,
    serial_mouse: device::mouse_serial::SerialMouseState,
    gameport: device::gameport::GamePort,
    mt32: Option<AtMt32State>,
    sc55: Option<AtSc55State>,
    timer2_gate: bool,
    fpu_busy_latch: bool,
    cpu_reset_pending: bool,
    pending_wait_cycles: i64,
    last_post_code: u8,
    bios: device::bios::BiosControllerState,
    hle_cr0: u32,
    hle_cr3: u32,
    hle_scancode: u8,
    bel_ticks_remaining: u8,
    needs_full_reinit: bool,
}}

/// PC/AT system bus.
pub struct AtBus<T: TraceSink = NoTrace> {
    /// Physical memory and the shadow/A20 decode.
    pub(crate) memory: AtMemory,
    /// Clock configuration.
    pub(crate) clocks: ClockConfig,
    /// Monotonic CPU cycle counter.
    pub(crate) current_cycle: u64,
    /// Cached next scheduled event cycle.
    pub(crate) next_event_cycle: u64,
    /// Event scheduler.
    pub(crate) scheduler: AtScheduler,
    /// CS4031 chipset configuration core.
    pub(crate) chipset: Cs4031,
    /// Cascaded 8259A interrupt controller pair.
    pub(crate) pic: I8259aPic,
    /// 8254 programmable interval timer.
    pub(crate) pit: I8253Pit,
    /// Dual-8237 DMA front-end.
    pub(crate) dma: AtDma,
    /// AT floppy disk controller with its two drives.
    pub(crate) fdc: AtFloppyController,
    /// Level of the FDC interrupt request on IRQ 6.
    fdc_irq_active: bool,
    /// IDE primary channel with up to two hard drives.
    pub(crate) ide: AtIdeController,
    /// IDE secondary channel with the ATAPI CD-ROM drive.
    pub(crate) ide_secondary: AtAtapiController,
    /// MC146818 RTC and CMOS RAM.
    pub(crate) rtc: Mc146818Rtc,
    /// 8042 keyboard controller and AT keyboard.
    pub(crate) kbc: I8042Kbc,
    /// ET4000AX display adapter.
    pub(crate) vga: Vga,
    /// VGA software renderer.
    pub(crate) renderer: VgaRenderer,
    /// Frame width of the most recent rendered frame.
    pub(crate) display_width: u32,
    /// Frame height of the most recent rendered frame.
    pub(crate) display_height: u32,
    /// Number assigned to the next published frame.
    pub(crate) presented_frames: u64,
    /// Cycle of the most recent VGA frame event (vertical sync start).
    pub(crate) last_vsync_start_cycle: u64,
    /// PC speaker beeper.
    pub(crate) beeper: Beeper,
    /// Sound Blaster 16 (CT1741 DSP, CT1745 mixer, YMF262 OPL3).
    pub(crate) sound_blaster_16: SoundBlaster16<SB16_PLATFORM_ISA_AT>,
    /// MPU-401 MIDI interface.
    pub(crate) mpu401: Mpu401,
    /// COM1 16450 UART (serial mouse).
    pub(crate) uart_com1: Ins8250Uart,
    /// Microsoft serial mouse attached to COM1.
    pub(crate) serial_mouse: SerialMouse,
    /// Standard analog game port (0x200-0x207).
    pub(crate) gameport: GamePort,
    /// Roland MT-32 module driven from the MPU-401 output.
    #[cfg(feature = "mt32")]
    pub(crate) mt32: Option<device::mt32::Mt32>,
    /// Roland SC-55 module driven from the MPU-401 output.
    #[cfg(feature = "sc55")]
    pub(crate) sc55: Option<device::sc55::Sc55>,
    /// Port 0x61 timer-2 gate latch (rising-edge detection for channel 2).
    pub(crate) timer2_gate: bool,
    /// FPU busy latch (FERR#); cleared by a port 0xF0/0xF1 write.
    pub(crate) fpu_busy_latch: bool,
    /// Pending CPU reset requested by the KBC or CS4031.
    pub(crate) cpu_reset_pending: bool,
    /// Pending wait-state cycles.
    pub(crate) pending_wait_cycles: i64,
    /// Most recent POST diagnostic code (port 0x80).
    pub(crate) last_post_code: u8,
    /// BIOS HLE trap controller.
    pub(crate) bios: device::bios::BiosController,
    /// CR0 snapshot for HLE guest memory accessors.
    pub(crate) hle_cr0: u32,
    /// CR3 snapshot for HLE guest memory accessors.
    pub(crate) hle_cr3: u32,
    /// Scancode latched through port 0x07F1 for the INT 09h HLE path.
    pub(crate) hle_scancode: u8,
    /// Timer ticks the INT 10h teletype BEL tone stays on.
    pub(crate) bel_ticks_remaining: u8,
    /// Whether the next pseudo-vector 0xF0 trap must re-run the full POST.
    pub(crate) needs_full_reinit: bool,
    /// Whether the loaded ROM set is the HLE stub pair. Real ROM images are
    /// never patched.
    pub(crate) hle_bios: bool,
    /// Log-once bitmap for unhandled read ports.
    unhandled_read_logged: Box<[u64; PORT_BITMAP_WORDS]>,
    /// Log-once bitmap for unhandled write ports.
    unhandled_write_logged: Box<[u64; PORT_BITMAP_WORDS]>,
    /// Source of the host local time, used to seed the RTC.
    host_date_time_source: SharedHostDateTimeSource,
    /// Clock of the current cycle.
    cycle_clock: Clock,
    /// Sum of the band limited sources. Its frame count applies to every source.
    mixer: StereoMixer,
    /// TraceSink sink.
    pub(crate) tracer: T,
}

impl<T: TraceSink> AtBus<T> {
    /// Builds a traced bus with the requested RAM, ROMs, and sample rate.
    pub fn new_with_trace_sink(
        cpu_clock_hz: u32,
        ram_size: u32,
        roms: LoadedRoms,
        sample_rate: u32,
        tracer: T,
    ) -> Self {
        let source = default_host_date_time_source();
        let cmos_seed = initial_cmos(ram_size as usize);
        let seed = source.now();
        let hle_bios = roms.hle;
        let cycle_clock = Clock::new(Rate::from_hertz(cpu_clock_hz));
        let mixer = StereoMixer::default();

        let mut bus = Self {
            memory: AtMemory::new(ram_size, roms.system_bios, roms.vga_bios),
            clocks: ClockConfig::new(cpu_clock_hz, sample_rate),
            current_cycle: 0,
            next_event_cycle: u64::MAX,
            scheduler: AtScheduler::new(),
            chipset: Cs4031::new(),
            pic: I8259aPic::new_zeroed(),
            pit: I8253Pit::new_zeroed(),
            dma: AtDma::new(),
            fdc: AtFloppyController::new(),
            fdc_irq_active: false,
            ide: AtIdeController::new(),
            ide_secondary: AtAtapiController::new(cycle_clock),
            rtc: Mc146818Rtc::new(seed, &cmos_seed),
            kbc: I8042Kbc::new(),
            vga: Vga::new(),
            renderer: VgaRenderer::new(),
            display_width: VGA_FALLBACK_WIDTH,
            display_height: VGA_FALLBACK_HEIGHT,
            presented_frames: 0,
            last_vsync_start_cycle: 0,
            beeper: Beeper::new(common::BeeperKind::PitDriven, cycle_clock, PIT_CLOCK_HZ),
            sound_blaster_16: SoundBlaster16::new(cpu_clock_hz),
            mpu401: Mpu401::new(),
            uart_com1: Ins8250Uart::new(cpu_clock_hz),
            serial_mouse: SerialMouse::new(),
            gameport: GamePort::new(cpu_clock_hz),
            #[cfg(feature = "mt32")]
            mt32: None,
            #[cfg(feature = "sc55")]
            sc55: None,
            timer2_gate: false,
            fpu_busy_latch: false,
            cpu_reset_pending: false,
            pending_wait_cycles: 0,
            last_post_code: 0,
            bios: device::bios::BiosController::new(),
            hle_cr0: 0,
            hle_cr3: 0,
            hle_scancode: 0,
            bel_ticks_remaining: 0,
            needs_full_reinit: true,
            hle_bios,
            unhandled_read_logged: Box::new([0; PORT_BITMAP_WORDS]),
            unhandled_write_logged: Box::new([0; PORT_BITMAP_WORDS]),
            host_date_time_source: source,
            cycle_clock,
            mixer,
            tracer,
        };
        bus.beeper.set_gates(false, bus.timer2_gate, 0);
        bus.memory.refresh_uma(&bus.chipset);
        // The chipset GATEA20 input follows the 8042 output port, which leaves
        // reset with its A20 line high.
        let chipset_effects = bus.chipset.set_ext_gate_a20(bus.kbc.a20_enabled());
        bus.apply_chipset_effects(chipset_effects);
        bus.reschedule_rtc_update();
        bus.schedule_next_vga_frame();
        bus
    }

    /// Returns stable identities for installed ROM resources.
    pub(crate) fn save_state_resources(
        &self,
    ) -> Result<save_state::ResourceManifest, save_state::StateValidationError> {
        save_state::ResourceManifest::new(self.memory.resource_bindings()?)
    }

    /// Returns stable identities for every mounted medium.
    pub(crate) fn save_state_media(
        &self,
    ) -> Result<save_state::MediaManifest, save_state::StateValidationError> {
        let mut bindings = Vec::new();
        bindings.extend_from_slice(self.fdc.mounted_media_manifest()?.bindings());
        bindings.extend_from_slice(self.ide.media_manifest()?.bindings());
        bindings.extend_from_slice(self.ide_secondary.media_manifest()?.bindings());
        save_state::MediaManifest::new(bindings)
    }

    /// Captures the complete PC/AT bus at a machine safe point.
    pub(crate) fn capture_runtime_state(
        &mut self,
    ) -> Result<AtBusState, save_state::SaveStateError> {
        Ok(AtBusState {
            memory: self.memory.capture_state(),
            current_cycle: self.current_cycle,
            scheduler: self.scheduler.capture_state(),
            chipset: self.chipset.capture_state(),
            pic: self.pic.capture_state(),
            pit: self.pit.state.clone(),
            dma: self.dma.capture_state(),
            fdc: self.fdc.capture_mounted_state()?,
            fdc_irq_active: self.fdc_irq_active,
            ide: self.ide.capture_state()?,
            ide_secondary: self.ide_secondary.capture_state()?,
            rtc: self.rtc.capture_state(),
            kbc: self.kbc.capture_state(),
            vga: self.vga.capture_state(),
            renderer: self.renderer.capture_state(),
            display_width: self.display_width,
            display_height: self.display_height,
            presented_frames: self.presented_frames,
            mixer: self.mixer.capture_state(),
            last_vsync_start_cycle: self.last_vsync_start_cycle,
            beeper: self.beeper.capture_state(),
            sound_blaster_16: self.sound_blaster_16.capture_state(),
            mpu401: self.mpu401.capture_state(),
            uart_com1: self.uart_com1.capture_state(),
            serial_mouse: self.serial_mouse.capture_state(),
            gameport: self.gameport.capture_state(),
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
            timer2_gate: self.timer2_gate,
            fpu_busy_latch: self.fpu_busy_latch,
            cpu_reset_pending: self.cpu_reset_pending,
            pending_wait_cycles: self.pending_wait_cycles,
            last_post_code: self.last_post_code,
            bios: self.bios.capture_state(),
            hle_cr0: self.hle_cr0,
            hle_cr3: self.hle_cr3,
            hle_scancode: self.hle_scancode,
            bel_ticks_remaining: self.bel_ticks_remaining,
            needs_full_reinit: self.needs_full_reinit,
        })
    }

    /// Restores the complete PC/AT bus while retaining host resources.
    pub(crate) fn restore_runtime_state(
        &mut self,
        state: AtBusState,
    ) -> Result<(), save_state::SaveStateError> {
        #[cfg(feature = "mt32")]
        let mt32_configuration_differs = state.mt32.is_some() != self.mt32.is_some();
        #[cfg(not(feature = "mt32"))]
        let mt32_configuration_differs = false;
        #[cfg(feature = "sc55")]
        let sc55_configuration_differs = state.sc55.is_some() != self.sc55.is_some();
        #[cfg(not(feature = "sc55"))]
        let sc55_configuration_differs = false;
        if mt32_configuration_differs || sc55_configuration_differs {
            return Err(
                save_state::StateValidationError::new("PC/AT MIDI configuration differs").into(),
            );
        }
        self.mixer.validate_state(&state.mixer)?;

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
            self.memory.restore_state(state.memory)?;
            self.scheduler.restore_state(state.scheduler)?;
            self.chipset.restore_state(state.chipset)?;
            self.pic.restore_state(state.pic)?;
            self.dma.restore_state(state.dma)?;
            self.fdc.restore_mounted_state(state.fdc)?;
            self.ide.restore_state(state.ide)?;
            self.ide_secondary.restore_state(state.ide_secondary)?;
            self.rtc.restore_state(state.rtc)?;
            self.kbc.restore_state(state.kbc)?;
            self.vga.restore_state(state.vga)?;
            self.renderer.restore_state(state.renderer)?;
            self.beeper.restore_state(state.beeper)?;
            self.sound_blaster_16
                .restore_state(state.sound_blaster_16)?;
            self.mpu401.restore_state(state.mpu401)?;
            self.uart_com1.restore_state(state.uart_com1)?;
            self.gameport.restore_state(state.gameport)?;

            self.current_cycle = state.current_cycle;
            self.pit.state = state.pit;
            self.fdc_irq_active = state.fdc_irq_active;
            self.display_width = state.display_width;
            self.display_height = state.display_height;
            self.presented_frames = state.presented_frames;
            self.mixer.restore_state(state.mixer)?;
            self.last_vsync_start_cycle = state.last_vsync_start_cycle;
            self.serial_mouse.restore_state(state.serial_mouse);
            self.timer2_gate = state.timer2_gate;
            self.fpu_busy_latch = state.fpu_busy_latch;
            self.cpu_reset_pending = state.cpu_reset_pending;
            self.pending_wait_cycles = state.pending_wait_cycles;
            self.last_post_code = state.last_post_code;
            self.bios.restore_state(state.bios);
            self.hle_cr0 = state.hle_cr0;
            self.hle_cr3 = state.hle_cr3;
            self.hle_scancode = state.hle_scancode;
            self.bel_ticks_remaining = state.bel_ticks_remaining;
            self.needs_full_reinit = state.needs_full_reinit;
            self.memory.refresh_uma(&self.chipset);
            self.schedule_fdc_execution();
            self.sync_floppy_arrival_event();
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
}

impl AtBus<NoTrace> {
    /// Builds an untraced bus with the requested RAM, ROMs, and sample rate.
    pub fn new(cpu_clock_hz: u32, ram_size: u32, roms: LoadedRoms, sample_rate: u32) -> Self {
        Self::new_with_trace_sink(cpu_clock_hz, ram_size, roms, sample_rate, NoTrace)
    }
}

impl<T: TraceSink> AtBus<T> {
    /// Installs the host date-time source and reseeds the RTC from it.
    pub fn set_host_date_time_source(&mut self, source: SharedHostDateTimeSource) {
        let now = source.now();
        self.rtc.reseed_time(now);
        self.host_date_time_source = source;
    }

    /// Turns the crossfade at the key-on of a sounding FM note on or off.
    pub(crate) fn set_fm_crossfade(&mut self, enabled: bool) {
        self.sound_blaster_16.set_fm_crossfade(enabled);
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
        (u64::from(self.clocks.cpu_clock_hz), 1)
    }

    /// Returns the stable automation model identifier.
    ///
    /// The AT bus is model-agnostic and is distinguished only by its configured
    /// CPU clock, so the model is recovered from that clock: the two i486DX2
    /// parts have disjoint core and bus clock rates.
    pub(crate) fn model_id(&self) -> &'static str {
        let clock_hz = self.clocks.cpu_clock_hz;
        if clock_hz == AtModel::At486Dx50.core_clock_hz()
            || clock_hz == AtModel::At486Dx50.bus_clock_hz()
        {
            "at486dx50"
        } else {
            "at486dx66"
        }
    }

    /// Generates and discards the audio up to the current cycle.
    pub(crate) fn drain_automation_audio(&mut self) {
        let mut scratch = [0.0f32; 480];
        while self.generate_audio_samples(1.0, &mut scratch) == scratch.len() {}
    }

    /// A shared reference to the bus-activity tracer.
    pub fn tracer(&self) -> &T {
        &self.tracer
    }

    /// A mutable reference to the bus-activity tracer.
    pub fn tracer_mut(&mut self) -> &mut T {
        &mut self.tracer
    }

    /// Returns the current PIC state.
    pub fn pic_state(&self) -> &I8259aPicState {
        &self.pic.state
    }

    /// Raises an IRQ line and notifies the tracer.
    pub(crate) fn raise_irq(&mut self, irq: u8) {
        let changed = self.pic.set_irq(irq);
        if T::ENABLED && changed {
            self.tracer.trace(
                TraceContext::main_cpu(
                    self.current_cycle,
                    Some(u64::from(self.clocks.cpu_clock_hz)),
                ),
                TraceEvent::maskable_interrupt(
                    trace_id::controller::AT_PIC,
                    u16::from(irq),
                    TraceInterruptAction::Assert,
                    None,
                ),
            );
        }
    }

    /// Clears an IRQ line and notifies the tracer.
    pub(crate) fn clear_irq(&mut self, irq: u8) {
        let changed = self.pic.clear_irq(irq);
        if T::ENABLED && changed {
            self.tracer.trace(
                TraceContext::main_cpu(
                    self.current_cycle,
                    Some(u64::from(self.clocks.cpu_clock_hz)),
                ),
                TraceEvent::maskable_interrupt(
                    trace_id::controller::AT_PIC,
                    u16::from(irq),
                    TraceInterruptAction::Clear,
                    None,
                ),
            );
        }
    }

    /// Sets the game-port buttons at `index` from the digital joystick state.
    pub fn set_joystick(&mut self, index: usize, state: common::JoystickState) {
        self.gameport
            .set_buttons(index, state.trigger1, state.trigger2);
    }

    /// Sets the analog game-port axes at `index` and marks the stick present.
    ///
    /// `None` disconnects the controller from the analog game port.
    pub fn set_joystick_axes(&mut self, index: usize, axes: Option<(i16, i16)>) {
        self.gameport.set_present(index, axes.is_some());
        if let Some((x, y)) = axes {
            self.gameport.set_axes(index, x, y);
        }
    }

    /// Returns the configured CPU clock in hertz.
    pub fn cpu_clock_hz(&self) -> u32 {
        self.clocks.cpu_clock_hz
    }

    /// Returns the derived clock and wait-state configuration.
    pub fn clock_config(&self) -> ClockConfig {
        self.clocks
    }

    /// Returns the rendered display framebuffer.
    pub fn display_framebuffer(&self) -> &[u8] {
        self.renderer.framebuffer()
    }

    /// A shared reference to the VGA device (register dumps and tests).
    pub fn vga(&self) -> &Vga {
        &self.vga
    }

    /// Returns the dimensions of the most recent rendered frame.
    pub fn display_dimensions(&self) -> (u32, u32) {
        (self.display_width, self.display_height)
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
        self.sound_blaster_16.write(&mut self.mixer, 1.0);
        self.ide_secondary.write_cd_audio(&mut self.mixer, 1.0);
        let count = self.mixer.read(volume, output);
        #[cfg(any(feature = "mt32", feature = "sc55"))]
        let output = &mut output[..count];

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

    /// Returns the drive types with a guest data transfer since the last call
    /// and clears them.
    pub fn take_drive_activity(&mut self) -> common::DriveActivity {
        common::DriveActivity {
            floppy: self.fdc.take_drive_access(),
            hard_disk: self.ide.take_drive_access(),
            cdrom: self.ide_secondary.take_drive_access(),
        }
    }

    /// Returns the current CD audio playback state and positions.
    pub fn cd_audio_status(&self) -> Option<common::CdAudioStatus> {
        if !self.ide_secondary.has_cdrom() {
            return None;
        }

        let player = self.ide_secondary.cd_audio_player();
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

    /// Installs a Roland MT-32 module driven from the MPU-401 output.
    #[cfg(feature = "mt32")]
    pub fn install_mt32(
        &mut self,
        rom_directory: &std::path::Path,
    ) -> Result<(), device::mt32::MuntError> {
        self.mt32 = Some(device::mt32::Mt32::new(rom_directory)?);
        Ok(())
    }

    /// Installs a Roland SC-55 module driven from the MPU-401 output.
    #[cfg(feature = "sc55")]
    pub fn install_sc55(
        &mut self,
        rom_directory: &std::path::Path,
    ) -> Result<(), device::sc55::Sc55Error> {
        self.sc55 = Some(device::sc55::Sc55::new(rom_directory)?);
        Ok(())
    }

    /// Returns whether a CPU reset is pending, consuming the flag.
    pub fn take_cpu_reset(&mut self) -> bool {
        core::mem::take(&mut self.cpu_reset_pending)
    }

    /// Returns a read-only hardware inspection view for focused assertions.
    pub(crate) fn inspection_state(&self) -> crate::AtInspectionState {
        crate::AtInspectionState {
            pic: self.pic.capture_state(),
            pit: self.pit.state.clone(),
            dma: self.dma.capture_state(),
            kbc: self.kbc.capture_state(),
            chipset: self.chipset.capture_state(),
            rtc: self.rtc.capture_state(),
            keyboard_leds: self.kbc.keyboard.leds,
            a20_enabled: self.chipset.a20_enabled(),
        }
    }

    /// Applies a CS4031 effect set to the bus.
    pub(crate) fn apply_chipset_effects(&mut self, effects: device::cs4031::Cs4031Effects) {
        if effects.shadow_map_changed {
            self.memory.refresh_uma(&self.chipset);
        }
        if effects.a20_changed {
            self.memory.set_a20(self.chipset.a20_enabled());
        }
        if effects.cpu_reset_pulse {
            self.pulse_cpu_reset();
        }
    }

    /// Pulses the CPU reset line.
    ///
    /// The reset opens the A20 mask of the CPU. The chipset gates, port 0x92
    /// and the 8042 output port keep their values until the next gate write
    /// drives the A20 line again.
    pub(crate) fn pulse_cpu_reset(&mut self) {
        self.cpu_reset_pending = true;
        self.needs_full_reinit = true;
        self.memory.set_a20(true);
    }

    /// Applies an 8042 effect set to the bus.
    ///
    /// The 8042 drives its reset output before its Gate A20 output.
    pub(crate) fn apply_kbc_effects(&mut self, effects: device::i8042_kbc::KbcEffects) {
        if effects.reset_pulse {
            let chipset_effects = self.chipset.kbc_reset_line(false);
            self.apply_chipset_effects(chipset_effects);
            // The line returns high after the pulse.
            let _ = self.chipset.kbc_reset_line(true);
        }
        if effects.output_port_changed {
            let chipset_effects = self.chipset.set_ext_gate_a20(self.kbc.a20_enabled());
            self.apply_chipset_effects(chipset_effects);
        }
        if effects.schedule_delivery {
            self.schedule_kbc_deliver();
        }
    }

    /// Recomputes the cached next-event cycle.
    fn update_next_event_cycle(&mut self) {
        self.next_event_cycle = self.scheduler.next_event_cycle().unwrap_or(u64::MAX);
    }

    /// Returns the earliest scheduled event cycle, if any.
    pub fn next_event_cycle(&self) -> Option<u64> {
        self.scheduler.next_event_cycle()
    }

    /// (Re)schedules the PIT channel 0 timer event from its current period.
    pub(crate) fn reschedule_pit_channel0(&mut self) {
        self.scheduler.cancel(EventAt::PitChannel0Low);
        let period = self
            .pit
            .timer0_period_cycles(self.clocks.cpu_clock_hz, PIT_CLOCK_HZ)
            .max(1);
        self.scheduler.schedule(
            EventAt::PitChannel0,
            self.current_cycle.saturating_add(period),
        );
        self.update_next_event_cycle();
    }

    /// Schedules the next one-second RTC update and anchors the UIP window.
    pub(crate) fn reschedule_rtc_update(&mut self) {
        let period = u64::from(self.clocks.cpu_clock_hz).max(1);
        let fire = self.current_cycle.saturating_add(period);
        self.scheduler.schedule(EventAt::RtcUpdate, fire);
        self.rtc.set_next_update_cycle(fire);
        self.update_next_event_cycle();
    }

    /// (Re)schedules or cancels the RTC periodic event from its rate.
    pub(crate) fn reschedule_rtc_periodic(&mut self) {
        match self.rtc.periodic_period_cycles(self.clocks.cpu_clock_hz) {
            Some(period) => self.scheduler.schedule(
                EventAt::RtcPeriodic,
                self.current_cycle.saturating_add(period.max(1)),
            ),
            None => self.scheduler.cancel(EventAt::RtcPeriodic),
        }
        self.update_next_event_cycle();
    }

    /// Schedules the next VGA frame event one frame period ahead.
    pub(crate) fn schedule_next_vga_frame(&mut self) {
        let period = self
            .vga
            .frame_timing()
            .frame_cycles(self.clocks.cpu_clock_hz);
        self.scheduler
            .schedule(EventAt::VgaFrame, self.current_cycle.saturating_add(period));
        self.update_next_event_cycle();
    }

    /// Computes the live retrace state for input status one reads.
    pub(crate) fn vga_retrace_status(&self) -> RetraceStatus {
        let cycles_into_frame = self.current_cycle - self.last_vsync_start_cycle;
        self.vga
            .frame_timing()
            .retrace_status(cycles_into_frame, self.clocks.cpu_clock_hz)
    }

    /// Resolves the VGA state and renders one frame.
    pub(crate) fn render_frame(&mut self) {
        let resolved = self.vga.resolve();
        let render_mode = match resolved.render_mode {
            DeviceVgaRenderMode::Text => VgaRenderMode::Text,
            DeviceVgaRenderMode::Planar16 => VgaRenderMode::Planar16,
            DeviceVgaRenderMode::Packed256 => VgaRenderMode::Packed256,
            DeviceVgaRenderMode::CgaInterleaved => VgaRenderMode::CgaInterleaved,
            DeviceVgaRenderMode::Mono1bpp => VgaRenderMode::Mono1bpp,
        };
        let inputs = RenderInputsVga {
            vram: self.vga.vram(),
            render_mode,
            blanked: resolved.blanked,
            columns: resolved.columns,
            character_width: resolved.character_width,
            character_height: resolved.character_height,
            scan_doubled: resolved.scan_doubled,
            active_scanlines: resolved.active_scanlines,
            start_address: resolved.start_address,
            row_pitch: resolved.row_pitch,
            address_step: resolved.address_step,
            plane_address_mask: resolved.plane_address_mask,
            map13_from_row_scan: resolved.map13_from_row_scan,
            map14_from_row_scan: resolved.map14_from_row_scan,
            line_compare: resolved.line_compare,
            pel_pan_reset_on_split: resolved.pel_pan_reset_on_split,
            preset_row_scan: resolved.preset_row_scan,
            cursor_address: resolved.cursor_address,
            cursor_start_row: resolved.cursor_start_row,
            cursor_end_row: resolved.cursor_end_row,
            cursor_visible: resolved.cursor_visible,
            blink_enabled: resolved.blink_enabled,
            blink_visible: resolved.blink_visible,
            line_graphics: resolved.line_graphics,
            font_offset_map_a: resolved.font_offset_map_a,
            font_offset_map_b: resolved.font_offset_map_b,
            pel_pan: resolved.pel_pan,
            packed_half_rate: resolved.packed_half_rate,
            border_color: resolved.border_color,
            pens: resolved.pens,
            pens_256: resolved.pens_256,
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

    /// Schedules the next 8042 output-buffer delivery if output is pending.
    pub(crate) fn schedule_kbc_deliver(&mut self) {
        if self.kbc.has_pending_output() {
            let period =
                (u64::from(self.clocks.cpu_clock_hz) * KBC_DELIVER_MICROS / 1_000_000).max(1);
            self.scheduler.schedule(
                EventAt::KbcDeliver,
                self.current_cycle.saturating_add(period),
            );
            self.update_next_event_cycle();
        }
    }

    /// Dispatches all events due at the current cycle and re-arms periodic ones.
    #[inline(never)]
    fn process_events(&mut self) {
        let due = self.scheduler.pop_due_events(self.current_cycle);
        for event in due.iter() {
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
                EventAt::PitChannel0 => {
                    let raise_irq = self.pit.advance_timer0(self.current_cycle);
                    self.reschedule_pit_channel0();
                    if raise_irq {
                        self.pit.channels[0].output = true;
                        self.raise_irq(IRQ_TIMER);
                        if let Some(delay) = self
                            .pit
                            .timer0_high_cycles(self.clocks.cpu_clock_hz, PIT_CLOCK_HZ)
                        {
                            self.scheduler.schedule(
                                EventAt::PitChannel0Low,
                                self.current_cycle.saturating_add(delay),
                            );
                            self.update_next_event_cycle();
                        }
                    }
                }
                EventAt::PitChannel0Low => {
                    self.pit.channels[0].output = false;
                    self.clear_irq(IRQ_TIMER);
                }
                EventAt::RtcUpdate => {
                    if self.rtc.advance_one_second() {
                        self.raise_irq(IRQ_RTC);
                    }
                    self.reschedule_rtc_update();
                }
                EventAt::RtcPeriodic => {
                    if self.rtc.periodic_tick() {
                        self.raise_irq(IRQ_RTC);
                    }
                    self.reschedule_rtc_periodic();
                }
                EventAt::KbcDeliver => {
                    if let Some(true) = self.kbc.deliver_next() {
                        self.raise_irq(IRQ_KEYBOARD);
                    }
                    self.schedule_kbc_deliver();
                }
                EventAt::KeyboardTypematic => {}
                EventAt::VgaFrame => {
                    self.last_vsync_start_cycle = self.current_cycle;
                    self.vga.on_vsync_start();
                    self.render_frame();
                    self.trace_presentation();
                    self.schedule_next_vga_frame();
                }
                EventAt::FdcExecution => self.handle_fdc_execution(),
                EventAt::IdeExecution => self.handle_ide_execution(),
                EventAt::IdeInterrupt => self.handle_ide_interrupt(),
                EventAt::IdeSecondaryExecution => self.handle_ide_secondary_execution(),
                EventAt::IdeSecondaryInterrupt => self.handle_ide_secondary_interrupt(),
                EventAt::Sb16OplTimerA => self.handle_sb16_opl_timer(
                    device::sound_blaster_16::SoundboardSb16Timer::OplTimerA,
                ),
                EventAt::Sb16OplTimerB => self.handle_sb16_opl_timer(
                    device::sound_blaster_16::SoundboardSb16Timer::OplTimerB,
                ),
                EventAt::Sb16DspDma => self.handle_sb16_dma_transfer(),
                EventAt::MpuTimer => self.handle_mpu_timer(),
                EventAt::UartRx => {
                    self.uart_com1.advance_to(self.current_cycle);
                    self.sync_com1_irq();
                    self.reschedule_uart_rx();
                }
                EventAt::FloppyArrival => self.on_floppy_arrival(),
            }
        }
        self.update_next_event_cycle();
    }

    /// Computes the port-0x61 refresh-detect bit from PIT channel 1.
    pub(crate) fn refresh_toggle(&self) -> bool {
        let channel = &self.pit.channels[1];
        let reload = if channel.value == 0 {
            0x1_0000u64
        } else {
            u64::from(channel.value)
        };
        let elapsed_cpu = self.current_cycle.saturating_sub(channel.last_load_cycle);
        let elapsed_pit =
            elapsed_cpu * u64::from(PIT_CLOCK_HZ) / u64::from(self.clocks.cpu_clock_hz).max(1);
        (elapsed_pit / reload) & 1 == 1
    }

    /// Computes the port-0x61 timer-2 output bit.
    pub(crate) fn timer2_output(&self) -> bool {
        if self.timer2_gate {
            self.pit.get_output(
                2,
                self.current_cycle,
                self.clocks.cpu_clock_hz,
                PIT_CLOCK_HZ,
            )
        } else {
            true
        }
    }

    /// Records a POST diagnostic code (port 0x80).
    pub(crate) fn record_post_code(&mut self, code: u8) {
        self.last_post_code = code;
        common::debug!("POST {code:#04X}");
    }

    /// Returns the most recent POST diagnostic code.
    pub fn last_post_code(&self) -> u8 {
        self.last_post_code
    }

    /// Returns one CMOS RAM byte (used by tests and diagnostics).
    pub fn cmos_byte(&self, index: usize) -> u8 {
        self.rtc.cmos[index & 0x7F]
    }

    /// Logs an unhandled read port once.
    pub(crate) fn log_unhandled_read(&mut self, port: u16) {
        let word = (port >> 6) as usize;
        let bit = 1u64 << (port & 0x3F);
        if self.unhandled_read_logged[word] & bit == 0 {
            self.unhandled_read_logged[word] |= bit;
            common::warn!("machine_at: unhandled I/O read from port {port:#06X}");
        }
    }

    /// Logs an unhandled write port once.
    pub(crate) fn log_unhandled_write(&mut self, port: u16, value: u8) {
        let word = (port >> 6) as usize;
        let bit = 1u64 << (port & 0x3F);
        if self.unhandled_write_logged[word] & bit == 0 {
            self.unhandled_write_logged[word] |= bit;
            common::warn!("machine_at: unhandled I/O write to port {port:#06X} value {value:#04X}");
        }
    }

    fn read_byte_for_cpu<const FETCH: bool>(&mut self, address: u32) -> u8 {
        let physical = self.memory.apply_a20(address);
        let value = if (VGA_WINDOW_BASE..UMA_BASE).contains(&physical) {
            if self.memory.ab_internal(physical) {
                self.memory.read_physical(physical)
            } else {
                self.pending_wait_cycles += self.clocks.vga_memory_wait_cycles;
                self.vga
                    .mem_read(physical - VGA_WINDOW_BASE)
                    .unwrap_or(OPEN_BUS_BYTE)
            }
        } else {
            self.memory.read_physical(physical)
        };
        if T::ENABLED {
            let kind = if FETCH {
                TraceAccessKind::Fetch
            } else {
                TraceAccessKind::Read
            };
            self.tracer.trace(
                TraceContext::main_cpu(
                    self.current_cycle,
                    Some(u64::from(self.clocks.cpu_clock_hz)),
                ),
                TraceEvent::access(
                    TraceAddressSpace::MAIN_MEMORY,
                    kind,
                    u64::from(physical),
                    TraceAccessWidth::Byte,
                    Some(u64::from(value)),
                    true,
                ),
            );
        }
        value
    }

    /// Reads one word while preserving data-read or instruction-fetch identity.
    fn read_word_for_cpu<const FETCH: bool>(&mut self, address: u32) -> u16 {
        let physical = self.memory.apply_a20(address);
        if let Some(value) = self.memory.read_ram_word(physical) {
            if T::ENABLED {
                let kind = if FETCH {
                    TraceAccessKind::Fetch
                } else {
                    TraceAccessKind::Read
                };
                self.tracer.trace(
                    TraceContext::main_cpu(
                        self.current_cycle,
                        Some(u64::from(self.clocks.cpu_clock_hz)),
                    ),
                    TraceEvent::access(
                        TraceAddressSpace::MAIN_MEMORY,
                        kind,
                        u64::from(physical),
                        TraceAccessWidth::Word,
                        Some(u64::from(value)),
                        true,
                    ),
                );
            }
            return value;
        }
        let low = self.read_byte_for_cpu::<FETCH>(address) as u16;
        let high = self.read_byte_for_cpu::<FETCH>(address.wrapping_add(1)) as u16;
        low | (high << 8)
    }

    /// Reads one doubleword while preserving data-read or instruction-fetch identity.
    fn read_dword_for_cpu<const FETCH: bool>(&mut self, address: u32) -> u32 {
        let physical = self.memory.apply_a20(address);
        if let Some(value) = self.memory.read_ram_dword(physical) {
            if T::ENABLED {
                let kind = if FETCH {
                    TraceAccessKind::Fetch
                } else {
                    TraceAccessKind::Read
                };
                self.tracer.trace(
                    TraceContext::main_cpu(
                        self.current_cycle,
                        Some(u64::from(self.clocks.cpu_clock_hz)),
                    ),
                    TraceEvent::access(
                        TraceAddressSpace::MAIN_MEMORY,
                        kind,
                        u64::from(physical),
                        TraceAccessWidth::Dword,
                        Some(u64::from(value)),
                        true,
                    ),
                );
            }
            return value;
        }
        let low = self.read_word_for_cpu::<FETCH>(address) as u32;
        let high = self.read_word_for_cpu::<FETCH>(address.wrapping_add(2)) as u32;
        low | (high << 16)
    }

    /// Reads one byte of physical memory without device side effects, for
    /// inspection. The VGA window and other MMIO read as physical DRAM or open
    /// bus rather than performing a device access.
    pub fn peek_byte(&self, physical_address: u32) -> u8 {
        self.memory.read_physical(physical_address)
    }

    /// Writes one byte through the physical memory decode without device side
    /// effects, for mutation. Writes to read-only regions are dropped.
    pub fn poke_byte(&mut self, physical_address: u32, value: u8) {
        self.memory.write_physical(physical_address, value);
    }
}

impl<T: TraceSink> Bus for AtBus<T> {
    fn read_byte(&mut self, address: u32) -> u8 {
        self.read_byte_for_cpu::<false>(address)
    }

    fn fetch_opcode_byte(&mut self, address: u32) -> u8 {
        self.read_byte_for_cpu::<true>(address)
    }

    fn fetch_opcode_word(&mut self, address: u32) -> u16 {
        self.read_word_for_cpu::<true>(address)
    }

    fn fetch_opcode_dword(&mut self, address: u32) -> u32 {
        self.read_dword_for_cpu::<true>(address)
    }

    fn write_byte(&mut self, address: u32, value: u8) {
        let physical = self.memory.apply_a20(address);
        if (VGA_WINDOW_BASE..UMA_BASE).contains(&physical) {
            if self.memory.ab_internal(physical) {
                self.memory.write_physical(physical, value);
            } else {
                self.pending_wait_cycles += self.clocks.vga_memory_wait_cycles;
                self.vga.mem_write(physical - VGA_WINDOW_BASE, value);
            }
        } else {
            self.memory.write_physical(physical, value);
        }
        if T::ENABLED {
            self.tracer.trace(
                TraceContext::main_cpu(
                    self.current_cycle,
                    Some(u64::from(self.clocks.cpu_clock_hz)),
                ),
                TraceEvent::access(
                    TraceAddressSpace::MAIN_MEMORY,
                    TraceAccessKind::Write,
                    u64::from(physical),
                    TraceAccessWidth::Byte,
                    Some(u64::from(value)),
                    true,
                ),
            );
        }
    }

    fn read_word(&mut self, address: u32) -> u16 {
        self.read_word_for_cpu::<false>(address)
    }

    fn read_dword(&mut self, address: u32) -> u32 {
        self.read_dword_for_cpu::<false>(address)
    }

    fn write_word(&mut self, address: u32, value: u16) {
        let physical = self.memory.apply_a20(address);
        if self.memory.write_ram_word(physical, value) {
            if T::ENABLED {
                self.tracer.trace(
                    TraceContext::main_cpu(
                        self.current_cycle,
                        Some(u64::from(self.clocks.cpu_clock_hz)),
                    ),
                    TraceEvent::access(
                        TraceAddressSpace::MAIN_MEMORY,
                        TraceAccessKind::Write,
                        u64::from(physical),
                        TraceAccessWidth::Word,
                        Some(u64::from(value)),
                        true,
                    ),
                );
            }
            return;
        }
        self.write_byte(address, value as u8);
        self.write_byte(address.wrapping_add(1), (value >> 8) as u8);
    }

    fn write_dword(&mut self, address: u32, value: u32) {
        let physical = self.memory.apply_a20(address);
        if self.memory.write_ram_dword(physical, value) {
            if T::ENABLED {
                self.tracer.trace(
                    TraceContext::main_cpu(
                        self.current_cycle,
                        Some(u64::from(self.clocks.cpu_clock_hz)),
                    ),
                    TraceEvent::access(
                        TraceAddressSpace::MAIN_MEMORY,
                        TraceAccessKind::Write,
                        u64::from(physical),
                        TraceAccessWidth::Dword,
                        Some(u64::from(value)),
                        true,
                    ),
                );
            }
            return;
        }
        self.write_word(address, value as u16);
        self.write_word(address.wrapping_add(2), (value >> 16) as u16);
    }

    fn io_read_byte(&mut self, port: u16) -> u8 {
        self.pending_wait_cycles += self.clocks.io_8bit_wait_cycles;
        let (value, handled) = self.io_read(port);
        if T::ENABLED {
            self.tracer.trace(
                TraceContext::main_cpu(
                    self.current_cycle,
                    Some(u64::from(self.clocks.cpu_clock_hz)),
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
        self.pending_wait_cycles += self.clocks.io_8bit_wait_cycles;
        let handled = self.io_write(port, value);
        if T::ENABLED {
            self.tracer.trace(
                TraceContext::main_cpu(
                    self.current_cycle,
                    Some(u64::from(self.clocks.cpu_clock_hz)),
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

    fn io_read_word(&mut self, port: u16) -> u16 {
        // The IDE data register transfers a full 16-bit word per access;
        // splitting it into byte reads would consume two buffer bytes and
        // spill into the error register.
        if port == 0x01F0 {
            self.pending_wait_cycles += self.clocks.io_16bit_wait_cycles;
            let value = self.ide_read_data_word();
            if T::ENABLED {
                self.tracer.trace(
                    TraceContext::main_cpu(
                        self.current_cycle,
                        Some(u64::from(self.clocks.cpu_clock_hz)),
                    ),
                    TraceEvent::access(
                        TraceAddressSpace::MAIN_IO,
                        TraceAccessKind::Read,
                        u64::from(port),
                        TraceAccessWidth::Word,
                        Some(u64::from(value)),
                        true,
                    ),
                );
            }
            return value;
        }
        if port == 0x0170 {
            self.pending_wait_cycles += self.clocks.io_16bit_wait_cycles;
            let value = self.ide_secondary_read_data_word();
            if T::ENABLED {
                self.tracer.trace(
                    TraceContext::main_cpu(
                        self.current_cycle,
                        Some(u64::from(self.clocks.cpu_clock_hz)),
                    ),
                    TraceEvent::access(
                        TraceAddressSpace::MAIN_IO,
                        TraceAccessKind::Read,
                        u64::from(port),
                        TraceAccessWidth::Word,
                        Some(u64::from(value)),
                        true,
                    ),
                );
            }
            return value;
        }
        let low = self.io_read_byte(port) as u16;
        let high = self.io_read_byte(port.wrapping_add(1)) as u16;
        low | (high << 8)
    }

    fn io_write_word(&mut self, port: u16, value: u16) {
        if port == 0x01F0 {
            self.pending_wait_cycles += self.clocks.io_16bit_wait_cycles;
            self.ide_write_data_word(value);
            if T::ENABLED {
                self.tracer.trace(
                    TraceContext::main_cpu(
                        self.current_cycle,
                        Some(u64::from(self.clocks.cpu_clock_hz)),
                    ),
                    TraceEvent::access(
                        TraceAddressSpace::MAIN_IO,
                        TraceAccessKind::Write,
                        u64::from(port),
                        TraceAccessWidth::Word,
                        Some(u64::from(value)),
                        true,
                    ),
                );
            }
            return;
        }
        if port == 0x0170 {
            self.pending_wait_cycles += self.clocks.io_16bit_wait_cycles;
            self.ide_secondary_write_data_word(value);
            if T::ENABLED {
                self.tracer.trace(
                    TraceContext::main_cpu(
                        self.current_cycle,
                        Some(u64::from(self.clocks.cpu_clock_hz)),
                    ),
                    TraceEvent::access(
                        TraceAddressSpace::MAIN_IO,
                        TraceAccessKind::Write,
                        u64::from(port),
                        TraceAccessWidth::Word,
                        Some(u64::from(value)),
                        true,
                    ),
                );
            }
            return;
        }
        self.io_write_byte(port, value as u8);
        self.io_write_byte(port.wrapping_add(1), (value >> 8) as u8);
    }

    fn drain_wait_cycles(&mut self) -> i64 {
        core::mem::take(&mut self.pending_wait_cycles)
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
                    Some(u64::from(self.clocks.cpu_clock_hz)),
                ),
                TraceEvent::interrupt(
                    trace_id::controller::AT_PIC,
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

    fn signal_fpu_error(&mut self) {
        self.fpu_busy_latch = true;
        self.raise_irq(IRQ_FPU);
    }

    fn reset_pending(&self) -> bool {
        self.cpu_reset_pending
    }

    fn cpu_should_yield(&self) -> bool {
        T::ENABLED && self.tracer.yield_requested() || self.bios.take_yield_requested()
    }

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
}

#[cfg(test)]
mod tests {
    use common::{
        Bus, CdAudioState, DriveActivity, NoTrace, TraceAccess, TraceAccessKind, TraceAccessWidth,
        TraceContext, TraceEvent, TraceInterrupt, TraceInterruptAction, TraceSink,
        temporary::TemporaryFile,
    };
    use device::{
        beeper::Beeper,
        cdrom::CdImage,
        disk::HddImage,
        floppy::FloppyImage,
        opn_fm::{OpnChip, Ymf262},
    };
    use step_synthesis::{Clock, Delay, LevelSource, Rate, StereoMixer};
    use test_support::{
        fm::{OPL_HOLD, OPL_MUTE, OPL_TONE, OPL_UNMUTE},
        sound::{
            assert_close, assert_common_delay, rise_frame, sine_counts, sine_level_and_distortion,
            step_delay, stream_edge,
        },
    };

    use super::AtBus;
    use crate::{config::PIT_CLOCK_HZ, rom::LoadedRoms, scheduler::EventAt};

    #[derive(Default)]
    struct AccessTrace {
        kinds: Vec<TraceAccessKind>,
        accesses: Vec<TraceAccess>,
        scheduled_contexts: Vec<TraceContext>,
        interrupts: Vec<(TraceContext, TraceInterrupt)>,
    }

    impl TraceSink for AccessTrace {
        fn trace(&mut self, context: TraceContext, event: TraceEvent<'_>) {
            match event {
                TraceEvent::Access(access) => {
                    self.kinds.push(access.kind);
                    self.accesses.push(access);
                }
                TraceEvent::Scheduled { .. } => self.scheduled_contexts.push(context),
                TraceEvent::Interrupt(interrupt) => self.interrupts.push((context, interrupt)),
                _ => {}
            }
        }
    }

    fn traced_bus() -> AtBus<AccessTrace> {
        let roms = LoadedRoms {
            system_bios: vec![0; 0x1_0000],
            vga_bios: vec![0; 0x8000],
            hle: false,
        };
        AtBus::new_with_trace_sink(66_000_000, 0x10_0000, roms, 48_000, AccessTrace::default())
    }

    #[test]
    fn opcode_fetch_is_distinct_from_data_read() {
        let mut bus = traced_bus();

        Bus::read_byte(&mut bus, 0);
        Bus::fetch_opcode_byte(&mut bus, 1);

        assert_eq!(
            bus.tracer().kinds,
            [TraceAccessKind::Read, TraceAccessKind::Fetch]
        );
    }

    #[test]
    fn wide_opcode_fetches_keep_ram_transaction_width() {
        let mut bus = traced_bus();

        Bus::fetch_opcode_word(&mut bus, 0);
        Bus::fetch_opcode_dword(&mut bus, 4);

        assert_eq!(bus.tracer().accesses.len(), 2);
        assert_eq!(bus.tracer().accesses[0].kind, TraceAccessKind::Fetch);
        assert_eq!(bus.tracer().accesses[0].width, TraceAccessWidth::Word);
        assert_eq!(bus.tracer().accesses[1].kind, TraceAccessKind::Fetch);
        assert_eq!(bus.tracer().accesses[1].width, TraceAccessWidth::Dword);
    }

    #[test]
    fn unhandled_io_emits_one_access_with_open_bus_value() {
        let mut bus = traced_bus();

        assert_eq!(Bus::io_read_byte(&mut bus, 0x1234), 0xFF);
        Bus::io_write_byte(&mut bus, 0x1235, 0x66);

        assert_eq!(bus.tracer().accesses.len(), 2);
        assert_eq!(bus.tracer().accesses[0].value, Some(0xFF));
        assert!(!bus.tracer().accesses[0].handled);
        assert_eq!(bus.tracer().accesses[1].value, Some(0x66));
        assert!(!bus.tracer().accesses[1].handled);
    }

    #[test]
    fn scheduler_context_has_explicit_source_and_clock() {
        let mut bus = traced_bus();
        bus.scheduler.schedule(EventAt::KbcDeliver, 7);
        bus.next_event_cycle = 7;

        Bus::set_current_cycle(&mut bus, 7);

        assert_eq!(bus.tracer().scheduled_contexts.len(), 1);
        assert_eq!(
            bus.tracer().scheduled_contexts[0],
            TraceContext::scheduler_main(7, Some(66_000_000))
        );
    }

    #[test]
    fn duplicate_irq_updates_trace_only_transitions() {
        let mut bus = traced_bus();

        bus.raise_irq(5);
        bus.raise_irq(5);
        bus.clear_irq(5);
        bus.clear_irq(5);

        assert_eq!(bus.tracer().interrupts.len(), 2);
        assert_eq!(bus.tracer().interrupts[0].1.line, Some(5));
        assert_eq!(
            bus.tracer().interrupts[0].1.action,
            TraceInterruptAction::Assert
        );
        assert_eq!(bus.tracer().interrupts[1].1.line, Some(5));
        assert_eq!(
            bus.tracer().interrupts[1].1.action,
            TraceInterruptAction::Clear
        );
    }

    #[test]
    fn slave_interrupt_acknowledgement_preserves_global_line() {
        let mut bus = traced_bus();
        bus.pic.write_port0(0, 0x11);
        bus.pic.write_port2(0, 0x08);
        bus.pic.write_port2(0, 0x04);
        bus.pic.write_port2(0, 0x01);
        bus.pic.write_port2(0, 0x00);
        bus.pic.write_port0(1, 0x11);
        bus.pic.write_port2(1, 0x70);
        bus.pic.write_port2(1, 0x02);
        bus.pic.write_port2(1, 0x01);
        bus.pic.write_port2(1, 0x00);
        bus.pic.set_irq(12);

        let vector = Bus::acknowledge_irq(&mut bus);

        assert_eq!(bus.tracer().interrupts.len(), 1);
        let (context, interrupt) = bus.tracer().interrupts[0];
        assert_eq!(context, TraceContext::main_cpu(0, Some(66_000_000)));
        assert_eq!(interrupt.line, Some(12));
        assert_eq!(interrupt.vector, Some(u32::from(vector)));
    }

    struct DisabledPanicTrace;

    impl TraceSink for DisabledPanicTrace {
        const ENABLED: bool = false;

        fn trace(&mut self, _context: TraceContext, _event: TraceEvent<'_>) {
            panic!("disabled tracing callback was invoked");
        }
    }

    #[test]
    fn disabled_sink_is_never_called() {
        let roms = LoadedRoms {
            system_bios: vec![0; 0x1_0000],
            vga_bios: vec![0; 0x8000],
            hle: false,
        };
        let mut bus =
            AtBus::new_with_trace_sink(66_000_000, 0x10_0000, roms, 48_000, DisabledPanicTrace);
        Bus::read_byte(&mut bus, 0);
        Bus::fetch_opcode_dword(&mut bus, 1);
        Bus::io_read_byte(&mut bus, 0x1234);
        Bus::io_write_byte(&mut bus, 0x1235, 0x66);
        bus.scheduler.schedule(EventAt::KbcDeliver, 7);
        bus.next_event_cycle = 7;
        Bus::set_current_cycle(&mut bus, 7);
        bus.trace_presentation();
    }

    fn plain_bus() -> AtBus<NoTrace> {
        let roms = LoadedRoms {
            system_bios: vec![0; 0x1_0000],
            vga_bios: vec![0; 0x8000],
            hle: false,
        };
        AtBus::new(50_000_000, 0x10_0000, roms, 48_000)
    }

    fn floppy_1440k() -> FloppyImage {
        FloppyImage::from_img_bytes(&vec![0x5A; 1_474_560]).expect("valid 1.44 MB image")
    }

    fn one_cylinder_hdd() -> HddImage {
        HddImage::from_at_flat(vec![0; 16 * 63 * 512]).expect("valid AT flat image")
    }

    fn data_disc() -> CdImage {
        let cue = "FILE \"data.bin\" BINARY\n  TRACK 01 MODE1/2048\n    INDEX 01 00:00:00\n";
        CdImage::from_cue(cue, vec![0; 2048 * 100]).expect("valid data disc")
    }

    fn audio_disc() -> CdImage {
        let cue = "FILE \"audio.bin\" BINARY\n  TRACK 01 AUDIO\n    INDEX 01 00:00:00\n";
        CdImage::from_cue(cue, vec![0x11; 2352 * 100]).expect("valid audio disc")
    }

    /// Runs the bus until its next event.
    fn run_to_next_event(bus: &mut AtBus<NoTrace>) {
        let next = bus.next_event_cycle().expect("an event is scheduled");
        Bus::set_current_cycle(bus, next.max(bus.current_cycle + 1));
    }

    /// Releases the FDC reset with drive 0 selected at 500 kbps and ends the
    /// reset polling.
    fn start_floppy_controller(bus: &mut AtBus<NoTrace>) {
        Bus::io_write_byte(bus, 0x3F2, 0x1C);
        Bus::io_write_byte(bus, 0x3F7, 0x00);
        bus.finish_fdc_reset_polling();
    }

    /// Programs DMA channel 2 with `dma_mode` for one 512-byte sector at
    /// 0x9000, writes the FDC `command` bytes, runs the bus until the result phase
    /// and returns the result bytes.
    fn run_floppy_command(bus: &mut AtBus<NoTrace>, dma_mode: u8, command: &[u8]) -> Vec<u8> {
        for (port, value) in [
            (0x0B, dma_mode),
            (0x0A, 0x02),
            (0x0C, 0x00),
            (0x04, 0x00),
            (0x04, 0x90),
            (0x05, 0xFF),
            (0x05, 0x01),
            (0x81, 0x00),
            (0xD4, 0x00),
        ] {
            Bus::io_write_byte(bus, port, value);
        }
        for &byte in command {
            Bus::io_write_byte(bus, 0x3F5, byte);
        }
        while Bus::io_read_byte(bus, 0x3F4) & 0xC0 != 0xC0 {
            run_to_next_event(bus);
        }
        let mut result = Vec::new();
        while Bus::io_read_byte(bus, 0x3F4) & 0xC0 == 0xC0 {
            result.push(Bus::io_read_byte(bus, 0x3F5));
        }
        result
    }

    /// Sets up a one-sector transfer at LBA `lba` of drive 0 and writes
    /// the ATA `command`.
    fn issue_hard_disk_command(bus: &mut AtBus<NoTrace>, command: u8, lba: u8) {
        for (port, value) in [
            (0x1F6, 0xE0),
            (0x1F2, 0x01),
            (0x1F3, lba),
            (0x1F4, 0x00),
            (0x1F5, 0x00),
            (0x1F7, command),
        ] {
            Bus::io_write_byte(bus, port, value);
        }
    }

    /// Sends a PACKET command with the 12-byte `cdb` and reads `word_count`
    /// response words.
    fn run_packet(bus: &mut AtBus<NoTrace>, cdb: [u8; 12], word_count: usize) {
        Bus::io_write_byte(bus, 0x174, 0xFE);
        Bus::io_write_byte(bus, 0x175, 0xFF);
        Bus::io_write_byte(bus, 0x177, 0xA0);
        for pair in cdb.as_chunks::<2>().0 {
            Bus::io_write_word(bus, 0x170, u16::from_le_bytes(*pair));
        }
        for _ in 0..word_count {
            Bus::io_read_word(bus, 0x170);
        }
    }

    /// Reads the INQUIRY response, which clears the media change attention.
    fn clear_media_attention(bus: &mut AtBus<NoTrace>) {
        run_packet(bus, [0x12, 0, 0, 0, 36, 0, 0, 0, 0, 0, 0, 0], 18);
    }

    #[test]
    fn controller_floppy_transfers_report_floppy_activity() {
        let mut bus = plain_bus();
        bus.insert_floppy(0, floppy_1440k(), None)
            .expect("insert succeeds");
        start_floppy_controller(&mut bus);
        assert!(bus.take_drive_activity().is_idle());

        let result = run_floppy_command(&mut bus, 0x46, &[0x46, 0x00, 0, 0, 1, 2, 1, 0x1B, 0xFF]);
        assert_eq!(result[..3], [0x00, 0x00, 0x00]);
        assert_eq!(Bus::read_byte(&mut bus, 0x91FF), 0x5A);
        assert_eq!(
            bus.take_drive_activity(),
            DriveActivity {
                floppy: true,
                ..DriveActivity::default()
            }
        );
        assert!(bus.take_drive_activity().is_idle());

        for offset in 0..512 {
            Bus::write_byte(&mut bus, 0x9000 + offset, 0x6B);
        }
        let result = run_floppy_command(&mut bus, 0x4A, &[0x45, 0x00, 0, 0, 1, 2, 1, 0x1B, 0xFF]);
        assert_eq!(result[..3], [0x00, 0x00, 0x00]);
        assert!(bus.take_drive_activity().floppy);
        assert_eq!(
            bus.fdc
                .drive(0)
                .unwrap()
                .sector_at_index(0, 0)
                .unwrap()
                .data[0],
            0x6B
        );
    }

    #[test]
    fn controller_floppy_scan_and_format_report_floppy_activity() {
        let mut bus = plain_bus();
        bus.insert_floppy(0, floppy_1440k(), None)
            .expect("insert succeeds");
        start_floppy_controller(&mut bus);
        for offset in 0..512 {
            Bus::write_byte(&mut bus, 0x9000 + offset, 0x5A);
        }

        let result = run_floppy_command(&mut bus, 0x4A, &[0x51, 0x00, 0, 0, 1, 2, 1, 0x1B, 0x01]);
        assert_eq!(result[..2], [0x00, 0x00]);
        assert!(bus.take_drive_activity().floppy);

        for (offset, byte) in [0u8, 0, 1, 2].into_iter().enumerate() {
            Bus::write_byte(&mut bus, 0x9000 + offset as u32, byte);
        }
        let result = run_floppy_command(&mut bus, 0x4A, &[0x4D, 0x00, 2, 1, 0x54, 0xF6]);
        assert_eq!(result[..2], [0x00, 0x00]);
        assert!(bus.take_drive_activity().floppy);
        assert_eq!(
            bus.fdc
                .drive(0)
                .unwrap()
                .sector_at_index(0, 0)
                .unwrap()
                .data[0],
            0xF6
        );
    }

    #[test]
    fn floppy_read_id_and_seek_report_no_activity() {
        let mut bus = plain_bus();
        bus.insert_floppy(0, floppy_1440k(), None)
            .expect("insert succeeds");
        start_floppy_controller(&mut bus);

        let result = run_floppy_command(&mut bus, 0x46, &[0x4A, 0x00]);
        assert_eq!(result[..3], [0x00, 0x00, 0x00]);
        for byte in [0x0F, 0x00, 5] {
            Bus::io_write_byte(&mut bus, 0x3F5, byte);
        }
        while !bus.fdc.interrupt_requested() {
            run_to_next_event(&mut bus);
        }
        assert_eq!(bus.fdc.chip().state.drive_cylinder[0], 5);
        assert!(bus.take_drive_activity().is_idle());
    }

    #[test]
    fn controller_hard_disk_transfers_report_hard_disk_activity() {
        let mut bus = plain_bus();
        bus.insert_hdd(0, one_cylinder_hdd(), None)
            .expect("insert succeeds");
        assert!(bus.take_drive_activity().is_idle());

        issue_hard_disk_command(&mut bus, 0xEC, 0);
        for _ in 0..256 {
            Bus::io_read_word(&mut bus, 0x1F0);
        }
        assert!(bus.take_drive_activity().is_idle());

        issue_hard_disk_command(&mut bus, 0x20, 3);
        for _ in 0..256 {
            Bus::io_read_word(&mut bus, 0x1F0);
        }
        assert_eq!(
            bus.take_drive_activity(),
            DriveActivity {
                hard_disk: true,
                ..DriveActivity::default()
            }
        );

        issue_hard_disk_command(&mut bus, 0x30, 3);
        for _ in 0..256 {
            Bus::io_write_word(&mut bus, 0x1F0, 0xA55A);
        }
        assert!(bus.take_drive_activity().hard_disk);
        assert!(bus.take_drive_activity().is_idle());
    }

    #[test]
    fn atapi_data_reads_report_cdrom_activity() {
        let mut bus = plain_bus();
        bus.insert_cdrom(data_disc()).expect("insert succeeds");
        clear_media_attention(&mut bus);
        run_packet(&mut bus, [0x25, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0], 4);
        run_packet(&mut bus, [0x43, 0, 0, 0, 0, 0, 0, 0, 12, 0, 0, 0], 6);
        assert!(bus.take_drive_activity().is_idle());

        run_packet(&mut bus, [0x28, 0, 0, 0, 0, 16, 0, 0, 1, 0, 0, 0], 1024);
        assert_eq!(
            bus.take_drive_activity(),
            DriveActivity {
                cdrom: true,
                ..DriveActivity::default()
            }
        );
        assert!(bus.take_drive_activity().is_idle());
    }

    #[test]
    fn cd_audio_playback_reports_no_activity() {
        let mut bus = plain_bus();
        bus.insert_cdrom(audio_disc()).expect("insert succeeds");
        clear_media_attention(&mut bus);

        run_packet(&mut bus, [0x45, 0, 0, 0, 0, 0, 0, 0, 50, 0, 0, 0], 0);
        assert_eq!(
            bus.cd_audio_status().expect("disc inserted").state,
            CdAudioState::Playing
        );
        bus.set_current_cycle(1_000_000);
        bus.generate_audio_samples(1.0, &mut [0.0; 4_096]);
        assert!(bus.take_drive_activity().is_idle());
    }

    #[test]
    fn cd_audio_plays_in_time_and_ends_without_a_collection_of_the_audio() {
        const START_CYCLE: u64 = 1_234_567;
        const CYCLES_PER_SECOND: u64 = 50_000_000;
        let mut bus = plain_bus();
        bus.insert_cdrom(audio_disc()).expect("insert succeeds");
        clear_media_attention(&mut bus);
        bus.set_current_cycle(START_CYCLE);
        run_packet(&mut bus, [0x45, 0, 0, 0, 0, 10, 0, 0, 75, 0, 0, 0], 0);
        assert_eq!(bus.current_cycle, START_CYCLE);

        let mut left = Vec::new();
        play_cycles(&mut bus, CYCLES_PER_SECOND / 40, &mut left);
        // The edge of the level lies half a sample period before the first sample.
        let expected = (START_CYCLE as f64 / CYCLES_PER_SECOND as f64 - 0.5 / 44_100.0) * 48_000.0;
        let rise = rise_frame(&left, f64::from(0x1111) / 32_768.0, 47);
        assert!((rise - expected).abs() < 0.05, "{rise} {expected}");

        for (cycle, state, sector) in [
            (CYCLES_PER_SECOND / 2, CdAudioState::Playing, 47),
            (CYCLES_PER_SECOND - 100, CdAudioState::Playing, 84),
            (CYCLES_PER_SECOND + 100, CdAudioState::Stopped, 85),
        ] {
            bus.set_current_cycle(START_CYCLE + cycle);
            let status = bus.cd_audio_status().expect("disc inserted");
            assert_eq!((status.state, status.current_lba), (state, sector));
            assert_eq!((status.start_lba, status.end_lba), (10, 85));
        }
    }

    #[test]
    fn restored_bus_continues_the_cd_audio_for_every_block_split() {
        let mut bus = plain_bus();
        bus.insert_cdrom(audio_disc()).expect("insert succeeds");
        clear_media_attention(&mut bus);
        run_packet(&mut bus, [0x45, 0, 0, 0, 0, 10, 0, 0, 20, 0, 0, 0], 0);
        play_cycles(&mut bus, 1_000_000, &mut Vec::new());
        bus.set_current_cycle(1_300_000);
        let mut outputs = [1, 13, 200].map(|blocks| {
            let state = bus.capture_runtime_state().expect("the state is captured");
            let mut frames = Vec::new();
            for _ in 0..blocks {
                play_cycles(&mut bus, 15_600_000 / blocks, &mut frames);
            }
            bus.restore_runtime_state(state)
                .expect("the state is restored");
            frames
        });
        let [expected, others @ ..] = &mut outputs;
        assert!(expected.iter().any(|sample| *sample > 0.1));
        for output in others {
            assert_close(output, expected, 1e-5);
        }
    }

    #[test]
    fn media_handling_and_state_report_no_activity() {
        let floppy_file = TemporaryFile::new("at_access", "floppy.img", &vec![0x5A; 1_474_560]);
        let hdd_file = TemporaryFile::new("at_access", "disk.hdd", &vec![0; 16 * 63 * 512]);
        let mut bus = plain_bus();
        bus.insert_floppy(0, floppy_1440k(), Some(floppy_file.path().to_path_buf()))
            .expect("insert succeeds");
        bus.insert_hdd(0, one_cylinder_hdd(), Some(hdd_file.path().to_path_buf()))
            .expect("insert succeeds");
        bus.insert_cdrom(data_disc()).expect("insert succeeds");
        assert!(bus.fdc.write_sector_at(0, 0, 0, &[0x22; 512], false));
        assert!(bus.ide.write_sector(0, 1, &[0x33; 512]));
        assert!(!bus.take_drive_activity().is_idle());

        let state = bus
            .capture_runtime_state()
            .expect("capture of the bus state");
        bus.restore_runtime_state(state)
            .expect("restore of the bus state");
        bus.flush_floppies().expect("flush succeeds");
        bus.flush_hdds().expect("flush succeeds");
        bus.eject_floppy(0);
        bus.eject_cdrom();

        assert!(bus.take_drive_activity().is_idle());
    }

    /// Plays 10000 uneven audio steps and checks that no output frame is lost.
    fn assert_frames_follow_the_elapsed_time(create_bus: impl Fn() -> AtBus<NoTrace>) {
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
        assert_frames_follow_the_elapsed_time(plain_bus);
    }

    /// Reload value of the tone, about 1 kHz to 2 kHz.
    const TONE_RELOAD: u16 = 1193;

    /// Starts the tone of the beeper.
    fn start_tone(bus: &mut AtBus<NoTrace>) {
        let [low, high] = TONE_RELOAD.to_le_bytes();
        Bus::io_write_byte(bus, 0x43, 0xB6);
        Bus::io_write_byte(bus, 0x42, low);
        Bus::io_write_byte(bus, 0x42, high);
        Bus::io_write_byte(bus, 0x61, 0x03);
    }

    /// Closes the gate of the beeper.
    fn stop_tone(bus: &mut AtBus<NoTrace>) {
        Bus::io_write_byte(bus, 0x61, 0x00);
    }

    #[test]
    fn beeper_changes_take_effect_at_their_cycle() {
        const START_CYCLE: u64 = 12_345;
        const STOP_CYCLE: u64 = 123_457;
        const END_CYCLE: u64 = 150_001;
        let mut bus = plain_bus();
        let mut beeper = Beeper::new(bus.beeper.kind(), bus.cycle_clock, PIT_CLOCK_HZ);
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

    /// Runs `bus` for `cycles` and appends the left channel of its sound to `frames`.
    fn play_cycles(bus: &mut AtBus<NoTrace>, cycles: u64, frames: &mut Vec<f32>) {
        bus.set_current_cycle(bus.current_cycle + cycles);
        let mut output = vec![0.0; 1 << 16];
        let count = bus.generate_audio_samples(1.0, &mut output);
        frames.extend(output[..count].iter().step_by(2));
    }

    #[test]
    fn speaker_bit_makes_a_sound_with_a_closed_timer_gate() {
        const HALF_PERIOD_CYCLES: u64 = 25_000;
        let mut bus = plain_bus();
        let mut frames = Vec::new();
        for _ in 0..500 {
            for port_b in [0x02, 0x00] {
                Bus::io_write_byte(&mut bus, 0x61, port_b);
                play_cycles(&mut bus, HALF_PERIOD_CYCLES, &mut frames);
            }
        }
        // The capacitor is charged after 0.25 s.
        for period in frames[12_000..].as_chunks::<48>().0 {
            let high = period.iter().filter(|sample| **sample > 0.4).count();
            let low = period.iter().filter(|sample| **sample < -0.4).count();
            assert!((22..=24).contains(&high) && (22..=24).contains(&low));
        }
    }

    #[test]
    fn rising_timer_gate_restarts_the_tone() {
        const CYCLES_PER_MILLISECOND: u64 = 50_000;
        // The period is 8.4 ms and the output is low from 4.2 ms on.
        let mut bus = plain_bus();
        let mut frames = Vec::new();
        for (port, value) in [(0x43, 0xB6), (0x42, 0x10), (0x42, 0x27), (0x61, 0x03)] {
            Bus::io_write_byte(&mut bus, port, value);
        }
        play_cycles(&mut bus, 6 * CYCLES_PER_MILLISECOND, &mut frames);
        Bus::io_write_byte(&mut bus, 0x61, 0x02);
        play_cycles(&mut bus, CYCLES_PER_MILLISECOND, &mut frames);
        Bus::io_write_byte(&mut bus, 0x61, 0x03);
        let mut outputs = Vec::new();
        for _ in 0..12 {
            play_cycles(&mut bus, CYCLES_PER_MILLISECOND, &mut frames);
            outputs.push(Bus::io_read_byte(&mut bus, 0x61) & 0x20 != 0);
        }
        // The sound has a delay of 47 frames.
        for (index, output) in outputs.iter().enumerate().take(10) {
            let expected = if *output { 0.5 } else { -0.5 };
            let sample = frames[(8 + index) * 48 + 47];
            assert!((sample - expected).abs() < 0.01, "{index}: {sample}");
        }
        assert_eq!(
            outputs[..8],
            [true, true, true, true, false, false, false, false]
        );
    }

    #[test]
    fn speaker_bit_that_stays_set_is_silent() {
        let mut bus = plain_bus();
        let mut frames = Vec::new();
        start_tone(&mut bus);
        play_cycles(&mut bus, 1_000_000, &mut frames);
        Bus::io_write_byte(&mut bus, 0x61, 0x02);
        for _ in 0..40 {
            play_cycles(&mut bus, 1_000_000, &mut frames);
        }
        assert!(frames.iter().all(|sample| sample.abs() < 0.6));
        assert!(frames[24_000..].iter().all(|sample| *sample == 0.0));
    }

    /// Opens the gate of the beeper after `writes` to I/O ports and returns the left channel of
    /// the sound.
    fn beeper_frames(writes: &[(u16, u8)], count: usize) -> Vec<f32> {
        let mut bus = plain_bus();
        for &(port, value) in writes.iter().chain(&[(0x61, 0x03)]) {
            Bus::io_write_byte(&mut bus, port, value);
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
            (0xB6, 0x0000, 65_536),
            (0xB4, 0x0000, 65_536),
            (0xB7, 0x0000, 10_000),
            (0xB7, 0x4000, 4_000),
        ] {
            let [low, high] = u16::to_le_bytes(count);
            let writes = [(0x43, control), (0x42, low), (0x42, high)];
            // The sound has a delay of 47 frames.
            let quarter_frame = |quarter: u64| {
                (quarter * period_ticks * 12_000 / u64::from(PIT_CLOCK_HZ)) as usize + 47
            };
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
    fn beeper_without_a_valid_count_is_silent() {
        let one = [(0x43, 0xB6), (0x42, 0x01), (0x42, 0x00)];
        for writes in [&[][..], &one[..]] {
            let frames = beeper_frames(writes, 4_800);
            assert!(frames.iter().all(|sample| *sample == 0.0), "{writes:?}");
        }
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
    fn stream_of_counts_plays_a_sine_wave() {
        const AMPLITUDE: f64 = 28.0;
        // Mode 1 starts a pulse with the rising timer gate.
        for (control, mode) in [(0x90, 0), (0x92, 1)] {
            let mut bus = plain_bus();
            let counts = sine_counts(SINE_HERTZ, bus.clocks.cpu_clock_hz, 37.0, AMPLITUDE);
            Bus::io_write_byte(&mut bus, 0x43, control);
            Bus::io_write_byte(&mut bus, 0x61, 0x03);
            let mut frames = Vec::new();
            for (index, &(cycle, count)) in counts.iter().enumerate() {
                let cycles = cycle - bus.current_cycle;
                if index % 160 == 7 {
                    play_cycles(&mut bus, cycles, &mut frames);
                }
                bus.set_current_cycle(cycle);
                Bus::io_write_byte(&mut bus, 0x42, count);
                if mode == 1 {
                    Bus::io_write_byte(&mut bus, 0x61, 0x02);
                    Bus::io_write_byte(&mut bus, 0x61, 0x03);
                }
            }
            let end = u64::from(bus.clocks.cpu_clock_hz) * 2 / 5;
            let cycles = end - bus.current_cycle;
            play_cycles(&mut bus, cycles, &mut frames);

            let clocks = [bus.cycle_clock, Clock::new(Rate::from_hertz(PIT_CLOCK_HZ))];
            let expected = stepped_pulses(&counts, clocks, PIT_CLOCK_HZ, mode == 0, end);
            assert_eq!(frames.len(), expected.len());
            for (frame, (sample, expected)) in frames.iter().zip(&expected).enumerate() {
                let error = (sample - expected).abs();
                assert!(error < 1e-3, "mode {mode}, frame {frame}: {error}");
            }
            let settled = &frames[frames.len() - SETTLED_FRAMES..];
            let start = -(Delay::default().frames() as f64);
            let (level, distortion) = sine_level_and_distortion(settled, SINE_HERTZ, start);
            let expected_level = -AMPLITUDE * 16_000.0 / f64::from(PIT_CLOCK_HZ);
            assert!((level / expected_level - 1.0).abs() < 0.01, "{level}");
            assert!(distortion < 0.05, "{distortion}");
        }
    }

    #[test]
    fn longest_count_in_mode_0_ends_after_65536_ticks() {
        let writes = [(0x43, 0xB0), (0x42, 0x00), (0x42, 0x00)];
        let frames = beeper_frames(&writes, 4_800);
        // The count ends at frame 2636.4, and the sound has a delay of 47 frames.
        assert!(frames[..2_636].iter().all(|sample| *sample == 0.0));
        assert!((frames[2_736] - 0.95).abs() < 0.03, "{}", frames[2_736]);
    }

    #[test]
    fn restored_bus_continues_the_sound_bit_identically() {
        let play = |bus: &mut AtBus<NoTrace>| {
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
        let mut bus = plain_bus();
        start_tone(&mut bus);
        bus.set_current_cycle(50_000);
        bus.generate_audio_samples(1.0, &mut [0.0; 20]);
        bus.set_current_cycle(100_000);
        stop_tone(&mut bus);
        start_tone(&mut bus);
        let state = bus.capture_runtime_state().expect("the state is captured");
        let mut restored = plain_bus();
        restored
            .restore_runtime_state(state)
            .expect("the state is restored");

        let expected = play(&mut bus);
        assert!(expected.iter().any(|sample| *sample != 0.0));
        assert_eq!(play(&mut restored), expected);
    }

    /// Closes the 8042 Gate A20 through the output port and checks the gate.
    fn bus_with_a20_gate_closed() -> AtBus<NoTrace> {
        let mut bus = plain_bus();
        Bus::io_write_byte(&mut bus, 0x64, 0xD1);
        Bus::io_write_byte(&mut bus, 0x60, 0xDD);
        assert!(!bus.chipset.a20_enabled(), "the gate is closed");
        bus
    }

    /// Checks that a CPU reset opened the A20 mask and left every gate closed.
    fn assert_reset_opens_the_a20_mask(bus: &mut AtBus<NoTrace>) {
        assert!(bus.take_cpu_reset(), "the CPU reset is pending");
        assert!(!bus.chipset.a20_enabled(), "the chipset gate stays closed");
        assert!(!bus.kbc.a20_enabled(), "the 8042 output port stays closed");
        assert_eq!(
            Bus::io_read_byte(bus, 0x92) & 0x02,
            0,
            "the fast gate stays closed"
        );
        assert_eq!(bus.memory.apply_a20(0xFFFF_FFF0), 0xFFFF_FFF0);
    }

    #[test]
    fn power_on_opens_the_a20_mask() {
        let bus = plain_bus();
        assert!(bus.chipset.a20_enabled());
        assert_eq!(bus.memory.apply_a20(0xFFFF_FFF0), 0xFFFF_FFF0);
    }

    #[test]
    fn port_92_reset_opens_the_a20_mask() {
        let mut bus = bus_with_a20_gate_closed();
        Bus::io_write_byte(&mut bus, 0x92, 0x01);
        assert_reset_opens_the_a20_mask(&mut bus);
    }

    #[test]
    fn keyboard_controller_reset_pulse_opens_the_a20_mask() {
        let mut bus = bus_with_a20_gate_closed();
        Bus::io_write_byte(&mut bus, 0x64, 0xFE);
        assert_reset_opens_the_a20_mask(&mut bus);
    }

    #[test]
    fn emulated_keyboard_reset_opens_the_a20_mask() {
        let mut bus = bus_with_a20_gate_closed();
        Bus::io_write_byte(&mut bus, 0x22, 0x1C);
        Bus::io_write_byte(&mut bus, 0x23, 0x10);
        Bus::io_write_byte(&mut bus, 0x64, 0xFE);
        assert_reset_opens_the_a20_mask(&mut bus);
    }

    #[test]
    fn gate_write_after_a_reset_drives_the_a20_mask_again() {
        let mut bus = bus_with_a20_gate_closed();
        Bus::io_write_byte(&mut bus, 0x92, 0x01);
        assert_reset_opens_the_a20_mask(&mut bus);
        Bus::io_write_byte(&mut bus, 0x92, 0x00);
        assert_eq!(bus.memory.apply_a20(0xFFFF_FFF0), 0xFFEF_FFF0);
    }

    #[test]
    fn unchanged_keyboard_gate_keeps_the_a20_mask_after_a_reset() {
        let mut bus = bus_with_a20_gate_closed();
        Bus::io_write_byte(&mut bus, 0x64, 0xFE);
        assert_reset_opens_the_a20_mask(&mut bus);
        Bus::io_write_byte(&mut bus, 0x64, 0xD1);
        Bus::io_write_byte(&mut bus, 0x60, 0xDD);
        assert_eq!(bus.memory.apply_a20(0xFFFF_FFF0), 0xFFFF_FFF0);
        Bus::io_write_byte(&mut bus, 0x64, 0xD1);
        Bus::io_write_byte(&mut bus, 0x60, 0xDF);
        Bus::io_write_byte(&mut bus, 0x64, 0xD1);
        Bus::io_write_byte(&mut bus, 0x60, 0xDD);
        assert_eq!(bus.memory.apply_a20(0xFFFF_FFF0), 0xFFEF_FFF0);
    }

    #[test]
    fn state_restore_keeps_the_a20_mask_of_a_reset() {
        let mut bus = bus_with_a20_gate_closed();
        Bus::io_write_byte(&mut bus, 0x92, 0x01);
        assert_reset_opens_the_a20_mask(&mut bus);
        let state = bus
            .capture_runtime_state()
            .expect("capture of the bus state");
        let mut restored = plain_bus();
        restored
            .restore_runtime_state(state)
            .expect("restore of the bus state");
        assert!(!restored.chipset.a20_enabled());
        assert_eq!(restored.memory.apply_a20(0xFFFF_FFF0), 0xFFFF_FFF0);
    }

    /// Input clock of the YMF262 in Hz.
    const OPL3_INPUT_CLOCK_HZ: u64 = 14_318_181;

    /// Sample rate of the DSP in Hz.
    const DSP_SAMPLE_RATE: u16 = 44_100;

    /// Address of the DSP samples in RAM.
    const DSP_SAMPLES_ADDRESS: u32 = 0x2_0000;

    /// Number of DSP samples. They last 23 ms.
    const DSP_SAMPLES: u16 = 1_000;

    /// Writes that unmask the cascade of the DMA controllers, set the full volume of the voice,
    /// switch the speaker of the DSP on, set its sample rate and program DMA channel 1 for the
    /// samples.
    const DSP_SETUP: [(u16, u8); 22] = [
        (0xD4, 0x00),
        (0x224, 0x30),
        (0x225, 0xF8),
        (0x224, 0x31),
        (0x225, 0xF8),
        (0x224, 0x32),
        (0x225, 0xF8),
        (0x224, 0x33),
        (0x225, 0xF8),
        (0x22C, 0xD1),
        (0x22C, 0x41),
        (0x22C, (DSP_SAMPLE_RATE >> 8) as u8),
        (0x22C, DSP_SAMPLE_RATE as u8),
        (0x0B, 0x49),
        (0x0C, 0x00),
        (0x02, DSP_SAMPLES_ADDRESS as u8),
        (0x02, (DSP_SAMPLES_ADDRESS >> 8) as u8),
        (0x83, (DSP_SAMPLES_ADDRESS >> 16) as u8),
        (0x0C, 0x00),
        (0x03, (DSP_SAMPLES - 1) as u8),
        (0x03, ((DSP_SAMPLES - 1) >> 8) as u8),
        (0x0A, 0x01),
    ];

    /// Writes of a single transfer of 8-bit unsigned mono samples.
    const DSP_TRANSFER: [(u16, u8); 4] = [
        (0x22C, 0xC0),
        (0x22C, 0x00),
        (0x22C, (DSP_SAMPLES - 1) as u8),
        (0x22C, ((DSP_SAMPLES - 1) >> 8) as u8),
    ];

    /// Writes that load the longest count of the timer of the speaker. Its high part lasts 27 ms.
    const SPEAKER_COUNT: [(u16, u8); 3] = [(0x43, 0xB6), (0x42, 0x00), (0x42, 0x00)];

    /// Change of the sound at a cycle.
    #[derive(Clone, Copy)]
    enum SoundChange {
        /// Writes to I/O ports.
        Ports(&'static [(u16, u8)]),
        /// Writes of OPL3 registers.
        Opl3(&'static [(u8, u8)]),
        /// PLAY AUDIO of the audio disc from sector 10 on.
        Cd,
    }

    /// Applies the changes at their cycles and returns the left side of the sound up to `end`. The
    /// host reads the sound every 5 ms.
    fn play_changes(
        bus: &mut AtBus<NoTrace>,
        changes: &[(u64, SoundChange)],
        end: u64,
    ) -> Vec<f32> {
        let block_cycles = 50_000_000 / 200;
        let mut left = Vec::new();
        for &(cycle, change) in changes.iter().chain(&[(end, SoundChange::Ports(&[]))]) {
            while bus.current_cycle + block_cycles <= cycle {
                play_cycles(bus, block_cycles, &mut left);
            }
            play_cycles(bus, cycle - bus.current_cycle, &mut left);
            match change {
                SoundChange::Ports(writes) => {
                    for &(port, value) in writes {
                        Bus::io_write_byte(bus, port, value);
                    }
                }
                SoundChange::Opl3(writes) => {
                    for &(register, value) in writes {
                        Bus::io_write_byte(bus, 0x388, register);
                        Bus::io_write_byte(bus, 0x389, value);
                    }
                }
                SoundChange::Cd => run_packet(bus, [0x45, 0, 0, 0, 0, 10, 0, 0, 75, 0, 0, 0], 0),
            }
        }
        left
    }

    #[test]
    fn all_sources_have_the_common_delay() {
        const CYCLES_PER_SECOND: u64 = 50_000_000;
        let delay = Delay::default().frames();
        let frame = |cycle: u64| cycle as f64 * 48_000.0 / CYCLES_PER_SECOND as f64;
        let millisecond = CYCLES_PER_SECOND / 1_000;
        let mut bus = plain_bus();
        bus.insert_cdrom(audio_disc()).expect("insert succeeds");
        clear_media_attention(&mut bus);
        for index in 0..u32::from(DSP_SAMPLES) {
            Bus::write_byte(&mut bus, DSP_SAMPLES_ADDRESS + index, 0xC0);
        }
        Bus::io_write_byte(&mut bus, 0x226, 0x01);
        Bus::io_write_byte(&mut bus, 0x226, 0x00);
        assert_eq!(Bus::io_read_byte(&mut bus, 0x22A), 0xAA);
        let [speaker_start, fm_start, dsp_start, cd_start] = [
            20 * millisecond + 7,
            40 * millisecond + 5,
            60 * millisecond + 11,
            80 * millisecond + 3,
        ];
        let changes = [
            (0, SoundChange::Ports(&DSP_SETUP)),
            (0, SoundChange::Opl3(&OPL_TONE)),
            (10 * millisecond, SoundChange::Opl3(&OPL_HOLD)),
            (speaker_start - 1_000, SoundChange::Ports(&SPEAKER_COUNT)),
            (speaker_start, SoundChange::Ports(&[(0x61, 0x03)])),
            (30 * millisecond, SoundChange::Ports(&[(0x61, 0x00)])),
            (fm_start, SoundChange::Opl3(&OPL_UNMUTE)),
            (50 * millisecond, SoundChange::Opl3(&OPL_MUTE)),
            (dsp_start, SoundChange::Ports(&DSP_TRANSFER)),
            (cd_start, SoundChange::Cd),
        ];
        let left = play_changes(&mut bus, &changes, 120 * millisecond);
        let fm_edge = stream_edge(
            fm_start,
            CYCLES_PER_SECOND,
            u64::from(<Ymf262 as OpnChip>::FIRST_SAMPLE_CLOCKS),
            u64::from(Ymf262::new().sample_clocks()),
            OPL3_INPUT_CLOCK_HZ,
        );
        // The first DSP sample comes one period after the start. The edge of the CD lies half a
        // sample period before its first sample.
        let dsp_edge = frame(dsp_start) + 0.5 * 48_000.0 / f64::from(DSP_SAMPLE_RATE);
        let cd_edge = frame(cd_start) - 0.5 * 48_000.0 / 44_100.0;
        let delays = [
            ("speaker", step_delay(&left, frame(speaker_start), delay)),
            ("OPL3", step_delay(&left, fm_edge, delay)),
            ("DSP", step_delay(&left, dsp_edge, delay)),
            ("CD", step_delay(&left, cd_edge, delay)),
        ];
        assert_common_delay(&delays, delay);
    }
}
