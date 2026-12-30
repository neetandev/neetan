use device::{
    floppy_drive::{FloppyDrive, disk_access::nanoseconds_to_clock_cycle},
    floppy_presence::FloppyPresence,
    upd765a_fdc::{FdcPhase, FloppyController},
};

use crate::{
    Pc9801Bus, TraceSink,
    bus::{
        FDC_640K_INPUT_REGISTER, FDC_INPUT_READY, INTERRUPT_DELAY_CYCLES,
        fdc_execution::FDC_INTERFACES, pc98_drives,
    },
    scheduler::Event98,
};

/// Number of floppy drives on the floppy interfaces.
const FLOPPY_DRIVE_COUNT: usize = 4;

impl<T: TraceSink> Pc9801Bus<T> {
    /// Makes the floppy disks present whose arrival cycle is reached.
    pub(super) fn on_floppy_arrival(&mut self) {
        self.complete_floppy_arrivals(self.current_cycle);
    }

    /// Makes the floppy disks present that arrive up to machine cycle `limit`.
    pub(super) fn complete_floppy_arrivals(&mut self, limit: u64) {
        let edges = self.change_floppy_drives(|bus| {
            let edges = bus.floppy.complete_arrivals(limit);
            bus.sync_floppy_arrival_event();
            edges
        });
        for drive in 0..FLOPPY_DRIVE_COUNT {
            if edges.arrived(drive) {
                self.invalidate_floppy_drive_caches(drive);
            }
        }
    }

    /// Arms the floppy arrival event at the arrival cycle of the disks on
    /// their way, or cancels it when no disk is on its way.
    pub(super) fn sync_floppy_arrival_event(&mut self) {
        match self.floppy.arrival_cycle() {
            Some(cycle) => self.scheduler.schedule(Event98::FloppyArrival, cycle),
            None => self.scheduler.cancel(Event98::FloppyArrival),
        }
        self.update_next_event_cycle();
    }

    /// Drops the HLE DOS caches of both floppy classes of a drive.
    pub(super) fn invalidate_floppy_drive_caches(&mut self, drive: usize) {
        if let Some(dos) = self.dos.as_mut() {
            dos.invalidate_drive_caches(pc98_drives::FLOPPY_2HD_CLASS | drive as u8);
            dos.invalidate_drive_caches(pc98_drives::FLOPPY_2DD_CLASS | drive as u8);
        }
    }

    /// Returns whether a drive of an interface sends its ready signal at `now`:
    /// its disk is present and the drive is ready with it.
    fn floppy_ready_signal(&self, interface: u8, drive: usize, now: u64) -> bool {
        self.floppy.has_drive(drive)
            && self.floppy_drives[self.floppy_drive_set(interface)][drive]
                .signal_start()
                .is_some_and(|start| start <= now)
    }

    /// Passes the ready signals of the drives to both interfaces. An FDC that
    /// answers on its ports reports a change. The other FDC takes the level
    /// without a report. The mounts at power-on report nothing.
    pub(super) fn update_floppy_ready_signals(&mut self) {
        let now = self.fdc_now();
        let is_power_on = FloppyPresence::is_power_on(self.current_cycle);
        for interface in 0..FDC_INTERFACES {
            let ready: [bool; FLOPPY_DRIVE_COUNT] =
                std::array::from_fn(|drive| self.floppy_ready_signal(interface, drive, now));
            let ready_mask = (0..FLOPPY_DRIVE_COUNT)
                .filter(|&drive| ready[drive])
                .fold(0, |mask, drive| mask | 1 << drive);
            let reports = !is_power_on && self.floppy.interface_answers(interface);
            let fdc = self.floppy.interface_fdc_mut(interface);
            fdc.set_drive_ready_mask(ready_mask);
            let mut reported = false;
            for (drive, ready) in ready.into_iter().enumerate() {
                if reports {
                    reported |= fdc.signal_ready_line_change(drive, ready);
                } else {
                    fdc.latch_ready_line(drive, ready);
                }
            }
            if reported {
                self.raise_fdc_ready_change_interrupt(interface);
            }
        }
    }

    /// Follows the drives when one of them becomes ready.
    pub(super) fn on_floppy_ready(&mut self) {
        self.change_floppy_drives(|_| {});
    }

    /// Arms the floppy ready event at the next time at which a drive becomes
    /// ready, or cancels it.
    pub(super) fn sync_floppy_ready_event(&mut self) {
        let now = self.fdc_now();
        let next = self
            .floppy_drives
            .iter()
            .flatten()
            .filter_map(FloppyDrive::signal_start)
            .filter(|&start| start > now)
            .min();
        match next {
            Some(start) => {
                let cycle = nanoseconds_to_clock_cycle(start, self.clocks.cpu_clock_hz);
                self.scheduler.schedule(Event98::FloppyReady, cycle);
            }
            None => self.scheduler.cancel(Event98::FloppyReady),
        }
        self.update_next_event_cycle();
    }

    /// Reads the external input register of the 640 KB interface. RDY gives the
    /// ready signal of the selected drive. The forced ready signal and the
    /// pull-up of the RDY input join it behind the register.
    pub(super) fn read_fdc_640k_input_register(&self) -> u8 {
        let fdc = self.floppy.fdc_640k();
        let ready = fdc.ready_signal(usize::from(fdc.state.selected_drive));
        FDC_640K_INPUT_REGISTER | if ready { FDC_INPUT_READY } else { 0 }
    }

    /// Reads the data register of an FDC interface. Draining a result lets the
    /// ready polling report a pending ready line change, and delivers the
    /// Seek End statuses that waited for the controller to turn idle.
    pub(super) fn read_fdc_data(&mut self, interface: u8) -> u8 {
        let (value, reported) = self
            .floppy
            .interface_fdc_mut(interface)
            .read_data_reporting();
        if reported {
            self.raise_fdc_ready_change_interrupt(interface);
        }
        self.deliver_waiting_fdc_statuses(interface);
        value
    }

    /// Raises the interrupt of an FDC interface after its ready polling
    /// reported a drive ready line change. One event delivers the interrupts of
    /// both interfaces.
    pub(super) fn raise_fdc_ready_change_interrupt(&mut self, interface: u8) {
        self.fdc_interrupt_interfaces |= 1 << interface;
        if !self.scheduler.is_scheduled(Event98::FdcInterrupt) {
            self.scheduler.schedule(
                Event98::FdcInterrupt,
                self.current_cycle + INTERRUPT_DELAY_CYCLES,
            );
            self.update_next_event_cycle();
        }
    }

    /// Delivers the interrupts of the interfaces whose ready polling reported a
    /// change. The INT output is inactive during a command. An interrupt that
    /// falls into a command stays due until the controller is idle.
    pub(super) fn handle_fdc_interrupt(&mut self) {
        let interfaces = std::mem::take(&mut self.fdc_interrupt_interfaces);
        for interface in 0..FDC_INTERFACES {
            if interfaces & (1 << interface) == 0 {
                continue;
            }
            let fdc = self.floppy.interface_fdc_mut(interface);
            if !fdc.drive_status_pending() {
                continue;
            }
            if fdc.state.phase == FdcPhase::Idle {
                self.raise_pic_irq(FloppyController::interface_irq_line(interface));
            } else {
                self.fdc_interrupt_interfaces |= 1 << interface;
            }
        }
    }

    /// Delivers an interrupt that became due during a command. The controller is
    /// idle again.
    pub(super) fn deliver_due_fdc_interrupt(&mut self, interface: u8) {
        if self.fdc_interrupt_interfaces & (1 << interface) != 0
            && !self.scheduler.is_scheduled(Event98::FdcInterrupt)
        {
            self.handle_fdc_interrupt();
        }
    }
}

#[cfg(test)]
mod tests {
    use common::{Bus, CpuMode, MachineModel};
    use device::{
        floppy::{D88Disk, D88MediaType, D88Sector, FloppyImage},
        floppy_drive::{FD235HG, disk_access::nanoseconds_to_clock_cycle, insert_delay_cycles},
    };

    use crate::{NoTrace, Pc9801Bus, bus::FLOPPY_REVOLUTIONS_PER_MINUTE, scheduler::Event98};

    /// Bytes of an HDM image: 77 cylinders, 2 heads, 8 sectors of 1024 bytes.
    const HDM_IMAGE_BYTES: usize = 77 * 2 * 8 * 1024;

    /// Machine cycle of the disk swap.
    const SWAP_CYCLE: u64 = 1000;

    /// ST3 bit of a ready drive.
    const ST3_READY: u8 = 0x20;

    /// Interrupt vector of IRQ 11, the 1MB FDC.
    const FDC_1MB_VECTOR: u8 = 0x13;

    /// ST0 of a ready line change to not ready on drive 0.
    const ST0_NOT_READY_CHANGE: u8 = 0xC8;

    /// ST0 of a ready line change to ready on drive 0.
    const ST0_READY_CHANGE: u8 = 0xC0;

    /// Interrupt vector of IRQ 10, the 640KB FDC.
    const FDC_640K_VECTOR: u8 = 0x12;

    /// FDC control value that clears the forced ready signal (FRY) with the
    /// change bit (AIE) set.
    const FDC_CONTROL_WITHOUT_FORCED_READY: u8 = 0x28;

    /// Size code (128 << N) of the sectors of the 2DD test disk.
    const DOUBLE_DENSITY_SIZE_CODE: u8 = 2;

    /// Builds a single-sector 2DD disk whose sector bytes hold `fill`.
    fn double_density_disk(fill: u8) -> FloppyImage {
        let sector = D88Sector {
            cylinder: 0,
            head: 0,
            record: 1,
            size_code: DOUBLE_DENSITY_SIZE_CODE,
            sector_count: 1,
            mfm_flag: 0x00,
            deleted: 0x00,
            status: 0x00,
            reserved: [0; 5],
            data: vec![fill; 128 << DOUBLE_DENSITY_SIZE_CODE],
            source_offset: None,
        };
        FloppyImage::from_d88(D88Disk::from_tracks(
            String::from("2DD"),
            false,
            D88MediaType::Disk2DD,
            vec![Some(vec![sector])],
        ))
    }

    /// Takes the pending interrupt, issues SENSE INTERRUPT STATUS to the 640KB
    /// FDC, ends the interrupt on both PICs and returns the vector and ST0.
    fn service_fdc_640k_interrupt(bus: &mut Pc9801Bus<NoTrace>) -> (u8, u8) {
        let vector = bus.acknowledge_irq();
        bus.io_write_byte(0xCA, 0x08);
        let st0 = bus.io_read_byte(0xCA);
        bus.io_read_byte(0xCA);
        bus.io_write_byte(0x08, 0x20);
        bus.io_write_byte(0x00, 0x20);
        (vector, st0)
    }

    /// Builds a 2HD disk whose every byte holds `fill`.
    fn disk(fill: u8) -> FloppyImage {
        FloppyImage::from_hdm_bytes(&vec![fill; HDM_IMAGE_BYTES]).expect("HDM image parse failed")
    }

    /// Programs both PICs and unmasks only the cascade and IRQ 11.
    fn initialize_pics(bus: &mut Pc9801Bus<NoTrace>) {
        for (port, value) in [
            (0x00, 0x11),
            (0x02, 0x08),
            (0x02, 0x80),
            (0x02, 0x1D),
            (0x02, 0x00),
            (0x08, 0x11),
            (0x0A, 0x10),
            (0x0A, 0x07),
            (0x0A, 0x09),
            (0x0A, 0x00),
            (0x02, 0x7F),
            (0x0A, 0xF7),
        ] {
            bus.io_write_byte(port, value);
        }
    }

    /// Issues SENSE INTERRUPT STATUS to the FDC with the data register at
    /// `data_port` until no drive status is left.
    fn drain_fdc_interrupt_statuses(bus: &mut Pc9801Bus<NoTrace>, data_port: u16) {
        loop {
            bus.io_write_byte(data_port, 0x08);
            if bus.io_read_byte(data_port) == 0x80 {
                return;
            }
            bus.io_read_byte(data_port);
        }
    }

    /// Takes the pending interrupt, issues SENSE INTERRUPT STATUS to the 1MB
    /// FDC, ends the interrupt on both PICs and returns the vector and ST0.
    fn service_fdc_interrupt(bus: &mut Pc9801Bus<NoTrace>) -> (u8, u8) {
        let vector = bus.acknowledge_irq();
        bus.io_write_byte(0x92, 0x08);
        let st0 = bus.io_read_byte(0x92);
        bus.io_read_byte(0x92);
        bus.io_write_byte(0x08, 0x20);
        bus.io_write_byte(0x00, 0x20);
        (vector, st0)
    }

    /// Returns ST3 of drive 0 head 0 from SENSE DRIVE STATUS on the 1MB FDC.
    fn sense_drive_status(bus: &mut Pc9801Bus<NoTrace>) -> u8 {
        bus.io_write_byte(0x92, 0x04);
        bus.io_write_byte(0x92, 0x00);
        bus.io_read_byte(0x92)
    }

    /// Mounts a disk at power-on, swaps it in place at [`SWAP_CYCLE`], takes
    /// the removal interrupt and returns the arrival cycle of the new disk.
    fn swap_disk() -> (Pc9801Bus<NoTrace>, u64) {
        let mut bus = Pc9801Bus::<NoTrace>::new(MachineModel::PC9821AP, CpuMode::High, 48000);
        initialize_pics(&mut bus);
        bus.insert_floppy(0, disk(0x55), None);
        bus.set_current_cycle(SWAP_CYCLE);
        drain_fdc_interrupt_statuses(&mut bus, 0x92);

        bus.insert_floppy(0, disk(0xAA), None);
        let arrival = SWAP_CYCLE
            + device::floppy_drive::insert_delay_cycles(
                u64::from(bus.clocks.cpu_clock_hz),
                FLOPPY_REVOLUTIONS_PER_MINUTE,
            );
        bus.set_current_cycle(SWAP_CYCLE + 1000);
        assert!(bus.has_irq(), "the old disk leaves the drive");
        assert_eq!(
            service_fdc_interrupt(&mut bus),
            (FDC_1MB_VECTOR, ST0_NOT_READY_CHANGE)
        );
        (bus, arrival)
    }

    /// Asserts that drive 0 reports no disk to the FDC and the HLE paths.
    fn assert_drive_empty(bus: &mut Pc9801Bus<NoTrace>) {
        assert_eq!(sense_drive_status(bus) & ST3_READY, 0);
        assert!(!bus.floppy.has_drive(0));
        assert!(bus.floppy.read_sector_data(0, 0, 0, 0, 1, 3).is_none());
    }

    /// Advances to the arrival cycle and asserts the arrival interrupt and the
    /// readable new disk.
    fn assert_new_disk_arrives(bus: &mut Pc9801Bus<NoTrace>, arrival: u64) {
        bus.set_current_cycle(arrival - 1);
        assert!(!bus.has_irq(), "the new disk is on its way");
        assert_drive_empty(bus);

        bus.set_current_cycle(arrival);
        bus.set_current_cycle(arrival + 1000);
        assert!(bus.has_irq(), "the new disk arrives");
        assert_eq!(
            service_fdc_interrupt(bus),
            (FDC_1MB_VECTOR, ST0_READY_CHANGE)
        );
        assert_ne!(sense_drive_status(bus) & ST3_READY, 0);
        assert_eq!(
            bus.floppy.read_sector_data(0, 0, 0, 0, 1, 3).unwrap()[0],
            0xAA
        );
    }

    #[test]
    fn swap_hides_the_new_disk_until_it_arrives() {
        let (mut bus, arrival) = swap_disk();
        assert_drive_empty(&mut bus);
        assert_eq!(
            bus.floppy_disk(0).map(|image| image.to_bytes()[0]),
            Some(0xAA),
            "the host view sees the disk on its way"
        );
        assert_new_disk_arrives(&mut bus, arrival);

        bus.set_current_cycle(arrival + 2000);
        assert!(!bus.has_irq());
    }

    #[test]
    fn a_ready_change_interrupt_waits_for_the_end_of_a_command() {
        for is_1mb in [true, false] {
            let mut bus = Pc9801Bus::<NoTrace>::new(MachineModel::PC9801VM, CpuMode::High, 48000);
            initialize_pics(&mut bus);
            let (media, control_port, data_port, slave_mask, vector) = if is_1mb {
                (0x03, 0x94, 0x92, 0xF7, FDC_1MB_VECTOR)
            } else {
                (0x00, 0xCC, 0xCA, 0xFB, FDC_640K_VECTOR)
            };
            bus.io_write_byte(0x0A, slave_mask);
            bus.io_write_byte(0xBE, media);
            bus.insert_floppy(0, disk(0x55), None);
            bus.io_write_byte(control_port, FDC_CONTROL_WITHOUT_FORCED_READY);
            bus.set_current_cycle(SWAP_CYCLE);
            drain_fdc_interrupt_statuses(&mut bus, data_port);

            bus.io_write_byte(data_port, 0x04);
            bus.eject_floppy(0);
            bus.io_write_byte(data_port, 0x00);
            assert_eq!(bus.io_read_byte(data_port) & ST3_READY, 0);

            bus.io_write_byte(data_port, 0x04);
            bus.set_current_cycle(SWAP_CYCLE + 1000);
            assert!(!bus.has_irq(), "INT is inactive during the command");
            bus.io_write_byte(data_port, 0x00);
            assert!(!bus.has_irq(), "INT is inactive before the result is read");
            assert_eq!(bus.io_read_byte(data_port) & ST3_READY, 0);
            assert!(bus.has_irq(), "the idle controller raises INT");
            let service = if is_1mb {
                service_fdc_interrupt
            } else {
                service_fdc_640k_interrupt
            };
            assert_eq!(service(&mut bus), (vector, ST0_NOT_READY_CHANGE));
            bus.set_current_cycle(SWAP_CYCLE + 2000);
            assert!(!bus.has_irq(), "the change interrupts once");
        }
    }

    #[test]
    fn a_ready_change_interrupt_waits_for_the_result_of_a_sense() {
        let mut bus = Pc9801Bus::<NoTrace>::new(MachineModel::PC9821AP, CpuMode::High, 48000);
        initialize_pics(&mut bus);
        bus.insert_floppy(0, disk(0x55), None);
        bus.insert_floppy(1, disk(0x55), None);
        bus.set_current_cycle(SWAP_CYCLE);
        drain_fdc_interrupt_statuses(&mut bus, 0x92);

        bus.eject_floppy(0);
        bus.eject_floppy(1);
        bus.io_write_byte(0x92, 0x08);
        bus.set_current_cycle(SWAP_CYCLE + 1000);
        assert_eq!(bus.io_read_byte(0x92), ST0_NOT_READY_CHANGE);
        assert!(!bus.has_irq(), "INT is inactive before the result is read");
        bus.io_read_byte(0x92);
        assert!(bus.has_irq(), "the idle controller raises INT");
        assert_eq!(
            service_fdc_interrupt(&mut bus),
            (FDC_1MB_VECTOR, ST0_NOT_READY_CHANGE | 0x01)
        );
    }

    /// Asserts that a swap of `old` for `new` in drive 0 reports the removal and
    /// the ready new disk on the interface that port BEh selects.
    fn assert_swap_on_the_selected_interface(
        machine_model: MachineModel,
        is_1mb: bool,
        old: FloppyImage,
        new: FloppyImage,
    ) {
        let name = format!(
            "{machine_model:?} 1 MB {is_1mb}, {:?} to {:?}",
            old.media_type, new.media_type
        );
        let (media, slave_mask, vector) = if is_1mb {
            (0x03, 0xF7, FDC_1MB_VECTOR)
        } else {
            (0x00, 0xFB, FDC_640K_VECTOR)
        };
        let mut bus = Pc9801Bus::<NoTrace>::new(machine_model, CpuMode::High, 48000);
        initialize_pics(&mut bus);
        bus.io_write_byte(0x0A, slave_mask);
        bus.io_write_byte(0xBE, media);
        let old_media_type = old.media_type;
        bus.insert_floppy(0, old, None);
        assert_eq!(bus.floppy.port_exc_is_1mb(), is_1mb, "{name}");
        let service = if is_1mb {
            bus.io_write_byte(0x94, FDC_CONTROL_WITHOUT_FORCED_READY);
            service_fdc_interrupt
        } else {
            bus.io_write_byte(0xCC, FDC_CONTROL_WITHOUT_FORCED_READY);
            service_fdc_640k_interrupt
        };
        bus.set_current_cycle(SWAP_CYCLE);
        drain_fdc_interrupt_statuses(&mut bus, if is_1mb { 0x92 } else { 0xCA });

        // A 3-mode drive turns the two densities of the 1 MB mode at two speeds.
        let speed_changes =
            machine_model.has_1440k_floppy_drives() && is_1mb && old_media_type != new.media_type;
        bus.insert_floppy(0, new, None);
        let clock_hz = bus.clocks.cpu_clock_hz;
        let hold_nanoseconds = if speed_changes {
            FD235HG.signal_hold_nanoseconds
        } else {
            0
        };
        let presence =
            SWAP_CYCLE + insert_delay_cycles(u64::from(clock_hz), FLOPPY_REVOLUTIONS_PER_MINUTE);
        let arrival = presence + nanoseconds_to_clock_cycle(hold_nanoseconds, clock_hz);
        bus.set_current_cycle(SWAP_CYCLE + 1000);
        assert!(bus.has_irq(), "{name}, the old disk leaves the drive");
        assert_eq!(service(&mut bus), (vector, ST0_NOT_READY_CHANGE), "{name}");

        if speed_changes {
            bus.set_current_cycle(presence);
        }
        bus.set_current_cycle(arrival - 1);
        assert!(!bus.has_irq(), "{name}, the new disk is not ready");
        bus.set_current_cycle(arrival);
        bus.set_current_cycle(arrival + 1000);
        assert!(bus.has_irq(), "{name}, the new disk is ready");
        assert_eq!(service(&mut bus), (vector, ST0_READY_CHANGE), "{name}");
        bus.set_current_cycle(arrival + 2000);
        assert!(!bus.has_irq(), "{name}");
        let other = if is_1mb {
            bus.floppy.fdc_640k()
        } else {
            bus.floppy.fdc_1mb()
        };
        assert!(
            other
                .state
                .drive_st0
                .iter()
                .all(|&st0| st0 & ST0_READY_CHANGE != ST0_READY_CHANGE),
            "{name}, the other FDC holds no ready line change"
        );
    }

    #[test]
    fn swap_reports_both_changes_on_the_interface_of_port_beh() {
        for machine_model in [
            MachineModel::PC9801VM,
            MachineModel::PC9801VX,
            MachineModel::PC9801RS,
            MachineModel::PC9801RA,
            MachineModel::PC9821AS,
            MachineModel::PC9821AP,
        ] {
            for is_1mb in [true, false] {
                for (old, new) in [
                    (double_density_disk(0x55), double_density_disk(0xAA)),
                    (double_density_disk(0x55), disk(0xAA)),
                    (disk(0x55), double_density_disk(0xAA)),
                    (disk(0x55), disk(0xAA)),
                ] {
                    assert_swap_on_the_selected_interface(machine_model, is_1mb, old, new);
                }
            }
        }
    }

    #[test]
    fn eject_during_the_arrival_keeps_the_drive_empty() {
        let (mut bus, arrival) = swap_disk();
        bus.eject_floppy(0);
        assert!(!bus.scheduler.is_scheduled(Event98::FloppyArrival));

        bus.set_current_cycle(arrival + 1000);
        assert!(!bus.has_irq(), "the disk on its way leaves unseen");
        assert_drive_empty(&mut bus);
        assert!(bus.floppy_disk(0).is_none());
    }

    #[test]
    fn reset_during_the_arrival_keeps_the_disk_on_its_way() {
        let (mut bus, arrival) = swap_disk();
        bus.io_write_byte(0xF0, 0x00);
        assert!(bus.take_reset_pending().is_some());
        bus.initialize_post_boot_state();
        initialize_pics(&mut bus);
        drain_fdc_interrupt_statuses(&mut bus, 0x92);

        assert_new_disk_arrives(&mut bus, arrival);
    }

    #[test]
    fn state_restore_during_the_arrival_keeps_the_disk_on_its_way() {
        let (mut bus, arrival) = swap_disk();
        let mut state = bus
            .capture_runtime_state()
            .expect("capture of the bus state");
        state.scheduler.fire_cycles[Event98::FloppyArrival as usize] = None;
        bus.set_current_cycle(arrival + 1000);
        assert!(bus.floppy.has_drive(0));

        bus.restore_runtime_state(state)
            .expect("restore of the bus state");
        assert!(bus.scheduler.is_scheduled(Event98::FloppyArrival));
        assert_new_disk_arrives(&mut bus, arrival);
    }

    #[test]
    fn state_restore_keeps_the_interface_of_port_beh_with_every_disk() {
        for image in [disk(0x55), double_density_disk(0x55)] {
            for (is_1mb, media) in [(true, 0xFB), (false, 0xF8)] {
                let mut bus =
                    Pc9801Bus::<NoTrace>::new(MachineModel::PC9801VM, CpuMode::High, 48000);
                bus.insert_floppy(0, image.clone(), None);
                bus.select_floppy_interface_mode(is_1mb);
                bus.write_fdc_control(1, FDC_CONTROL_WITHOUT_FORCED_READY);
                let control = bus.floppy.fdc_640k().state.control;
                let state = bus
                    .capture_runtime_state()
                    .expect("capture of the bus state");

                bus.select_floppy_interface_mode(!is_1mb);
                bus.io_write_byte(0xCC, 0x68);
                bus.restore_runtime_state(state)
                    .expect("restore of the bus state");
                assert_eq!(bus.io_read_byte(0xBE), media);
                assert_eq!(bus.floppy.port_exc_is_1mb(), is_1mb);
                assert_eq!(bus.floppy.fdc_640k().state.control, control);
            }
        }
    }

    #[test]
    fn the_640k_input_register_gives_the_ready_signal_of_the_selected_drive() {
        use MachineModel::{PC9801F, PC9801RA, PC9801VM, PC9821AS};
        for (machine_model, empty_drive) in [
            (PC9801F, 0x64),
            (PC9801VM, 0x64),
            (PC9801RA, 0x64),
            (PC9821AS, 0x64),
        ] {
            let mut bus = Pc9801Bus::<NoTrace>::new(machine_model, CpuMode::Low, 48_000);
            let disk = D88Disk::from_tracks(String::new(), false, D88MediaType::Disk2DD, vec![]);
            bus.insert_floppy(0, FloppyImage::from_d88(disk), None);
            bus.select_floppy_interface_mode(false);
            for control in [0x28, 0x68] {
                bus.io_write_byte(0xCC, control);
                for (drive, value) in [(0, 0x74), (1, empty_drive), (2, empty_drive)] {
                    bus.io_write_byte(0xCA, 0x04);
                    bus.io_write_byte(0xCA, drive);
                    bus.io_read_byte(0xCA);
                    assert_eq!(
                        bus.io_read_byte(0xCC),
                        value,
                        "{machine_model:?} drive {drive} control {control:02X}h"
                    );
                }
                for command in [&[0x07][..], &[0x0F, 0x00]] {
                    for (drive, value) in [(1, empty_drive), (0, 0x74)] {
                        bus.io_write_byte(0xCA, command[0]);
                        bus.io_write_byte(0xCA, drive);
                        for &parameter in &command[1..] {
                            bus.io_write_byte(0xCA, parameter);
                        }
                        assert_eq!(
                            bus.io_read_byte(0xCC),
                            value,
                            "{machine_model:?} drive {drive} command {:02X}h",
                            command[0]
                        );
                    }
                }
            }
        }
    }
}
