//! PC-88VA2 bus construction and device wiring.

use device::{
    cgrom_pc88va::CgromVa,
    graphics_access_pc88va::GraphicsAccessVa,
    i8253_pit::I8253Pit,
    i8259a_pic::I8259aPic,
    keyboard_pc88va::KeyboardVa,
    mouse_pc88va::MouseVa,
    pc80s31k::{Pc80s31kMemory, Pc80s31kPpiLink},
    soundboard_ii::SoundboardII,
    system_port_pc88va::SysPortVa,
    tsp_pc88va::{FramePhase, Sysp4Phase, TspState},
    upd765a_fdc::{
        FloppyController, Upd765aFdc,
        sequencer::{FdcSequencer, SequencerTiming},
    },
    upd4990a_rtc::Upd4990aRtc,
    upd71071_dma::Upd71071Dma,
    video_pc88va::VideoVa,
};
use software_renderer::va::VaRenderer;
use step_synthesis::{Clock, Rate, StereoMixer};

use super::{
    Pc88VaBus,
    floppy::{FLOPPY_DRIVE_MODEL, stopped_floppy_drives},
    sgp::SgpState,
};
use crate::{
    config::ClockConfig,
    memory::Pc88VaMemory,
    scheduler::{Event88Va, Pc88VaScheduler},
};

#[cfg(test)]
impl<T: common::TraceSink + Default> Pc88VaBus<T> {
    pub(crate) fn from_parts(memory: Pc88VaMemory, clocks: ClockConfig) -> Self {
        Self::from_parts_with_trace_sink(memory, clocks, T::default())
    }
}

impl<T: common::TraceSink> Pc88VaBus<T> {
    pub(crate) fn from_parts_with_trace_sink(
        memory: Pc88VaMemory,
        clocks: ClockConfig,
        tracer: T,
    ) -> Self {
        let renderer = VaRenderer::new(memory.font_rom());
        // The sub CPU runs at sub_clock_hz; convert elapsed main-clock units to
        // sub T-states by this power-of-two shift (main/sub is 2 on the VA).
        let sub_to_main_shift = (clocks.main_clock_hz / clocks.sub_clock_hz).trailing_zeros();
        let mut bus = Self {
            tracer,
            memory,
            clocks,
            current_cycle: 0,
            next_event_cycle: u64::MAX,
            scheduler: Pc88VaScheduler::new(),
            pic: I8259aPic::new(),
            pit: I8253Pit::new(true),
            rtc: Upd4990aRtc::new(),
            sysport: SysPortVa::new(),
            tsp: TspState::new(),
            video: VideoVa::new(),
            gactrlva: GraphicsAccessVa::new(),
            sgp: SgpState::new(),
            soundboard: SoundboardII::new(clocks.main_clock_hz),
            mouse: MouseVa::default(),
            joystick_port_a: 0xFF,
            joystick_port_b: 0xFF,
            joystick_selected: true,
            keyboard: KeyboardVa::default(),
            cgrom: CgromVa::default(),
            renderer,
            line_doubling: common::LineDoubling::default(),
            display_width: 0,
            display_height: 0,
            presented_frames: 0,
            host_date_time_source: common::default_host_date_time_source(),
            cycle_clock: Clock::new(Rate::from_hertz(clocks.main_clock_hz)),
            mixer: StereoMixer::default(),
            sub_mem: Pc80s31kMemory::new(),
            sub_cycle: 0,
            sub_to_main_shift,
            fdc: Upd765aFdc::new(),
            fdc_sequencer: FdcSequencer::new(SequencerTiming::upd765a(&FLOPPY_DRIVE_MODEL)),
            fdc_due_sub_cycle: u64::MAX,
            fdc_mode_change_nanoseconds: 0,
            floppy: FloppyController::new(),
            floppy_drives: stopped_floppy_drives(),
            ppi_link: Pc80s31kPpiLink::new(),
            drive_mode: 0,
            motor_on: 0,
            resync_until: 0,
            fdc_dma_mode: false,
            fdc_dma_enabled: false,
            fdc_forced_ready: false,
            fdc_irq_active: false,
            dmac: Upd71071Dma::new(),
            timer3_ctrl: 0,
            rom_bindings: Vec::new(),
        };

        bus.update_forced_ready_signal();

        // Compute the reset-default frame timing and arm the frame loop. The
        // first frame event is the VSYNC phase.
        bus.gactrlva.set_single_plane(bus.memory.gmsp_bit() != 0);

        let mode = bus.hsyncmode();
        bus.tsp.update_clock(clocks.main_clock_hz, mode);
        bus.tsp.frame_phase = FramePhase::Vsync;
        bus.scheduler
            .schedule(Event88Va::TspFrame, bus.tsp.dispclock);
        bus.tsp.sysp4_phase = Sysp4Phase::End;
        bus.scheduler
            .schedule(Event88Va::Sysp4Vsync, bus.tsp.sysp4vsyncextension);

        bus.schedule_pit_timer0();
        bus.update_next_event_cycle();
        bus
    }
}
