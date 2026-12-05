# cpu_286

A clock-level Intel 80286 core that executes the microcode of the Harris 80C286. A Python
generator decodes the raw transistor bits of the microcode ROM, the constant ROM and the control
PLAs and emits one Rust match arm per microword.

The raw data under `codegen/cmos` and `codegen/nmos` comes from the x86_microcode project
(https://github.com/dbalsom/x86_microcode/) and is vendored unchanged. The CMOS die provides the
microcode ROM (the CROM of [P484]), the constant ROM, the instruction unit control PLA (PLA02),
the event ROM (ROM01) and the protection test PLA (PLA03). The entry point PLA (PLA01) comes from
the NMOS die.

From this directory, regenerate the microcode file with Python 3:

```bash
python3 -I -B codegen/generate_286.py src/intel286/microcode_generated.rs
cargo +nightly fmt --all
```

A fresh run followed by the formatter reproduces the checked-in file byte for byte.

Sources: [P484] US patent 4442484, [P849] US patent 4547849, [HAR] the Harris 80C286 datasheet,
[HRM87] the 1987 hardware reference manual and [PRM] the programmer's reference manual. A [HAR]
page is the number of its footer "Page N of 65", which equals the PDF page counted from 1.

## Open points

- Clock slip traces: `tests/clock_slip_traces.txt` lists the traces that match the clock slip
  pattern. Their cause is unknown: measurement errors or real behavior of the CPU. The test
  `clock_slip_list_matches_the_pattern` proves only the pattern match. Entries with the marker
  `ambiguous` match with more than one possible slip position.
- Address lines outside a Ts: some tests of every file hold the address of a Ts through its Tc,
  where the core drives the next address (01 #204). In most exception tests the Ti rows before the
  handler fetch show another address than the core. Both lie outside the gate, in the pipelined
  lines that `survey_all_suite_files` reports.
- Open traces: `tests/open_traces.txt` lists the 66 failing tests that no mechanism of the core
  explains and that match no slip pattern. Their cause is unknown, and the opcode tests skip them.
  `open_trace_list_holds_only_failing_tests` fails when a listed test passes or shows another
  first divergence. The header of the file describes the groups.
- Processor extension paths: no trace shows the exception 7. The mechanism that keeps the opcode
  of a failed ESC test from port 00F8 (DB E0-FF at 281, D9 /7, DD /7 and DF E0-FF at 2CC) is
  unknown. The condition latches 3 and 5 of the store forms and the BUSY# loops are untested.
  The PM ESC memory test stops the core on C15: the columns 100 and 101 differ only in C15, and
  its source in protected mode is unknown. PEREQ, PEACK and the exception 9 (2DC) are not
  modeled.
- Redirect delay: the delays of 3 and 4 words of the protection test words are `assumed`. Whether
  a stalled clock counts toward the delay is open.
- Probe violation event: the event 3E5 after a violating M_RD_PROBE, its entry clock, the drop
  of a waiting null selector redirect at the entry and the end of the prefetch halt of word 3E8
  at the RNI have no trace.
- PLA03: column 000 (no input, all of Q4 to Q16), C12 in every source and the other inputs that
  `PROTECTION_INPUTS` marks as open points have no known meaning. A firing term on such an input
  stops the core, and so does a second redirect while one waits. The CPL load of the columns 027,
  087 and 088 is `assumed`. Q4 in other columns, Q3 of column 059 and the F row have no known
  effect. The F row splits the array at column 057, and both halves hold fault and continuation
  redirects. For the gate tests 20, 21, 38 and 39 the meaning of C12 to C14 is unknown, and C15 as
  a gate DPL below CPL (and RPL for 38 and 39) is `assumed`.
- RPL latch: a selector test whose firing terms drive Q3 latches the RPL of the test value
  (`assumed`).
- New stack cache: the cache that holds the new stack of an inner transfer until CT 03 is
  `assumed`. A new stack in the CS cache explains the same data.
- Violation count: the events that count as a violation and their count at a redirect target
  are open. Three rules are fitted to one test each: the count at the target, the word width after
  a violation and the read flush at 5AB and 5B4.
- EXT bit: the fault tail adds EXT to the error code of every exception, since 53C sets latch 2
  for all of them. [PRM] p.9-5 gives EXT only for external events and the exception 7. A gate of
  exception 6 that is not present gives the error code 33 in the core and 32 in [PRM].
- Reset state: no word of 000 to 014 writes MSW or CPL, and RESET presets them from
  [HRM87] Table 3-6 p.3-66 (`assumed`). The CS base bits 23 to 16 keep the preset FF, since the
  real mode UPPER write of word 007 leaves the base byte (`assumed`). Word 007 leaves the CS access
  rights F0 (DPL 3), where [HRM87] p.3-65 gives privilege level 0. Word 00E and [HRM87] give the
  IDT limit FFFF, where [HAR] p.16 gives 03FF.
- Delivery checks: the gate offset beyond the code limit faults at the code fetch of the handler,
  after the pushes. A stack without room faults at the first push beyond the limit. [PRM] INT
  checks both before the pushes. The IDT limit check covers only the words that the delivery reads
  (entry offsets 0 to 5), where [PRM] checks the whole entry.
- Unknown words of the delivery: test 2F at 54A has no known effect beyond the violation of
  column 022. CT 1B at 5E2 and 5EC has no known effect.
- Outer return data segments: the core nulls DS or ES by the DPL against the new CPL only. [PRM]
  RETF and IRET also keep a DPL at or above the RPL. C15 of the tests 22 and 23 is `assumed`.
- Test word SIGMA: the ALU effect of a protection test word is unknown. The rule (zero flags,
  SIGMA kept) is fitted to 2CD, 5D2, 5D8, 5F1, 520 and 537.
- IOPL decision: the clock that samples CPL and IOPL for the trap of the I/O sensitive
  instructions and the timing of its marker are `assumed`.
- Protected mode clocks (m = 1) against [HAR]: far JMP 26 for 24, RETF 28 for 26, IRET 33 for 32,
  INT n 46, INT 3 45 and INTO 47 for 41, 41 and 42, LGDT 13, LIDT 14 and LTR 18 for 11, 12 and 17,
  SGDT, SIDT and LMSW 1 over, ARPL 8 and 10 for 10 and 11. Ring changes: CALL through a call gate
  41 for 42, JMP through it 40 for 39, CALL to an inner level 82 for 83 and 91 and 99 for 91 and 99
  with 1 and 3 parameters, RETF to an outer level 55 for 56, IRET 62 for 56, INT n inner 83 for
  79. The rules behind these differences in both directions are unknown. [HAR] also differs by 1
  from the real mode INT 3 and IRET traces.
- Task switch clocks (m = 1) against [HAR]: JMP 190 for 176 through a TSS and 196 for 181 through
  a task gate, CALL 187 for 178 and 193 for 183, INT n through a task gate 192 for 168, IRET to the
  linked task 186 for 170. The cause of the excess is unknown.
- PUSHA at SP 1 in real mode delivers exception 13, where [PRM] PUSHA gives a shutdown. No suite
  trace starts PUSHA with SP below 8.
- Accessed bit: the descriptor load writes the AR word on every load, since no PLA03 term of the
  tests 10, 12, 13 and 1C reads AR bit 0. [P484] col. 10, l. 19-26 sets the bit "if not already
  set". [PRM] p.10-8 sets it for LAR, LSL, VERR and VERW too, whose words 3D6 to 3E4 hold no write.
- ARPL on a read only segment without an adjust runs without a fault, where [PRM] gives #GP(0): the
  redirect discards the write before its check.
- RETF beyond the code limit: the RETF path holds no limit test of the new IP. The FETCH of 584
  reaches the code limit marker, and #GP(0) arrives at the new CS:IP. [PRM] gives it to RETF.
- Limit fault timing: no trace shows ENTER with a failed limit check or an instruction past offset
  FFFF. The fault timing of ENTER and the clock in which the aborted fetch places the code limit
  marker are `assumed`.
- LOADALL and STOREALL: AJ 24, 26 and 27 and RS 37 have no known effect. The core does not model
  the outputs of the tests 2C and 2D. The raw cache writes of INDEXED_CACHE are `assumed`, and no
  trace covers LOADALL or STOREALL.
- Count conditions: AJ 48 and 49 test the count for 1 or for at most 1, AJ 4A for 2 or for greater
  than 2. The descending counts of 304, 309, 432 and 2EF do not separate the readings.
- ALU PLA: `ALU_PLA_02_raw.txt` of the x86_microcode project holds an ALU PLA with 12 dual rail
  inputs, 47 terms and 14 outputs. Its input mapping is unknown, and the generator selects the ALU
  operations by hand.
- Conditions AJ 46 (JBUSY) and 54 are `assumed`. JBUSY jumps while an execution unit transfer
  waits for the bus or runs on it, and no passing test separates it from a condition that never
  holds. AJ 54 jumps while condition latch 4 of COUNT_REC_EN is clear.
- KEEP rule: an address control word with an MD outside the address destinations keeps the
  segment. MD 00, 18 and 1A in such words are `assumed`.
- Decode operands: the operand and width rules of `decode_opcode` are `assumed`.
- OPR_R between syncs: OPR_R keeps its data until the next sync value, and a word that reads OPR_R
  without one sees that data. The rule is `assumed`.
- FLAGS mask: the signal that lets the task switch load the whole flag word is unknown. The core
  uses condition latch 0 (`assumed`). 59A writes FLAGS with the CPL before the CPL load of the
  same word (`assumed`).
- Fault dispatch: its first word runs two clocks after the fault. The delay is fitted to the limit
  faults of the suite, and its cause is unknown. JNREC at 5BD runs only with condition latch 4
  set, where it never jumps.
- F1 decodes as a prefix in PLA02. The model latches it as a LOCK alias without a trace.
- IDIV quotient 80: a negative quotient with X2 plus the correction equal to 80 or 8000 returns
  AL 80 or AX 8000 without a divide error, also out of range. The byte traces show it, and no
  trace covers words.
- Task switch CPL: [PRM] p.B-13 sets CPL to the CS RPL after the LDT load of p.B-12. The core
  loads CPL at 487, before the LDT load at 48D: test 27 reads X2 bits 14 and 13, where 484 and 485
  leave the CS RPL in bits 15 and 14. The SS load at 491 sets the CPL of [PRM]. A fault of the LDT
  load sees the first value.
- Task switch NT: [PRM] Table 8-2 clears NT on a JMP to a task. The core keeps the NT of the TSS
  image.
- Task return to an idle task: [PRM] p.8-7 gives #GP and p.B-51 gives #TS. The core raises #TS.
- Task switch segment checks: [PRM] Table 8-1 gives SF or GP for an invalid SS, DS or ES of the
  new task. The core raises #TS as [PRM] Table 9-5 and p.B-12/13 give it.
- CBW width: a byte width from an AL or AH source and a width of SIGN_RESULT {2B} from the
  instruction fit the suite equally.
- FLAGS bits 12 to 15 start as zero in every test. The traces do not decide their write.
- Interrupt inhibit: CT 18 and 1D end every MOV and POP of a segment register. The core inhibits the
  events only behind a load of SS, as [PRM] p.8-73 and p.8-83 give it. Whether the chip inhibits
  behind every such load is unknown.
- Interrupt acknowledge: LOCK is active in the second INTA cycle as in [HAR] p.30, where [HRM87]
  p.3-23 shows it inactive. HOLD waits for the end of the locked sequence as [HRM87] Table 3-5
  counts it, where [HAR] p.34 honors it after the second INTA cycle.
- LOCK in wait states: every locked cycle drops LOCK after its first Tc. [HAR] p.30 gives this for
  the next-to-last cycle and for the INTA cycles and keeps LOCK active through the wait states of
  the earlier cycles of a sequence.
- RESET: the first code fetch starts 19 clocks after the release ([HRM87] p.3-67), where [HAR] p.6
  gives about 50 CLK. A RESET inside a bus cycle drops the cycle, where [HRM87] p.3-68 ends it with
  READY.

## License

This crate is licensed under the BSD Zero Clause License (0BSD), see `LICENSE`.
