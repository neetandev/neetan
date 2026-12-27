//! Integration test of the PPI mailbox of the disk unit through the I/O ports of
//! both CPUs.

mod harness;

use harness::build_machine_with;

#[test]
fn mailbox_carries_data_both_directions() {
    let mut machine = build_machine_with(|_| {});

    // Host writes port A; the sub reads it on port B.
    machine.bus.io_write(0xFC, 0x3C);
    assert_eq!(machine.bus.sub_io_read(0xFD).0, 0x3C);

    // Sub writes port A; the host reads it on port B.
    machine.bus.sub_io_write(0xFC, 0xC3);
    assert_eq!(machine.bus.io_read(0xFD).0, 0xC3);
}
