//! Execution unit transfers: the width and the bus cycles of a transfer, the read data with
//! its sync points, the locked sequences and the limit fault.

use super::{
    Intel286,
    address_unit::{Access, CheckedAddress},
    bus_unit::{ADDRESS_MASK, BusCycle, CyclePart, Requester},
    microsequencer::CheckEvent,
    register_file::Register,
};
use crate::{BusStatus, TState, UnimplementedPath};

/// Reads that the execution unit keeps outstanding at most.
const READ_QUEUE_CAPACITY: usize = 4;

/// Data that a write transfer sends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum TransferData {
    /// No data: the transfer is a read.
    None,
    /// The data of the last synchronized read (OPR_R) at the end of the Ts clock of the write.
    OperandRead,
    /// The write data of the bus unit (OPR_W).
    OperandWrite,
}

save_state::runtime_state! {
    /// Read data of the execution unit reads in request order.
    #[derive(Debug, Clone, Default, PartialEq, Eq)]
    pub(super) struct ReadQueue {
        /// Data of the completed reads that no sync point consumed yet.
        committed: [u16; READ_QUEUE_CAPACITY],
        /// Number of entries in `committed`.
        committed_count: usize,
        /// Number of requested reads without their data.
        pending: usize,
        /// Low byte of a word read at an odd address after its first cycle.
        low_byte: u16,
        /// Number of outstanding reads whose data a flush dropped.
        discarded: usize,
    }
}

impl ReadQueue {
    /// Returns true when the number of completed reads, of the reads without data and of the
    /// discarded reads each fit the queue capacity. At most three reads are on their way: in
    /// the request latch, in the latch of the next bus cycle and on the bus.
    pub(super) fn is_valid(&self) -> bool {
        self.committed_count <= READ_QUEUE_CAPACITY
            && self.pending <= READ_QUEUE_CAPACITY
            && self.discarded <= READ_QUEUE_CAPACITY
    }

    /// Appends the data of a completed read. Returns false when the queue is full.
    fn commit(&mut self, value: u16) -> bool {
        if self.discarded > 0 {
            self.discarded -= 1;
            return true;
        }
        self.pending = self.pending.saturating_sub(1);
        self.append(value)
    }

    /// Appends data that no bus cycle delivers. Returns false when the queue is full.
    fn append(&mut self, value: u16) -> bool {
        if self.committed_count == READ_QUEUE_CAPACITY {
            return false;
        }
        self.committed[self.committed_count] = value;
        self.committed_count += 1;
        true
    }

    /// Drops the data of the completed reads and of the reads that have not completed yet.
    fn flush(&mut self) {
        self.discarded += self.pending;
        self.pending = 0;
        self.committed_count = 0;
    }

    /// Removes the oldest completed read.
    fn consume(&mut self) {
        if self.committed_count == 0 {
            return;
        }
        self.committed.copy_within(1..self.committed_count, 0);
        self.committed_count -= 1;
    }
}

save_state::runtime_state! {
    /// State of the LOCK output over the transfers of an instruction.
    #[derive(Debug, Clone, Default, PartialEq, Eq)]
    pub(super) struct LockState {
        /// True while a locked sequence is open.
        pub open: bool,
        /// True after LOCK_END. The next transfer is the last of the sequence. The lock of the LOCK
        /// prefix ignores it and lasts until the last transfer of the instruction.
        pub end_pending: bool,
        /// True when the current microword marks its transfer as the last of the instruction.
        pub last_marked: bool,
    }
}

impl Intel286 {
    /// Requests an execution unit transfer at the address of the address unit.
    ///
    /// The transfer is a word for a word instruction, else a byte. A byte register as the
    /// address source makes it a byte, and WORD_MODE and a descriptor table make it a word. A
    /// word at an odd address runs two cycles: the low byte at the address on D15-D8 with BHE
    /// active, then the high byte at the next address on D7-D0 with BHE inactive. A transfer
    /// that violates the limit or the access rights runs an aborted cycle and raises the fault.
    pub(super) fn request_transfer(&mut self, status: BusStatus, data: TransferData) {
        let word = (self.current.word && !self.address_unit.byte_transfer)
            || self.word_mode
            || self.descriptor_table_transfer();
        let access = if status.is_write() {
            Access::Write
        } else {
            Access::Read
        };
        let checked = self.checked_transfer_address(if word { 2 } else { 1 }, access);
        let value = match data {
            TransferData::None | TransferData::OperandRead => 0,
            TransferData::OperandWrite => self.registers.operand_write,
        };
        let odd = checked.address & 1 != 0;
        let mut cycle = BusCycle::new(
            checked.address,
            status,
            word || odd,
            Requester::ExecutionUnit,
        );
        cycle.forwards_read = data == TransferData::OperandRead;
        cycle.forwards_incomplete_read = cycle.forwards_read && self.reads.pending > 0;
        if status.is_read() {
            self.reads.pending += 1;
        }
        if checked.violation.is_some() {
            cycle.aborted = true;
            self.execution_request = Some(cycle);
            self.transfer_requested_in_word = true;
            return;
        }

        let end = core::mem::take(&mut self.lock.end_pending) && !self.current.lock;
        let last = self.lock.last_marked || end;
        if !self.lock.open && self.current.lock && !last {
            self.lock.open = true;
        }
        let locked = self.lock.open;
        if last {
            self.lock.open = false;
        }
        let final_cycle_locked = locked && !last;
        self.transfer_requested_in_word = true;

        if word && odd {
            self.execution_request = Some(BusCycle {
                write_data: byte_on_both_lanes(value),
                part: CyclePart::FirstHalf,
                locked,
                sequence_member: locked,
                ..cycle
            });
            self.second_half = Some(BusCycle {
                address: (checked.address + 1) & ADDRESS_MASK,
                bhe_active: false,
                write_data: byte_on_both_lanes(value >> 8),
                part: CyclePart::SecondHalf,
                locked: final_cycle_locked,
                sequence_member: locked,
                ..cycle
            });
        } else {
            self.execution_request = Some(BusCycle {
                write_data: if word {
                    value
                } else {
                    byte_on_both_lanes(value)
                },
                locked: final_cycle_locked,
                sequence_member: locked,
                ..cycle
            });
        }
    }

    /// Requests an interrupt acknowledge cycle at the address of the address unit (INTA). The
    /// cycle is locked while the lock is open, [HAR] p.37 Figure 29, and BHE is inactive
    /// (assumed). Its read data is the vector on D7-D0. In protected mode the lock lasts through
    /// the IDT reads until LAST of word 548 (assumed).
    pub(super) fn request_interrupt_acknowledge(&mut self) {
        let address = self.checked_address(1, Access::Read).address;
        self.reads.pending += 1;
        self.transfer_requested_in_word = true;
        self.execution_request = Some(BusCycle {
            locked: self.lock.open,
            sequence_member: self.lock.open,
            ..BusCycle::new(
                address,
                BusStatus::InterruptAcknowledge,
                false,
                Requester::ExecutionUnit,
            )
        });
    }

    /// Takes the data of an execution unit read cycle in its Tc, [P484] col. 29, l. 8-10. A read
    /// beyond the capacity of the read queue stops the core.
    pub(super) fn complete_read(&mut self, cycle: BusCycle, value: u16) {
        let odd = cycle.address & 1 != 0;
        let data = match cycle.part {
            CyclePart::FirstHalf => {
                self.reads.low_byte = value >> 8;
                return;
            }
            CyclePart::SecondHalf => (value << 8) | self.reads.low_byte,
            CyclePart::Whole if odd => value >> 8,
            CyclePart::Whole if cycle.bhe_active => value,
            CyclePart::Whole => value & 0x00FF,
        };
        if !self.reads.commit(data) {
            self.unimplemented(UnimplementedPath::ReadQueueOverflow);
        }
    }

    /// Passes OPR_R to a write of read data (M_WR_FWD) at the end of its Ts clock, after the
    /// microword of that clock. The execution unit passes the data at the beginning of the write
    /// cycle, [P849] col. 5, l. 29-30. The clock of the pass is fitted to the ENTER traces.
    pub(super) fn pass_forwarded_write_data(&mut self) {
        let Some(cycle) = self.bus.cycle.as_ref().filter(|cycle| cycle.forwards_read) else {
            return;
        };
        let cycle = *cycle;
        let value = self.registers.operand_read;
        let write_data = match cycle.part {
            CyclePart::FirstHalf => byte_on_both_lanes(value),
            CyclePart::SecondHalf => byte_on_both_lanes(value >> 8),
            CyclePart::Whole if cycle.bhe_active && cycle.address & 1 == 0 => value,
            CyclePart::Whole => byte_on_both_lanes(value),
        };
        self.bus.cycle = Some(BusCycle {
            write_data,
            ..cycle
        });
    }

    /// Records a stall of the current microword when `condition` holds and returns it.
    pub(super) fn stall_if(&mut self, condition: bool) -> bool {
        self.stalled |= condition;
        condition
    }

    /// Stalls the microword while an earlier execution unit request waits in the request
    /// latch.
    pub(super) fn stall_while_request_pending(&mut self) -> bool {
        self.stall_if(self.execution_request.is_some())
    }

    /// Stalls the microword (BUS_SYNC) until the oldest unconsumed read runs the Tc of its
    /// last cycle or has completed. Without an outstanding read it stalls while any bus cycle
    /// runs its Tc. The rule is fitted to WAIT (9B).
    pub(super) fn stall_until_read_in_last_transfer(&mut self) -> bool {
        if self.reads.committed_count > 0 {
            return false;
        }
        if self.reads.pending == 0 {
            let cycle_ending = self.bus.t_state == TState::Tc && self.bus.cycle.is_some();
            return self.stall_if(cycle_ending);
        }
        let in_last_transfer = self.bus.t_state == TState::Tc
            && self.bus.cycle.is_some_and(|cycle| {
                cycle.requester == Requester::ExecutionUnit
                    && cycle.status.is_read()
                    && cycle.part != CyclePart::FirstHalf
            });
        self.stall_if(!in_last_transfer)
    }

    /// Stalls the microword ({0A}) until the last requested execution unit transfer runs the
    /// Tc of its last cycle or has completed. The rule is fitted to the end of the ESC routine
    /// (D8).
    pub(super) fn stall_until_transfer_in_last_cycle(&mut self) -> bool {
        let latched = self.execution_request.is_some()
            || self.second_half.is_some()
            || self
                .bus
                .request
                .is_some_and(|cycle| cycle.requester == Requester::ExecutionUnit);
        let in_bus = self.bus.cycle.is_some_and(|cycle| {
            cycle.requester == Requester::ExecutionUnit
                && !cycle.aborted
                && (self.bus.t_state == TState::Ts || cycle.part == CyclePart::FirstHalf)
        });
        self.stall_if(latched || in_bus)
    }

    /// Stalls the microword until the oldest unconsumed read has completed. Then OPR_R takes
    /// its data.
    ///
    /// OPR_R keeps the data until the next sync point. A microword that reads OPR_R without a
    /// sync point sees the data of the last one. This rule is assumed.
    pub(super) fn stall_until_read_data(&mut self) -> bool {
        if self.reads.committed_count > 0 {
            self.registers.operand_read = self.reads.committed[0];
            return false;
        }
        self.stall_if(self.reads.pending > 0)
    }

    /// Consumes the oldest completed read.
    pub(super) fn consume_read(&mut self) {
        self.reads.consume();
    }

    /// Opens a locked sequence (LOCK_BEGIN).
    pub(super) fn begin_lock(&mut self) {
        self.lock.open = true;
    }

    /// Closes an open locked sequence without a transfer (LOCK_RELEASE).
    pub(super) fn release_lock(&mut self) {
        self.lock.open = false;
        self.lock.end_pending = false;
    }

    /// Marks the next transfer as the last of the locked sequence (LOCK_END).
    pub(super) fn end_lock(&mut self) {
        self.lock.end_pending = true;
    }

    /// Requests a word read of a descriptor (M_RD_PROBE). A read that violates the limit or the
    /// access rights runs no bus cycle and raises the probe violation event in the next clock
    /// (assumed).
    pub(super) fn request_probe_read(&mut self) {
        if self.checked_address(2, Access::Read).violation.is_none() {
            self.request_transfer(BusStatus::MemoryRead, TransferData::None);
            return;
        }
        self.check_event = Some(CheckEvent::ProbeViolation);
    }

    /// Returns the checked address of a transfer and latches the class of a violation.
    fn checked_transfer_address(&mut self, size: u32, access: Access) -> CheckedAddress {
        let checked = self.checked_address(size, access);
        if let Some(class) = checked.violation {
            self.address_unit.fault_class = class;
        }
        checked
    }

    /// Checks a word transfer at the latched address without a bus cycle (LIMIT_CHECK for a
    /// read, LIMIT_CHECK_WR for a write). A violation raises the limit fault: the next clock discards its word and starts the fault
    /// dispatch. The timing is fitted to the ESC operands at offset FFFF in D8.
    pub(super) fn check_word_limit(&mut self, access: Access) {
        if self.checked_transfer_address(2, access).violation.is_some() {
            self.check_event = Some(CheckEvent::LimitFault);
        }
    }

    /// Marks the transfer of the current microword as the last of the instruction.
    pub(super) fn mark_last_transfer(&mut self) {
        self.lock.last_marked = true;
    }

    /// Makes the transfers and the ALU functions of the instruction words (WORD_MODE).
    pub(super) fn select_word_mode(&mut self) {
        self.word_mode = true;
    }

    /// Returns true while an execution unit transfer waits for the bus or runs on it.
    ///
    /// This condition of the fault dispatch is assumed. An aborted cycle does not count.
    pub(super) fn execution_transfer_in_bus_unit(&self) -> bool {
        let running = |cycle: Option<BusCycle>| {
            cycle.is_some_and(|cycle| cycle.requester == Requester::ExecutionUnit && !cycle.aborted)
        };
        self.execution_request.is_some() || running(self.bus.cycle) || running(self.bus.request)
    }

    /// Returns true when a count recovery or a stack recovery waits (JNREC).
    pub(super) fn recovery_pending(&self) -> bool {
        self.count_recovery_pending || self.stack_recovery_pending
    }

    /// Arms the stack recovery in protected mode (STACK_REC_EN). The first arming of an
    /// instruction copies SP into X3 before the word writes SP. The fault entry writes X3 back
    /// to SP.
    pub(super) fn enable_stack_recovery(&mut self) {
        if !self.protected_mode() || self.stack_recovery_pending {
            return;
        }
        let stack_pointer = self.registers.read(Register::Sp);
        self.registers.write(Register::X3, stack_pointer);
        self.stack_recovery_pending = true;
    }

    /// Ends the fault states that AJ 36 and AJ 30 start (END_RECOVERY): the stack recovery and
    /// the condition latch 0 of a TSS access (assumed).
    pub(super) fn end_recovery(&mut self) {
        self.stack_recovery_pending = false;
        self.clear_condition_latch(0);
    }

    /// Starts the count recovery (COUNT_REC_EN), condition latch 4 (assumed). It holds until
    /// the next instruction starts or {2E} ends it.
    pub(super) fn enable_count_recovery(&mut self) {
        self.count_recovery_pending = true;
    }

    /// Returns true while the count recovery holds.
    pub(super) fn count_recovery_pending(&self) -> bool {
        self.count_recovery_pending
    }

    /// Ends the count recovery ({2E}).
    pub(super) fn end_count_recovery(&mut self) {
        self.count_recovery_pending = false;
    }

    /// Discards an execution unit transfer whose first cycle waits in the request latch and
    /// that the word of this clock requested. A discarded read leaves the count of the reads
    /// without data. The discard is assumed. After a failed ESC test no ESC operation follows,
    /// [P849] col. 17, l. 25-29 and col. 18, l. 53-55.
    pub(super) fn discard_waiting_transfer(&mut self) {
        if !self.transfer_requested_in_word {
            return;
        }
        let Some(cycle) = self.execution_request else {
            return;
        };
        if cycle.part == CyclePart::SecondHalf {
            return;
        }
        if cycle.status.is_read() {
            self.reads.pending = self.reads.pending.saturating_sub(1);
        }
        self.execution_request = None;
        self.second_half = None;
    }

    /// Flushes the outstanding read work of the bus unit (FLUSH34 and FLUSH39): the data of
    /// the completed reads and of the reads still on their way is dropped. The meaning is
    /// assumed.
    pub(super) fn flush_bus_unit_work(&mut self) {
        self.reads.flush();
    }

    /// Drops the outstanding transfers at the entry of the fault dispatch.
    pub(super) fn cancel_transfers(&mut self) {
        self.reads = ReadQueue::default();
        self.lock.end_pending = false;
        self.word_mode = false;
        self.execution_request = None;
        self.second_half = None;
    }
}

/// Returns the low byte of a value on both byte lanes.
fn byte_on_both_lanes(value: u16) -> u16 {
    (value & 0x00FF) * 0x0101
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::intel286::{address_unit::AddressBase, descriptor_cache::DescriptorBank};

    fn core_with_word_instruction() -> Intel286 {
        let mut cpu = Intel286::new();
        cpu.current.word = true;
        cpu
    }

    #[test]
    fn flush_drops_completed_and_outstanding_reads() {
        let mut cpu = core_with_word_instruction();
        cpu.load_address(AddressBase::Absolute, 0x0100);
        cpu.request_transfer(BusStatus::MemoryRead, TransferData::None);
        let first = cpu.execution_request.take().unwrap();
        cpu.load_address(AddressBase::Absolute, 0x0200);
        cpu.request_transfer(BusStatus::MemoryRead, TransferData::None);
        let second = cpu.execution_request.take().unwrap();
        cpu.complete_read(first, 0x1111);
        cpu.flush_bus_unit_work();
        cpu.complete_read(second, 0x2222);
        assert_eq!(cpu.reads.committed_count, 0);
        assert_eq!(cpu.reads.pending, 0);
        cpu.load_address(AddressBase::Absolute, 0x0300);
        cpu.request_transfer(BusStatus::MemoryRead, TransferData::None);
        let third = cpu.execution_request.take().unwrap();
        cpu.complete_read(third, 0x3333);
        assert!(!cpu.stall_until_read_data());
        assert_eq!(cpu.registers.operand_read, 0x3333);
    }

    #[test]
    fn violating_probe_read_raises_the_event_without_a_cycle() {
        let mut cpu = core_with_word_instruction();
        cpu.registers.caches[DescriptorBank::Ss.index()].limit = 0x0011;
        cpu.load_address(AddressBase::Stack, 0x0010);
        cpu.request_probe_read();
        assert_eq!(cpu.check_event, None);
        assert!(cpu.execution_request.is_some());
        cpu.execution_request = None;
        cpu.load_address(AddressBase::Stack, 0x0011);
        cpu.request_probe_read();
        assert_eq!(cpu.check_event, Some(CheckEvent::ProbeViolation));
        assert!(cpu.execution_request.is_none());
    }

    #[test]
    fn word_at_an_odd_address_runs_two_cycles() {
        let mut cpu = core_with_word_instruction();
        cpu.registers.operand_write = 0x1234;
        cpu.load_address(AddressBase::Absolute, 0x0101);
        cpu.request_transfer(BusStatus::MemoryWrite, TransferData::OperandWrite);
        let first = cpu.execution_request.unwrap();
        let second = cpu.second_half.unwrap();
        assert_eq!((first.address, first.bhe_active), (0x0101, true));
        assert_eq!(first.write_data >> 8, 0x34);
        assert_eq!((second.address, second.bhe_active), (0x0102, false));
        assert_eq!(second.write_data & 0xFF, 0x12);
    }

    #[test]
    fn forwarded_write_takes_the_read_data_of_its_ts_clock() {
        let mut cpu = core_with_word_instruction();
        cpu.registers.operand_read = 0x1111;
        cpu.load_address(AddressBase::Absolute, 0x0100);
        cpu.request_transfer(BusStatus::MemoryWrite, TransferData::OperandRead);
        cpu.bus.cycle = cpu.execution_request.take();
        cpu.registers.operand_read = 0xABCD;
        cpu.pass_forwarded_write_data();
        assert_eq!(cpu.bus.cycle.unwrap().write_data, 0xABCD);
    }

    #[test]
    fn split_read_assembles_the_word() {
        let mut cpu = core_with_word_instruction();
        cpu.load_address(AddressBase::Absolute, 0x0101);
        cpu.request_transfer(BusStatus::MemoryRead, TransferData::None);
        let first = cpu.execution_request.unwrap();
        let second = cpu.second_half.unwrap();
        cpu.complete_read(first, 0x34FF);
        assert!(cpu.stall_until_read_data());
        cpu.complete_read(second, 0xFF12);
        assert!(!cpu.stall_until_read_data());
        assert_eq!(cpu.registers.operand_read, 0x1234);
    }

    #[test]
    fn read_beyond_the_queue_capacity_stops_the_core() {
        let mut cpu = core_with_word_instruction();
        cpu.load_address(AddressBase::Absolute, 0x0100);
        for _ in 0..=READ_QUEUE_CAPACITY {
            cpu.request_transfer(BusStatus::MemoryRead, TransferData::None);
            let cycle = cpu.execution_request.take().unwrap();
            cpu.complete_read(cycle, 0x1234);
        }
        assert!(cpu.stop_reason().is_some());
    }

    #[test]
    fn locked_sequence_releases_before_the_last_cycle() {
        let mut cpu = core_with_word_instruction();
        cpu.load_address(AddressBase::Absolute, 0x0100);
        cpu.begin_lock();
        cpu.request_transfer(BusStatus::MemoryRead, TransferData::None);
        assert!(cpu.execution_request.take().unwrap().locked);
        cpu.end_lock();
        cpu.request_transfer(BusStatus::MemoryWrite, TransferData::OperandWrite);
        assert!(!cpu.execution_request.take().unwrap().locked);
        assert!(!cpu.lock.open);
    }

    #[test]
    fn prefix_lock_lasts_past_lock_end_until_the_last_transfer() {
        let mut cpu = core_with_word_instruction();
        cpu.current.lock = true;
        cpu.load_address(AddressBase::Absolute, 0x0100);
        cpu.end_lock();
        cpu.request_transfer(BusStatus::MemoryWrite, TransferData::OperandWrite);
        assert!(cpu.execution_request.take().unwrap().locked);
        cpu.request_transfer(BusStatus::MemoryWrite, TransferData::OperandWrite);
        assert!(cpu.execution_request.take().unwrap().locked);
        cpu.mark_last_transfer();
        cpu.request_transfer(BusStatus::MemoryRead, TransferData::None);
        assert!(!cpu.execution_request.take().unwrap().locked);
        assert!(!cpu.lock.open);
    }

    #[test]
    fn word_limit_check_raises_the_fault_without_a_cycle() {
        let mut cpu = core_with_word_instruction();
        cpu.registers.caches[DescriptorBank::Ss.index()].limit = 0xFFFF;
        cpu.load_address(AddressBase::Stack, 0xFFFE);
        cpu.check_word_limit(Access::Read);
        assert_eq!(cpu.check_event, None);
        cpu.load_address(AddressBase::Stack, 0xFFFF);
        cpu.check_word_limit(Access::Read);
        assert_eq!(cpu.check_event, Some(CheckEvent::LimitFault));
        assert!(cpu.execution_request.is_none());
    }

    #[test]
    fn transfer_sync_waits_for_the_tc_of_the_last_cycle() {
        let mut cpu = core_with_word_instruction();
        cpu.load_address(AddressBase::Absolute, 0x0100);
        cpu.request_transfer(BusStatus::IoWrite, TransferData::OperandWrite);
        assert!(cpu.stall_until_transfer_in_last_cycle());
        cpu.bus.latch(cpu.execution_request.take().unwrap());
        cpu.bus.begin_clock(true);
        assert!(cpu.stall_until_transfer_in_last_cycle());
        cpu.bus.begin_clock(true);
        assert!(!cpu.stall_until_transfer_in_last_cycle());
    }

    #[test]
    fn bus_sync_without_a_read_waits_while_a_cycle_runs_its_tc() {
        let mut cpu = Intel286::new();
        cpu.bus.latch(BusCycle::new(
            0x1000,
            BusStatus::CodeRead,
            true,
            Requester::Prefetcher,
        ));
        cpu.bus.begin_clock(true);
        assert!(!cpu.stall_until_read_in_last_transfer());
        cpu.bus.begin_clock(true);
        assert!(cpu.stall_until_read_in_last_transfer());
        cpu.bus.begin_clock(true);
        assert!(!cpu.stall_until_read_in_last_transfer());
    }

    #[test]
    fn single_transfer_with_lock_prefix_stays_unlocked() {
        let mut cpu = core_with_word_instruction();
        cpu.current.lock = true;
        cpu.load_address(AddressBase::Absolute, 0x0100);
        cpu.mark_last_transfer();
        cpu.request_transfer(BusStatus::MemoryRead, TransferData::None);
        assert!(!cpu.execution_request.unwrap().locked);
    }

    #[test]
    fn read_counts_beyond_the_capacity_make_the_queue_invalid() {
        let counts: [fn(&mut ReadQueue); 3] = [
            |queue| queue.committed_count = READ_QUEUE_CAPACITY + 1,
            |queue| queue.pending = READ_QUEUE_CAPACITY + 1,
            |queue| queue.discarded = READ_QUEUE_CAPACITY + 1,
        ];
        assert!(ReadQueue::default().is_valid());
        for (index, corrupt) in counts.into_iter().enumerate() {
            let mut queue = ReadQueue::default();
            corrupt(&mut queue);
            assert!(!queue.is_valid(), "case {index}");
        }
    }
}
