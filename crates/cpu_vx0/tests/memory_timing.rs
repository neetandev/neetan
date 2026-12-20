//! Clocks of V30 loops with one wait state for each bus cycle, as a PC-9801VM2 runs them.

#[allow(dead_code)]
#[path = "common/pin_host.rs"]
mod pin_host;

use cpu_vx0::{NecVx0Model, QueueReadState};
use pin_host::setup;

/// Repetitions of an instruction group.
const REPETITIONS: usize = 400;
/// Repetitions that the measurement covers.
const MEASURED_REPETITIONS: usize = 100;

/// Returns the clocks of `MEASURED_REPETITIONS` runs of the instruction group `group` with
/// `instructions` instructions.
fn group_clocks(group: &[u8], instructions: usize) -> usize {
    let program = group.repeat(REPETITIONS);
    let (mut cpu, mut host) = setup(NecVx0Model::V30, 0xF002, &program);
    host.wait_states = 1;
    let mut starts = Vec::new();
    for clock in 0.. {
        cpu.clock(&mut host);
        if cpu.queue_status() == QueueReadState::FirstByte {
            starts.push(clock);
        }
        if starts.len() > 2 * MEASURED_REPETITIONS * instructions {
            break;
        }
    }
    starts[2 * MEASURED_REPETITIONS * instructions] - starts[MEASURED_REPETITIONS * instructions]
}

#[test]
fn memory_operand_groups_take_the_clocks_of_the_pc9801vm2() {
    let groups: [(&str, &[u8], usize, usize); 7] = [
        ("MOV AX,[SI]", &[0x8B, 0x04], 1, 1200),
        ("ADD AX,[SI]", &[0x03, 0x04], 1, 1200),
        ("MOV [SI],AX", &[0x89, 0x04], 1, 1200),
        ("MOV AX,[SI+0]; NOP", &[0x8B, 0x44, 0x00, 0x90], 2, 1700),
        ("MOV [SI+1234h],AX", &[0x89, 0x84, 0x34, 0x12], 1, 1500),
        (
            "AAM; NOP; NOP; MOV AX,[SI]",
            &[0xD4, 0x0A, 0x90, 0x90, 0x8B, 0x04],
            4,
            3400,
        ),
        (
            "DEC SP; PUSH AX; POP AX; INC SP",
            &[0x4C, 0x50, 0x58, 0x44],
            4,
            3600,
        ),
    ];
    for (name, group, instructions, clocks) in groups {
        assert_eq!(group_clocks(group, instructions), clocks, "{name}");
    }
}
