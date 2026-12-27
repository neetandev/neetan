//! FM Towns system bus.
//!
//! Owns the memory map and the core chipset (dual 8259 PICs, the interval
//! timer, the two uPD71071 DMA controllers, the MSM58321 RTC, and the serial
//! keyboard), and dispatches the CPU's memory and I/O accesses. The FM Towns
//! decodes the full 16-bit I/O port address, so the dispatch matches on the
//! whole port value.

mod bios;
mod dos_adapter;
mod floppy;
mod hle_dos;
mod io_read;
mod io_write;
mod scsi_command;

use common::{
    BeeperKind, Bus, NoTrace, SharedHostDateTimeSource, TraceAccessKind, TraceAccessWidth,
    TraceAddressSpace, TraceContext, TraceDeviceEvent, TraceEvent, TraceEventKey, TraceField,
    TraceInterruptAction, TraceInterruptKind, TracePresentation, TraceSink, TraceValue, trace_id,
};
use device::{
    beeper::Beeper,
    bios::BiosController,
    cdrom_towns::TownsCdController,
    disk::HddImage,
    electronic_volume_towns::ElectronicVolume,
    floppy_drive::FD235HG,
    gameport_towns::TownsGamePort,
    i8251_serial::I8251Serial,
    i8259a_pic::I8259aPic,
    keyboard_towns::TownsKeyboard,
    msm58321_rtc::Msm58321Rtc,
    opn_fm::{FmTimerAction, OpnFm, Ymf276},
    rf5c68::Rf5c68,
    scsi::{ScsiDmaRequest, TownsScsiController},
    sprite_towns::TownsSprite,
    timer_towns::{TIMER_CLOCK_HZ, TownsTimer},
    upd71071_dma::Upd71071Dma,
    video_towns::TownsVideo,
    wd17xx_fdc::{RotationalTiming, WD17XX_PLATFORM_FM_TOWNS, Wd17xxFdc},
};
use software_renderer::{RenderInputsTowns, TownsRenderer};
use step_synthesis::{Clock, Rate, StereoMixer, StereoMixerState};

use crate::{
    config::{ClockConfig, TownsModel},
    memory::TownsMemory,
    rom::LoadedRoms,
    scheduler::{EventTowns, TownsScheduler},
};

/// FM Towns VSYNC interrupt line into the slave PIC (slave IR3 = IRQ 11).
const IRQ_VSYNC: u8 = 11;

/// FM Towns CD-ROM interrupt line into the slave PIC (slave IR1 = IRQ 9).
const IRQ_CDROM: u8 = 9;

/// FM Towns built-in RS-232C interrupt line into the master PIC (IRQ 2).
const IRQ_RS232C: u8 = 2;

/// RS-232C interrupt-enable bit (I/O 0x0A08) for the receiver-ready source.
const RS232C_INT_ENABLE_RXRDY: u8 = 0x02;

/// FM Towns sound interrupt line into the slave PIC (slave IR5 = IRQ 13). The
/// OPN2 FM timers and the RF5C68 PCM chip share it.
const IRQ_SOUND: u8 = 13;

/// YM3438/YMF276 (OPN2) input clock: 8 MHz (internal FM clock 8 MHz / 12).
const OPN2_INPUT_CLOCK_HZ: u32 = 8_000_000;

/// Sound mute latch bit gating the RF5C68 PCM output.
const MUTE_PCM_AUDIBLE: u8 = 0x01;
/// Sound mute latch bit gating the OPN2 FM output.
const MUTE_FM_AUDIBLE: u8 = 0x02;
/// Audio-out latch bit enabling the speaker/line output as a whole.
const AUDIO_OUT_ENABLE: u8 = 0x40;

/// Output gain of the OPN2 FM chip relative to the RF5C68 PCM chip and CD-DA.
const FM_OUTPUT_GAIN: f32 = 2.0;

/// The electronic-volume chip whose channels 0/1 attenuate CD-DA left/right.
const ELEVOL_CD: usize = 1;
const ELEVOL_CD_LEFT: usize = 0;
const ELEVOL_CD_RIGHT: usize = 1;

/// Memory-mapped FMR buzzer control (0xCFF98): reading it turns the beep on,
/// writing it turns the beep off. Independent of the SOUND enable bit at I/O
/// 0x0060; either source gates the same buzzer.
const TOWNSMEMIO_BUZZER_CONTROL: u32 = 0x000C_FF98;

/// Physical base of the RF5C68 wave-RAM window (4 KB, banked).
const RF5C68_WAVE_WINDOW_BASE: u32 = 0xC220_0000;
/// One past the last byte of the RF5C68 wave-RAM window.
const RF5C68_WAVE_WINDOW_END: u32 = 0xC220_1000;

/// The CD-ROM controller drives DMA channel 3 of the main uPD71071.
const CDROM_DMA_CHANNEL: usize = 3;

/// FM Towns FDC interrupt line into the master PIC (IRQ 6).
const IRQ_FDC: u8 = 6;

/// The MB8877 FDC drives DMA channel 0 of the main uPD71071.
const FDC_DMA_CHANNEL: usize = 0;

/// Timing of the MB8877 with 3.5-inch drives. The FD-235HG is assumed for every
/// model.
const FDC_TIMING: RotationalTiming = RotationalTiming::fd179x(FD235HG);

/// FM Towns SCSI interrupt line into the slave PIC (slave IR0 = IRQ 8).
const IRQ_SCSI: u8 = 8;

/// The SCSI SPC drives DMA channel 1 of the main uPD71071.
const SCSI_DMA_CHANNEL: usize = 1;

/// Memory waits programmed by a FASTMODE (I/O 0x05EC) write with bit 0 clear.
const SLOW_MODE_MEMORY_WAITS: u8 = 6;

/// The FASTMODE lamp reads lit while the VRAM wait stays below this value.
const FAST_MODE_LAMP_VRAM_WAIT_LIMIT: u8 = 3;

/// Baseline wait-state cycles charged on every video-memory access on top of the
/// programmed VRAM wait latch, modeling VRAM being inherently slower than RAM.
/// Experimental tuning knob.
const VRAM_BASELINE_WAIT_CYCLES: i64 = 2;

/// Vertical-sync pulse duration in microseconds (measured ~60 us on a real MX).
const VSYNC_DURATION_MICROS: u64 = 60;

/// Scanline period in nanoseconds (~31 kHz horizontal frequency).
const SCANLINE_DURATION_NANOS: u64 = 32_768;

/// Displayed portion of a scanline in nanoseconds; the remainder up to
/// [`SCANLINE_DURATION_NANOS`] is the horizontal blanking window.
const SCANLINE_DISPLAY_NANOS: u64 = 30_000;

/// Number of microseconds in one second, for sub-second time derivation.
const MICROS_PER_SECOND: u64 = 1_000_000;

/// Number of nanoseconds in one second, for scanline timing derivation.
const NANOS_PER_SECOND: u64 = 1_000_000_000;

/// The two DMA controllers: the main uPD71071 and the second "EXDMAC" bank.
const DMA_MAIN: usize = 0;
const DMA_EXTENDED: usize = 1;

#[cfg(feature = "mt32")]
type TownsMt32State = device::mt32::MuntActorState;
#[cfg(not(feature = "mt32"))]
save_state::runtime_state! {
/// Empty MT-32 state used when MT-32 support is not compiled in.
#[derive(Clone)]
struct TownsMt32State {}
}

#[cfg(feature = "sc55")]
type TownsSc55State = device::sc55::Sc55ActorState;
#[cfg(not(feature = "sc55"))]
save_state::runtime_state! {
/// Empty SC-55 state used when SC-55 support is not compiled in.
#[derive(Clone)]
struct TownsSc55State {}
}

save_state::runtime_state! {
/// Complete authoritative FM Towns bus state.
#[derive(Clone)]
pub(crate) struct TownsBusState {
    memory: crate::memory::TownsMemoryState,
    current_cycle: u64,
    scheduler: crate::scheduler::TownsSchedulerState,
    pic: device::i8259a_pic::I8259aPicState,
    timer: device::timer_towns::TownsTimerRuntimeState,
    dmac: [device::upd71071_dma::Upd71071State; 2],
    rtc: device::msm58321_rtc::Msm58321RuntimeState,
    keyboard: device::keyboard_towns::TownsKeyboardState,
    cdc: device::cdrom_towns::TownsCdControllerState,
    fdc: device::wd17xx_fdc::Wd17xxFdcState,
    scsi: device::scsi::TownsScsiControllerState,
    beeper: device::beeper::BeeperState,
    buzzer_memio: bool,
    fm: device::opn_fm::Ymf276RuntimeState,
    pcm: Rf5c68,
    sound_mute: u8,
    sound_audio: u8,
    elevol: [device::electronic_volume_towns::ElectronicVolumeState; 2],
    main_ram_wait: u8,
    vram_wait: u8,
    pending_wait_cycles: i64,
    gameport: device::gameport_towns::TownsGamePortState,
    video: device::video_towns::TownsVideoRuntimeState,
    sprite: device::sprite_towns::TownsSpriteRuntimeState,
    renderer: software_renderer::towns::TownsRendererRuntimeState,
    display_width: u32,
    display_height: u32,
    presented_frames: u64,
    mixer: StereoMixerState,
    model: u8,
    machine_id: (u8, u8),
    last_vsync_start_cycle: u64,
    nmi_mask: u8,
    rs232c: device::i8251_serial::I8251SerialState,
    rs232c_int_enable: u8,
    reset_reason: u8,
    soft_reset_pending: bool,
    power_off_requested: bool,
    serial_rom_bit_count: u8,
    last_serial_rom_command: u8,
    memcard_bank: u8,
    memcard_reg: bool,
    mt32: Option<TownsMt32State>,
    sc55: Option<TownsSc55State>,
    bios: device::bios::BiosControllerState,
    bios_state: bios::TownsBiosState,
    dos: Option<dos::NeetanDos>,
}}

/// Default host time source (a fixed timestamp) until the app installs one.
/// The FM Towns system bus.
pub struct TownsBus<T: TraceSink = NoTrace> {
    pub(crate) memory: TownsMemory,
    pub(crate) clocks: ClockConfig,
    pub(crate) current_cycle: u64,
    pub(crate) next_event_cycle: u64,
    pub(crate) scheduler: TownsScheduler,
    pub(crate) pic: I8259aPic,
    pub(crate) timer: TownsTimer,
    pub(crate) dmac: [Upd71071Dma; 2],
    pub(crate) rtc: Msm58321Rtc,
    pub(crate) keyboard: TownsKeyboard,
    pub(crate) cdc: TownsCdController,
    /// MB8877 floppy disk controller at I/O 0x0200-0x020E (IRQ 6, DMA channel 0).
    pub(crate) fdc: Wd17xxFdc<WD17XX_PLATFORM_FM_TOWNS>,
    /// MB89352-class SCSI controller at I/O 0x0C30-0x0C37 (IRQ 8, DMA channel 1).
    pub(crate) scsi: TownsScsiController,
    /// PC-speaker-style buzzer. Its tone follows interval-timer channel 2 and it
    /// is gated by the SOUND enable bit (I/O 0x0060) or the memory-mapped buzzer
    /// control (0xCFF98).
    pub(crate) beeper: Beeper,
    /// Latched state of the memory-mapped buzzer control (0xCFF98): true while a
    /// read has turned the beep on and no write has turned it off.
    pub(crate) buzzer_memio: bool,
    /// OPN2 FM sound chip (YMF276/YM3438 class) at I/O 0x04D8-0x04DE.
    pub(crate) fm: OpnFm<Ymf276>,
    /// RF5C68 8-channel PCM chip at I/O 0x04F0-0x04F8, wave RAM at 0xC2200000.
    pub(crate) pcm: Rf5c68,
    /// Sound mute latch (I/O 0x04D5): bit 1 gates the FM output, bit 0 the PCM
    /// output.
    pub(crate) sound_mute: u8,
    /// Audio-out latch (I/O 0x04EC): bit 6 is the master output enable gating
    /// FM, PCM, and CD-DA.
    pub(crate) sound_audio: u8,
    /// Electronic-volume attenuators (I/O 0x04E0-0x04E3); the second chip's
    /// channels 0/1 set the CD-DA left/right level.
    pub(crate) elevol: [ElectronicVolume; 2],
    /// Main-RAM wait latch (I/O 0x05E0 first-generation alias / 0x05E2). Charged
    /// as wait-state cycles on every non-video memory access (RAM, ROM, CMOS).
    pub(crate) main_ram_wait: u8,
    /// VRAM wait latch (I/O 0x05E6). Charged as wait-state cycles on every video
    /// memory access (native VRAM, sprite RAM, and the mapped FMR VRAM window).
    pub(crate) vram_wait: u8,
    /// Memory wait-state cycles accumulated since the last drain. The CPU pulls
    /// these through [`Bus::drain_wait_cycles`] after each instruction.
    pub(crate) pending_wait_cycles: i64,
    pub(crate) gameport: TownsGamePort,
    pub(crate) video: TownsVideo,
    pub(crate) sprite: TownsSprite,
    pub(crate) renderer: TownsRenderer,
    /// Valid display width from the last composed frame.
    pub(crate) display_width: u32,
    /// Valid display height from the last composed frame.
    pub(crate) display_height: u32,
    /// Number assigned to the next published frame.
    pub(crate) presented_frames: u64,
    /// The machine model this bus was built for.
    pub(crate) model: TownsModel,
    /// Machine identity bytes for I/O 0x0030 (low) and 0x0031 (high).
    pub(crate) machine_id: (u8, u8),
    /// Cycle of the most recent vertical-sync start edge, anchoring the raster
    /// position within the current frame.
    pub(crate) last_vsync_start_cycle: u64,
    /// NMI mask register latch (I/O 0x0028).
    pub(crate) nmi_mask: u8,
    /// Built-in RS-232C USART (I/O 0x0A00-0x0A08), IRQ 2.
    pub(crate) rs232c: I8251Serial,
    /// RS-232C interrupt-enable latch (I/O 0x0A08): bit 0 TxRDY, bit 1 RxRDY,
    /// bit 2 SYNDET.
    pub(crate) rs232c_int_enable: u8,
    /// Reset-reason latch (I/O 0x0020): bit 0 set after a software reset,
    /// cleared when the port is read.
    pub(crate) reset_reason: u8,
    /// A soft reset was requested through I/O 0x0020/0x0022 and is pending.
    pub(crate) soft_reset_pending: bool,
    /// A power-off was requested through I/O 0x0020/0x0022.
    pub(crate) power_off_requested: bool,
    /// Bit position of the next serial machine-ID EEPROM bit (I/O 0x0032).
    pub(crate) serial_rom_bit_count: u8,
    /// Last value written to the serial machine-ID EEPROM port (I/O 0x0032),
    /// for edge detection on the clock and ID-reset lines.
    pub(crate) last_serial_rom_command: u8,
    /// Selected memory-card bank (I/O 0x0490).
    pub(crate) memcard_bank: u8,
    /// Memory-card attribute register-select latch (I/O 0x0491 bit 0).
    pub(crate) memcard_reg: bool,
    /// Clock of the current cycle.
    cycle_clock: Clock,
    /// Sum of the band limited sources. Its frame count applies to every source.
    mixer: StereoMixer,
    /// BIOS HLE trap latch on port 07F0h.
    pub(crate) bios: BiosController,
    /// Runtime state of the HLE system ROM services.
    pub(crate) bios_state: bios::TownsBiosState,
    /// NeetanDos as the DOS kernel of the booted `IO.SYS`. Present with the
    /// HLE firmware.
    pub(crate) dos: Option<dos::NeetanDos>,
    /// Roland MT-32 sound module, fed by RS-MIDI bytes (optional, requires munt).
    #[cfg(feature = "mt32")]
    mt32: Option<device::mt32::Mt32>,
    /// Roland SC-55 sound module, fed by RS-MIDI bytes (optional, requires Nuked-SC55).
    #[cfg(feature = "sc55")]
    sc55: Option<device::sc55::Sc55>,
    pub(crate) tracer: T,
}

impl<T: TraceSink> TownsBus<T> {
    /// Builds a traced bus for a model from its validated ROM set.
    pub fn new_with_trace_sink(
        model: TownsModel,
        cpu_mode: common::CpuMode,
        roms: LoadedRoms,
        sample_rate: u32,
        tracer: T,
    ) -> Self {
        let clocks = ClockConfig {
            cpu_clock_hz: model.cpu_clock_hz(cpu_mode),
            sample_rate,
        };
        Self::from_parts(TownsMemory::new(model, roms), clocks, model, tracer)
    }

    /// Builds the bus over a prepared memory map and clock configuration.
    pub(crate) fn from_parts(
        memory: TownsMemory,
        clocks: ClockConfig,
        model: TownsModel,
        tracer: T,
    ) -> Self {
        let mut rtc = Msm58321Rtc::new();
        rtc.seed_time(common::default_host_date_time(), 0);
        let dos = memory.hle_system_rom().then(hle_dos::new_towns_dos);
        let cycle_clock = Clock::new(Rate::from_hertz(clocks.cpu_clock_hz));
        let mut bus = Self {
            memory,
            clocks,
            current_cycle: 0,
            next_event_cycle: u64::MAX,
            scheduler: TownsScheduler::new(),
            // The SYSROM programs the PICs; start from a cleared state.
            pic: I8259aPic::new_zeroed(),
            timer: TownsTimer::new(),
            dmac: [Upd71071Dma::new(), Upd71071Dma::new()],
            rtc,
            keyboard: TownsKeyboard::new(),
            cdc: TownsCdController::new(clocks.cpu_clock_hz),
            fdc: Wd17xxFdc::new(clocks.cpu_clock_hz, FDC_TIMING),
            scsi: TownsScsiController::new(clocks.cpu_clock_hz),
            beeper: Beeper::new(BeeperKind::PitDriven, cycle_clock, TIMER_CLOCK_HZ),
            buzzer_memio: false,
            fm: OpnFm::new(clocks.cpu_clock_hz, OPN2_INPUT_CLOCK_HZ),
            pcm: Rf5c68::new(cycle_clock),
            sound_mute: 0,
            sound_audio: 0,
            elevol: [ElectronicVolume::new(), ElectronicVolume::new()],
            main_ram_wait: 0,
            vram_wait: 0,
            pending_wait_cycles: 0,
            gameport: TownsGamePort::new(clocks.cpu_clock_hz),
            video: TownsVideo::new(model.high_res_available()),
            sprite: TownsSprite::new(clocks.cpu_clock_hz),
            renderer: TownsRenderer::new(),
            display_width: 640,
            display_height: 480,
            presented_frames: 0,
            model,
            machine_id: model.machine_id(),
            last_vsync_start_cycle: 0,
            nmi_mask: 0,
            rs232c: I8251Serial::new(),
            rs232c_int_enable: 0,
            reset_reason: 0,
            soft_reset_pending: false,
            power_off_requested: false,
            serial_rom_bit_count: 0,
            last_serial_rom_command: 0,
            memcard_bank: 0,
            memcard_reg: false,
            cycle_clock,
            mixer: StereoMixer::default(),
            bios: BiosController::new(),
            bios_state: bios::TownsBiosState::new(),
            dos,
            #[cfg(feature = "mt32")]
            mt32: None,
            #[cfg(feature = "sc55")]
            sc55: None,
            tracer,
        };
        bus.update_sound_gains();
        bus.schedule_next_vsync();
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
        bindings.extend_from_slice(self.cdc.media_manifest()?.bindings());
        bindings.extend_from_slice(self.fdc.media_manifest()?.bindings());
        bindings.extend_from_slice(self.scsi.media_manifest()?.bindings());
        save_state::MediaManifest::new(bindings)
    }

    /// Captures the complete FM Towns bus at a machine safe point.
    pub(crate) fn capture_runtime_state(
        &mut self,
    ) -> Result<TownsBusState, save_state::SaveStateError> {
        Ok(TownsBusState {
            memory: self.memory.capture_state(),
            current_cycle: self.current_cycle,
            scheduler: self.scheduler.capture_state(),
            pic: self.pic.capture_state(),
            timer: self.timer.capture_state(),
            dmac: [self.dmac[0].state.clone(), self.dmac[1].state.clone()],
            rtc: self.rtc.capture_state(),
            keyboard: self.keyboard.capture_state(),
            cdc: self.cdc.capture_state()?,
            fdc: self.fdc.capture_state()?,
            scsi: self.scsi.capture_state()?,
            beeper: self.beeper.capture_state(),
            buzzer_memio: self.buzzer_memio,
            fm: self.fm.capture_state(),
            pcm: self.pcm.clone(),
            sound_mute: self.sound_mute,
            sound_audio: self.sound_audio,
            elevol: [
                self.elevol[0].capture_state(),
                self.elevol[1].capture_state(),
            ],
            main_ram_wait: self.main_ram_wait,
            vram_wait: self.vram_wait,
            pending_wait_cycles: self.pending_wait_cycles,
            gameport: self.gameport.capture_state(),
            video: self.video.capture_state(),
            sprite: self.sprite.capture_state(),
            renderer: self.renderer.capture_state(),
            display_width: self.display_width,
            display_height: self.display_height,
            presented_frames: self.presented_frames,
            mixer: self.mixer.capture_state(),
            model: match self.model {
                TownsModel::FmTowns => 0,
                TownsModel::FmTownsIICx => 1,
                TownsModel::FmTownsIIMx => 2,
            },
            machine_id: self.machine_id,
            last_vsync_start_cycle: self.last_vsync_start_cycle,
            nmi_mask: self.nmi_mask,
            rs232c: self.rs232c.state.clone(),
            rs232c_int_enable: self.rs232c_int_enable,
            reset_reason: self.reset_reason,
            soft_reset_pending: self.soft_reset_pending,
            power_off_requested: self.power_off_requested,
            serial_rom_bit_count: self.serial_rom_bit_count,
            last_serial_rom_command: self.last_serial_rom_command,
            memcard_bank: self.memcard_bank,
            memcard_reg: self.memcard_reg,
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
            bios: self.bios.capture_state(),
            bios_state: self.capture_bios_state(),
            dos: self.dos.clone(),
        })
    }

    /// Restores the complete FM Towns bus while retaining host resources.
    pub(crate) fn restore_runtime_state(
        &mut self,
        state: TownsBusState,
    ) -> Result<(), save_state::SaveStateError> {
        let model = match state.model {
            0 => TownsModel::FmTowns,
            1 => TownsModel::FmTownsIICx,
            2 => TownsModel::FmTownsIIMx,
            _ => {
                return Err(
                    save_state::StateValidationError::new("FM Towns model is invalid").into(),
                );
            }
        };
        #[cfg(feature = "mt32")]
        let mt32_configuration_differs = state.mt32.is_some() != self.mt32.is_some();
        #[cfg(not(feature = "mt32"))]
        let mt32_configuration_differs = false;
        #[cfg(feature = "sc55")]
        let sc55_configuration_differs = state.sc55.is_some() != self.sc55.is_some();
        #[cfg(not(feature = "sc55"))]
        let sc55_configuration_differs = false;
        if model != self.model
            || state.machine_id != self.machine_id
            || state.dos.is_some() != self.dos.is_some()
            || mt32_configuration_differs
            || sc55_configuration_differs
        {
            return Err(save_state::StateValidationError::new(
                "FM Towns machine configuration differs",
            )
            .into());
        }
        for controller in &state.dmac {
            if controller.selected_channel >= controller.channels.len() {
                return Err(save_state::StateValidationError::new(
                    "FM Towns DMA channel selection is invalid",
                )
                .into());
            }
        }
        self.mixer.validate_state(&state.mixer)?;
        self.pcm.validate_state(&state.pcm)?;
        let pcm_event = state
            .scheduler
            .fire_cycles
            .get(EventTowns::PcmInterrupt as usize)
            .copied()
            .flatten();
        let pcm_interrupt = state.pcm.next_interrupt_cycle();
        if pcm_event.is_some() != pcm_interrupt.is_some() || pcm_event > pcm_interrupt {
            return Err(save_state::StateValidationError::new(
                "FM Towns PCM interrupt event and chip differ",
            )
            .into());
        }

        let mut restored_dos = state.dos;
        if let Some(dos) = restored_dos.as_mut() {
            hle_dos::validate_towns_dos(dos)?;
            dos.prepare_restore(self.rtc_date_time_source())?;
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
            self.memory.restore_state(state.memory)?;
            self.scheduler.restore_state(state.scheduler)?;
            self.pic.restore_state(state.pic)?;
            self.timer.restore_state(state.timer)?;
            self.rtc.restore_state(state.rtc)?;
            self.keyboard.restore_state(state.keyboard)?;
            self.cdc.restore_state(state.cdc)?;
            self.fdc.restore_state(state.fdc, state.current_cycle)?;
            self.scsi.restore_state(state.scsi)?;
            self.beeper.restore_state(state.beeper)?;
            self.fm.restore_state(state.fm)?;
            self.pcm.restore_state(state.pcm)?;
            self.elevol[0].restore_state(state.elevol[0].clone())?;
            self.elevol[1].restore_state(state.elevol[1].clone())?;
            self.gameport.restore_state(state.gameport)?;
            self.video.restore_state(state.video)?;
            self.sprite.restore_state(state.sprite)?;
            self.renderer.restore_state(state.renderer)?;

            let [main_dma, extended_dma] = state.dmac;
            self.dmac[0].state = main_dma;
            self.dmac[1].state = extended_dma;
            self.current_cycle = state.current_cycle;
            self.buzzer_memio = state.buzzer_memio;
            self.sound_mute = state.sound_mute;
            self.sound_audio = state.sound_audio;
            self.main_ram_wait = state.main_ram_wait;
            self.vram_wait = state.vram_wait;
            self.pending_wait_cycles = state.pending_wait_cycles;
            self.display_width = state.display_width;
            self.display_height = state.display_height;
            self.presented_frames = state.presented_frames;
            self.mixer.restore_state(state.mixer)?;
            self.last_vsync_start_cycle = state.last_vsync_start_cycle;
            self.nmi_mask = state.nmi_mask;
            self.rs232c.state = state.rs232c;
            self.rs232c_int_enable = state.rs232c_int_enable;
            self.reset_reason = state.reset_reason;
            self.soft_reset_pending = state.soft_reset_pending;
            self.power_off_requested = state.power_off_requested;
            self.serial_rom_bit_count = state.serial_rom_bit_count;
            self.last_serial_rom_command = state.last_serial_rom_command;
            self.memcard_bank = state.memcard_bank;
            self.memcard_reg = state.memcard_reg;
            self.bios.restore_state(state.bios);
            self.restore_bios_state(state.bios_state)?;
            self.dos = restored_dos;
            self.sync_floppy_arrival_event();
            self.next_event_cycle = self.scheduler.next_event_cycle().unwrap_or(u64::MAX);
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

impl TownsBus<NoTrace> {
    /// Builds an untraced bus for a model from its validated ROM set.
    pub fn new(
        model: TownsModel,
        cpu_mode: common::CpuMode,
        roms: LoadedRoms,
        sample_rate: u32,
    ) -> Self {
        Self::new_with_trace_sink(model, cpu_mode, roms, sample_rate, NoTrace)
    }
}

impl<T: TraceSink> TownsBus<T> {
    /// Sets the RTC to the current time of `source`. The RTC advances from there
    /// with the emulated time.
    pub(crate) fn set_host_date_time_source(&mut self, source: SharedHostDateTimeSource) {
        self.rtc.seed_time(source.now(), self.current_cycle);
    }

    /// Turns the crossfade at the key-on of a sounding FM note on or off.
    pub(crate) fn set_fm_crossfade(&mut self, enabled: bool) {
        self.fm.set_crossfade(enabled);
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
    pub(crate) fn model_id(&self) -> &'static str {
        match self.model {
            TownsModel::FmTowns => "fmtowns",
            TownsModel::FmTownsIICx => "fmtownsiicx",
            TownsModel::FmTownsIIMx => "fmtownsiimx",
        }
    }

    /// Generates and discards the audio up to the current cycle.
    pub(crate) fn drain_automation_audio(&mut self) {
        let mut scratch = [0.0f32; 480];
        while self.generate_audio_samples(1.0, &mut scratch) == scratch.len() {}
    }

    /// Installs a Roland MT-32 sound module driven by RS-MIDI (RS-232C) output.
    #[cfg(feature = "mt32")]
    pub fn install_mt32(
        &mut self,
        rom_directory: &std::path::Path,
    ) -> Result<(), device::mt32::MuntError> {
        self.mt32 = Some(device::mt32::Mt32::new(rom_directory)?);
        self.rs232c.enable_midi_capture();
        Ok(())
    }

    /// Installs a Roland SC-55 sound module driven by RS-MIDI (RS-232C) output.
    #[cfg(feature = "sc55")]
    pub fn install_sc55(
        &mut self,
        rom_directory: &std::path::Path,
    ) -> Result<(), device::sc55::Sc55Error> {
        self.sc55 = Some(device::sc55::Sc55::new(rom_directory)?);
        self.rs232c.enable_midi_capture();
        Ok(())
    }

    /// Enables RS-232C MIDI transmit capture without installing a sound module.
    /// Used to exercise the RS-MIDI path without loading ROMs.
    pub fn enable_midi_capture(&mut self) {
        self.rs232c.enable_midi_capture();
    }

    /// Copies RS-232C MIDI into `target` and returns the number of bytes written.
    pub fn flush_midi_into(&mut self, target: &mut [u8]) -> usize {
        self.rs232c.flush_midi_into(target)
    }

    /// Injects a byte into the RS-232C receiver as if it arrived on the serial
    /// line, refreshing the interrupt. Used to exercise the receive path in
    /// tests without external hardware.
    pub fn push_rs232c_received_byte(&mut self, byte: u8) {
        self.rs232c.push_received_byte(byte);
        self.refresh_rs232c_irq();
    }

    /// Queues a keyboard scancode from the host and refreshes IRQ 1.
    pub(crate) fn push_key_scancode(&mut self, code: u8) {
        self.keyboard.push_scancode(code);
        self.refresh_keyboard_irq();
    }

    /// Accumulates a relative mouse movement from the host.
    pub(crate) fn push_mouse_delta(&mut self, dx: i16, dy: i16) {
        self.gameport.push_mouse_delta(dx, dy);
    }

    /// Updates the mouse button state.
    pub(crate) fn set_mouse_buttons(&mut self, left: bool, right: bool) {
        self.gameport.set_mouse_buttons(left, right);
    }

    /// Connects a game pad to port `index` and updates its direction and button
    /// state.
    pub(crate) fn set_pad(&mut self, index: usize, state: common::JoystickState) {
        self.gameport.set_pad(index, state);
    }

    /// Disconnects the game pad from port `index`.
    pub(crate) fn disconnect_pad(&mut self, index: usize) {
        self.gameport.disconnect_pad(index);
    }

    /// Selects the type of the game pads.
    pub(crate) fn set_pad_type(&mut self, kind: crate::config::TownsPadType) {
        self.gameport.set_pad_type(kind);
    }

    /// Whether a power-off has been requested through I/O 0x0020/0x0022.
    pub(crate) fn power_off_requested(&self) -> bool {
        self.power_off_requested
    }

    /// Consumes a pending soft-reset request, returning whether one was set.
    pub(crate) fn take_soft_reset(&mut self) -> bool {
        let pending = self.soft_reset_pending;
        self.soft_reset_pending = false;
        pending
    }

    /// Read-only view of the VRAM, for tests and debugging tools.
    pub fn vram(&self) -> &[u8] {
        self.memory.vram()
    }

    /// Returns a reference to the tracer.
    pub fn tracer(&self) -> &T {
        &self.tracer
    }

    /// Returns a mutable reference to the tracer.
    pub fn tracer_mut(&mut self) -> &mut T {
        &mut self.tracer
    }

    /// The cycle of the next scheduled event, if any.
    pub(crate) fn next_event_cycle(&self) -> Option<u64> {
        self.scheduler.next_event_cycle()
    }

    /// The free-running 1 MHz microsecond counter (I/O 0x0026-0x0027).
    fn free_run_counter(&self) -> u16 {
        let micros = self.current_cycle * MICROS_PER_SECOND / u64::from(self.clocks.cpu_clock_hz);
        micros as u16
    }

    /// Recomputes the buzzer gate from its two sources (the SOUND enable bit and
    /// the memory-mapped buzzer latch) and records the transition for the beeper.
    fn refresh_beeper_gate(&mut self) {
        let enabled = self.timer.sound_enabled() || self.buzzer_memio;
        self.beeper.set_buzzer_enabled(enabled, self.current_cycle);
    }

    /// Sets a PIC IRQ line and traces state transitions.
    fn set_pic_irq(&mut self, irq: u8, asserted: bool) {
        let changed = if asserted {
            self.pic.set_irq(irq)
        } else {
            self.pic.clear_irq(irq)
        };
        if T::ENABLED && changed {
            let action = if asserted {
                TraceInterruptAction::Assert
            } else {
                TraceInterruptAction::Clear
            };
            self.tracer.trace(
                TraceContext::main_cpu(
                    self.current_cycle,
                    Some(u64::from(self.clocks.cpu_clock_hz)),
                ),
                TraceEvent::maskable_interrupt(
                    trace_id::controller::TOWNS_PIC,
                    u16::from(irq),
                    action,
                    None,
                ),
            );
        }
    }

    /// Reasserts or clears the timer IRQ 0 line into the master PIC.
    fn refresh_timer_irq(&mut self) {
        self.set_pic_irq(0, self.timer.irq_active());
    }

    /// Reasserts or clears the VSYNC IRQ 11 line (slave IR3) into the PIC.
    fn refresh_vsync_irq(&mut self) {
        self.set_pic_irq(IRQ_VSYNC, self.video.vsync_irq_pending());
    }

    /// Whether the CRTC is inside the horizontal blanking window of the
    /// current scanline. Raster-effect code polls the FR register's DSPTH bits
    /// for this edge, so it must toggle once per scanline during the vertical
    /// display period.
    pub(crate) fn hsync_active(&self) -> bool {
        let cpu_clock_hz = u64::from(self.clocks.cpu_clock_hz);
        let scanline_cycles = (cpu_clock_hz * SCANLINE_DURATION_NANOS / NANOS_PER_SECOND).max(1);
        let display_cycles = cpu_clock_hz * SCANLINE_DISPLAY_NANOS / NANOS_PER_SECOND;
        (self.current_cycle % scanline_cycles) >= display_cycles
    }

    /// The per-layer vertical display state at the current raster position,
    /// measured from the most recent vertical-sync start edge.
    pub(crate) fn vertical_display_active(&self) -> (bool, bool) {
        let frame_cycles = self.video.frame_cycles(self.clocks.cpu_clock_hz).max(1);
        let into_frame = self
            .current_cycle
            .saturating_sub(self.last_vsync_start_cycle)
            % frame_cycles;
        self.video.vertical_display_active(into_frame, frame_cycles)
    }

    /// Schedules the next VSYNC start edge one frame period ahead.
    fn schedule_next_vsync(&mut self) {
        let period = self.video.frame_cycles(self.clocks.cpu_clock_hz).max(1);
        self.scheduler.schedule(
            EventTowns::VsyncStart,
            self.current_cycle.saturating_add(period),
        );
        self.update_next_event_cycle();
    }

    /// The composed RGBA framebuffer from the last rendered frame.
    pub(crate) fn display_framebuffer(&self) -> &[u8] {
        self.renderer.framebuffer()
    }

    /// The valid `(width, height)` of the composed framebuffer.
    pub(crate) fn display_dimensions(&self) -> (u32, u32) {
        (self.display_width, self.display_height)
    }

    /// Composes one frame into the renderer's framebuffer from CRTC state.
    fn render_frame(&mut self) {
        let display_planes = self.memory.fmr_display_planes();
        let fmr_display_page_offset = self.memory.fmr_display_page_offset();
        let sprite_display_offset = self.sprite.display_vram_offset();
        let resolved = self.video.resolve(
            display_planes,
            fmr_display_page_offset,
            sprite_display_offset,
        );
        let inputs = RenderInputsTowns {
            vram: self.memory.vram(),
            single_page: resolved.single_page,
            priority_page: resolved.priority_page,
            layers: resolved.layers,
            palette_16: resolved.palette_16,
            palette_256: resolved.palette_256,
            width: resolved.width,
            height: resolved.height,
            high_res: resolved.high_res,
            mouse_cursor: resolved.mouse_cursor,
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

    /// Reasserts or clears the RS-232C IRQ 2 line into the master PIC. The
    /// receiver-ready source is gated by its interrupt-enable bit (0x0A08).
    fn refresh_rs232c_irq(&mut self) {
        let rx_int = self.rs232c_int_enable & RS232C_INT_ENABLE_RXRDY != 0
            && self.rs232c.read_status() & 0x02 != 0;
        self.set_pic_irq(IRQ_RS232C, rx_int);
    }

    /// The RS-232C interrupt-reason byte (I/O 0x0A06): the upper bits float high
    /// and bit 0 reflects an active, enabled interrupt source.
    pub(crate) fn rs232c_int_reason(&self) -> u8 {
        let rx_int = self.rs232c_int_enable & RS232C_INT_ENABLE_RXRDY != 0
            && self.rs232c.read_status() & 0x02 != 0;
        0xF8 | u8::from(rx_int)
    }

    /// Advances the serial machine-ID EEPROM state on a write to I/O 0x0032.
    /// Bit 5 is chip-select (active low), bit 6 is ID-reset, bit 7 is the clock.
    pub(crate) fn write_serial_rom(&mut self, value: u8) {
        let last = self.last_serial_rom_command;
        let chip_selected = value & 0x20 == 0;
        if chip_selected && last & 0x80 != 0 && value & 0x80 == 0 {
            // Falling clock edge while selected: restart the bit sequence.
            self.serial_rom_bit_count = 0;
        } else if value & 0xA0 == 0 && last & 0x40 == 0 && value & 0x40 != 0 {
            // Rising ID-reset edge while selected: advance to the next bit.
            self.serial_rom_bit_count = self.serial_rom_bit_count.wrapping_add(1);
        }
        self.last_serial_rom_command = value;
    }

    /// Reads one bit of the serial machine-ID EEPROM (I/O 0x0032). The clock and
    /// ID-reset bits echo back in the upper bits; bit 0 carries the ROM bit,
    /// walking the array from the last byte backwards, least-significant bit first.
    pub(crate) fn read_serial_rom(&self) -> u8 {
        let mut data = self.last_serial_rom_command & 0xC0;
        let serial_rom = self.memory.serial_rom();
        if !serial_rom.is_empty() {
            let index = serial_rom.len() - 1 - usize::from(self.serial_rom_bit_count >> 3);
            let bit = 1u8 << (self.serial_rom_bit_count & 7);
            if serial_rom[index] & bit != 0 {
                data |= 0x01;
            }
        }
        data
    }

    /// Reasserts or clears the keyboard IRQ 1 line into the master PIC.
    fn refresh_keyboard_irq(&mut self) {
        self.set_pic_irq(1, self.keyboard.irq_line());
    }

    /// Reasserts or clears the CD-ROM IRQ 9 line (slave IR1) into the PIC.
    fn refresh_cdrom_irq(&mut self) {
        let (status_irq, data_end_irq) = self.cdc.interrupt_flags();
        if T::ENABLED
            && self.tracer.interested(TraceEventKey::Device {
                device: trace_id::device::TOWNS_CDROM,
                action: trace_id::action::INTERRUPT,
            })
        {
            self.tracer.trace(
                TraceContext::main_cpu(
                    self.current_cycle,
                    Some(u64::from(self.clocks.cpu_clock_hz)),
                ),
                TraceEvent::Device(TraceDeviceEvent {
                    device: trace_id::device::TOWNS_CDROM,
                    action: trace_id::action::INTERRUPT,
                    fields: &[
                        TraceField {
                            name: trace_id::field::STATUS,
                            value: TraceValue::Bool(status_irq),
                        },
                        TraceField {
                            name: trace_id::field::DATA_END,
                            value: TraceValue::Bool(data_end_irq),
                        },
                    ],
                }),
            );
        }
        self.set_pic_irq(IRQ_CDROM, self.cdc.irq_line());
    }

    /// Rearms the CD-ROM controller task from its next internal deadline.
    fn reschedule_cdrom(&mut self) {
        match self.cdc.next_task_cycle() {
            Some(cycle) => self.scheduler.schedule(EventTowns::CdTask, cycle),
            None => self.scheduler.cancel(EventTowns::CdTask),
        }
        self.update_next_event_cycle();
    }

    /// True when DMA channel 3 (CD-ROM) is unmasked with a nonzero remaining count.
    fn cdrom_dma_ready(&self) -> bool {
        self.dmac[DMA_MAIN].channel_unmasked(CDROM_DMA_CHANNEL)
            && self.dmac[DMA_MAIN].transfer_length(CDROM_DMA_CHANNEL) > 0
    }

    /// Dispatches a CD-ROM I/O access to the controller and refreshes its IRQ and
    /// scheduled task afterwards.
    fn cdrom_io_read(&mut self, port: u16) -> u8 {
        let value = self.cdc.io_read(port, self.current_cycle);
        if port == 0x04C2
            && T::ENABLED
            && self.tracer.interested(TraceEventKey::Device {
                device: trace_id::device::TOWNS_CDROM,
                action: trace_id::action::STATUS,
            })
        {
            self.tracer.trace(
                TraceContext::main_cpu(
                    self.current_cycle,
                    Some(u64::from(self.clocks.cpu_clock_hz)),
                ),
                TraceEvent::Device(TraceDeviceEvent {
                    device: trace_id::device::TOWNS_CDROM,
                    action: trace_id::action::STATUS,
                    fields: &[TraceField {
                        name: trace_id::field::BYTES,
                        value: TraceValue::Bytes(&[value]),
                    }],
                }),
            );
        }
        self.refresh_cdrom_irq();
        self.reschedule_cdrom();
        value
    }

    fn cdrom_io_write(&mut self, port: u16, value: u8) {
        let trace_command = port == 0x04C2
            && T::ENABLED
            && self.tracer.interested(TraceEventKey::Device {
                device: trace_id::device::TOWNS_CDROM,
                action: trace_id::action::COMMAND,
            });
        let mut trace_parameters = [0; 8];
        let trace_parameter_count = if trace_command {
            let parameters = self.cdc.params();
            trace_parameters[..parameters.len()].copy_from_slice(parameters);
            parameters.len()
        } else {
            0
        };
        let dma_ready = self.cdrom_dma_ready();
        self.cdc
            .io_write(port, value, self.current_cycle, dma_ready);
        if trace_command {
            self.tracer.trace(
                TraceContext::main_cpu(
                    self.current_cycle,
                    Some(u64::from(self.clocks.cpu_clock_hz)),
                ),
                TraceEvent::Device(TraceDeviceEvent {
                    device: trace_id::device::TOWNS_CDROM,
                    action: trace_id::action::COMMAND,
                    fields: &[
                        TraceField {
                            name: trace_id::field::OPCODE,
                            value: TraceValue::Unsigned(u64::from(value)),
                        },
                        TraceField {
                            name: trace_id::field::PARAMETERS,
                            value: TraceValue::Bytes(&trace_parameters[..trace_parameter_count]),
                        },
                    ],
                }),
            );
        }
        self.refresh_cdrom_irq();
        self.reschedule_cdrom();
    }

    /// Runs the CD-ROM controller task, performing any DMA sector transfer it
    /// requests over channel 3.
    fn service_cdrom_task(&mut self) {
        let dma_ready = self.cdrom_dma_ready();
        let outcome = self.cdc.run_task(self.current_cycle, dma_ready);
        if let Some(sector) = outcome.dma_sector {
            let result = self.dmac[DMA_MAIN].transfer_write_to_memory(CDROM_DMA_CHANNEL, &sector);
            for (address, byte) in result.writes {
                self.memory.write_byte(address, byte);
            }
            // The controller signals ~END to the DMA channel after each sector.
            self.dmac[DMA_MAIN].set_terminal_count(CDROM_DMA_CHANNEL);
            self.cdc.on_dma_transfer_complete(self.current_cycle);
        }
        self.refresh_cdrom_irq();
        self.reschedule_cdrom();
    }

    /// Selects the CD-ROM drive timing: the compatibility mode models the real
    /// drive's per-sector and seek delays for games that depend on them.
    pub(crate) fn set_cdrom_compatibility_timing(&mut self, enabled: bool) {
        let mode = if enabled {
            device::cdrom_towns::CdTimingMode::Compatibility {
                drive_speed: self.model.cd_drive_speed(),
            }
        } else {
            device::cdrom_towns::CdTimingMode::Fast
        };
        self.cdc.set_timing_mode(mode);
    }

    /// Inserts a CD-ROM disc image into the drive.
    pub(crate) fn insert_cdrom(&mut self, image: device::cdrom::CdImage) {
        self.cdc.insert(image, self.current_cycle);
        self.invalidate_dos_cdrom();
        self.refresh_cdrom_irq();
        self.reschedule_cdrom();
    }

    /// Ejects the CD-ROM disc, if any.
    pub(crate) fn eject_cdrom(&mut self) {
        self.cdc.eject(self.current_cycle);
        self.invalidate_dos_cdrom();
        self.refresh_cdrom_irq();
        self.reschedule_cdrom();
    }

    /// Whether a CD-ROM disc is present.
    pub(crate) fn has_cdrom(&self) -> bool {
        self.cdc.has_disc()
    }

    /// Whether a SCSI hard disk is attached.
    pub(crate) fn has_hdd(&self) -> bool {
        self.scsi.has_drive()
    }

    /// Reasserts or clears the FDC interrupt line (IRQ 6, master PIC).
    fn refresh_fdc_irq(&mut self) {
        self.set_pic_irq(IRQ_FDC, self.fdc.irq_line());
    }

    /// Rearms the FDC command task from its next internal deadline.
    fn reschedule_fdc(&mut self) {
        match self.fdc.next_task_cycle() {
            Some(cycle) => self.scheduler.schedule(EventTowns::FdcTask, cycle),
            None => self.scheduler.cancel(EventTowns::FdcTask),
        }
        self.update_next_event_cycle();
    }

    /// Dispatches an FDC I/O read and refreshes its IRQ and scheduled task. The
    /// low nibble of the port selects the register.
    fn fdc_io_read(&mut self, port: u16) -> u8 {
        let value = match port & 0x0F {
            0x00 => self.fdc.read_status(self.current_cycle),
            0x02 => self.fdc.read_track_register(),
            0x04 => self.fdc.read_sector_register(),
            0x06 => self.fdc.read_data_register(),
            0x08 => self.read_drive_status(),
            0x0D => self.read_drive_identification(),
            0x0E => 0xFF,
            _ => 0xFF,
        };
        self.refresh_fdc_irq();
        self.reschedule_fdc();
        value
    }

    /// Emits an FDC read device trace event for a read-sector command.
    fn trace_fdc_read(&mut self) {
        if !T::ENABLED
            || !self.tracer.interested(TraceEventKey::Device {
                device: trace_id::device::TOWNS_FDC,
                action: trace_id::action::READ,
            })
        {
            return;
        }
        let cylinder = self.fdc.read_track_register();
        let record = self.fdc.read_sector_register();
        self.tracer.trace(
            TraceContext::main_cpu(
                self.current_cycle,
                Some(u64::from(self.clocks.cpu_clock_hz)),
            ),
            TraceEvent::Device(TraceDeviceEvent {
                device: trace_id::device::TOWNS_FDC,
                action: trace_id::action::READ,
                fields: &[
                    TraceField {
                        name: trace_id::field::CYLINDER,
                        value: TraceValue::Unsigned(u64::from(cylinder)),
                    },
                    TraceField {
                        name: trace_id::field::RECORD,
                        value: TraceValue::Unsigned(u64::from(record)),
                    },
                ],
            }),
        );
    }

    fn fdc_io_write(&mut self, port: u16, value: u8) {
        match port & 0x0F {
            0x00 => {
                self.fdc.write_command(value, self.current_cycle);
                // WD17xx Type II Read Sector opcodes are 0x80..0x9F.
                if value & 0xE0 == 0x80 {
                    self.trace_fdc_read();
                }
            }
            0x02 => self.fdc.write_track_register(value, self.current_cycle),
            0x04 => self.fdc.write_sector_register(value, self.current_cycle),
            0x06 => self.fdc.write_data_register(value),
            0x08 => self.fdc.write_drive_control(value, self.current_cycle),
            0x0C => self.write_drive_select(value),
            _ => {}
        }
        self.refresh_fdc_irq();
        self.reschedule_fdc();
    }

    /// Runs the FDC command task, performing any DMA sector transfer it requests
    /// over channel 0. Read transfers rely on the DMA counter for terminal count;
    /// the FDC is not forced to signal ~END (the CAMELTRY read-sector quirk).
    fn service_fdc_task(&mut self) {
        let outcome = self.fdc.run_task(self.current_cycle);
        if let Some(sector) = outcome.dma_read {
            let result = self.dmac[DMA_MAIN].transfer_write_to_memory(FDC_DMA_CHANNEL, &sector);
            let transferred = result.transferred;
            for (address, byte) in result.writes {
                self.memory.write_byte(address, byte);
            }
            self.fdc
                .on_read_dma_complete(self.current_cycle, transferred);
        } else if let Some(length) = outcome.dma_write_len {
            let result = self.dmac[DMA_MAIN].transfer_read_from_memory(FDC_DMA_CHANNEL, length);
            let data: Vec<u8> = result
                .addresses
                .iter()
                .map(|&address| self.memory.read_byte(address))
                .collect();
            self.fdc.on_write_dma_complete(&data);
        }
        self.refresh_fdc_irq();
        self.reschedule_fdc();
    }

    /// Returns the current in-memory bytes of the floppy in `drive`, if mounted.
    pub(crate) fn floppy_image_bytes(&self, drive: usize) -> Option<Vec<u8>> {
        self.fdc.drive_image_bytes(drive)
    }

    /// Flushes all mounted floppies to their backing files.
    pub(crate) fn flush_floppies(&mut self) -> Result<(), common::FlushError> {
        self.fdc.flush_all()
    }

    /// Reasserts or clears the SCSI interrupt line (IRQ 8, slave PIC).
    fn refresh_scsi_irq(&mut self) {
        self.set_pic_irq(IRQ_SCSI, self.scsi.irq_line());
    }

    /// Rearms the SCSI command task from its next internal deadline.
    fn reschedule_scsi(&mut self) {
        match self.scsi.next_task_cycle() {
            Some(cycle) => self.scheduler.schedule(EventTowns::ScsiTask, cycle),
            None => self.scheduler.cancel(EventTowns::ScsiTask),
        }
        self.update_next_event_cycle();
    }

    /// Dispatches a SCSI I/O read and refreshes its IRQ and scheduled task.
    fn scsi_io_read(&mut self, port: u16) -> u8 {
        let value = self.scsi.io_read(port, self.current_cycle);
        self.refresh_scsi_irq();
        self.reschedule_scsi();
        value
    }

    fn scsi_io_write(&mut self, port: u16, value: u8) {
        self.scsi.io_write(port, value, self.current_cycle);
        self.refresh_scsi_irq();
        self.reschedule_scsi();
    }

    /// Runs the scheduled SCSI task, attempting any DMA data transfer the
    /// controller requests over channel 1. A transfer only moves data once the
    /// host has programmed and unmasked the channel; otherwise it is retried on
    /// the controller's data interval.
    fn service_scsi_task(&mut self) {
        match self.scsi.run_task(self.current_cycle) {
            ScsiDmaRequest::None => {}
            ScsiDmaRequest::DataIn => self.service_scsi_data_in(),
            ScsiDmaRequest::DataOut => self.service_scsi_data_out(),
        }
        self.refresh_scsi_irq();
        self.reschedule_scsi();
    }

    /// Attempts one DATA IN chunk: moves pending target bytes into memory
    /// through DMA channel 1 and signals ~END for the transferred chunk.
    fn service_scsi_data_in(&mut self) {
        if !self.dmac[DMA_MAIN].channel_unmasked(SCSI_DMA_CHANNEL) {
            self.scsi.retry_data_transfer(self.current_cycle);
            return;
        }
        let data = self.scsi.data_in_remaining().to_vec();
        let result = self.dmac[DMA_MAIN].transfer_write_to_memory(SCSI_DMA_CHANNEL, &data);
        let transferred = result.transferred;
        for (address, byte) in result.writes {
            self.memory.write_byte(address, byte);
        }
        if transferred == 0 {
            self.scsi.retry_data_transfer(self.current_cycle);
        } else {
            self.dmac[DMA_MAIN].set_terminal_count(SCSI_DMA_CHANNEL);
            self.scsi
                .on_data_in_transferred(transferred, self.current_cycle);
        }
    }

    /// Attempts one DATA OUT chunk: collects memory bytes through DMA channel 1
    /// and feeds them to the target, signalling ~END for the collected chunk.
    fn service_scsi_data_out(&mut self) {
        if !self.dmac[DMA_MAIN].channel_unmasked(SCSI_DMA_CHANNEL) {
            self.scsi.retry_data_transfer(self.current_cycle);
            return;
        }
        let remaining = self.scsi.data_out_remaining();
        let result = self.dmac[DMA_MAIN].transfer_read_from_memory(SCSI_DMA_CHANNEL, remaining);
        if result.addresses.is_empty() {
            self.scsi.retry_data_transfer(self.current_cycle);
            return;
        }
        let data: Vec<u8> = result
            .addresses
            .iter()
            .map(|&address| self.memory.read_byte(address))
            .collect();
        self.dmac[DMA_MAIN].set_terminal_count(SCSI_DMA_CHANNEL);
        self.scsi.on_data_out_collected(&data, self.current_cycle);
    }

    /// Attaches a hard disk image with the requested backing at the given SCSI
    /// drive index (0-based) and registers its MS-DOS partitions in the CMOS
    /// drive-assignment table so the Towns OS mounts a drive letter for each
    /// of them (and can therefore boot from the first one). A disk without an
    /// FM Towns partition table registers partition 0.
    pub(crate) fn insert_hdd_backed(
        &mut self,
        drive: usize,
        image: HddImage,
        backing: common::MediaBacking,
    ) {
        self.scsi.insert_drive(
            drive,
            device::disk::mounted_hdd_from_backing(image, backing),
        );
        let partition_count = self.scsi_ms_dos_partition_count(drive).max(1);
        self.scsi.clear_target_drive_activity(drive);
        for partition in 0..partition_count {
            self.memory.register_scsi_hdd(drive as u8, partition);
        }
    }

    /// Returns the number of MS-DOS partitions in the FM Towns partition
    /// table of the SCSI disk at `drive`.
    fn scsi_ms_dos_partition_count(&mut self, drive: usize) -> u8 {
        let Ok(target) = u8::try_from(drive) else {
            return 0;
        };
        let mut disk = dos_adapter::DosDiskIo {
            floppy: &mut self.fdc,
            scsi: &mut self.scsi,
            cdrom: &mut self.cdc,
            os_rom: crate::rom::hle_os_rom_image(),
            current_cycle: self.current_cycle,
        };
        dos::filesystem::towns_partition::read_partition_table(
            dos::drive_map::fm_towns::scsi_device_id(target),
            &mut disk,
        )
        .map_or(0, |table| {
            u8::try_from(table.ms_dos_partition_count()).unwrap_or(u8::MAX)
        })
    }

    /// Returns the current in-memory bytes of the disk at `drive`, if mounted.
    pub(crate) fn hdd_image_bytes(&self, drive: usize) -> Option<Vec<u8>> {
        self.scsi.drive_image_bytes(drive)
    }

    /// Flushes all attached hard disks to their backing files.
    pub(crate) fn flush_hdds(&mut self) -> Result<(), common::FlushError> {
        self.scsi.flush()
    }

    /// Returns the drive types with a guest data transfer since the last call
    /// and clears them.
    pub(crate) fn take_drive_activity(&mut self) -> common::DriveActivity {
        self.scsi.take_drive_activity()
            | common::DriveActivity {
                floppy: self.fdc.take_drive_access(),
                cdrom: self.cdc.take_drive_access(),
                ..common::DriveActivity::default()
            }
    }

    /// Reasserts or clears the shared sound IRQ 13 line (slave IR5). The OPN2 FM
    /// timers and the RF5C68 PCM interrupt are OR-merged onto it.
    fn refresh_sound_irq(&mut self) {
        self.set_pic_irq(
            IRQ_SOUND,
            self.fm.irq_asserted() || self.pcm.interrupt_asserted(),
        );
    }

    /// Drains the OPN2's pending FM timer requests onto the scheduler and routes
    /// its IRQ edge to the shared sound IRQ.
    fn apply_sound_timers(&mut self) {
        // At most two timer actions; copy them out to release the device borrow.
        let actions: [Option<FmTimerAction>; 2] = {
            let drained = self.fm.drain_timers();
            let mut out = [None, None];
            for (slot, action) in out.iter_mut().zip(drained.iter()) {
                *slot = Some(*action);
            }
            out
        };
        for action in actions.into_iter().flatten() {
            match action {
                FmTimerAction::Schedule {
                    timer_id,
                    fire_cycle,
                } => {
                    let kind = if timer_id == 0 {
                        EventTowns::FmTimerA
                    } else {
                        EventTowns::FmTimerB
                    };
                    self.scheduler.schedule(kind, fire_cycle);
                }
                FmTimerAction::Cancel { timer_id } => {
                    let kind = if timer_id == 0 {
                        EventTowns::FmTimerA
                    } else {
                        EventTowns::FmTimerB
                    };
                    self.scheduler.cancel(kind);
                }
            }
        }
        if self.fm.take_irq_change().is_some() {
            self.refresh_sound_irq();
        }
        self.update_next_event_cycle();
    }

    /// Synchronizes the RF5C68, updates the sound IRQ and schedules the next PCM interrupt.
    fn reschedule_pcm_interrupt(&mut self) {
        self.pcm.sync(self.current_cycle);
        self.refresh_sound_irq();
        match self.pcm.next_interrupt_cycle() {
            Some(cycle) => self.scheduler.schedule(EventTowns::PcmInterrupt, cycle),
            None => self.scheduler.cancel(EventTowns::PcmInterrupt),
        }
        self.update_next_event_cycle();
    }

    /// Passes the mute latch, the audio-out enable and the CD electronic volume to the sources.
    fn update_sound_gains(&mut self) {
        let output_gain = if self.sound_audio & AUDIO_OUT_ENABLE != 0 {
            1.0
        } else {
            0.0
        };
        let gain = |audible_bit: u8| {
            if self.sound_mute & audible_bit != 0 {
                output_gain
            } else {
                0.0
            }
        };
        let (fm_gain, pcm_gain) = (gain(MUTE_FM_AUDIBLE), gain(MUTE_PCM_AUDIBLE));
        let cd_gain = [ELEVOL_CD_LEFT, ELEVOL_CD_RIGHT]
            .map(|channel| output_gain * self.elevol[ELEVOL_CD].channel_ratio(channel));
        self.fm.set_fm_gain([fm_gain; 2], self.current_cycle);
        self.pcm.set_output_gain(pcm_gain, self.current_cycle);
        self.cdc.set_audio_gain(cd_gain, self.current_cycle);
    }

    /// Generates the audio up to the current cycle into `output` (interleaved
    /// stereo), returning the number of samples written.
    ///
    /// The audio ends before a PCM interrupt that the machine did not serve
    /// yet. Band limited sources write into the open block of the mixer. The
    /// other sources add to the read frames.
    ///
    /// The mute latch, the audio-out enable, and the CD electronic volume gate
    /// the mix only: muted chips still advance.
    pub(crate) fn generate_audio_samples(&mut self, volume: f32, output: &mut [f32]) -> usize {
        let end_cycle = self
            .scheduler
            .event_cycle(EventTowns::PcmInterrupt)
            .map_or(self.current_cycle, |cycle| {
                self.current_cycle.min(cycle.saturating_sub(1))
            });
        self.mixer.open_block(self.cycle_clock.time(end_cycle));
        self.beeper.write(&mut self.mixer);
        self.fm.write(&mut self.mixer, FM_OUTPUT_GAIN);
        self.pcm.write(&mut self.mixer, 1.0);
        self.cdc.write_audio(&mut self.mixer, 1.0);
        let count = self.mixer.read(volume, output);
        #[cfg(any(feature = "mt32", feature = "sc55"))]
        let output = &mut output[..count];

        self.apply_sound_timers();

        // FM Towns RS-MIDI: bytes the guest transmits on the RS-232C port are
        // captured by the USART and forwarded to whichever module is installed.
        #[cfg(feature = "mt32")]
        if let Some(ref mut mt32) = self.mt32 {
            mt32.exchange(volume, output, |buffer| self.rs232c.flush_midi_into(buffer));
        }
        #[cfg(feature = "sc55")]
        if let Some(ref mut sc55) = self.sc55 {
            sc55.exchange(volume, output, |buffer| self.rs232c.flush_midi_into(buffer));
        }

        count
    }

    /// Writes the CMOS boot-device type and boot-device bytes the IPL reads.
    pub(crate) fn set_boot_device_cmos(&mut self, device_type: u8, boot_device: u8) {
        self.memory.set_boot_device_cmos(device_type, boot_device);
    }

    /// Reschedules an interrupt-capable timer channel's next edge, or cancels it
    /// when the channel is not producing edges.
    fn reschedule_timer(&mut self, channel: usize) {
        let event = match channel {
            0 => EventTowns::TimerChannel0,
            1 => EventTowns::TimerChannel1,
            _ => return,
        };
        match self
            .timer
            .interrupt_period_cycles(channel, self.clocks.cpu_clock_hz)
        {
            Some(period) => self
                .scheduler
                .schedule(event, self.current_cycle.saturating_add(period.max(1))),
            None => self.scheduler.cancel(event),
        }
        self.update_next_event_cycle();
    }

    /// Recomputes the next scheduled event cycle.
    fn update_next_event_cycle(&mut self) {
        self.next_event_cycle = self.scheduler.next_event_cycle().unwrap_or(u64::MAX);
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
                EventTowns::TimerChannel0 => {
                    self.timer.latch_channel_out(0);
                    self.refresh_timer_irq();
                    self.reschedule_timer(0);
                }
                EventTowns::TimerChannel1 => {
                    self.timer.latch_channel_out(1);
                    self.refresh_timer_irq();
                    // Channel 1 is one-shot; it re-arms only on reprogramming.
                }
                EventTowns::KeyboardReady => {}
                EventTowns::VsyncStart => {
                    self.last_vsync_start_cycle = event.fire_cycle;
                    self.video.enter_vsync();
                    self.memory.set_sync_status(true, false);
                    self.refresh_vsync_irq();
                    // The frame that ends at this VSYNC still shows the sprite page
                    // of its scan-out. The page flip applies to the next frame.
                    self.render_frame();
                    self.trace_presentation();
                    // Sprites only transfer when the screen mode presents layer 1
                    // as a 16 bpp 512-byte-per-line page.
                    if self.video.screen_mode_accepts_sprite()
                        && let Some(delay) = self.sprite.on_vsync_start()
                    {
                        self.scheduler.schedule(
                            EventTowns::SpriteFinish,
                            self.current_cycle.saturating_add(delay.max(1)),
                        );
                    }
                    let duration = self.vsync_duration_cycles();
                    self.scheduler.schedule(
                        EventTowns::VsyncEnd,
                        self.current_cycle.saturating_add(duration),
                    );
                    self.schedule_next_vsync();
                }
                EventTowns::VsyncEnd => {
                    self.video.leave_vsync();
                    self.memory.set_sync_status(false, false);
                }
                EventTowns::CdTask => {
                    self.service_cdrom_task();
                }
                EventTowns::FmTimerA => {
                    self.fm.timer_expired(0, event.fire_cycle);
                    self.apply_sound_timers();
                }
                EventTowns::FmTimerB => {
                    self.fm.timer_expired(1, event.fire_cycle);
                    self.apply_sound_timers();
                }
                EventTowns::SpriteFinish => {
                    if let Some(params) = self.sprite.on_finish() {
                        self.memory.render_sprites(&params);
                    }
                }
                EventTowns::FdcTask => {
                    self.service_fdc_task();
                }
                EventTowns::ScsiTask => {
                    self.service_scsi_task();
                }
                EventTowns::FloppyArrival => {
                    self.on_floppy_arrival();
                }
                EventTowns::PcmInterrupt => {
                    self.reschedule_pcm_interrupt();
                }
            }
        }
        self.update_next_event_cycle();
    }

    /// The vertical-sync pulse duration in CPU cycles.
    fn vsync_duration_cycles(&self) -> u64 {
        (u64::from(self.clocks.cpu_clock_hz) * VSYNC_DURATION_MICROS / MICROS_PER_SECOND).max(1)
    }

    /// Charges one memory access at `address` its programmed wait-state cycles:
    /// the VRAM wait latch for video memory, the main-RAM wait latch otherwise.
    /// Called once per access regardless of width, matching a single bus cycle
    /// on the 32-bit data bus; the 386SX 16-bit split penalty is charged by the
    /// CPU core.
    fn charge_memory_wait(&mut self, address: u32) {
        if self.memory.is_video_memory(address) {
            self.pending_wait_cycles += VRAM_BASELINE_WAIT_CYCLES + i64::from(self.vram_wait);
        } else {
            self.pending_wait_cycles += i64::from(self.main_ram_wait);
        }
    }

    /// Reads a byte through the memory-mapped windows (RF5C68 wave RAM, FMR
    /// buzzer control) and the physical memory map, without charging waits.
    /// Reads one byte of physical memory without device side effects, for
    /// inspection. This goes straight through the physical memory decode and
    /// never touches the PCM wave window, the buzzer gate, or other MMIO.
    pub fn peek_byte(&mut self, physical_address: u32) -> u8 {
        self.memory.read_byte(physical_address)
    }

    /// Writes one byte through the physical memory decode without device side
    /// effects, for mutation. Writes to ROM windows are dropped.
    pub fn poke_byte(&mut self, physical_address: u32, value: u8) {
        self.memory.write_byte(physical_address, value);
    }

    fn read_byte_data(&mut self, address: u32) -> u8 {
        if (RF5C68_WAVE_WINDOW_BASE..RF5C68_WAVE_WINDOW_END).contains(&address) {
            return self
                .pcm
                .read_wave_ram((address - RF5C68_WAVE_WINDOW_BASE) as u16);
        }
        if address == TOWNSMEMIO_BUZZER_CONTROL && self.memory.fmr_window_mapped() {
            self.buzzer_memio = true;
            self.refresh_beeper_gate();
        }
        self.memory.read_byte(address)
    }

    /// Writes a byte through the memory-mapped windows and the physical memory
    /// map, without charging waits.
    fn write_byte_data(&mut self, address: u32, value: u8) {
        if (RF5C68_WAVE_WINDOW_BASE..RF5C68_WAVE_WINDOW_END).contains(&address) {
            self.pcm.write_wave_ram(
                (address - RF5C68_WAVE_WINDOW_BASE) as u16,
                value,
                self.current_cycle,
            );
            return;
        }
        if address == TOWNSMEMIO_BUZZER_CONTROL && self.memory.fmr_window_mapped() {
            self.buzzer_memio = false;
            self.refresh_beeper_gate();
        }
        self.memory.write_byte(address, value);
    }

    fn read_byte_for_cpu<const FETCH: bool>(&mut self, address: u32) -> u8 {
        self.charge_memory_wait(address);
        let value = self.read_byte_data(address);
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
                    u64::from(address),
                    TraceAccessWidth::Byte,
                    Some(u64::from(value)),
                    true,
                ),
            );
        }
        value
    }

    /// Reads one word with a single wait charge and the requested trace kind.
    fn read_word_for_cpu<const FETCH: bool>(&mut self, address: u32) -> u16 {
        self.charge_memory_wait(address);
        let value = u16::from(self.read_byte_data(address))
            | (u16::from(self.read_byte_data(address.wrapping_add(1))) << 8);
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
                    u64::from(address),
                    TraceAccessWidth::Word,
                    Some(u64::from(value)),
                    true,
                ),
            );
        }
        value
    }

    /// Reads one doubleword with a single wait charge and the requested trace kind.
    fn read_dword_for_cpu<const FETCH: bool>(&mut self, address: u32) -> u32 {
        self.charge_memory_wait(address);
        let value = u32::from(self.read_byte_data(address))
            | (u32::from(self.read_byte_data(address.wrapping_add(1))) << 8)
            | (u32::from(self.read_byte_data(address.wrapping_add(2))) << 16)
            | (u32::from(self.read_byte_data(address.wrapping_add(3))) << 24);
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
                    u64::from(address),
                    TraceAccessWidth::Dword,
                    Some(u64::from(value)),
                    true,
                ),
            );
        }
        value
    }
}

impl<T: TraceSink> Bus for TownsBus<T> {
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
        self.charge_memory_wait(address);
        self.write_byte_data(address, value);
        if T::ENABLED {
            self.tracer.trace(
                TraceContext::main_cpu(
                    self.current_cycle,
                    Some(u64::from(self.clocks.cpu_clock_hz)),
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

    fn read_word(&mut self, address: u32) -> u16 {
        self.read_word_for_cpu::<false>(address)
    }

    fn write_word(&mut self, address: u32, value: u16) {
        self.charge_memory_wait(address);
        self.write_byte_data(address, value as u8);
        self.write_byte_data(address.wrapping_add(1), (value >> 8) as u8);
        if T::ENABLED {
            self.tracer.trace(
                TraceContext::main_cpu(
                    self.current_cycle,
                    Some(u64::from(self.clocks.cpu_clock_hz)),
                ),
                TraceEvent::access(
                    TraceAddressSpace::MAIN_MEMORY,
                    TraceAccessKind::Write,
                    u64::from(address),
                    TraceAccessWidth::Word,
                    Some(u64::from(value)),
                    true,
                ),
            );
        }
    }

    fn read_dword(&mut self, address: u32) -> u32 {
        self.read_dword_for_cpu::<false>(address)
    }

    fn write_dword(&mut self, address: u32, value: u32) {
        self.charge_memory_wait(address);
        self.write_byte_data(address, value as u8);
        self.write_byte_data(address.wrapping_add(1), (value >> 8) as u8);
        self.write_byte_data(address.wrapping_add(2), (value >> 16) as u8);
        self.write_byte_data(address.wrapping_add(3), (value >> 24) as u8);
        if T::ENABLED {
            self.tracer.trace(
                TraceContext::main_cpu(
                    self.current_cycle,
                    Some(u64::from(self.clocks.cpu_clock_hz)),
                ),
                TraceEvent::access(
                    TraceAddressSpace::MAIN_MEMORY,
                    TraceAccessKind::Write,
                    u64::from(address),
                    TraceAccessWidth::Dword,
                    Some(u64::from(value)),
                    true,
                ),
            );
        }
    }

    fn drain_wait_cycles(&mut self) -> i64 {
        core::mem::take(&mut self.pending_wait_cycles)
    }

    fn cpu_should_yield(&self) -> bool {
        T::ENABLED && self.tracer.yield_requested()
            || self.hle_bios() && self.bios.take_yield_requested()
    }

    fn io_read_byte(&mut self, port: u16) -> u8 {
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

    fn io_write_word(&mut self, port: u16, value: u16) {
        // The high-res "image out" register file uses 16/32-bit accesses: the
        // index latch takes a full 16-bit word, and a 32-bit register write
        // arrives as a low word to 0x0474 then a high word to 0x0476 (the latter
        // completing the access and advancing the palette index). Everything
        // else keeps the default two-byte decomposition.
        match port {
            0x0472 => {
                self.video.write_high_res_addr_word(value);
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
            }
            0x0474 => {
                self.video.write_high_res_data_low_word(value);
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
            }
            0x0476 => {
                self.video.write_high_res_data_high_word(value);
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
            }
            _ => {
                self.io_write_byte(port, value as u8);
                self.io_write_byte(port.wrapping_add(1), (value >> 8) as u8);
            }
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
                    Some(u64::from(self.clocks.cpu_clock_hz)),
                ),
                TraceEvent::interrupt(
                    trace_id::controller::TOWNS_PIC,
                    TraceInterruptKind::Maskable,
                    acknowledge.line.map(u16::from),
                    TraceInterruptAction::Acknowledge,
                    Some(u32::from(acknowledge.vector)),
                ),
            );
        }
        acknowledge.vector
    }

    fn reset_pending(&self) -> bool {
        self.soft_reset_pending || self.power_off_requested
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
}

#[cfg(test)]
mod tests {
    use common::{
        Bus, CpuMode, TraceAccess, TraceAccessKind, TraceAccessWidth, TraceContext, TraceEvent,
        TraceInterrupt, TraceInterruptAction, TraceSink,
    };
    use device::{
        beeper::Beeper,
        cdrom::CdImage,
        opn_fm::{OpnChip, Ymf276},
        rf5c68::RF5C68_SAMPLE_RATE,
        timer_towns::TIMER_CLOCK_HZ,
    };
    use step_synthesis::{Clock, Delay, OUTPUT_SAMPLE_RATE, Rate, SampleSource, StereoMixer};
    use test_support::{
        allocation::count_allocations,
        encoded_state::overwrite_after,
        fm::{OPN_HOLD, OPN_MUTE, OPN_TONE, OPN_UNMUTE},
        sound::{assert_close, assert_common_delay, rise_frame, step_delay, stream_edge},
    };

    use super::TownsBus;
    use crate::{config::TownsModel, rom::LoadedRoms};

    #[derive(Default)]
    struct AccessTrace {
        kinds: Vec<TraceAccessKind>,
        accesses: Vec<TraceAccess>,
        interrupts: Vec<TraceInterrupt>,
        command_parameters: Vec<Vec<u8>>,
    }

    impl TraceSink for AccessTrace {
        fn trace(&mut self, _context: TraceContext, event: TraceEvent<'_>) {
            match event {
                TraceEvent::Access(access) => {
                    self.kinds.push(access.kind);
                    self.accesses.push(access);
                }
                TraceEvent::Interrupt(interrupt) => self.interrupts.push(interrupt),
                TraceEvent::Device(device)
                    if device.device == common::trace_id::device::TOWNS_CDROM
                        && device.action == common::trace_id::action::COMMAND =>
                {
                    let parameters = device
                        .fields
                        .iter()
                        .find(|field| field.name == common::trace_id::field::PARAMETERS)
                        .and_then(|field| match field.value {
                            common::TraceValue::Bytes(parameters) => Some(parameters.to_vec()),
                            _ => None,
                        })
                        .expect("command parameters field");
                    self.command_parameters.push(parameters);
                }
                _ => {}
            }
        }
    }

    fn traced_bus() -> TownsBus<AccessTrace> {
        let roms = LoadedRoms {
            firmware: crate::rom::TownsFirmware::Rom {
                system: vec![0; 0x4_0000],
                os: vec![0; 0x8_0000],
            },
            font: vec![0; 0x4_0000],
            f20: vec![0; 0x8_0000],
            dictionary: vec![0; 0x8_0000],
            serial: vec![0; 0x20],
        };
        TownsBus::new_with_trace_sink(
            TownsModel::FmTownsIIMx,
            CpuMode::High,
            roms,
            48_000,
            AccessTrace::default(),
        )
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
    fn wide_opcode_fetches_keep_width_and_single_wait_charge() {
        let mut bus = traced_bus();
        bus.main_ram_wait = 3;

        Bus::fetch_opcode_word(&mut bus, 0);
        assert_eq!(Bus::drain_wait_cycles(&mut bus), 3);
        Bus::fetch_opcode_dword(&mut bus, 4);
        assert_eq!(Bus::drain_wait_cycles(&mut bus), 3);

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
    fn cdrom_command_trace_preserves_submitted_parameters() {
        let mut bus = traced_bus();
        let parameters = [0x00, 0x02, 0x00, 0x00, 0x03, 0x00, 0x01, 0x00];

        for parameter in parameters {
            Bus::io_write_byte(&mut bus, 0x04C4, parameter);
        }
        Bus::io_write_byte(&mut bus, 0x04C2, 0x04);

        assert_eq!(bus.tracer().command_parameters, [parameters]);
    }

    #[test]
    fn duplicate_irq_updates_trace_only_transitions() {
        let mut bus = traced_bus();

        bus.set_pic_irq(8, true);
        bus.set_pic_irq(8, true);
        bus.set_pic_irq(8, false);
        bus.set_pic_irq(8, false);

        assert_eq!(bus.tracer().interrupts.len(), 2);
        assert_eq!(bus.tracer().interrupts[0].line, Some(8));
        assert_eq!(
            bus.tracer().interrupts[0].action,
            TraceInterruptAction::Assert
        );
        assert_eq!(bus.tracer().interrupts[1].line, Some(8));
        assert_eq!(
            bus.tracer().interrupts[1].action,
            TraceInterruptAction::Clear
        );
    }

    #[test]
    fn interrupt_acknowledgement_is_traced() {
        let mut bus = traced_bus();
        bus.pic.write_port0(0, 0x11);
        bus.pic.write_port2(0, 0x08);
        bus.pic.write_port2(0, 0x80);
        bus.pic.write_port2(0, 0x01);
        bus.pic.write_port2(0, 0x00);
        bus.pic.write_port0(1, 0x11);
        bus.pic.write_port2(1, 0x10);
        bus.pic.write_port2(1, 0x07);
        bus.pic.write_port2(1, 0x01);
        bus.pic.write_port2(1, 0x00);
        bus.pic.set_irq(8);

        let vector = Bus::acknowledge_irq(&mut bus);

        assert_eq!(bus.tracer().interrupts.len(), 1);
        assert_eq!(bus.tracer().interrupts[0].line, Some(8));
        assert_eq!(bus.tracer().interrupts[0].vector, Some(u32::from(vector)));
    }

    /// Returns a bus that runs the HLE firmware with the generated serial
    /// ROM of the MX.
    fn hle_bus() -> TownsBus {
        let roms = LoadedRoms {
            firmware: crate::rom::TownsFirmware::Hle,
            font: vec![0; 0x4_0000],
            f20: vec![0xFF; 0x8_0000],
            dictionary: vec![0xFF; 0x8_0000],
            serial: crate::serial_rom::generate_serial_rom(TownsModel::FmTownsIIMx),
        };
        TownsBus::new(TownsModel::FmTownsIIMx, CpuMode::High, roms, 48_000)
    }

    /// Reads `count` bits of the serial ROM through I/O `0032h` from bit
    /// `first` on, least significant bit first.
    fn read_serial_bits(bus: &mut TownsBus, first: u32, count: u32) -> u32 {
        /// Clock bit of I/O `0032h`. Its falling edge restarts the bit sequence.
        const CLOCK: u8 = 0x80;
        /// ID reset bit of I/O `0032h`. Its rising edge advances to the next bit.
        const ID_RESET: u8 = 0x40;
        Bus::io_write_byte(bus, 0x0032, CLOCK);
        Bus::io_write_byte(bus, 0x0032, 0x00);
        for _ in 0..first {
            Bus::io_write_byte(bus, 0x0032, ID_RESET);
            Bus::io_write_byte(bus, 0x0032, 0x00);
        }
        let mut value = 0;
        for bit in 0..count {
            value |= u32::from(Bus::io_read_byte(bus, 0x0032) & 0x01) << bit;
            Bus::io_write_byte(bus, 0x0032, ID_RESET);
            Bus::io_write_byte(bus, 0x0032, 0x00);
        }
        value
    }

    #[test]
    fn inserted_hdd_registers_every_ms_dos_partition() {
        /// CMOS index of the drive assignment slot of D:.
        const SLOT_D: usize = 0xEE + 3 * 2;
        let mut image = vec![0u8; 128 * 1024];
        let table = &mut image[0x200..0x400];
        table[..6].copy_from_slice(&dos::filesystem::towns_partition::FUJITSU_SIGNATURE);
        table[0x0E..0x10].copy_from_slice(&0x0200u16.to_le_bytes());
        for (index, system_type) in [0x01u8, 0x90, 0x01].into_iter().enumerate() {
            let entry = &mut table[0x20 + index * 0x30..0x50 + index * 0x30];
            entry[1] = system_type;
            entry[2..6].copy_from_slice(&(3 + index as u32 * 0x40).to_le_bytes());
            entry[6..10].copy_from_slice(&0x40u32.to_le_bytes());
        }
        let mut bus = traced_bus();
        bus.insert_hdd_backed(
            1,
            device::disk::HddImage::from_raw_flat(image).unwrap(),
            common::MediaBacking::Ram,
        );
        let slots: Vec<u8> = (SLOT_D..SLOT_D + 6)
            .map(|index| bus.memory.cmos_byte(index))
            .collect();
        assert_eq!(slots, [0x02, 0x10, 0x02, 0x11, 0xFF, 0xFF]);
    }

    #[test]
    fn generated_serial_rom_reads_back_in_the_port_bit_order() {
        let mut bus = hle_bus();
        assert_eq!(read_serial_bits(&mut bus, 72, 16), 0xFFFF);
        assert_eq!(read_serial_bits(&mut bus, 64, 8), 0x0C);
        assert_eq!(read_serial_bits(&mut bus, 56, 8), 0x02);
        assert_eq!(read_serial_bits(&mut bus, 88, 8), 0xFE);
        assert_eq!(read_serial_bits(&mut bus, 248, 8), 0x04);
    }

    /// Builds a one-track floppy with two 256-byte sectors.
    fn two_sector_floppy() -> device::floppy::FloppyImage {
        use device::floppy::{D88Disk, D88MediaType, D88Sector, FloppyImage};
        let sectors = (1..=2)
            .map(|record| D88Sector {
                cylinder: 0,
                head: 0,
                record,
                size_code: 1,
                sector_count: 2,
                mfm_flag: 0x00,
                deleted: 0x00,
                status: 0x00,
                reserved: [0; 5],
                data: vec![record; 256],
                source_offset: None,
            })
            .collect();
        FloppyImage::from_d88(D88Disk::from_tracks(
            String::new(),
            false,
            D88MediaType::Disk2HD,
            vec![Some(sectors)],
        ))
    }

    /// Builds a bus with a SCSI disk at ID 0, a floppy in drive 0 and a
    /// data CD.
    fn bus_with_media() -> TownsBus<AccessTrace> {
        let mut bus = traced_bus();
        let hdd = device::disk::HddImage::from_raw_flat(vec![0; 256 * 512]).unwrap();
        bus.insert_hdd_backed(0, hdd, common::MediaBacking::Ram);
        bus.insert_floppy_backed(0, two_sector_floppy(), common::MediaBacking::Ram);
        let cue = "FILE \"test.bin\" BINARY\n  TRACK 01 MODE1/2048\n    INDEX 01 00:00:00\n";
        bus.insert_cdrom(device::cdrom::CdImage::from_cue(cue, vec![0; 2048 * 20]).unwrap());
        bus
    }

    #[test]
    fn hle_transfers_report_their_drive_types() {
        use common::{CdromIo, DiskIo, DriveActivity};

        let mut bus = bus_with_media();
        let mut disk = super::dos_adapter::DosDiskIo {
            floppy: &mut bus.fdc,
            scsi: &mut bus.scsi,
            cdrom: &mut bus.cdc,
            os_rom: crate::rom::hle_os_rom_image(),
            current_cycle: bus.current_cycle,
        };
        assert!(disk.read_sectors(0xB0, 1, 2).is_ok());
        assert!(disk.write_sectors(0xB0, 3, &[0x5A; 512]).is_ok());
        assert_eq!(
            bus.take_drive_activity(),
            DriveActivity {
                hard_disk: true,
                ..DriveActivity::default()
            }
        );

        let mut disk = super::dos_adapter::DosDiskIo {
            floppy: &mut bus.fdc,
            scsi: &mut bus.scsi,
            cdrom: &mut bus.cdc,
            os_rom: crate::rom::hle_os_rom_image(),
            current_cycle: bus.current_cycle,
        };
        assert!(disk.read_sectors(0x20, 0, 1).is_ok());
        assert!(disk.write_sectors(0x20, 1, &[0x33; 256]).is_ok());
        let mut sector = [0u8; 2048];
        assert_eq!(disk.read_sector_cooked(2, &mut sector), Some(2048));
        assert_eq!(
            bus.take_drive_activity(),
            DriveActivity {
                floppy: true,
                cdrom: true,
                ..DriveActivity::default()
            }
        );
        assert!(bus.take_drive_activity().is_idle());
    }

    #[test]
    fn media_handling_metadata_and_state_report_no_drive_activity() {
        use common::{CdromIo, DiskIo};

        let mut bus = bus_with_media();
        let disk = super::dos_adapter::DosDiskIo {
            floppy: &mut bus.fdc,
            scsi: &mut bus.scsi,
            cdrom: &mut bus.cdc,
            os_rom: crate::rom::hle_os_rom_image(),
            current_cycle: bus.current_cycle,
        };
        assert_eq!(DiskIo::total_sectors(&disk, 0xB0), Some(256));
        assert_eq!(disk.sector_size(0x20), Some(256));
        assert!(disk.track_info(1).is_some());
        let state = bus
            .capture_runtime_state()
            .expect("capture of the bus state");
        bus.restore_runtime_state(state)
            .expect("restore of the bus state");
        bus.flush_hdds().expect("flush succeeds");
        bus.flush_floppies().expect("flush succeeds");
        bus.eject_floppy(0);
        bus.eject_cdrom();

        assert!(bus.take_drive_activity().is_idle());
    }

    /// Plays 10000 uneven audio steps and checks that no output frame is lost.
    fn assert_frames_follow_the_elapsed_time(create_bus: impl Fn() -> TownsBus) {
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
        assert_frames_follow_the_elapsed_time(hle_bus);
    }

    /// Reload value of the tone, about 1 kHz to 2 kHz.
    const TONE_RELOAD: u16 = 307;

    /// Starts the tone of the beeper.
    fn start_tone(bus: &mut TownsBus) {
        let [low, high] = TONE_RELOAD.to_le_bytes();
        Bus::io_write_byte(bus, 0x46, 0xB6);
        Bus::io_write_byte(bus, 0x44, low);
        Bus::io_write_byte(bus, 0x44, high);
        Bus::io_write_byte(bus, 0x60, 0x04);
    }

    /// Closes the gate of the beeper.
    fn stop_tone(bus: &mut TownsBus) {
        Bus::io_write_byte(bus, 0x60, 0x00);
    }

    #[test]
    fn beeper_changes_take_effect_at_their_cycle() {
        const START_CYCLE: u64 = 12_345;
        const STOP_CYCLE: u64 = 123_457;
        const END_CYCLE: u64 = 150_001;
        let mut bus = hle_bus();
        let mut beeper = Beeper::new(bus.beeper.kind(), bus.cycle_clock, TIMER_CLOCK_HZ);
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

    /// Opens the gate of the beeper after `writes` to I/O ports and returns the left channel of
    /// the sound.
    fn beeper_frames(writes: &[(u16, u8)], count: usize) -> Vec<f32> {
        let mut bus = hle_bus();
        for &(port, value) in writes.iter().chain(&[(0x60, 0x04)]) {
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
            (0xB6, 0x1000, 4_096),
        ] {
            let [low, high] = u16::to_le_bytes(count);
            let writes = [(0x46, control), (0x44, low), (0x44, high)];
            // The sound has a delay of 47 frames.
            let quarter_frame = |quarter: u64| {
                (quarter * period_ticks * 12_000 / u64::from(TIMER_CLOCK_HZ)) as usize + 47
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
        let one = [(0x46, 0xB6), (0x44, 0x01), (0x44, 0x00)];
        for writes in [&[][..], &one[..]] {
            let frames = beeper_frames(writes, 4_800);
            assert!(frames.iter().all(|sample| *sample == 0.0), "{writes:?}");
        }
    }

    #[test]
    fn restored_bus_continues_the_sound_bit_identically() {
        let play = |bus: &mut TownsBus| {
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
        let mut bus = hle_bus();
        start_tone(&mut bus);
        bus.set_current_cycle(50_000);
        bus.generate_audio_samples(1.0, &mut [0.0; 20]);
        bus.set_current_cycle(100_000);
        stop_tone(&mut bus);
        start_tone(&mut bus);
        let state = bus.capture_runtime_state().expect("the state is captured");
        let mut restored = hle_bus();
        restored
            .restore_runtime_state(state)
            .expect("the state is restored");

        let expected = play(&mut bus);
        assert!(expected.iter().any(|sample| *sample != 0.0));
        assert_eq!(play(&mut restored), expected);
    }

    /// Advances the bus event by event up to `end` and returns the number of served events.
    fn run_events_until(bus: &mut TownsBus, end: u64) -> usize {
        let mut events = 0;
        while bus.next_event_cycle <= end {
            bus.set_current_cycle(bus.next_event_cycle.max(bus.current_cycle));
            events += 1;
        }
        bus.set_current_cycle(end);
        events
    }

    /// Opens all outputs and starts one looping PCM channel with an interrupt of its first bank.
    fn start_pcm(bus: &mut TownsBus) {
        for (port, value) in [(0x04EC, 0x40), (0x04D5, 0x03), (0x04F7, 0x00)] {
            Bus::io_write_byte(bus, port, value);
        }
        for offset in 0..0x1000 {
            let value = if (offset / 40) % 2 == 0 { 0xC0 } else { 0x40 };
            Bus::write_byte(bus, super::RF5C68_WAVE_WINDOW_BASE + offset, value);
        }
        Bus::write_byte(bus, super::RF5C68_WAVE_WINDOW_BASE + 0xFFF, 0xFF);
        let registers = [
            (0x04EA, 0x01),
            (0x04F7, 0xC0),
            (0x04F0, 0xFF),
            (0x04F1, 0xFF),
            (0x04F2, 0x00),
            (0x04F3, 0x0C),
            (0x04F6, 0x00),
            (0x04F7, 0x80),
            (0x04F8, 0xFE),
        ];
        for (port, value) in registers {
            Bus::io_write_byte(bus, port, value);
        }
    }

    /// Inserts a disc of four seconds with a constant level and plays its first second.
    fn start_cd(bus: &mut TownsBus, is_repeated: bool) {
        let cue = "FILE \"test.bin\" BINARY\n  TRACK 01 AUDIO\n    INDEX 01 00:00:00\n";
        let image = CdImage::from_cue(cue, vec![0x20; 2352 * 300]).unwrap();
        bus.insert_cdrom(image);
        play_first_second(bus, is_repeated);
    }

    fn play_first_second(bus: &mut TownsBus, is_repeated: bool) {
        for parameter in [0, 2, 0, 0, 3, 0, u8::from(is_repeated), 0] {
            Bus::io_write_byte(bus, 0x04C4, parameter);
        }
        Bus::io_write_byte(bus, 0x04C2, 0x04);
    }

    /// Reads the audio up to the current cycle.
    fn read_audio(bus: &mut TownsBus) -> Vec<f32> {
        let mut output = vec![0.0; 1 << 17];
        let count = bus.generate_audio_samples(1.0, &mut output);
        output.truncate(count);
        output
    }

    #[test]
    fn pcm_interrupts_come_at_the_cycle_of_their_sample() {
        const START_CYCLE: u64 = 100_000;
        let mut bus = hle_bus();
        let cycles_per_second = u64::from(bus.clocks.cpu_clock_hz);
        bus.scheduler.cancel(super::EventTowns::VsyncStart);
        bus.set_current_cycle(START_CYCLE);
        start_pcm(&mut bus);
        // 4095 wave bytes at 1.5 bytes a sample. The first sample plays the first byte, and the
        // sample of the interrupt plays the first byte again.
        let interrupt_cycle = |samples: u64| {
            let sample = START_CYCLE * 8_000_000 / (384 * cycles_per_second) + samples;
            (sample * 384 * cycles_per_second).div_ceil(8_000_000)
        };
        let is_pending = |bus: &TownsBus| bus.pic.state.chips[1].irr & 0x20 != 0;
        let mut events = 0;
        for samples in [2_731, 2_731 + 2_730] {
            let cycle = interrupt_cycle(samples);
            events += run_events_until(&mut bus, cycle - 1);
            assert!(!is_pending(&bus), "{samples}");
            // The generation of audio leaves the interrupt to its event.
            read_audio(&mut bus);
            assert!(!is_pending(&bus), "{samples}");
            events += run_events_until(&mut bus, cycle);
            assert!(is_pending(&bus), "{samples}");
            assert_eq!(Bus::io_read_byte(&mut bus, 0x04E9), 0x08);
            assert_eq!(Bus::io_read_byte(&mut bus, 0x04EB), 0x01);
            assert!(!is_pending(&bus), "{samples}");
        }
        assert!(events < 40, "{events}");
    }

    #[test]
    fn audio_ends_before_an_overdue_pcm_interrupt() {
        let started_bus = || {
            let mut bus = hle_bus();
            bus.scheduler.cancel(super::EventTowns::VsyncStart);
            start_pcm(&mut bus);
            bus
        };
        let mut late = started_bus();
        let event = late
            .scheduler
            .event_cycle(super::EventTowns::PcmInterrupt)
            .unwrap();
        let end = event + 500_000;
        late.current_cycle = end;
        let mut output = read_audio(&mut late);
        assert!(!late.pcm.interrupt_asserted());
        let frames = event as f64 * 48_000.0 / f64::from(late.clocks.cpu_clock_hz);
        assert!((output.len() as f64 / 2.0 - frames).abs() <= 1.0);
        run_events_until(&mut late, end);
        output.extend(read_audio(&mut late));

        let mut punctual = started_bus();
        run_events_until(&mut punctual, end);
        assert!(punctual.pcm.interrupt_asserted());
        assert!(late.pcm.interrupt_asserted());
        assert_close(&output, &read_audio(&mut punctual), 1e-6);
    }

    #[test]
    fn audio_is_equal_for_every_block_split() {
        let play = |step: u64| {
            let mut bus = hle_bus();
            start_pcm(&mut bus);
            start_cd(&mut bus, true);
            let mut output = Vec::new();
            let end = u64::from(bus.clocks.cpu_clock_hz) * 13 / 10;
            while bus.current_cycle < end {
                let target = (bus.current_cycle + step).min(end);
                run_events_until(&mut bus, target);
                output.extend(read_audio(&mut bus));
            }
            output
        };
        let expected = play(u64::MAX / 2);
        assert!(expected.iter().any(|level| level.abs() > 0.1));
        for step in [1_000_003, 77_777] {
            assert_close(&play(step), &expected, 1e-5);
        }
    }

    #[test]
    fn cd_audio_starts_in_time_with_the_command_and_repeats_without_a_gap() {
        let mut bus = hle_bus();
        for (port, value) in [(0x04EC, 0x40), (0x04E3, 0x0C), (0x04E3, 0x0D)] {
            Bus::io_write_byte(&mut bus, port, value);
        }
        let cycles_per_second = u64::from(bus.clocks.cpu_clock_hz);
        run_events_until(&mut bus, 1_234_567);
        start_cd(&mut bus, true);
        // The controller starts the playback with its task.
        let task = bus.scheduler.event_cycle(super::EventTowns::CdTask);
        let start = task.unwrap() as f64 / cycles_per_second as f64;
        run_events_until(&mut bus, 5 * cycles_per_second / 2);
        let left: Vec<f32> = read_audio(&mut bus).iter().step_by(2).copied().collect();
        let level = f64::from(0x2020) / 32_768.0;
        // The edge of the level lies half a sample period before the first sample.
        let expected = (start - 0.5 / 44_100.0) * 48_000.0;
        let rise = rise_frame(&left[..20_000 + expected as usize], level, 47);
        assert!((rise - expected).abs() < 0.05, "{rise} {expected}");
        for sample in &left[expected as usize + 200..] {
            assert!((f64::from(*sample) - level).abs() < 1e-4, "{sample}");
        }
    }

    /// Change of the sound at a cycle.
    #[derive(Clone, Copy)]
    enum SoundChange {
        /// Writes to I/O ports.
        Ports(&'static [(u16, u8)]),
        /// Writes of FM registers.
        Fm(&'static [(u8, u8)]),
        /// Start of the first second of a disc with a constant level.
        Cd,
    }

    /// Writes that open the outputs of all sources and set the volume of the CD.
    const OPEN_OUTPUTS: [(u16, u8); 4] = [
        (0x04EC, 0x40),
        (0x04D5, 0x03),
        (0x04E3, 0x0C),
        (0x04E3, 0x0D),
    ];

    /// Writes that prepare PCM channel 1 with a constant level and a loop over the first bank.
    const PCM_CHANNEL: [(u16, u8); 9] = [
        (0x04F7, 0xC0),
        (0x04F0, 0xFF),
        (0x04F1, 0xFF),
        (0x04F2, 0x00),
        (0x04F3, 0x0C),
        (0x04F4, 0x00),
        (0x04F5, 0x00),
        (0x04F6, 0x00),
        (0x04F7, 0x80),
    ];

    /// Writes that load the longest count of the beeper timer. Its high part lasts 107 ms.
    const BEEPER_COUNT: [(u16, u8); 3] = [(0x46, 0xB6), (0x44, 0x00), (0x44, 0x00)];

    /// Applies the changes at their cycles and returns the left side of the sound up to `end` with
    /// the cycle at which the CD starts. The host reads the sound every 5 ms.
    fn play_changes(
        bus: &mut TownsBus,
        changes: &[(u64, SoundChange)],
        end: u64,
    ) -> (Vec<f32>, Option<u64>) {
        let block_cycles = u64::from(bus.clocks.cpu_clock_hz) / 200;
        let mut left = Vec::new();
        let mut cd_start = None;
        let mut next_read = block_cycles;
        for &(cycle, change) in changes.iter().chain(&[(end, SoundChange::Ports(&[]))]) {
            while next_read <= cycle {
                run_events_until(bus, next_read);
                left.extend(read_audio(bus).iter().step_by(2));
                next_read += block_cycles;
            }
            run_events_until(bus, cycle);
            match change {
                SoundChange::Ports(writes) => {
                    for &(port, value) in writes {
                        Bus::io_write_byte(bus, port, value);
                    }
                }
                SoundChange::Fm(writes) => {
                    for &(register, value) in writes {
                        Bus::io_write_byte(bus, 0x04D8, register);
                        Bus::io_write_byte(bus, 0x04DA, value);
                    }
                }
                SoundChange::Cd => {
                    start_cd(bus, false);
                    cd_start = bus.scheduler.event_cycle(super::EventTowns::CdTask);
                }
            }
        }
        left.extend(read_audio(bus).iter().step_by(2));
        (left, cd_start)
    }

    #[test]
    fn all_sources_have_the_common_delay() {
        let delay = Delay::default().frames();
        let mut bus = hle_bus();
        for offset in 0..0xFFF {
            Bus::write_byte(&mut bus, super::RF5C68_WAVE_WINDOW_BASE + offset, 0xC0);
        }
        Bus::write_byte(&mut bus, super::RF5C68_WAVE_WINDOW_BASE + 0xFFF, 0xFF);
        let cpu_clock_hz = u64::from(bus.clocks.cpu_clock_hz);
        let frame = |cycle: u64| cycle as f64 * 48_000.0 / cpu_clock_hz as f64;
        let millisecond = cpu_clock_hz / 1_000;
        let [fm_start, pcm_start, beeper_start, cd_command] = [
            20 * millisecond + 5,
            40 * millisecond + 11,
            60 * millisecond + 3,
            80 * millisecond,
        ];
        let changes = [
            (0, SoundChange::Ports(&OPEN_OUTPUTS)),
            (0, SoundChange::Ports(&PCM_CHANNEL)),
            (0, SoundChange::Fm(&OPN_TONE)),
            (10 * millisecond, SoundChange::Fm(&OPN_HOLD)),
            (fm_start, SoundChange::Fm(&OPN_UNMUTE)),
            (30 * millisecond, SoundChange::Fm(&OPN_MUTE)),
            (pcm_start, SoundChange::Ports(&[(0x04F8, 0xFE)])),
            (50 * millisecond, SoundChange::Ports(&[(0x04F8, 0xFF)])),
            (beeper_start - 1_000, SoundChange::Ports(&BEEPER_COUNT)),
            (beeper_start, SoundChange::Ports(&[(0x60, 0x04)])),
            (70 * millisecond, SoundChange::Ports(&[(0x60, 0x00)])),
            (cd_command, SoundChange::Cd),
        ];
        let (left, cd_start) = play_changes(&mut bus, &changes, 200 * millisecond);
        let fm_edge = stream_edge(
            fm_start,
            cpu_clock_hz,
            u64::from(<Ymf276 as OpnChip>::FIRST_SAMPLE_CLOCKS),
            u64::from(Ymf276::new().sample_clocks()),
            u64::from(super::OPN2_INPUT_CLOCK_HZ),
        );
        let pcm_edge = stream_edge(pcm_start, cpu_clock_hz, 0, 384, 8_000_000);
        // The edge of the CD lies half a sample period before its first sample.
        let cd_start = cd_start.expect("the controller starts the playback with its task");
        let cd_edge = frame(cd_start) - 0.5 * 48_000.0 / 44_100.0;
        let delays = [
            ("FM", step_delay(&left, fm_edge, delay)),
            ("PCM", step_delay(&left, pcm_edge, delay)),
            ("beeper", step_delay(&left, frame(beeper_start), delay)),
            ("CD", step_delay(&left, cd_edge, delay)),
        ];
        assert_common_delay(&delays, delay);
    }

    #[test]
    fn cd_volume_acts_at_the_cycle_of_the_write() {
        let mut bus = hle_bus();
        for (port, value) in [(0x04EC, 0x40), (0x04E3, 0x0C), (0x04E3, 0x0D)] {
            Bus::io_write_byte(&mut bus, port, value);
        }
        start_cd(&mut bus, true);
        run_events_until(&mut bus, 6_600_000);
        // The left channel is disabled at 0.1 s, and the audio-out latch closes at 0.15 s.
        Bus::io_write_byte(&mut bus, 0x04E3, 0x00);
        run_events_until(&mut bus, 9_900_000);
        Bus::io_write_byte(&mut bus, 0x04EC, 0x00);
        run_events_until(&mut bus, 13_200_000);
        let output = read_audio(&mut bus);
        let level = f32::from(0x2020_i16) / 32_768.0;
        for (frame, left, right) in [
            (4_800, level, level),
            (4_900, 0.0, level),
            (7_200, 0.0, level),
            (7_300, 0.0, 0.0),
        ] {
            assert!((output[2 * frame] - left).abs() < 1e-4, "left, {frame}");
            assert!(
                (output[2 * frame + 1] - right).abs() < 1e-4,
                "right, {frame}"
            );
        }
    }

    #[test]
    fn restored_bus_continues_pcm_and_cd_audio_bit_identically() {
        let play = |bus: &mut TownsBus| {
            let mut output = Vec::new();
            for _ in 0..20 {
                let end = bus.current_cycle + 1_000_000;
                run_events_until(bus, end);
                Bus::io_read_byte(bus, 0x04EB);
                output.extend(read_audio(bus));
            }
            output
        };
        let mut bus = hle_bus();
        start_pcm(&mut bus);
        start_cd(&mut bus, false);
        run_events_until(&mut bus, 5_000_000);
        read_audio(&mut bus);
        run_events_until(&mut bus, 5_100_000);
        let state = bus.capture_runtime_state().unwrap();
        let expected = play(&mut bus);
        bus.restore_runtime_state(state).unwrap();
        assert_eq!(play(&mut bus), expected);
    }

    #[test]
    fn state_without_the_pcm_interrupt_event_is_rejected() {
        let mut bus = hle_bus();
        start_pcm(&mut bus);
        bus.scheduler.cancel(super::EventTowns::PcmInterrupt);
        let state = bus.capture_runtime_state().unwrap();
        assert!(hle_bus().restore_runtime_state(state).is_err());
    }

    #[test]
    fn states_with_a_broken_pcm_chip_are_rejected() {
        /// Offset of the play position of channel 0 in the encoded chip.
        const POSITION_OFFSET: usize = 7;
        let mut bus = hle_bus();
        start_pcm(&mut bus);
        let cycle_clock = save_state::encode_runtime_state(&bus.cycle_clock);
        let encoded = save_state::encode_runtime_state(&bus.pcm);
        // The denominator of the cycle clock and the numerator of the stream clock.
        let [denominator, numerator] = [4, cycle_clock.len()].map(|distance| {
            let mut changed = encoded.clone();
            overwrite_after(&mut changed, &cycle_clock, distance, &[0; 4]);
            changed
        });
        let mut position = encoded;
        position[POSITION_OFFSET..POSITION_OFFSET + 4].fill(0xFF);
        for chip in [denominator, numerator, position] {
            let mut state = bus.capture_runtime_state().unwrap();
            state.pcm = save_state::decode_runtime_state(&chip, 1 << 20).unwrap();
            assert!(bus.restore_runtime_state(state).is_err());
        }
    }

    #[test]
    fn audio_makes_no_allocation() {
        let mut bus = hle_bus();
        start_pcm(&mut bus);
        start_cd(&mut bus, true);
        // The rendered frames, the CD-ROM task and the first FM timer actions belong to the setup.
        run_events_until(&mut bus, 100_000);
        bus.apply_sound_timers();
        let start = bus.mixer.capture_state();
        let block_start = bus.mixer.next_block_start();
        let output_clock = Clock::new(Rate::from_hertz(OUTPUT_SAMPLE_RATE));
        bus.mixer
            .open_block(output_clock.time(block_start.frame() + 1));
        SampleSource::new(RF5C68_SAMPLE_RATE, block_start).write_mono(
            &mut bus.mixer,
            [1.0; 2],
            &[0.0],
        );
        bus.mixer.restore_state(start).unwrap();
        let mut output = [0.0; 2_048];
        let mut play = |bus: &mut TownsBus| {
            count_allocations(|| {
                for _ in 0..100 {
                    bus.current_cycle += 660_000;
                    bus.reschedule_pcm_interrupt();
                    bus.generate_audio_samples(1.0, &mut output);
                }
            })
        };
        assert_eq!(play(&mut bus).0, 0);
    }
}
