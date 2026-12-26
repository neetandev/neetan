//! uPD72065 FDC and drive-control glue: registers, media, and DMA pacing.
//!
//! The FDC data register sits behind DMAC channel 0: each media byte raises
//! one external transfer request at the selected data rate (16 us per byte at
//! 500 kbps), and the DMAC moves it between the data register and memory as a
//! bus-master cycle. Sector lookups, drive readiness, the IOC FDC/FDD
//! interrupt latches, and DIM/XDF/D88 media mounting all live here.

use common::{
    TraceContext, TraceDeviceEvent, TraceEvent, TraceEventKey, TraceField, TraceSink, TraceValue,
    trace_id,
};
use device::{
    floppy::{FloppyImage, MountedFloppy},
    floppy_drive::disk_access::recorded_density,
    upd765a_fdc::{
        FdcAction, FdcCommand, FdcPhase, ST0_NOT_READY, ST1_MISSING_ADDRESS_MARK, ST1_NOT_WRITABLE,
    },
};

use super::X68kBus;
use crate::{IocSource, scheduler::EventX68k};

/// Highest drive unit that accepts media (the X68000 has two internal drives).
const INSERTABLE_DRIVES: usize = 2;

/// Rotation speed of a 2HD floppy disk in revolutions per minute.
const FLOPPY_REVOLUTIONS_PER_MINUTE: u64 = 360;

impl<T: TraceSink> X68kBus<T> {
    /// Reads one odd-address FDC block register.
    pub(super) fn read_fdc_register(&mut self, address: u32) -> u8 {
        match address & 7 {
            1 => self.fdc.read_status(),
            3 => {
                let value = self.fdc.read_data();
                self.after_fdc_data_access();
                value
            }
            5 => self.fdd.read_status(),
            _ => 0xFF,
        }
    }

    /// Writes one odd-address FDC block register.
    pub(super) fn write_fdc_register(&mut self, address: u32, value: u8) {
        match address & 7 {
            1 => {
                self.fdc.write_auxiliary_command(value);
                self.sync_fdc_interrupt();
            }
            3 => {
                let executing = self.fdc.execution_active();
                if !executing && self.fdc.state.phase == FdcPhase::Idle {
                    self.interrupts.ioc.clear(IocSource::Fdc);
                }
                let cylinders_before = self.fdc.state.drive_cylinder;
                let action = self.fdc.write_data(value);
                if executing {
                    self.after_fdc_data_access();
                } else {
                    self.on_fdc_action(action, cylinders_before);
                }
            }
            5 => {
                let effects = self.fdd.write_control(value);
                if effects.clear_fdd_interrupt {
                    self.interrupts.ioc.clear(IocSource::Fdd);
                }
                self.process_fdd_ejects(effects.eject_request_mask);
            }
            7 => {
                let effects = self.fdd.write_select(value);
                if effects.clear_fdd_interrupt {
                    self.interrupts.ioc.clear(IocSource::Fdd);
                }
                if effects.motor_changed {
                    self.sync_fdc_ready_lines();
                }
            }
            _ => {}
        }
    }

    /// Dispatches the action returned by an assembled FDC command.
    fn on_fdc_action(&mut self, action: FdcAction, cylinders_before: [u8; 4]) {
        match action {
            FdcAction::None | FdcAction::ReadyChangeInterrupt => {}
            FdcAction::StartSeek { drive, target } => {
                self.fdc.complete_seek_at_once(drive, target);
                self.schedule_fdc_seek_interrupt(cylinders_before);
            }
            FdcAction::StartReadData => self.start_fdc_read(),
            FdcAction::StartWriteData => self.start_fdc_write(),
            FdcAction::StartReadId => self.handle_fdc_read_id(),
            FdcAction::StartFormatTrack => self.start_fdc_format(),
            FdcAction::StartScan => self.start_fdc_scan(),
        }
        self.sync_fdc_interrupt();
    }

    /// Defers the seek/recalibrate completion by the stepped distance.
    fn schedule_fdc_seek_interrupt(&mut self, cylinders_before: [u8; 4]) {
        self.fdc.state.interrupt_pending = false;
        let drive = (self.fdc.state.params[0] & 0x03) as usize;
        self.fdc.defer_drive_status(drive);
        let steps = cylinders_before[drive].abs_diff(self.fdc.state.drive_cylinder[drive]);
        let step_milliseconds = 16 - u64::from(self.fdc.state.srt & 0x0F);
        let cycles = u64::from(steps).max(1) * step_milliseconds * self.cpu_clock_hz / 1000;
        self.scheduler
            .schedule(EventX68k::FdcInterrupt, self.current_cycle + cycles.max(1));
    }

    /// Raises the deferred seek/recalibrate completion interrupt.
    pub(super) fn on_fdc_seek_complete(&mut self) {
        if self.fdc.state.phase == FdcPhase::Idle {
            self.fdc.release_waiting_drive_statuses();
            self.interrupts.ioc.signal(IocSource::Fdc);
        }
    }

    /// Serves one data-rate DRQ tick: one DMAC channel-0 external request. The
    /// tick after a finished sector loads the next one first. An empty
    /// sector requests no byte.
    pub(super) fn on_fdc_drq(&mut self) {
        if self.fdc.execution_active() && self.fdc.execution_sector_done() {
            self.load_next_fdc_sector();
        }
        if !self.fdc.execution_active() {
            return;
        }
        if self.dmac.channel_active(0) && !self.fdc.execution_sector_done() {
            self.assert_fdc_dmac_request();
        }
        if self.fdc.execution_active() {
            self.schedule_fdc_byte_event();
        }
    }

    /// Ends the active transfer when DMAC channel 0 exhausts its count. C/H/R
    /// name the sector after the last one that transferred at least one byte.
    pub(super) fn on_fdc_terminal_count(&mut self) {
        self.fdc.signal_terminal_count();
        if !self.fdc.execution_active() {
            return;
        }
        match self.fdc.state.active_command {
            FdcCommand::ReadData => {
                if self.fdc.state.exec_index == 0 {
                    self.fdc.complete_success();
                } else if !self.fdc.end_command_at_sector() {
                    self.fdc.advance_sector();
                    self.fdc.complete_success();
                }
            }
            FdcCommand::WriteData => {
                if self.fdc.state.exec_index > 0 {
                    if !self.fdc.execution_sector_done() {
                        self.flush_fdc_write_sector();
                    }
                    self.fdc.advance_sector();
                }
                self.fdc.complete_success();
            }
            FdcCommand::ReadId | FdcCommand::None => self.fdc.complete_success(),
            FdcCommand::FormatTrack => self.flush_fdc_format(),
            FdcCommand::Scan => {
                if self.fdc.state.exec_index > 0 || self.fdc.state.sector_outcome.skipped {
                    self.fdc.complete_scan();
                } else {
                    self.fdc.complete_scan_before_data();
                }
            }
        }
        self.sync_fdc_interrupt();
    }

    /// Handles execution-phase bookkeeping after a data-register access.
    fn after_fdc_data_access(&mut self) {
        if self.fdc.execution_active() && self.fdc.execution_sector_done() {
            match self.fdc.state.active_command {
                FdcCommand::ReadData => self.finish_fdc_read_sector(),
                FdcCommand::WriteData => self.finish_fdc_write_sector(),
                FdcCommand::FormatTrack => self.flush_fdc_format(),
                FdcCommand::Scan => self.finish_fdc_scan_sector(),
                FdcCommand::ReadId | FdcCommand::None => {}
            }
        }
        self.sync_fdc_interrupt();
        if self.fdc.state.phase == FdcPhase::Idle && self.fdc.has_waiting_drive_status() {
            self.scheduler.schedule(
                EventX68k::FdcInterrupt,
                self.current_cycle + self.cpu_clock_hz / 10_000,
            );
        }
    }

    /// Handles a drained read sector. Its mark, its defect or the end of the
    /// cylinder ends the command.
    fn finish_fdc_read_sector(&mut self) {
        if !self.fdc.end_command_at_sector() && self.fdc.at_last_sector() {
            self.fdc.advance_sector();
            self.fdc.complete_success();
        }
    }

    /// Advances a READ, WRITE or SCAN past its finished sector and loads the next
    /// one. A FORMAT TRACK without a sector ends here.
    fn load_next_fdc_sector(&mut self) {
        let command_ended = match self.fdc.state.active_command {
            FdcCommand::ReadData | FdcCommand::WriteData => {
                if self.fdc.end_command_at_sector() {
                    true
                } else if self.fdc.advance_sector() {
                    self.fdc.complete_success();
                    true
                } else {
                    false
                }
            }
            FdcCommand::Scan => {
                if self.fdc.scan_ends_at_sector() {
                    self.fdc.complete_scan();
                    true
                } else {
                    self.fdc.advance_scan_sector();
                    false
                }
            }
            FdcCommand::FormatTrack => {
                self.flush_fdc_format();
                true
            }
            FdcCommand::ReadId | FdcCommand::None => return,
        };
        if !command_ended {
            self.begin_fdc_sector(self.fdc.current_drive());
        }
        self.sync_fdc_interrupt();
    }

    /// Handles a filled write sector: persist it. The last one ends the command.
    fn finish_fdc_write_sector(&mut self) {
        self.flush_fdc_write_sector();
        if self.fdc.at_last_sector() {
            self.fdc.advance_sector();
            self.fdc.complete_success();
        }
    }

    /// Handles a fully compared scan sector, which can end the command.
    fn finish_fdc_scan_sector(&mut self) {
        if self.fdc.scan_ends_at_sector() {
            self.fdc.complete_scan();
        }
    }

    /// Starts a READ DATA transfer through the DMA byte cadence.
    /// Emits an FDC read device trace event for the active command sector.
    fn trace_fdc_read(&mut self, drive: usize) {
        if !T::ENABLED
            || !self.tracer.interested(TraceEventKey::Device {
                device: trace_id::device::X68K_FDC,
                action: trace_id::action::READ,
            })
        {
            return;
        }
        let track_index = self.fdc.current_track_index();
        let state = &self.fdc.state;
        self.tracer.trace(
            TraceContext::main_cpu(self.current_cycle, Some(self.cpu_clock_hz)),
            TraceEvent::Device(TraceDeviceEvent {
                device: trace_id::device::X68K_FDC,
                action: trace_id::action::READ,
                fields: &[
                    TraceField {
                        name: trace_id::field::DRIVE,
                        value: TraceValue::Unsigned(drive as u64),
                    },
                    TraceField {
                        name: trace_id::field::TRACK_INDEX,
                        value: TraceValue::Unsigned(track_index as u64),
                    },
                    TraceField {
                        name: trace_id::field::CYLINDER,
                        value: TraceValue::Unsigned(u64::from(state.c)),
                    },
                    TraceField {
                        name: trace_id::field::HEAD,
                        value: TraceValue::Unsigned(u64::from(state.h)),
                    },
                    TraceField {
                        name: trace_id::field::RECORD,
                        value: TraceValue::Unsigned(u64::from(state.r)),
                    },
                    TraceField {
                        name: trace_id::field::SIZE_CODE,
                        value: TraceValue::Unsigned(u64::from(state.n)),
                    },
                ],
            }),
        );
    }

    fn start_fdc_read(&mut self) {
        let drive = self.fdc.current_drive();
        self.trace_fdc_read(drive);
        if !self.fdc_drive_ready(drive) {
            self.fdc.complete_error(ST0_NOT_READY, 0, 0);
            return;
        }
        if self.begin_fdc_sector(drive) {
            self.schedule_fdc_byte_event();
        }
    }

    /// Starts a WRITE DATA transfer through the DMA byte cadence.
    fn start_fdc_write(&mut self) {
        let drive = self.fdc.current_drive();
        if !self.fdc_drive_ready(drive) {
            self.fdc.complete_error(ST0_NOT_READY, 0, 0);
            return;
        }
        if self.fdc_drive_write_protected(drive) {
            self.fdc.complete_error(0, ST1_NOT_WRITABLE, 0);
            return;
        }
        if self.begin_fdc_sector(drive) {
            self.schedule_fdc_byte_event();
        }
    }

    /// Starts a FORMAT TRACK: collects four ID bytes per sector by DMA.
    fn start_fdc_format(&mut self) {
        let drive = self.fdc.current_drive();
        if !self.fdc_drive_ready(drive) {
            self.fdc.complete_error(ST0_NOT_READY, 0, 0);
            return;
        }
        if self.fdc_drive_write_protected(drive) {
            self.fdc.complete_error(0, ST1_NOT_WRITABLE, 0);
            return;
        }
        let sector_count = self.fdc.state.eot as usize;
        self.fdc.begin_execution_write(sector_count * 4);
        self.schedule_fdc_byte_event();
    }

    /// Starts a SCAN comparison through the DMA byte cadence.
    fn start_fdc_scan(&mut self) {
        let drive = self.fdc.current_drive();
        if !self.fdc_drive_ready(drive) {
            self.fdc.complete_error(ST0_NOT_READY, 0, 0);
            return;
        }
        if self.begin_fdc_sector(drive) {
            self.schedule_fdc_byte_event();
        }
    }

    /// Serves a READ ID from the current rotational position.
    fn handle_fdc_read_id(&mut self) {
        let drive = self.fdc.current_drive();
        if !self.fdc_drive_ready(drive) {
            self.fdc.complete_error(ST0_NOT_READY, 0, 0);
            return;
        }
        let image = self.readable_floppy(drive);
        match self.fdc.identifier_in_sequence(image) {
            Some(((c, h, r, n), next)) => {
                self.fdc.provide_read_id(c, h, r, n);
                self.fdc.state.crcn = next;
                self.fdc.complete_success();
            }
            None => self.fdc.complete_error(0, ST1_MISSING_ADDRESS_MARK, 0),
        }
    }

    /// Schedules the next data-rate byte request.
    fn schedule_fdc_byte_event(&mut self) {
        let cycles = (self.cpu_clock_hz * 8)
            .div_ceil(u64::from(self.fdd.data_rate_hz()))
            .max(1);
        let effective = self
            .current_cycle
            .wrapping_add(self.wait_cycles.max(0) as u64);
        self.scheduler.schedule(EventX68k::Fdc, effective + cycles);
    }

    /// Ends a data command whose sector the disk does not have.
    fn complete_fdc_missing_sector(&mut self, drive: usize) {
        let (st1, st2) = self.fdc.missing_sector_status(self.readable_floppy(drive));
        self.fdc.complete_error(0, st1, st2);
    }

    /// Starts the sector named by C/H/R/N: loads it into the read FIFO or the
    /// scan comparator, or arms the write FIFO. A skipped sector takes no byte.
    /// A found sector of a read or a SCAN records a floppy access. Returns
    /// `false` when the command ended before the data field.
    fn begin_fdc_sector(&mut self, drive: usize) -> bool {
        let image = self.readable_floppy(drive);
        let Some((sector, outcome)) = self.fdc.command_sector(image) else {
            self.complete_fdc_missing_sector(drive);
            return false;
        };
        if self.fdc.state.active_command == FdcCommand::WriteData {
            let length = self.fdc_sector_size();
            if !self.fdc.begin_sector(outcome) {
                return false;
            }
            self.fdc.begin_execution_write(length);
            return true;
        }
        let data = outcome.read_data(sector);
        if !self.fdc.begin_sector(outcome) {
            return false;
        }
        self.floppy_access.record();
        if self.fdc.state.active_command == FdcCommand::Scan {
            self.fdc.begin_scan_sector(&data);
        } else {
            self.fdc.begin_execution_read(&data);
        }
        true
    }

    /// Persists the accumulated write FIFO to the target sector. A written
    /// sector records a floppy access.
    fn flush_fdc_write_sector(&mut self) {
        let drive = self.fdc.current_drive();
        let image = self.readable_floppy(drive);
        let Some((track_index, slot)) = self.fdc.command_sector_slot(image) else {
            return;
        };
        let data = self.fdc.execution_write_buf().to_vec();
        let deleted_mark = self.fdc.is_write_deleted();
        if let Some(mounted) = self.inserted_floppy_mut(drive)
            && mounted.write_sector_at(track_index, slot, &data, deleted_mark)
        {
            self.floppy_access.record();
        }
    }

    /// Builds the track from the streamed ID bytes and formats it. A
    /// formatted track records a floppy access.
    fn flush_fdc_format(&mut self) {
        let drive = self.fdc.current_drive();
        let track_index = self.fdc.current_track_index();
        let data_n = self.fdc.state.n;
        let fill_byte = self.fdc.state.dtl;
        let mfm = self.fdc.state.mf;
        let received = self.fdc.state.exec_index & !3;
        let identifiers = self.fdc.execution_write_buf()[..received].to_vec();
        let chrn: Vec<(u8, u8, u8, u8)> = identifiers
            .as_chunks::<4>()
            .0
            .iter()
            .map(|entry| (entry[0], entry[1], entry[2], entry[3]))
            .collect();
        if !chrn.is_empty()
            && let Some(mounted) = self.inserted_floppy_mut(drive)
        {
            mounted.format_track(track_index, &chrn, data_n, fill_byte, mfm, &[]);
            self.floppy_access.record();
        }
        self.fdc.complete_success();
    }

    /// Returns the sector size selected by the command's N parameter.
    fn fdc_sector_size(&self) -> usize {
        128usize << (self.fdc.state.n as usize).min(7)
    }

    /// Returns whether the drive is ready (media inserted, motor running).
    fn fdc_drive_ready(&self, drive: usize) -> bool {
        self.fdc_forced_ready || self.fdd.ready_mask() & (1 << drive) != 0
    }

    /// Applies the OPM CT forced-ready control to the FDC ready lines.
    pub(super) fn set_fdc_forced_ready(&mut self, forced: bool) {
        if self.fdc_forced_ready == forced {
            return;
        }
        self.fdc_forced_ready = forced;
        self.sync_fdc_ready_lines();
    }

    /// Returns whether the mounted media is write-protected.
    fn fdc_drive_write_protected(&self, drive: usize) -> bool {
        self.inserted_floppy(drive)
            .is_some_and(|mounted| mounted.image().write_protected)
    }

    /// Returns the media of `drive` when it is inserted. Arriving media stays
    /// out of reach of the FDC.
    fn inserted_floppy(&self, drive: usize) -> Option<&MountedFloppy> {
        if !self.fdd.inserted(drive) {
            return None;
        }
        self.floppy_drives.get(drive)?.as_ref()
    }

    /// Returns the disk in `drive` when its density matches the selected data
    /// rate. The FDC finds no address mark at the other data rate.
    fn readable_floppy(&self, drive: usize) -> Option<&FloppyImage> {
        let image = self.inserted_floppy(drive)?.image();
        (recorded_density(image) == self.fdd.media_density()).then_some(image)
    }

    /// Returns the writable media of `drive` when it is inserted.
    fn inserted_floppy_mut(&mut self, drive: usize) -> Option<&mut MountedFloppy> {
        if !self.fdd.inserted(drive) {
            return None;
        }
        self.floppy_drives.get_mut(drive)?.as_mut()
    }

    /// Forwards a completed-command edge to the IOC FDC signal.
    fn sync_fdc_interrupt(&mut self) {
        if self.fdc.state.sense_interrupt_result {
            self.interrupts.ioc.clear(IocSource::Fdc);
            return;
        }
        if self.fdc.take_interrupt_pending() {
            self.interrupts.ioc.signal(IocSource::Fdc);
        } else if self.fdc.state.phase == FdcPhase::Idle {
            self.interrupts.ioc.clear(IocSource::Fdc);
        }
    }

    /// Latches an IOC FDD interrupt for a media insert or eject.
    fn sync_fdd_interrupt(&mut self) {
        if self.fdd.take_status_changed() {
            self.interrupts.ioc.signal(IocSource::Fdd);
        }
    }

    /// Propagates drive readiness and write protection into the FDC.
    pub(super) fn sync_fdc_ready_lines(&mut self) {
        let ready_mask = if self.fdc_forced_ready {
            0x0F
        } else {
            self.fdd.ready_mask()
        };
        self.fdc.set_drive_ready_mask(ready_mask);
        let mut protected_mask = 0u8;
        for drive in 0..self.floppy_drives.len() {
            if self.fdc_drive_write_protected(drive) {
                protected_mask |= 1 << drive;
            }
        }
        self.fdc.set_drive_write_protected_mask(protected_mask);
    }

    /// Ejects every drive requested by a drive option control write.
    fn process_fdd_ejects(&mut self, mask: u8) {
        if mask == 0 {
            return;
        }
        for drive in 0..self.floppy_drives.len() {
            if mask & (1 << drive) == 0 {
                continue;
            }
            if let Some(mounted) = self.floppy_drives[drive].take() {
                let earlier = self.guest_eject_result.clone();
                self.guest_eject_result = common::FlushError::combine([earlier, mounted.close()]);
            }
            self.fdd.eject(drive);
        }
        self.sync_floppy_arrival_event();
        self.sync_fdc_ready_lines();
        self.sync_fdd_interrupt();
    }

    /// Mounts a floppy image into `drive`, remembering its backing path.
    pub fn insert_floppy(
        &mut self,
        drive: usize,
        image: FloppyImage,
        path: Option<std::path::PathBuf>,
    ) -> Result<(), String> {
        self.insert_floppy_backed(drive, image, path.into())
    }

    /// Mounts a floppy image into `drive` with the requested backing. A disk
    /// that replaces another one empties the drive first, like the removal of
    /// a physical disk. A disk inserted while the machine runs arrives after
    /// `floppy_drive::INSERT_DELAY_REVOLUTIONS` revolutions. A disk mounted
    /// at power-on arrives at once.
    pub fn insert_floppy_backed(
        &mut self,
        drive: usize,
        image: FloppyImage,
        backing: common::MediaBacking,
    ) -> Result<(), String> {
        self.check_floppy_drive(drive)?;
        self.insert_mounted_floppy(drive, device::floppy::mounted_from_backing(image, backing));
        Ok(())
    }

    /// Returns an error for a floppy drive the machine lacks.
    pub fn check_floppy_drive(&self, drive: usize) -> Result<(), String> {
        if drive >= INSERTABLE_DRIVES {
            return Err(format!("X68000 drive {drive} is not installed"));
        }
        Ok(())
    }

    /// Mounts a mounted floppy into `drive`. A disk that replaces another one
    /// empties the drive first. A disk inserted while the machine runs
    /// arrives after `floppy_drive::INSERT_DELAY_REVOLUTIONS` revolutions. A
    /// disk mounted at power-on arrives at once. The drive passed
    /// [`Self::check_floppy_drive`].
    pub fn insert_mounted_floppy(&mut self, drive: usize, mounted: MountedFloppy) {
        if let Some(previous) = self.floppy_drives[drive].take() {
            previous.eject();
        }
        self.floppy_drives[drive] = Some(mounted);
        let delay_cycles = device::floppy_drive::insert_delay_cycles(
            self.cpu_clock_hz,
            FLOPPY_REVOLUTIONS_PER_MINUTE,
        );
        self.fdd.insert(drive, self.current_cycle, delay_cycles);
        self.sync_floppy_arrival_event();
        self.sync_fdc_ready_lines();
        self.sync_fdd_interrupt();
    }

    /// Inserts the floppy disks that are on their way into their drives.
    pub(super) fn on_floppy_arrival(&mut self) {
        self.fdd.complete_arrivals(self.current_cycle);
        self.sync_floppy_arrival_event();
        self.sync_fdc_ready_lines();
        self.sync_fdd_interrupt();
    }

    /// Arms the floppy arrival event at the arrival cycle of the disks on
    /// their way, or cancels it when no disk is on its way.
    pub(super) fn sync_floppy_arrival_event(&mut self) {
        match self.fdd.arrival_cycle() {
            Some(cycle) => self.scheduler.schedule(EventX68k::FloppyArrival, cycle),
            None => self.scheduler.cancel(EventX68k::FloppyArrival),
        }
    }

    /// Returns the current in-memory bytes of the floppy in `drive`, if mounted.
    pub fn floppy_image_bytes(&self, drive: usize) -> Option<Vec<u8>> {
        self.floppy_drives
            .get(drive)?
            .as_ref()
            .map(MountedFloppy::image_bytes)
    }

    /// Ejects and flushes the floppy in `drive`.
    pub fn eject_floppy(&mut self, drive: usize) {
        if let Some(mounted) = self.take_floppy(drive) {
            mounted.eject();
        }
    }

    /// Takes the floppy out of `drive` without a flush. The drive becomes
    /// empty and a disk on its way never arrives.
    pub fn take_floppy(&mut self, drive: usize) -> Option<MountedFloppy> {
        let mounted = self.floppy_drives.get_mut(drive).and_then(Option::take)?;
        self.fdd.eject(drive);
        self.sync_floppy_arrival_event();
        self.sync_fdc_ready_lines();
        self.sync_fdd_interrupt();
        Some(mounted)
    }

    /// Returns the floppy image mounted in `drive`, present or on its way.
    pub fn mounted_floppy_image(&self, drive: usize) -> Option<&FloppyImage> {
        self.floppy_drives
            .get(drive)?
            .as_ref()
            .map(MountedFloppy::image)
    }

    /// Flushes every mounted floppy to its backing file.
    pub fn flush_floppies(&mut self) -> Result<(), common::FlushError> {
        common::FlushError::combine(
            self.floppy_drives
                .iter_mut()
                .flatten()
                .map(|drive| drive.flush())
                .chain(std::iter::once(self.guest_eject_result.clone())),
        )
    }
}

#[cfg(test)]
mod tests {
    use common::{Bus, CpuMode, M68000AccessSize, M68000FunctionCode};
    use device::{
        floppy::{
            D88Disk, D88MediaType, D88Sector, FloppyImage,
            d88::{
                D88_DELETED_MARK, D88_SINGLE_DENSITY_FLAG, D88_STATUS_DATA_CRC_ERROR,
                D88_STATUS_DELETED, D88_STATUS_ID_CRC_ERROR, D88_STATUS_NO_DATA_ADDRESS_MARK,
                D88_STATUS_NO_ID_ADDRESS_MARK,
            },
        },
        upd765a_fdc::{
            ST0_ABNORMAL_TERMINATION, ST1_MISSING_ADDRESS_MARK, ST1_NO_DATA, ST2_SCAN_NOT_SATISFIED,
        },
    };

    use crate::{
        X68kMachine, X68kModel,
        bus::{
            X68kBus, X68kRegion,
            test_support::{access, bus, test_roms},
        },
    };

    /// Sector size in bytes read and written by the boot-chain test.
    const SECTOR_BYTES: usize = 1024;
    /// Size code (128 << N) for a 1024-byte sector.
    const SECTOR_SIZE_CODE: u8 = 3;

    /// Writes one byte register through the supervisor bus.
    fn write_register(bus: &mut X68kBus, address: u32, value: u8) {
        bus.m68000_write(
            access(
                address,
                M68000AccessSize::Byte,
                M68000FunctionCode::SupervisorData,
            ),
            u16::from(value),
        )
        .expect("register write must not raise a CPU bus error");
    }

    /// Reads one byte register through the supervisor bus.
    fn read_register(bus: &mut X68kBus, address: u32) -> u8 {
        bus.m68000_read(access(
            address,
            M68000AccessSize::Byte,
            M68000FunctionCode::SupervisorData,
        ))
        .expect("register read must not raise a CPU bus error") as u8
    }

    /// Builds a single-sector 2HD disk whose sector holds a recognizable ramp.
    fn ramp_disk() -> FloppyImage {
        let sector = D88Sector {
            cylinder: 0,
            head: 0,
            record: 1,
            size_code: SECTOR_SIZE_CODE,
            sector_count: 1,
            mfm_flag: 0x00,
            deleted: 0x00,
            status: 0x00,
            reserved: [0; 5],
            data: (0..SECTOR_BYTES).map(|index| index as u8).collect(),
            source_offset: None,
        };
        FloppyImage::from_d88(D88Disk::from_tracks(
            String::from("RAMP"),
            false,
            D88MediaType::Disk2HD,
            vec![Some(vec![sector])],
        ))
    }

    /// Builds a 2HD disk with two sectors on each side of cylinder 0 and
    /// distinct byte patterns.
    fn two_sector_disk_with_sides(sides: u8) -> FloppyImage {
        let tracks = (0..sides)
            .map(|head| {
                let sectors = (1..=2u8)
                    .map(|record| {
                        let first_value = record.wrapping_mul(0x40) + head * 0x20;
                        D88Sector {
                            cylinder: 0,
                            head,
                            record,
                            size_code: SECTOR_SIZE_CODE,
                            sector_count: 2,
                            mfm_flag: 0x00,
                            deleted: 0x00,
                            status: 0x00,
                            reserved: [0; 5],
                            data: (0..SECTOR_BYTES)
                                .map(|index| (index as u8).wrapping_add(first_value))
                                .collect(),
                            source_offset: None,
                        }
                    })
                    .collect();
                Some(sectors)
            })
            .collect();
        FloppyImage::from_d88(D88Disk::from_tracks(
            String::from("TWO SECTORS"),
            false,
            D88MediaType::Disk2HD,
            tracks,
        ))
    }

    /// Builds a two-sector 2HD disk with distinct byte patterns.
    fn two_sector_disk() -> FloppyImage {
        two_sector_disk_with_sides(1)
    }

    #[test]
    fn decoder_places_the_fdc_window() {
        assert_eq!(
            X68kBus::<common::NoTrace>::decode_region(0xE93FFF),
            X68kRegion::Adpcm
        );
        assert_eq!(
            X68kBus::<common::NoTrace>::decode_region(0xE94000),
            X68kRegion::Fdc
        );
        assert_eq!(
            X68kBus::<common::NoTrace>::decode_region(0xE95FFF),
            X68kRegion::Fdc
        );
        assert_eq!(
            X68kBus::<common::NoTrace>::decode_region(0xE96000),
            X68kRegion::StorageController
        );
    }

    #[test]
    fn even_bytes_read_ff_and_registers_mirror_every_eight_bytes() {
        let mut bus = bus(X68kModel::X68000);
        // Even byte reads are open bus.
        assert_eq!(read_register(&mut bus, 0xE94000), 0xFF);
        assert_eq!(read_register(&mut bus, 0xE94002), 0xFF);
        // The MSR reports RQM ready at reset, mirrored across the window.
        assert_eq!(read_register(&mut bus, 0xE94001), 0x80);
        assert_eq!(read_register(&mut bus, 0xE94009), 0x80);
        assert_eq!(read_register(&mut bus, 0xE95001), 0x80);
    }

    #[test]
    fn opm_ct_output_forces_the_drive_ready_line() {
        let mut bus = bus(X68kModel::X68000);
        let sense_device_status = |bus: &mut X68kBus| {
            write_register(bus, 0xE94003, 0x04);
            write_register(bus, 0xE94003, 0x00);
            read_register(bus, 0xE94003)
        };
        assert_eq!(sense_device_status(&mut bus) & 0x20, 0);

        write_register(&mut bus, 0xE90001, 0x1B);
        write_register(&mut bus, 0xE90003, 0x40);
        assert_ne!(sense_device_status(&mut bus) & 0x20, 0);

        write_register(&mut bus, 0xE90001, 0x1B);
        write_register(&mut bus, 0xE90003, 0x00);
        assert_eq!(sense_device_status(&mut bus) & 0x20, 0);
    }

    #[test]
    fn forced_ready_recalibrate_finds_only_the_two_internal_drives() {
        let mut bus = bus(X68kModel::X68000);
        write_register(&mut bus, 0xE90001, 0x1B);
        write_register(&mut bus, 0xE90003, 0x40);
        let mut statuses = [0u8; 4];
        for (drive, status) in statuses.iter_mut().enumerate() {
            write_register(&mut bus, 0xE94003, 0x07);
            write_register(&mut bus, 0xE94003, drive as u8);
            bus.on_fdc_seek_complete();
            write_register(&mut bus, 0xE94003, 0x08);
            *status = read_register(&mut bus, 0xE94003);
            read_register(&mut bus, 0xE94003);
        }
        assert_eq!(statuses, [0x20, 0x21, 0x72, 0x73]);
    }

    #[test]
    fn drive_control_and_select_clear_the_fdd_interrupt() {
        let mut bus = bus(X68kModel::X68000);
        bus.signal_ioc_interrupt(crate::IocSource::Fdd);
        assert_ne!(read_register(&mut bus, 0xE9C001) & 0x40, 0);
        write_register(&mut bus, 0xE94005, 0x00);
        assert_eq!(read_register(&mut bus, 0xE9C001) & 0x40, 0);

        bus.signal_ioc_interrupt(crate::IocSource::Fdd);
        write_register(&mut bus, 0xE94007, 0x80);
        assert_eq!(read_register(&mut bus, 0xE9C001) & 0x40, 0);
    }

    #[test]
    fn insert_and_eject_latch_the_fdd_interrupt_with_subvector_one() {
        let mut bus = bus(X68kModel::X68000);
        write_register(&mut bus, 0xE9C001, 0x0F);
        write_register(&mut bus, 0xE9C003, 0x40);

        bus.insert_floppy(0, ramp_disk(), None).unwrap();
        assert_ne!(
            read_register(&mut bus, 0xE9C001) & 0x40,
            0,
            "insert latches FDD"
        );
        assert_eq!(bus.m68000_interrupt_level(), 1);
        assert_eq!(bus.m68000_acknowledge_interrupt(1), 0x41, "FDD subvector 1");

        bus.eject_floppy(0);
        assert_ne!(
            read_register(&mut bus, 0xE9C001) & 0x40,
            0,
            "eject latches FDD"
        );
        assert_eq!(bus.m68000_acknowledge_interrupt(1), 0x41);
    }

    /// Advances the bus to `cycle` and serves the events due by then.
    fn run_to(bus: &mut X68kBus, cycle: u64) {
        bus.advance_idle_to(cycle);
        bus.process_due_events();
    }

    /// Returns the cycles from a runtime insert until the disk arrives.
    fn insert_delay(bus: &X68kBus) -> u64 {
        device::floppy_drive::insert_delay_cycles(
            bus.cpu_clock_hz,
            super::FLOPPY_REVOLUTIONS_PER_MINUTE,
        )
    }

    /// Mounts a disk at power-on in drive 0, starts the motor, swaps the disk
    /// at `swap_cycle` and returns the arrival cycle of the new disk.
    fn swap_disk_at(bus: &mut X68kBus, swap_cycle: u64) -> u64 {
        bus.insert_floppy(0, ramp_disk(), None).unwrap();
        write_register(bus, 0xE94007, 0x80);
        write_register(bus, 0xE94005, 0x01);
        run_to(bus, swap_cycle);
        bus.insert_floppy(0, two_sector_disk(), None).unwrap();
        swap_cycle + insert_delay(bus)
    }

    #[test]
    fn swap_reports_the_empty_drive_until_the_new_disk_arrives() {
        let mut bus = bus(X68kModel::X68000);
        write_register(&mut bus, 0xE9C001, 0x0F);
        let arrival = swap_disk_at(&mut bus, 1000);

        assert_ne!(
            read_register(&mut bus, 0xE9C001) & 0x40,
            0,
            "the old disk leaves the drive"
        );
        write_register(&mut bus, 0xE94005, 0x01);
        assert_eq!(read_register(&mut bus, 0xE94005) & 0x80, 0);
        assert!(bus.inserted_floppy(0).is_none());
        assert_eq!(bus.fdd.ready_mask(), 0);

        run_to(&mut bus, arrival - 1);
        assert_eq!(read_register(&mut bus, 0xE9C001) & 0x40, 0);
        assert_eq!(read_register(&mut bus, 0xE94005) & 0x80, 0);

        run_to(&mut bus, arrival);
        assert_ne!(
            read_register(&mut bus, 0xE9C001) & 0x40,
            0,
            "the new disk arrives"
        );
        write_register(&mut bus, 0xE94005, 0x01);
        assert_ne!(read_register(&mut bus, 0xE94005) & 0x80, 0);
        assert!(bus.inserted_floppy(0).is_some());
        assert_eq!(bus.fdd.ready_mask(), 0x01);
    }

    #[test]
    fn reset_keeps_a_disk_on_its_way() {
        let mut bus = bus(X68kModel::X68000);
        let arrival = swap_disk_at(&mut bus, 1000);
        bus.m68000_reset_line(true);
        assert!(bus.inserted_floppy(0).is_none(), "the disk is on its way");
        assert_eq!(
            bus.scheduler
                .event_cycle(crate::scheduler::EventX68k::FloppyArrival),
            Some(arrival)
        );

        run_to(&mut bus, arrival);
        write_register(&mut bus, 0xE94005, 0x01);
        assert_ne!(read_register(&mut bus, 0xE94005) & 0x80, 0);
        assert!(bus.inserted_floppy(0).is_some());
    }

    #[test]
    fn a_failed_write_at_a_guest_eject_reaches_every_later_flush() {
        let mut bus = bus(X68kModel::X68000);
        let path = std::env::temp_dir().join("neetan-missing-folder/disk.d88");
        bus.insert_floppy(0, ramp_disk(), Some(path)).unwrap();
        assert_eq!(bus.flush_floppies(), Ok(()));
        let mounted = bus.floppy_drives[0].as_mut().unwrap();
        assert!(mounted.write_sector_data(0, 0, 0, 1, 3, &[0x42; SECTOR_BYTES], false));

        bus.process_fdd_ejects(1);
        assert!(bus.floppy_drives[0].is_none());
        for _ in 0..2 {
            let error = bus.flush_floppies().expect_err("the file is missing");
            assert_eq!(error.messages.len(), 1);
            assert!(error.pending.is_empty());
        }
    }

    #[test]
    fn eject_during_the_arrival_keeps_the_drive_empty() {
        let mut bus = bus(X68kModel::X68000);
        write_register(&mut bus, 0xE9C001, 0x0F);
        let arrival = swap_disk_at(&mut bus, 1000);
        write_register(&mut bus, 0xE94005, 0x01);
        assert_eq!(read_register(&mut bus, 0xE9C001) & 0x40, 0);

        run_to(&mut bus, arrival / 2);
        bus.eject_floppy(0);
        assert_eq!(
            read_register(&mut bus, 0xE9C001) & 0x40,
            0,
            "a disk on its way leaves unseen"
        );
        assert_eq!(
            bus.scheduler
                .event_cycle(crate::scheduler::EventX68k::FloppyArrival),
            None
        );

        run_to(&mut bus, arrival);
        assert_eq!(read_register(&mut bus, 0xE9C001) & 0x40, 0);
        write_register(&mut bus, 0xE94005, 0x01);
        assert_eq!(read_register(&mut bus, 0xE94005) & 0x80, 0);
        assert!(bus.inserted_floppy(0).is_none());
        assert_eq!(bus.fdd.ready_mask(), 0);
    }

    #[test]
    fn state_restore_during_the_arrival_keeps_the_disk_on_its_way() {
        let mut bus = bus(X68kModel::X68000);
        let arrival = swap_disk_at(&mut bus, 1000);
        let mut state = bus
            .capture_runtime_state()
            .expect("capture of the bus state");
        state.scheduler.fire_cycles[crate::scheduler::EventX68k::FloppyArrival as usize] = None;

        run_to(&mut bus, arrival);
        assert!(bus.inserted_floppy(0).is_some());
        bus.restore_runtime_state(state)
            .expect("restore of the bus state");
        assert!(bus.inserted_floppy(0).is_none(), "the disk is on its way");
        assert_eq!(
            bus.scheduler
                .event_cycle(crate::scheduler::EventX68k::FloppyArrival),
            Some(arrival)
        );

        run_to(&mut bus, arrival);
        write_register(&mut bus, 0xE94005, 0x01);
        assert_ne!(read_register(&mut bus, 0xE94005) & 0x80, 0);
        assert!(bus.inserted_floppy(0).is_some());
        assert_eq!(bus.fdd.ready_mask(), 0x01);
    }

    #[test]
    fn drive_status_reports_inserted_media_for_the_control_target() {
        let mut bus = bus(X68kModel::X68000);
        bus.insert_floppy(1, ramp_disk(), None).unwrap();
        write_register(&mut bus, 0xE94005, 0x02);
        assert_ne!(read_register(&mut bus, 0xE94005) & 0x80, 0);
        write_register(&mut bus, 0xE94005, 0x01);
        assert_eq!(read_register(&mut bus, 0xE94005) & 0x80, 0);
    }

    #[test]
    fn recalibrate_defers_its_completion_interrupt() {
        let mut bus = bus(X68kModel::X68000);
        write_register(&mut bus, 0xE9C001, 0x0F);
        bus.fdc.state.drive_cylinder[0] = 5;
        // RECALIBRATE command (0x07) plus its drive-select parameter.
        write_register(&mut bus, 0xE94003, 0x07);
        write_register(&mut bus, 0xE94003, 0x00);
        assert_eq!(bus.fdc.state.drive_cylinder[0], 0, "head steps to track 0");
        assert_eq!(
            read_register(&mut bus, 0xE9C001) & 0x80,
            0,
            "the FDC interrupt is deferred, not immediate"
        );
        // Advance through intermediate device events until the deferred FDC
        // completion interrupt latches in the IOC.
        let mut latched = false;
        for _ in 0..1_000 {
            let deadline = bus.next_event_cycle().expect("a pending device event");
            bus.set_current_cycle(deadline);
            bus.process_due_events();
            if read_register(&mut bus, 0xE9C001) & 0x80 != 0 {
                latched = true;
                break;
            }
        }
        assert!(latched, "the deferred FDC interrupt eventually latches");
    }

    /// Emits a straight-line IPL that performs `writes` then spins in place.
    fn boot_ipl(writes: &[(u32, u8)]) -> Vec<u8> {
        let mut ipl = test_roms(X68kModel::X68000).ipl;
        let mut offset = 0x0008;
        for &(address, value) in writes {
            for word in [
                0x13FCu16,
                u16::from(value),
                (address >> 16) as u16,
                address as u16,
            ] {
                ipl[offset..offset + 2].copy_from_slice(&word.to_be_bytes());
                offset += 2;
            }
        }
        // BRA.S * keeps the CPU running (draining DMAC stall) at interrupt mask 7.
        ipl[offset..offset + 2].copy_from_slice(&0x60FEu16.to_be_bytes());
        ipl
    }

    #[test]
    fn boot_chain_dma_reads_a_sector_and_paces_at_the_data_rate() {
        let buffer = 0x0000_2000u32;
        let mtc = SECTOR_BYTES as u16;
        let writes: [(u32, u8); 29] = [
            // Spin the motor on drive 0.
            (0xE94007, 0x80),
            // DMAC channel 0: dual-address 8-bit port, device->memory byte
            // transfer, external request, MAR up, DAR static at the FDC data
            // register.
            (0xE84004, 0x00),
            (0xE84005, 0x82),
            (0xE84006, 0x04),
            (0xE8400A, (mtc >> 8) as u8),
            (0xE8400B, mtc as u8),
            (0xE8400C, (buffer >> 24) as u8),
            (0xE8400D, (buffer >> 16) as u8),
            (0xE8400E, (buffer >> 8) as u8),
            (0xE8400F, buffer as u8),
            (0xE84014, 0x00),
            (0xE84015, 0xE9),
            (0xE84016, 0x40),
            (0xE84017, 0x03),
            (0xE84025, 0x40),
            (0xE84007, 0x80),
            // IOC: unmask every source, program the vector base.
            (0xE9C001, 0x0F),
            (0xE9C003, 0x40),
            // RECALIBRATE drive 0.
            (0xE94003, 0x07),
            (0xE94003, 0x00),
            // READ DATA (MFM) drive 0, head 0, sector 1.
            (0xE94003, 0x46),
            (0xE94003, 0x00),
            (0xE94003, 0x00),
            (0xE94003, 0x00),
            (0xE94003, 0x01),
            (0xE94003, SECTOR_SIZE_CODE),
            (0xE94003, 0x01),
            (0xE94003, 0x1B),
            (0xE94003, 0xFF),
        ];
        let mut loaded = test_roms(X68kModel::X68000);
        loaded.ipl = boot_ipl(&writes);
        let mut machine: X68kMachine =
            crate::bus::test_support::machine(X68kModel::X68000, CpuMode::High, loaded);
        machine.bus.insert_floppy(0, ramp_disk(), None).unwrap();

        let start = machine.bus.current_cycle();
        let mut completion = None;
        for _ in 0..4000 {
            machine.run_for(2_000);
            if machine.bus.ram_byte(buffer + SECTOR_BYTES as u32 - 1)
                == Some((SECTOR_BYTES - 1) as u8)
                && machine.bus.fdc.state.phase != device::upd765a_fdc::FdcPhase::Execution
            {
                completion = Some(machine.bus.current_cycle());
                break;
            }
        }
        let elapsed = completion.expect("the DMA read must complete") - start;

        // Every sector byte landed in RAM through the DMAC.
        for index in 0..SECTOR_BYTES {
            assert_eq!(
                machine.bus.ram_byte(buffer + index as u32),
                Some(index as u8),
                "sector byte {index}"
            );
        }
        // The FDC completion arrived through the IOC at level 1, subvector 0.
        assert_ne!(read_register(&mut machine.bus, 0xE9C001) & 0x04, 0);
        assert_eq!(machine.bus.m68000_interrupt_level(), 1);
        assert_eq!(machine.bus.m68000_acknowledge_interrupt(1), 0x40);
        // The transfer was paced by the 16 us/byte data rate, not copied instantly.
        let minimum_cycles = SECTOR_BYTES as u64 * 160;
        assert!(
            elapsed >= minimum_cycles,
            "expected at least {minimum_cycles} cycles of DRQ pacing, got {elapsed}"
        );
    }

    /// Reads the two sector disk by DMA from sector 1 up to `end_of_track` with
    /// a transfer count of `sector_count` sectors. Checks the data of both
    /// sectors and returns the result bytes.
    fn dma_read_of_two_sector_disk(end_of_track: u8, sector_count: usize) -> [u8; 7] {
        let buffer = 0x0000_2000u32;
        let mtc = (SECTOR_BYTES * sector_count) as u16;
        let writes: [(u32, u8); 27] = [
            (0xE94007, 0x80),
            (0xE84004, 0x00),
            (0xE84005, 0x82),
            (0xE84006, 0x04),
            (0xE8400A, (mtc >> 8) as u8),
            (0xE8400B, mtc as u8),
            (0xE8400C, (buffer >> 24) as u8),
            (0xE8400D, (buffer >> 16) as u8),
            (0xE8400E, (buffer >> 8) as u8),
            (0xE8400F, buffer as u8),
            (0xE84014, 0x00),
            (0xE84015, 0xE9),
            (0xE84016, 0x40),
            (0xE84017, 0x03),
            (0xE84025, 0x40),
            (0xE84007, 0x80),
            (0xE94003, 0x46),
            (0xE94003, 0x00),
            (0xE94003, 0x00),
            (0xE94003, 0x00),
            (0xE94003, 0x01),
            (0xE94003, SECTOR_SIZE_CODE),
            (0xE94003, end_of_track),
            (0xE94003, 0x1B),
            (0xE94003, 0xFF),
            (0xE9C001, 0x0F),
            (0xE9C003, 0x40),
        ];
        let mut loaded = test_roms(X68kModel::X68000);
        loaded.ipl = boot_ipl(&writes);
        let mut machine: X68kMachine =
            crate::bus::test_support::machine(X68kModel::X68000, CpuMode::High, loaded);
        machine
            .bus
            .insert_floppy(0, two_sector_disk(), None)
            .unwrap();

        for _ in 0..8_000 {
            machine.run_for(2_000);
            if machine.bus.fdc.state.phase == device::upd765a_fdc::FdcPhase::Result {
                break;
            }
        }
        assert_eq!(
            machine.bus.fdc.state.phase,
            device::upd765a_fdc::FdcPhase::Result
        );
        for sector in 1..=2u8 {
            for index in 0..SECTOR_BYTES {
                assert_eq!(
                    machine.bus.ram_byte(
                        buffer + ((usize::from(sector - 1) * SECTOR_BYTES + index) as u32)
                    ),
                    Some((index as u8).wrapping_add(sector.wrapping_mul(0x40))),
                    "sector {sector} byte {index}"
                );
            }
        }
        std::array::from_fn(|_| read_register(&mut machine.bus, 0xE94003))
    }

    /// The disk has no sector 3. Only a transfer that requests it fails.
    #[test]
    fn boot_chain_dma_reads_multiple_sectors_and_reports_terminal_chrn() {
        assert_eq!(
            dma_read_of_two_sector_disk(2, 2),
            [0, 0, 0, 1, 0, 1, SECTOR_SIZE_CODE]
        );
        assert_eq!(
            dma_read_of_two_sector_disk(3, 2),
            [0, 0, 0, 0, 0, 3, SECTOR_SIZE_CODE]
        );
        assert_eq!(
            dma_read_of_two_sector_disk(3, 3),
            [
                ST0_ABNORMAL_TERMINATION,
                ST1_NO_DATA,
                0,
                0,
                0,
                3,
                SECTOR_SIZE_CODE
            ]
        );
    }

    /// Writes the bytes of an FDC command to the data register.
    fn write_fdc_command(bus: &mut X68kBus, bytes: &[u8]) {
        for &value in bytes {
            write_register(bus, 0xE94003, value);
        }
    }

    /// Reads the seven result bytes of a finished data command.
    fn drain_fdc_result(bus: &mut X68kBus) {
        for _ in 0..7 {
            read_register(bus, 0xE94003);
        }
    }

    /// The terminal count arrives inside of sector 1, after its last byte, with
    /// sector 2 loaded and inside of the last sector of the track.
    #[test]
    fn terminal_count_reports_the_sector_after_the_final_one() {
        const READ_DATA: u8 = 0x46;
        const WRITE_DATA: u8 = 0x45;

        for command in [READ_DATA, WRITE_DATA] {
            for (
                byte_count,
                next_sector_requested,
                end_of_track,
                expected_cylinder,
                expected_record,
            ) in [
                (3, false, 2, 0, 2),
                (SECTOR_BYTES, false, 2, 0, 2),
                (SECTOR_BYTES, true, 2, 0, 2),
                (3, false, 1, 1, 1),
            ] {
                let mut bus = bus(X68kModel::X68000);
                bus.insert_floppy(0, two_sector_disk(), None).unwrap();
                bus.set_fdc_forced_ready(true);
                write_fdc_command(
                    &mut bus,
                    &[
                        command,
                        0x00,
                        0x00,
                        0x00,
                        0x01,
                        SECTOR_SIZE_CODE,
                        end_of_track,
                        0x1B,
                        0xFF,
                    ],
                );
                for _ in 0..byte_count {
                    if command == READ_DATA {
                        read_register(&mut bus, 0xE94003);
                    } else {
                        write_register(&mut bus, 0xE94003, 0x5A);
                    }
                }
                if next_sector_requested {
                    bus.on_fdc_drq();
                }
                assert!(bus.fdc.execution_active());

                bus.on_fdc_terminal_count();
                let result_bytes: [u8; 7] =
                    std::array::from_fn(|_| read_register(&mut bus, 0xE94003));
                assert_eq!(
                    result_bytes,
                    [
                        0,
                        0,
                        0,
                        expected_cylinder,
                        0,
                        expected_record,
                        SECTOR_SIZE_CODE
                    ]
                );
                let second_sector = bus.floppy_drives[0]
                    .as_ref()
                    .and_then(|mounted| {
                        mounted
                            .image()
                            .find_sector_near_track_index(0, 0, 0, 2, SECTOR_SIZE_CODE)
                    })
                    .expect("sector 2");
                assert_eq!(second_sector.data[0], 0x80);
            }
        }
    }

    /// No byte is ready after the last byte of sector 1. The next data request
    /// loads sector 2, also after a restore of the state.
    #[test]
    fn gap_between_two_read_sectors_offers_no_byte() {
        let mut bus = bus(X68kModel::X68000);
        bus.insert_floppy(0, two_sector_disk(), None).unwrap();
        bus.set_fdc_forced_ready(true);
        write_fdc_command(
            &mut bus,
            &[0x46, 0, 0, 0, 1, SECTOR_SIZE_CODE, 2, 0x1B, 0xFF],
        );
        for _ in 0..SECTOR_BYTES {
            read_register(&mut bus, 0xE94003);
        }
        assert_eq!(read_register(&mut bus, 0xE94003), 0xFF);
        assert_eq!(bus.fdc.state.r, 1);

        let state = bus
            .capture_runtime_state()
            .expect("capture of the bus state");
        bus.on_fdc_drq();
        assert_eq!(bus.fdc.state.r, 2);
        bus.restore_runtime_state(state)
            .expect("restore of the bus state");
        assert_eq!(bus.fdc.state.r, 1);
        bus.on_fdc_drq();
        assert_eq!(bus.fdc.state.r, 2);
        assert_eq!(read_register(&mut bus, 0xE94003), 0x80);
    }

    /// The disk has no sector 3. WRITE DATA and WRITE DELETED DATA end with the
    /// error of READ DATA and request no byte of that sector. A terminal count
    /// after sector 2 ends the command normally.
    #[test]
    fn missing_sector_ends_read_and_write_without_a_data_request() {
        const READ_DATA: u8 = 0x46;
        const FAILED: [u8; 3] = [ST0_ABNORMAL_TERMINATION, ST1_NO_DATA, 0];

        for command in [READ_DATA, 0x45, 0x49] {
            for (first_record, terminal_count, expected_status) in
                [(3, false, FAILED), (2, false, FAILED), (2, true, [0; 3])]
            {
                let mut bus = bus(X68kModel::X68000);
                bus.insert_floppy(0, two_sector_disk(), None).unwrap();
                bus.set_fdc_forced_ready(true);
                write_fdc_command(
                    &mut bus,
                    &[
                        command,
                        0,
                        0,
                        0,
                        first_record,
                        SECTOR_SIZE_CODE,
                        8,
                        0x1B,
                        0xFF,
                    ],
                );
                if first_record == 2 {
                    for _ in 0..SECTOR_BYTES {
                        if command == READ_DATA {
                            read_register(&mut bus, 0xE94003);
                        } else {
                            write_register(&mut bus, 0xE94003, 0x5A);
                        }
                    }
                    assert!(bus.fdc.execution_active());
                    if terminal_count {
                        bus.on_fdc_terminal_count();
                    } else {
                        bus.on_fdc_drq();
                    }
                }

                assert!(!bus.fdc.execution_active());
                let result_bytes: [u8; 7] =
                    std::array::from_fn(|_| read_register(&mut bus, 0xE94003));
                assert_eq!(result_bytes[..3], expected_status);
                assert_eq!(result_bytes[3..], [0, 0, 3, SECTOR_SIZE_CODE]);
            }
        }
    }

    #[test]
    fn multi_track_read_continues_on_side_1() {
        let mut bus = bus(X68kModel::X68000);
        bus.insert_floppy(0, two_sector_disk_with_sides(2), None)
            .unwrap();
        bus.set_fdc_forced_ready(true);
        write_fdc_command(
            &mut bus,
            &[0xC6, 0, 0, 0, 2, SECTOR_SIZE_CODE, 2, 0x1B, 0xFF],
        );
        for first_value in [0x80, 0x60u8] {
            for index in 0..SECTOR_BYTES {
                assert_eq!(
                    read_register(&mut bus, 0xE94003),
                    first_value.wrapping_add(index as u8)
                );
            }
            if first_value == 0x80 {
                bus.on_fdc_drq();
            }
        }
        bus.on_fdc_terminal_count();
        let result: [u8; 7] = std::array::from_fn(|_| read_register(&mut bus, 0xE94003));
        assert_eq!(result, [0x04, 0, 0, 0, 1, 2, SECTOR_SIZE_CODE]);
    }

    /// Both sides have sectors 1 and 2, and EOT is 2. The host sends a number of
    /// equal bytes for each sector. `MATCH` fits every sector and `MISS` none.
    #[test]
    fn scan_result_names_the_position_and_the_side() {
        const SCAN_EQUAL: u8 = 0x51;
        const MULTI_TRACK: u8 = 0x80;
        const MATCH: (u8, usize) = (0xFF, SECTOR_BYTES);
        const MISS: (u8, usize) = (0x5A, SECTOR_BYTES);
        const PARTIAL: (u8, usize) = (0xFF, 100);

        for (command, record, step, host, terminal_count, expected) in [
            (SCAN_EQUAL, 1, 1, vec![MATCH], false, [0, 0, 0x08, 0, 0, 1]),
            (SCAN_EQUAL, 1, 1, vec![MISS], true, [0, 0, 0x04, 0, 0, 2]),
            (SCAN_EQUAL, 1, 1, vec![PARTIAL], true, [0, 0, 0x04, 0, 0, 1]),
            (SCAN_EQUAL, 2, 1, vec![MISS], false, [0, 0, 0x04, 1, 0, 1]),
            (
                SCAN_EQUAL,
                1,
                2,
                vec![MISS],
                false,
                [0x40, 0x04, 0, 0, 0, 3],
            ),
            (
                SCAN_EQUAL | MULTI_TRACK,
                2,
                2,
                vec![MISS],
                true,
                [0, 0, 0x04, 0, 1, 1],
            ),
            (
                SCAN_EQUAL | MULTI_TRACK,
                2,
                2,
                vec![MISS, MATCH],
                false,
                [0x04, 0, 0x08, 0, 1, 1],
            ),
        ] {
            let mut bus = bus(X68kModel::X68000);
            bus.insert_floppy(0, two_sector_disk_with_sides(2), None)
                .unwrap();
            bus.set_fdc_forced_ready(true);
            write_fdc_command(
                &mut bus,
                &[command, 0, 0, 0, record, SECTOR_SIZE_CODE, 2, 0x1B, step],
            );
            for (index, &(value, byte_count)) in host.iter().enumerate() {
                if index > 0 {
                    bus.on_fdc_drq();
                }
                for _ in 0..byte_count {
                    write_register(&mut bus, 0xE94003, value);
                }
            }
            if terminal_count {
                bus.on_fdc_terminal_count();
            } else if bus.fdc.execution_active() {
                bus.on_fdc_drq();
            }
            let result: [u8; 6] = std::array::from_fn(|_| read_register(&mut bus, 0xE94003));
            assert_eq!(result, expected);
        }
    }

    /// RAM address of the DMA transfers that `program_fdc_dmac` starts.
    const DMA_BUFFER: u32 = 0x0000_2000;

    /// Starts DMAC channel 0 for `length` bytes between the FDC and the buffer.
    fn program_fdc_dmac(bus: &mut X68kBus, to_memory: bool, length: u16) {
        let [length_high, length_low] = length.to_be_bytes();
        for (address, value) in [
            (0xE84004, 0x00),
            (0xE84005, if to_memory { 0x82 } else { 0x02 }),
            (0xE84006, 0x04),
            (0xE8400A, length_high),
            (0xE8400B, length_low),
            (0xE8400C, 0x00),
            (0xE8400D, 0x00),
            (0xE8400E, 0x20),
            (0xE8400F, 0x00),
            (0xE84014, 0x00),
            (0xE84015, 0xE9),
            (0xE84016, 0x40),
            (0xE84017, 0x03),
            (0xE84025, 0x40),
            (0xE84007, 0x80),
        ] {
            write_register(bus, address, value);
        }
    }

    /// Builds a 2HD disk with one track of sectors that hold the given data.
    fn disk_with_track(track: Vec<Vec<u8>>) -> FloppyImage {
        let sector_count = track.len() as u16;
        let sectors = (1..)
            .zip(track)
            .map(|(record, data)| D88Sector {
                cylinder: 0,
                head: 0,
                record,
                size_code: SECTOR_SIZE_CODE,
                sector_count,
                mfm_flag: 0x00,
                deleted: 0x00,
                status: 0x00,
                reserved: [0; 5],
                data,
                source_offset: None,
            })
            .collect();
        FloppyImage::from_d88(D88Disk::from_tracks(
            String::from("TRACK"),
            false,
            D88MediaType::Disk2HD,
            vec![Some(sectors)],
        ))
    }

    /// READ DATA transfers the bytes of the two sectors with data and no byte of
    /// the empty one.
    #[test]
    fn read_passes_an_empty_sector_without_a_data_request() {
        const DMA_COUNT: u16 = 4096;
        const UNTOUCHED: u8 = 0xEE;

        for empty_index in 0..3 {
            let mut track = vec![vec![0x11; SECTOR_BYTES], vec![0x22; SECTOR_BYTES]];
            let mut expected = track.concat();
            expected.resize(usize::from(DMA_COUNT), UNTOUCHED);
            track.insert(empty_index, Vec::new());

            let mut bus = bus(X68kModel::X68000);
            bus.insert_floppy(0, disk_with_track(track), None).unwrap();
            bus.set_fdc_forced_ready(true);
            for offset in 0..u32::from(DMA_COUNT) {
                write_register(&mut bus, DMA_BUFFER + offset, UNTOUCHED);
            }
            program_fdc_dmac(&mut bus, true, DMA_COUNT);
            write_fdc_command(
                &mut bus,
                &[0x46, 0, 0, 0, 1, SECTOR_SIZE_CODE, 3, 0x1B, 0xFF],
            );
            for _ in 0..DMA_COUNT {
                if bus.fdc.execution_active() {
                    bus.on_fdc_drq();
                }
            }

            let result: [u8; 7] = std::array::from_fn(|_| read_register(&mut bus, 0xE94003));
            assert_eq!(result, [0, 0, 0, 1, 0, 1, SECTOR_SIZE_CODE]);
            let remaining_count =
                [0xE8400A, 0xE8400B].map(|address| read_register(&mut bus, address));
            assert_eq!(u16::from_be_bytes(remaining_count), DMA_COUNT - 2048);
            let memory: Vec<u8> = (0..u32::from(DMA_COUNT))
                .map(|offset| bus.ram_byte(DMA_BUFFER + offset).unwrap())
                .collect();
            assert!(memory == expected, "empty sector index {empty_index}");
        }
    }

    /// Sector 2 of three sectors carries a data address mark and a D88 status.
    /// The DMA count covers three sectors. The host sends 0x22, the content of
    /// sector 2, for a WRITE DATA and 0x22 or 0x33, the content of sector 3, for
    /// a SCAN EQUAL.
    #[test]
    fn command_follows_the_mark_and_the_defect_of_a_sector() {
        const DELETED: (u8, u8) = (D88_DELETED_MARK, D88_STATUS_DELETED);
        const DATA_CRC: (u8, u8) = (0, D88_STATUS_DATA_CRC_ERROR);
        const ID_CRC: (u8, u8) = (0, D88_STATUS_ID_CRC_ERROR);
        const NO_DATA_MARK: (u8, u8) = (0, D88_STATUS_NO_DATA_ADDRESS_MARK);
        const NO_ID_MARK: (u8, u8) = (0, D88_STATUS_NO_ID_ADDRESS_MARK);

        for (mark, command, first_record, host, read_values, expected) in [
            (DELETED, 0x46, 1, 0, vec![0x11, 0x22], [0, 0, 0x40, 0, 0, 2]),
            (DELETED, 0x66, 1, 0, vec![0x11, 0x33], [0, 0, 0x40, 1, 0, 1]),
            (DELETED, 0x4C, 2, 0, vec![0x22, 0x33], [0, 0, 0x40, 0, 0, 3]),
            (
                DATA_CRC,
                0x46,
                1,
                0,
                vec![0x11, 0x22],
                [0x40, 0x20, 0x20, 0, 0, 2],
            ),
            (ID_CRC, 0x46, 1, 0, vec![0x11], [0x40, 0x20, 0, 0, 0, 2]),
            (ID_CRC, 0x45, 2, 0x22, vec![], [0x40, 0x20, 0, 0, 0, 2]),
            (
                NO_DATA_MARK,
                0x46,
                1,
                0,
                vec![0x11],
                [0x40, 0x01, 0x01, 0, 0, 2],
            ),
            (NO_ID_MARK, 0x46, 1, 0, vec![0x11], [0x40, 0x01, 0, 0, 0, 2]),
            (DELETED, 0x51, 1, 0x33, vec![], [0, 0, 0x44, 0, 0, 2]),
            (DELETED, 0x51, 1, 0x22, vec![], [0, 0, 0x48, 0, 0, 2]),
            (DELETED, 0x71, 1, 0x33, vec![], [0, 0, 0x48, 0, 0, 3]),
            (DELETED, 0x71, 1, 0x22, vec![], [0, 0, 0x44, 1, 0, 1]),
            (DATA_CRC, 0x51, 1, 0x22, vec![], [0x40, 0x20, 0x20, 0, 0, 2]),
        ] {
            let reads = matches!(command & 0x1F, 0x06 | 0x0C);
            let track = [0x11, 0x22, 0x33].map(|value| vec![value; SECTOR_BYTES]);
            let mut image = disk_with_track(track.to_vec());
            let marked = image.sector_at_index_mut(0, 1).expect("sector 2");
            (marked.deleted, marked.status) = mark;
            let mut bus = bus(X68kModel::X68000);
            bus.insert_floppy(0, image, None).unwrap();
            bus.set_fdc_forced_ready(true);
            let length = SECTOR_BYTES * 3;
            for offset in 0..length as u32 {
                write_register(&mut bus, DMA_BUFFER + offset, host);
            }
            program_fdc_dmac(&mut bus, reads, length as u16);
            write_fdc_command(
                &mut bus,
                &[command, 0, 0, 0, first_record, SECTOR_SIZE_CODE, 3, 0x1B, 1],
            );
            for _ in 0..length * 2 {
                if bus.fdc.execution_active() {
                    bus.on_fdc_drq();
                }
            }

            let result: [u8; 6] = std::array::from_fn(|_| read_register(&mut bus, 0xE94003));
            assert_eq!(result, expected, "{mark:X?} {command:#04X} {host:#04X}");
            for (index, &value) in read_values.iter().enumerate() {
                let address = DMA_BUFFER + (index * SECTOR_BYTES) as u32;
                assert_eq!(bus.ram_byte(address), Some(value));
            }
            if reads {
                let end = DMA_BUFFER + (read_values.len() * SECTOR_BYTES) as u32;
                assert_eq!(bus.ram_byte(end), Some(0), "{mark:X?} {command:#04X}");
            }
        }
    }

    /// Sector 2 of three sectors carries a data address mark and a D88 status.
    /// The terminal count follows the load of sector 2, before its first byte.
    #[test]
    fn scan_terminal_count_before_the_first_byte_hides_the_status_of_the_sector() {
        const DELETED: (u8, u8) = (D88_DELETED_MARK, D88_STATUS_DELETED);
        const DATA_CRC: (u8, u8) = (0, D88_STATUS_DATA_CRC_ERROR);

        for (mark, command, expected) in [
            (DATA_CRC, 0x51, [0, 0, 0x04, 0, 0, 2]),
            (DELETED, 0x51, [0, 0, 0x04, 0, 0, 2]),
            (DELETED, 0x71, [0, 0, 0x44, 0, 0, 3]),
        ] {
            let track = [0x11, 0x22, 0x33].map(|value| vec![value; SECTOR_BYTES]);
            let mut image = disk_with_track(track.to_vec());
            let marked = image.sector_at_index_mut(0, 1).expect("sector 2");
            (marked.deleted, marked.status) = mark;
            let mut bus = bus(X68kModel::X68000);
            bus.insert_floppy(0, image, None).unwrap();
            bus.set_fdc_forced_ready(true);
            write_fdc_command(
                &mut bus,
                &[command, 0, 0, 0, 1, SECTOR_SIZE_CODE, 3, 0x1B, 1],
            );
            for _ in 0..SECTOR_BYTES {
                write_register(&mut bus, 0xE94003, 0x5A);
            }
            bus.on_fdc_drq();
            bus.on_fdc_terminal_count();
            let result: [u8; 6] = std::array::from_fn(|_| read_register(&mut bus, 0xE94003));
            assert_eq!(result, expected, "{mark:X?} {command:#04X}");
        }
    }

    #[test]
    fn format_without_a_sector_ends_with_the_next_data_request() {
        let mut bus = bus(X68kModel::X68000);
        bus.insert_floppy(0, two_sector_disk(), None).unwrap();
        bus.set_fdc_forced_ready(true);
        program_fdc_dmac(&mut bus, false, 4);
        write_fdc_command(&mut bus, &[0x4D, 0, SECTOR_SIZE_CODE, 0, 0x54, 0xE5]);
        bus.on_fdc_drq();
        assert!(!bus.fdc.execution_active());
    }

    /// SCAN EQUAL compares at most 1024 bytes of each sector, and an empty
    /// sector takes no byte of the host. The host sends the first value for 1024
    /// bytes and the second value after it.
    #[test]
    fn scan_compares_the_sector_size_and_passes_an_empty_sector() {
        for (track, host, length, expected) in [
            // The sector holds more data than its size code names.
            (
                vec![vec![0x11; 2048]],
                [0x11, 0x11],
                1024,
                [0, 0, 0x08, 0, 0, 1],
            ),
            (
                vec![vec![0x11; 512]],
                [0x11, 0x11],
                1024,
                [0, 0, 0x08, 0, 0, 1],
            ),
            (
                vec![vec![], vec![0x11; 1024]],
                [0x11, 0x11],
                1024,
                [0, 0, 0x08, 0, 0, 2],
            ),
            (
                vec![vec![0x22; 1024], vec![], vec![0x11; 1024]],
                [0x33, 0x11],
                2048,
                [0, 0, 0x08, 0, 0, 3],
            ),
            (
                vec![vec![0x22; 1024], vec![]],
                [0x33, 0x33],
                2048,
                [0, 0, 0x04, 1, 0, 1],
            ),
        ] {
            let sector_count = track.len() as u8;
            let mut bus = bus(X68kModel::X68000);
            bus.insert_floppy(0, disk_with_track(track), None).unwrap();
            bus.set_fdc_forced_ready(true);
            for offset in 0..2048 {
                write_register(
                    &mut bus,
                    DMA_BUFFER + offset,
                    host[offset as usize / SECTOR_BYTES],
                );
            }
            assert_eq!(bus.ram_byte(DMA_BUFFER), Some(host[0]));
            program_fdc_dmac(&mut bus, false, length);
            write_fdc_command(
                &mut bus,
                &[0x51, 0, 0, 0, 1, SECTOR_SIZE_CODE, sector_count, 0x1B, 1],
            );
            for _ in 0..2 * length {
                if bus.fdc.execution_active() {
                    bus.on_fdc_drq();
                }
            }
            let result: [u8; 6] = std::array::from_fn(|_| read_register(&mut bus, 0xE94003));
            assert_eq!(result, expected);
        }
    }

    /// SCAN EQUAL compares both sectors of a disk without sector 3. The terminal
    /// count ends it without a hit. The next data request finds no sector.
    #[test]
    fn scan_searches_the_next_sector_with_the_next_data_request() {
        for (terminal_count, expected_status) in [
            (true, [0, 0, ST2_SCAN_NOT_SATISFIED]),
            (false, [ST0_ABNORMAL_TERMINATION, ST1_NO_DATA, 0]),
        ] {
            let mut bus = bus(X68kModel::X68000);
            bus.insert_floppy(0, two_sector_disk(), None).unwrap();
            bus.set_fdc_forced_ready(true);
            write_fdc_command(
                &mut bus,
                &[0x51, 0, 0, 0, 1, SECTOR_SIZE_CODE, 3, 0x1B, 0x01],
            );
            for record in 1..=2 {
                assert_eq!(bus.fdc.state.r, record);
                for _ in 0..SECTOR_BYTES {
                    write_register(&mut bus, 0xE94003, 0x5A);
                }
                if record == 1 {
                    bus.on_fdc_drq();
                }
            }
            if terminal_count {
                bus.on_fdc_terminal_count();
            } else {
                bus.on_fdc_drq();
            }
            let result_bytes: [u8; 7] = std::array::from_fn(|_| read_register(&mut bus, 0xE94003));
            assert_eq!(result_bytes[..3], expected_status);
            assert_eq!(result_bytes[3..], [0, 0, 3, SECTOR_SIZE_CODE]);
        }
    }

    #[test]
    fn sector_read_and_write_record_floppy_activity_until_taken() {
        let floppy = common::DriveActivity {
            floppy: true,
            ..common::DriveActivity::default()
        };
        let mut bus = bus(X68kModel::X68000);
        bus.insert_floppy(0, two_sector_disk(), None).unwrap();
        bus.set_fdc_forced_ready(true);
        assert!(bus.take_drive_activity().is_idle());

        write_fdc_command(
            &mut bus,
            &[
                0x46,
                0x00,
                0x00,
                0x00,
                0x01,
                SECTOR_SIZE_CODE,
                0x01,
                0x1B,
                0xFF,
            ],
        );
        assert_eq!(bus.take_drive_activity(), floppy);
        assert!(bus.take_drive_activity().is_idle());
        bus.on_fdc_terminal_count();
        drain_fdc_result(&mut bus);

        write_fdc_command(
            &mut bus,
            &[
                0x45,
                0x00,
                0x00,
                0x00,
                0x02,
                SECTOR_SIZE_CODE,
                0x02,
                0x1B,
                0xFF,
            ],
        );
        assert!(bus.take_drive_activity().is_idle());
        for _ in 0..SECTOR_BYTES {
            write_register(&mut bus, 0xE94003, 0x5A);
        }
        assert_eq!(bus.take_drive_activity(), floppy);
        drain_fdc_result(&mut bus);
        assert_eq!(
            bus.floppy_drives[0].as_ref().and_then(|mounted| mounted
                .image()
                .find_sector_near_track_index(0, 0, 0, 2, SECTOR_SIZE_CODE)
                .map(|sector| sector.data[0])),
            Some(0x5A)
        );
    }

    #[test]
    fn read_id_head_movement_media_handling_and_state_record_no_floppy_activity() {
        let mut bus = bus(X68kModel::X68000);
        bus.insert_floppy(0, two_sector_disk(), None).unwrap();
        bus.set_fdc_forced_ready(true);
        write_fdc_command(&mut bus, &[0x4A, 0x00]);
        drain_fdc_result(&mut bus);
        write_fdc_command(&mut bus, &[0x07, 0x00]);
        write_fdc_command(&mut bus, &[0x0F, 0x00, 0x05]);
        let state = bus
            .capture_runtime_state()
            .expect("capture of the bus state");
        bus.restore_runtime_state(state)
            .expect("restore of the bus state");
        bus.flush_floppies().expect("flush succeeds");
        bus.eject_floppy(0);

        assert!(bus.take_drive_activity().is_idle());
    }

    /// The FDC reads the ID of a disk only at the data rate of its density.
    #[test]
    fn read_id_needs_the_data_rate_of_the_disk() {
        for (media_type, matching_select) in
            [(D88MediaType::Disk2HD, 0x80), (D88MediaType::Disk2DD, 0x90)]
        {
            let mut image = ramp_disk();
            image.media_type = media_type;
            let mut bus = bus(X68kModel::X68000);
            bus.insert_floppy(0, image, None).unwrap();
            for select in [0x80, 0x90] {
                write_register(&mut bus, 0xE94007, select);
                write_fdc_command(&mut bus, &[0x4A, 0]);
                let result: [u8; 7] = std::array::from_fn(|_| read_register(&mut bus, 0xE94003));
                let expected = if select == matching_select {
                    [0, 0]
                } else {
                    [ST0_ABNORMAL_TERMINATION, ST1_MISSING_ADDRESS_MARK]
                };
                assert_eq!(result[..2], expected, "{select:02X}");
            }
        }
    }

    /// Sector 1 is on the track in FM and in MFM. Each command reads and writes
    /// the copy of its recording mode, and READ ID returns only the IDs of it.
    #[test]
    fn mixed_track_answers_in_the_recording_mode_of_the_command() {
        let track = [0xF1, 0x11, 0x22].map(|value| vec![value; SECTOR_BYTES]);
        let mut image = disk_with_track(track.to_vec());
        for (slot, record) in [1, 1, 2].into_iter().enumerate() {
            image.sector_at_index_mut(0, slot).unwrap().record = record;
        }
        image.sector_at_index_mut(0, 0).unwrap().mfm_flag = D88_SINGLE_DENSITY_FLAG;
        let mut bus = bus(X68kModel::X68000);
        bus.insert_floppy(0, image, None).unwrap();
        bus.set_fdc_forced_ready(true);

        for (mode, slot, value, records) in [(0x00, 0, 0xF1, [1, 1, 1]), (0x40, 1, 0x11, [1, 2, 1])]
        {
            bus.fdc.state.crcn = 0;
            for record in records {
                write_fdc_command(&mut bus, &[mode | 0x0A, 0]);
                let result: [u8; 7] = std::array::from_fn(|_| read_register(&mut bus, 0xE94003));
                assert_eq!(result, [0, 0, 0, 0, 0, record, SECTOR_SIZE_CODE]);
            }
            for command in [0x06, 0x05] {
                write_fdc_command(
                    &mut bus,
                    &[mode | command, 0, 0, 0, 1, SECTOR_SIZE_CODE, 1, 0x1B, 0xFF],
                );
                for _ in 0..SECTOR_BYTES {
                    if command == 0x06 {
                        assert_eq!(read_register(&mut bus, 0xE94003), value);
                    } else {
                        write_register(&mut bus, 0xE94003, value + 1);
                    }
                }
                bus.on_fdc_terminal_count();
                let result: [u8; 7] = std::array::from_fn(|_| read_register(&mut bus, 0xE94003));
                assert_eq!(result[..3], [0, 0, 0]);
            }
            let image = bus.mounted_floppy_image(0).unwrap();
            let written = image.sector_at_index(0, slot).unwrap();
            assert_eq!(written.data, [value + 1; SECTOR_BYTES]);
        }
        let image = bus.mounted_floppy_image(0).unwrap();
        assert_eq!(image.sector_at_index(0, 0).unwrap().data[0], 0xF2);
    }
}
