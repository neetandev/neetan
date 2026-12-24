//! Protection test unit: the test PLA (PLA03) with its test inputs and the privilege level
//! logic, the latches of the PTSAV, SELECT and SELECTOR words, the redirect of the
//! microsequencer and the protection violations of an instruction. [P484] FIG. 3 names the TEST
//! PLA 240, the TEST REGISTER 242 and the PRIVILEGE LEVEL LOGIC 246.

use super::{
    Intel286,
    address_unit::FaultClass,
    alu::{AluWidth, flag_if, result_flags},
    descriptor_cache::{
        ACCESS_EXECUTABLE, ACCESS_EXPAND_DOWN, ACCESS_READ_WRITE, ACCESS_SEGMENT, DescriptorBank,
        descriptor_privilege,
    },
    microcode_generated::PROTECTION_PLA_TERMS,
    register_file::Register,
};
use crate::UnimplementedPath;

/// Inputs C0 to C5 of PLA03: the test number.
const TEST_NUMBER_INPUTS: u16 = 0x003F;
/// Input C6 of PLA03.
const INPUT_C6: u16 = 1 << 6;
/// Input C7 of PLA03.
const INPUT_C7: u16 = 1 << 7;
/// Input C8 of PLA03.
const INPUT_C8: u16 = 1 << 8;
/// Input C9 of PLA03.
const INPUT_C9: u16 = 1 << 9;
/// Input C10 of PLA03.
const INPUT_C10: u16 = 1 << 10;
/// Input C11 of PLA03.
const INPUT_C11: u16 = 1 << 11;
/// Input C13 of PLA03.
const INPUT_C13: u16 = 1 << 13;
/// Input C14 of PLA03.
const INPUT_C14: u16 = 1 << 14;
/// Input C15 of PLA03.
const INPUT_C15: u16 = 1 << 15;

/// MP bit of the machine status word: a processor extension is present.
const MONITOR_PROCESSOR_EXTENSION: u16 = 1 << 1;
/// EM bit of the machine status word: software emulates the processor extension.
const EMULATE_PROCESSOR_EXTENSION: u16 = 1 << 2;
/// TS bit of the machine status word: a task switch took place.
pub(super) const TASK_SWITCHED: u16 = 1 << 3;

/// Position of the access rights byte in the AR word of a descriptor.
const ACCESS_RIGHTS_SHIFT: u16 = 8;
/// Accessed bit of the AR word of a descriptor.
const ACCESSED_BIT: u16 = 1 << 8;
/// Busy bit of the AR word of a TSS descriptor.
const BUSY_BIT: u16 = 1 << 9;
/// Output Q0 of PLA03: a protection violation (assumed).
const OUTPUT_Q0: u8 = 1 << 0;
/// Output Q1 of PLA03: the accessed bit mark.
const OUTPUT_Q1: u8 = 1 << 1;
/// Output Q3 of PLA03: it loads the RPL latch at a Selector test (assumed).
const OUTPUT_Q3: u8 = 1 << 3;
/// Outputs Q2 and Q3 of PLA03: the busy bit mark without Q1.
const OUTPUTS_Q2_Q3: u8 = (1 << 2) | (1 << 3);
/// Outputs Q1 to Q4 of PLA03.
const OUTPUTS_Q1_TO_Q4: u8 = 0x1E;
/// Outputs Q1 and Q4 of PLA03 with Q2 and Q3 clear: they load CPL from the DPL of the test value
/// (assumed, columns 027, 087 and 088).
const OUTPUTS_CPL_LOAD: u8 = (1 << 1) | (1 << 4);
/// Present bit of the AR word of a descriptor.
const PRESENT_BIT: u16 = 1 << 15;
/// AR word bits 12 to 8, the bits that C6 to C10 test complemented.
const LOW_ACCESS_RIGHTS_BITS: u16 = 0x1F;

/// Requested privilege level bits of a selector.
const REQUESTED_PRIVILEGE: u16 = 0x0003;
/// Table indicator bit of a selector.
const TABLE_INDICATOR: u16 = 0x0004;

/// SELECT latch value of the SS bank.
const STACK_SELECT_VALUE: u8 = DescriptorBank::Ss as u8;

/// Test class of the segment register loads (PTSAV0).
const LOAD_CLASS: u8 = 0;
/// Test class of LDS, LES, LAR, LSL, VERR and VERW (PTSAV1).
const POINTER_LOAD_CLASS: u8 = 1;
/// Test class of the far returns (PTSAV3).
const RETURN_CLASS: u8 = 3;
/// Test class of the far control transfers (PTSAV7).
const TRANSFER_CLASS: u8 = 7;

/// Microwords from a protection test word with an M bus transfer to its redirect target: the
/// target replaces the fourth word after the test word. The value is assumed, together with
/// C15 = 0 in real mode.
const REDIRECT_DELAY_WORDS: u8 = 4;
/// Microwords from a protection test word with MS and MD 1F to its redirect target: the target
/// replaces the third word after the test word (assumed).
const IDLE_REDIRECT_DELAY_WORDS: u8 = 3;

/// Term of PLA03: the term fires when the inputs in `mask` equal `value`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct ProtectionTerm {
    /// Inputs that the term tests, Ci in bit i.
    pub mask: u16,
    /// Values of the tested inputs.
    pub value: u16,
    /// Outputs Q0 to Q4, Qi in bit i.
    pub outputs: u8,
    /// Output Q5: the term enables the redirect.
    pub redirect_enable: bool,
    /// Outputs Q6 to Q16: the address bits of the redirect target, Q6 most significant.
    pub redirect_address: u16,
}

/// Value that a protection test word tests.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum TestOperand {
    /// The M bus value of a word that writes X1 or SELECTOR, which loads the test register.
    Transfer(u16),
    /// The test register X1 in a word that transfers another value on the M bus.
    Held,
    /// The test register X1 in a word without an M bus transfer.
    Idle,
}

/// Test number of a protection test word.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum TestNumber {
    /// The RS field of the word.
    Fixed(u8),
    /// The RS field of the word ORed with the SELECT latch (PTOVRR).
    WithBank(u8),
}

/// Source of the inputs C6 to C15 of a protection test word.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum TestInputs {
    /// MP, EM and TS of the test value.
    MachineStatus,
    /// The test value as a selector.
    Selector,
    /// The access rights byte of the test value as an AR word and the privilege level logic.
    AccessRights,
    /// The access rights byte of the test value as the AR word of a gate and the gate DPL
    /// against CPL.
    Gate,
    /// The access rights byte of the AR word of a call gate and the gate DPL against the greater
    /// of CPL and the RPL of the selector latch, [PRM] CALL.
    CallGate,
    /// The cache of a data segment register: C15 marks a segment that the current level may
    /// not use with the RPL of its selector (assumed, [PRM] RETF).
    DataSegment(DescriptorBank),
    /// The class of the last address unit fault.
    FaultClass,
    /// The test value as a selector against the RPL latch.
    RequestedPrivilege,
    /// No input beyond the test number.
    Nothing,
}

/// Write of the test value into X1 by a protection test word, after the writes of the word.
/// A write of an RPL also loads the RPL latch (assumed).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum TestEffect {
    /// No write.
    None,
    /// The outputs of the firing terms mark the descriptor of the AR word: Q1 sets the accessed
    /// bit, Q2 and Q3 without Q1 set the busy bit (assumed).
    MarkDescriptor,
    /// The RPL of the selector rises to the RPL latch when it is below it.
    RaiseRpl,
    /// The RPL of the selector becomes CPL.
    RplFromCpl,
    /// The RPL of the AR word becomes its DPL (assumed).
    RplFromDpl,
}

save_state::runtime_state! {
    /// Latches of the protection test unit.
    #[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
    pub(super) struct ProtectionLatches {
        /// Selector of the descriptor under test (SELECTOR).
        pub selector: u16,
        /// Test class of the last PTSAV word.
        pub test_class: u8,
        /// RS value of the last SELECT, the segment register number for SEGMENT.
        pub selected_bank: u8,
        /// RPL of the selector of the last Selector test or of the last RPL write of an effect.
        pub requested_privilege: u8,
        /// True after SET_ERROR_CODE_FLAG: the exception entry pushes X4 as the error code.
        pub error_code_flag: bool,
    }
}

impl Intel286 {
    /// Runs a protection test word: evaluates PLA03 for the test number and the inputs of the
    /// source and requests the redirect of the firing terms. The address bits of all firing
    /// terms combine by OR, and Q5 of any firing term enables the redirect (assumed). Q0 marks a
    /// protection violation. It counts when the redirect target runs (fitted to LLDT with TI
    /// set, whose descriptor read faults in the delay words), or at once without a redirect. Q1
    /// and Q4 without Q2 and Q3 load CPL from the DPL of the test value (assumed). Q3 at a
    /// selector test latches the RPL of the test value (assumed): the task switch checks the SS
    /// RPL at 491 against the CS RPL of 478 across test 05 at 48E, whose columns drive no Q3.
    /// The word latches the flags of a zero result and keeps SIGMA (fitted: the conditions after
    /// 2CD, 5D2, 5D8 and 5F1 read the flags, and 520 and 537 write SP from the SIGMA of 514 and
    /// 52A across the test words 517 and 52D). A firing term that tests an input without a meaning
    /// stops the core.
    pub(super) fn protection_test(
        &mut self,
        operand: TestOperand,
        number: TestNumber,
        inputs: TestInputs,
        effect: TestEffect,
    ) {
        let value = match operand {
            TestOperand::Transfer(value) => value,
            TestOperand::Held | TestOperand::Idle => self.registers.read(Register::X1),
        };
        let delay = if operand == TestOperand::Idle {
            IDLE_REDIRECT_DELAY_WORDS
        } else {
            REDIRECT_DELAY_WORDS
        };
        let number = match number {
            TestNumber::Fixed(number) => number,
            TestNumber::WithBank(number) => number | self.protection.selected_bank,
        };
        let (input_known, input_values) = self.test_inputs(inputs, value);
        let known = TEST_NUMBER_INPUTS | input_known;
        let values = (u16::from(number) & TEST_NUMBER_INPUTS) | input_values;
        let mut address = 0;
        let mut enable = false;
        let mut outputs = 0;
        for term in &PROTECTION_PLA_TERMS {
            if (values ^ term.value) & term.mask & known != 0 {
                continue;
            }
            if term.mask & !known != 0 {
                self.unimplemented(UnimplementedPath::ProtectionTestInput);
                return;
            }
            outputs |= term.outputs;
            address |= term.redirect_address;
            enable |= term.redirect_enable;
        }
        if inputs == TestInputs::Selector && outputs & OUTPUT_Q3 != 0 {
            self.protection.requested_privilege = requested_privilege(value);
        }
        let violation = outputs & OUTPUT_Q0 != 0;
        if enable {
            self.request_redirect(address, violation, delay);
        } else if violation && let Some(entry) = self.count_violation() {
            self.request_redirect(entry, false, delay);
        }
        self.set_sigma_with_flags(self.registers.sigma, result_flags(0, AluWidth::Word));
        if outputs & OUTPUTS_Q1_TO_Q4 == OUTPUTS_CPL_LOAD {
            self.registers.current_privilege_level = access_rights_privilege(value);
        }
        match effect {
            TestEffect::None => {}
            TestEffect::MarkDescriptor => {
                self.registers
                    .write(Register::X1, value | descriptor_mark(outputs));
            }
            TestEffect::RaiseRpl => {
                let latch = self.protection.requested_privilege;
                if requested_privilege(value) < latch {
                    self.write_test_register_rpl(value, latch);
                }
            }
            TestEffect::RplFromCpl => {
                self.write_test_register_rpl(value, self.current_privilege_level());
            }
            TestEffect::RplFromDpl => {
                self.write_test_register_rpl(value, access_rights_privilege(value));
            }
        }
    }

    /// Writes the test value with an RPL into X1 and loads the RPL latch with it.
    fn write_test_register_rpl(&mut self, value: u16, privilege: u8) {
        let selector = (value & !REQUESTED_PRIVILEGE) | u16::from(privilege);
        self.registers.write(Register::X1, selector);
        self.protection.requested_privilege = privilege;
    }

    /// Returns the inputs with a meaning for a source and their values, both with Ci in bit i.
    fn test_inputs(&self, inputs: TestInputs, value: u16) -> (u16, u16) {
        match inputs {
            TestInputs::MachineStatus => {
                let known = INPUT_C6 | INPUT_C7 | INPUT_C8;
                let values = flag_if(value & MONITOR_PROCESSOR_EXTENSION == 0, INPUT_C6)
                    | flag_if(value & EMULATE_PROCESSOR_EXTENSION == 0, INPUT_C7)
                    | flag_if(value & TASK_SWITCHED == 0, INPUT_C8);
                let bank = DescriptorBank::of_segment(self.operand_segment());
                let access_rights = self.cache(bank).access_rights;
                (
                    known | INPUT_C15,
                    values | flag_if(expand_down_data_segment(access_rights), INPUT_C15),
                )
            }
            TestInputs::Selector => {
                let requested = requested_privilege(value);
                let current = self.current_privilege_level();
                (
                    INPUT_C9 | INPUT_C10 | INPUT_C11 | INPUT_C14 | INPUT_C15,
                    flag_if(
                        self.protection.selected_bank != STACK_SELECT_VALUE,
                        INPUT_C9,
                    ) | flag_if(value & TABLE_INDICATOR == 0, INPUT_C10)
                        | flag_if(value & !REQUESTED_PRIVILEGE == 0, INPUT_C11)
                        | flag_if(requested == current, INPUT_C14)
                        | flag_if(requested < current, INPUT_C15),
                )
            }
            TestInputs::AccessRights => {
                let (privilege_known, privilege_values) =
                    self.privilege_inputs(access_rights_privilege(value));
                (
                    ACCESS_RIGHTS_INPUTS | privilege_known,
                    access_rights_values(value) | privilege_values,
                )
            }
            TestInputs::Gate => {
                let below_current = access_rights_privilege(value) < self.current_privilege_level();
                (
                    ACCESS_RIGHTS_INPUTS | INPUT_C15,
                    access_rights_values(value) | flag_if(below_current, INPUT_C15),
                )
            }
            TestInputs::CallGate => {
                let effective = self
                    .current_privilege_level()
                    .max(requested_privilege(self.protection.selector));
                let below_effective = access_rights_privilege(value) < effective;
                (
                    ACCESS_RIGHTS_INPUTS | INPUT_C15,
                    access_rights_values(value) | flag_if(below_effective, INPUT_C15),
                )
            }
            TestInputs::DataSegment(bank) => {
                let access_rights = self.cache(bank).access_rights;
                let privilege = self
                    .current_privilege_level()
                    .max(requested_privilege(self.registers.selectors[bank.index()]));
                let usable = data_segment_usable(access_rights, privilege);
                (INPUT_C15, flag_if(!usable, INPUT_C15))
            }
            TestInputs::FaultClass => {
                let values = match self.address_unit.fault_class {
                    FaultClass::Segment => INPUT_C11,
                    FaultClass::Stack => INPUT_C6 | INPUT_C8,
                    FaultClass::DescriptorTable => INPUT_C7,
                    FaultClass::InterruptTable => INPUT_C6,
                };
                (
                    INPUT_C6 | INPUT_C7 | INPUT_C8 | INPUT_C9 | INPUT_C11,
                    values,
                )
            }
            TestInputs::RequestedPrivilege => {
                let latch = self.protection.requested_privilege;
                let requested = requested_privilege(value);
                (
                    INPUT_C11 | INPUT_C14 | INPUT_C15,
                    flag_if(value & !REQUESTED_PRIVILEGE == 0, INPUT_C11)
                        | flag_if(requested == latch, INPUT_C14)
                        | flag_if(requested < latch, INPUT_C15),
                )
            }
            TestInputs::Nothing => (0, 0),
        }
    }

    /// Returns the privilege inputs of an access rights test and their values for the test
    /// class of the last PTSAV word. A class without known inputs gives none.
    fn privilege_inputs(&self, descriptor_privilege: u8) -> (u16, u16) {
        let current = self.current_privilege_level();
        let requested = requested_privilege(self.protection.selector);
        match self.protection.test_class {
            LOAD_CLASS | POINTER_LOAD_CLASS => {
                let violation = if self.protection.test_class == LOAD_CLASS
                    && self.protection.selected_bank == STACK_SELECT_VALUE
                {
                    descriptor_privilege != current
                } else {
                    descriptor_privilege < current.max(requested)
                };
                (
                    INPUT_C14 | INPUT_C15,
                    flag_if(requested == current, INPUT_C14) | flag_if(violation, INPUT_C15),
                )
            }
            RETURN_CLASS => (
                INPUT_C14 | INPUT_C15,
                flag_if(descriptor_privilege == requested, INPUT_C14)
                    | flag_if(descriptor_privilege > requested, INPUT_C15),
            ),
            TRANSFER_CLASS => (
                INPUT_C13 | INPUT_C14 | INPUT_C15,
                flag_if(requested > current, INPUT_C13)
                    | flag_if(descriptor_privilege == current, INPUT_C14)
                    | flag_if(descriptor_privilege > current, INPUT_C15),
            ),
            _ => (0, 0),
        }
    }

    /// SET_TS: sets TS in the machine status word.
    pub(super) fn set_task_switched(&mut self) {
        self.registers.machine_status |= TASK_SWITCHED;
    }

    /// PTSAVn: latches the test class n.
    pub(super) fn save_test_class(&mut self, class: u8) {
        self.protection.test_class = class;
    }

    /// SET_ERROR_CODE_FLAG: latches that the exception entry pushes an error code.
    pub(super) fn set_error_code_flag(&mut self) {
        self.protection.error_code_flag = true;
    }

    /// Returns true after SET_ERROR_CODE_FLAG (JERRC).
    pub(super) fn error_code_flag(&self) -> bool {
        self.protection.error_code_flag
    }

    /// Returns the current privilege level.
    pub(super) fn current_privilege_level(&self) -> u8 {
        self.registers.current_privilege_level
    }
}

/// Inputs C6 to C11 of an access rights source: AR bits 0 to 4 complemented and P.
const ACCESS_RIGHTS_INPUTS: u16 = INPUT_C6 | INPUT_C7 | INPUT_C8 | INPUT_C9 | INPUT_C10 | INPUT_C11;

/// Returns the values of C6 to C11 for an AR word: AR bits 0 to 4 complemented
/// on C6 to C10 and P on C11.
fn access_rights_values(value: u16) -> u16 {
    let low_bits = !(value >> ACCESS_RIGHTS_SHIFT) & LOW_ACCESS_RIGHTS_BITS;
    (low_bits << 6) | flag_if(value & PRESENT_BIT != 0, INPUT_C11)
}

/// Returns true when an access rights byte describes an expand down data segment.
fn expand_down_data_segment(access_rights: u8) -> bool {
    access_rights & (ACCESS_SEGMENT | ACCESS_EXECUTABLE | ACCESS_EXPAND_DOWN)
        == ACCESS_SEGMENT | ACCESS_EXPAND_DOWN
}

/// Returns true when a data segment register with an access rights byte stays valid at a
/// privilege level, the greater of CPL and the RPL of its selector: a data segment or a
/// readable code segment, and a DPL at or above the level unless the segment is conforming
/// code, [PRM] RETF.
fn data_segment_usable(access_rights: u8, privilege: u8) -> bool {
    if access_rights & ACCESS_SEGMENT == 0 {
        return false;
    }
    let code = access_rights & ACCESS_EXECUTABLE != 0;
    if code && access_rights & ACCESS_READ_WRITE == 0 {
        return false;
    }
    let conforming = code && access_rights & ACCESS_EXPAND_DOWN != 0;
    conforming || descriptor_privilege(access_rights) >= privilege
}

/// Returns the DPL of an AR word.
fn access_rights_privilege(value: u16) -> u8 {
    descriptor_privilege((value >> ACCESS_RIGHTS_SHIFT) as u8)
}

/// Returns the bits that the outputs Q0 to Q4 of the firing terms set in the AR word: the
/// accessed bit with Q1, the busy bit with Q2 and Q3 but without Q1, else none (assumed).
fn descriptor_mark(outputs: u8) -> u16 {
    if outputs & OUTPUT_Q1 != 0 {
        ACCESSED_BIT
    } else if outputs & OUTPUTS_Q2_Q3 == OUTPUTS_Q2_Q3 {
        BUSY_BIT
    } else {
        0
    }
}

/// Returns the requested privilege level of a selector.
fn requested_privilege(selector: u16) -> u8 {
    (selector & REQUESTED_PRIVILEGE) as u8
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        BusStatus, CpuState,
        intel286::{
            microcode_generated::{DOUBLE_FAULT_ENTRY, SHUTDOWN_ENTRY},
            tests::{
                ESCAPE_REGISTER, EXCEPTION_ENTRY, HALT, PROGRAM_OFFSET, RESERVED_FLAG, RamHost,
                bytes_at, install_halt_handler, program, protected_mode_state, real_mode_state,
                run_state, run_state_to_word,
            },
        },
    };

    /// LGDT [0200].
    const LOAD_GLOBAL_TABLE: [u8; 5] = [0x0F, 0x01, 0x16, 0x00, 0x02];
    /// Table operand of LGDT: limit 00FF and base 012000.
    const GLOBAL_TABLE_OPERAND: [u8; 6] = [0xFF, 0x00, 0x00, 0x20, 0x01, 0x00];
    /// NOP.
    const NO_OPERATION: u8 = 0x90;
    /// SIGMA at the protected mode exception entry of the general protection exception: the
    /// vector 13 times 2.
    const GENERAL_PROTECTION_SIGMA: u16 = 13 * 2;
    /// Interrupt vector of the processor extension not available exception.
    const EXTENSION_NOT_AVAILABLE_VECTOR: u16 = 7;
    /// Offset of the HLT of the exception handler.
    const HANDLER_OFFSET: u16 = 0x0300;

    /// Runs LGDT and HLT from a state and returns the core.
    fn run_load_global_table(state: &CpuState) -> Intel286 {
        let mut host = RamHost::new(&program(&[&LOAD_GLOBAL_TABLE, &[HALT]]));
        host.memory[0x200..0x206].copy_from_slice(&GLOBAL_TABLE_OPERAND);
        run_state(&mut host, state)
    }

    #[test]
    fn privileged_instruction_runs_in_real_mode_and_at_level_0() {
        for state in [real_mode_state(), protected_mode_state(0)] {
            let cpu = run_load_global_table(&state);
            assert_eq!(cpu.stop_reason(), None);
            assert!(cpu.halted());
            let global = cpu.registers.caches[DescriptorBank::GlobalTable.index()];
            assert_eq!((global.base, global.limit), (0x01_2000, 0x00FF));
        }
    }

    #[test]
    fn privileged_instruction_at_level_3_raises_general_protection() {
        let state = protected_mode_state(3);
        let mut host = RamHost::new(&program(&[&LOAD_GLOBAL_TABLE, &[HALT]]));
        host.memory[0x200..0x206].copy_from_slice(&GLOBAL_TABLE_OPERAND);
        let cpu = run_state_to_word(&mut host, &state, EXCEPTION_ENTRY);
        let stopped = cpu.state();
        assert_eq!(stopped.sigma, GENERAL_PROTECTION_SIGMA);
        assert!(stopped.error_code_flag);
        assert_eq!(stopped.internal[4], 0);
        assert_eq!(
            stopped.caches[DescriptorBank::GlobalTable.index()],
            state.caches[DescriptorBank::GlobalTable.index()]
        );
    }

    /// FNINIT (DB E3).
    const INITIALIZE_EXTENSION: [u8; 2] = [0xDB, 0xE3];
    /// FNSTSW AX (DF E0).
    const STORE_STATUS_TO_AX: [u8; 2] = [0xDF, 0xE0];
    /// FNSTCW [0400] (D9 /7 memory).
    const STORE_CONTROL_WORD: [u8; 4] = [0xD9, 0x3E, 0x00, 0x04];

    /// Runs a NOP, an ESC instruction and HLT in real mode with MSW bits set. Returns the core
    /// and the host.
    fn run_escape(escape: &[u8], machine_status_bits: u16) -> (Intel286, RamHost) {
        let code = program(&[&[NO_OPERATION], escape, &[HALT]]);
        let mut host = RamHost::new(&code);
        install_halt_handler(&mut host, EXTENSION_NOT_AVAILABLE_VECTOR, HANDLER_OFFSET);
        let state = CpuState {
            msw: real_mode_state().msw | machine_status_bits,
            ..real_mode_state()
        };
        let cpu = run_state(&mut host, &state);
        assert_eq!(cpu.stop_reason(), None);
        (cpu, host)
    }

    /// Asserts exception 7 at the first byte of the ESC instruction and no I/O write before.
    fn assert_extension_not_available(escape: &[u8], machine_status_bits: u16) {
        let (cpu, host) = run_escape(escape, machine_status_bits);
        let state = cpu.state();
        assert_eq!(state.ip, HANDLER_OFFSET, "{escape:02X?}");
        assert_eq!(state.sp, 0x8000 - 6);
        let [low, high] = (PROGRAM_OFFSET + 1).to_le_bytes();
        assert_eq!(
            bytes_at(&host, 0x8000 - 6, 6),
            [low, high, 0x00, 0x00, RESERVED_FLAG as u8, 0x00]
        );
        assert!(
            !host
                .writes
                .iter()
                .any(|&(_, status, _)| status == BusStatus::IoWrite),
            "{escape:02X?} writes {:X?}",
            host.writes
        );
    }

    #[test]
    fn escape_with_emulation_set_raises_exception_7_in_real_mode() {
        assert_extension_not_available(&ESCAPE_REGISTER, EMULATE_PROCESSOR_EXTENSION);
    }

    #[test]
    fn failed_escape_test_keeps_the_opcode_from_the_bus() {
        assert_extension_not_available(&INITIALIZE_EXTENSION, EMULATE_PROCESSOR_EXTENSION);
        assert_extension_not_available(&STORE_STATUS_TO_AX, EMULATE_PROCESSOR_EXTENSION);
        assert_extension_not_available(&STORE_CONTROL_WORD, TASK_SWITCHED);
    }

    #[test]
    fn passed_escape_test_writes_the_opcode() {
        let (cpu, host) = run_escape(&INITIALIZE_EXTENSION, 0);
        assert!(cpu.halted());
        assert_eq!(cpu.state().ip, PROGRAM_OFFSET + 3);
        assert_eq!(host.ports[0xF8], 0xDB);
        assert_eq!(host.ports[0xF9], 0xE3);
    }

    /// Entry of the processor extension not available exception (7).
    const EXTENSION_FAULT_ENTRY: u16 = 0x2D5;
    /// Continuation of a passed ESC test of the memory forms, which loads the segment limit.
    const ESCAPE_MEMORY_ENTRY: u16 = 0x289;
    /// Continuation of a passed ESC test of the memory forms for an expand down segment.
    const ESCAPE_EXPAND_DOWN_ENTRY: u16 = 0x28A;

    /// Runs a machine status test in real mode and returns the redirect target.
    fn machine_status_redirect(test: u8, machine_status: u16) -> Option<u16> {
        let mut cpu = Intel286::new();
        cpu.protection_test(
            TestOperand::Transfer(machine_status),
            TestNumber::Fixed(test),
            TestInputs::MachineStatus,
            TestEffect::None,
        );
        assert_eq!(cpu.stop_reason(), None);
        cpu.sequencer.redirect.map(|redirect| redirect.target)
    }

    #[test]
    fn escape_and_wait_redirect_for_every_extension_bit_combination() {
        for bits in 0..8u16 {
            let machine_status = 0xFFF0 | (bits << 1);
            let monitor = machine_status & MONITOR_PROCESSOR_EXTENSION != 0;
            let emulate = machine_status & EMULATE_PROCESSOR_EXTENSION != 0;
            let switched = machine_status & TASK_SWITCHED != 0;
            let escape_fault = emulate || switched;
            assert_eq!(
                machine_status_redirect(0x29, machine_status),
                escape_fault.then_some(EXTENSION_FAULT_ENTRY),
                "ESC register form, MSW {machine_status:04X}"
            );
            assert_eq!(
                machine_status_redirect(0x28, machine_status),
                Some(if escape_fault {
                    EXTENSION_FAULT_ENTRY
                } else {
                    ESCAPE_MEMORY_ENTRY
                }),
                "ESC memory form, MSW {machine_status:04X}"
            );
            assert_eq!(
                machine_status_redirect(0x2A, machine_status),
                (monitor && switched).then_some(EXTENSION_FAULT_ENTRY),
                "WAIT, MSW {machine_status:04X}"
            );
        }
    }

    #[test]
    fn escape_memory_test_skips_the_limit_of_an_expand_down_segment() {
        for (access_rights, target) in [
            (0x91, ESCAPE_MEMORY_ENTRY),
            (0x93, ESCAPE_MEMORY_ENTRY),
            (0x95, ESCAPE_EXPAND_DOWN_ENTRY),
            (0x97, ESCAPE_EXPAND_DOWN_ENTRY),
            (0x9B, ESCAPE_MEMORY_ENTRY),
            (0x9F, ESCAPE_MEMORY_ENTRY),
        ] {
            let mut cpu = Intel286::new();
            cpu.registers.machine_status = 1;
            cpu.registers.caches[DescriptorBank::Ds.index()].access_rights = access_rights;
            cpu.protection_test(
                TestOperand::Transfer(0xFFF1),
                TestNumber::Fixed(0x28),
                TestInputs::MachineStatus,
                TestEffect::None,
            );
            assert_eq!(cpu.stop_reason(), None);
            assert_eq!(
                cpu.sequencer.redirect.map(|redirect| redirect.target),
                Some(target),
                "access rights {access_rights:02X}"
            );
        }
    }

    #[test]
    fn test_word_latches_a_zero_result() {
        let mut cpu = Intel286::new();
        cpu.set_sigma(0x8000, AluWidth::Word);
        cpu.protection_test(
            TestOperand::Transfer(0),
            TestNumber::Fixed(0x2F),
            TestInputs::Nothing,
            TestEffect::None,
        );
        assert!(cpu.sigma_zero());
        assert!(!cpu.sigma_less());
    }

    #[test]
    fn bank_test_number_takes_the_select_latch() {
        let mut cpu = Intel286::new();
        cpu.registers.machine_status = 1;
        cpu.save_test_class(TRANSFER_CLASS);
        cpu.select_bank(0x0C);
        cpu.protection.selector = 0x0008;
        cpu.protection_test(
            TestOperand::Transfer(0x9B0F),
            TestNumber::WithBank(0x10),
            TestInputs::AccessRights,
            TestEffect::MarkDescriptor,
        );
        assert_eq!(cpu.registers.read(Register::X1), 0x9B0F | ACCESSED_BIT);
        assert_eq!(
            cpu.sequencer.redirect.map(|redirect| redirect.target),
            Some(0x4B1)
        );
    }

    #[test]
    fn segment_load_checks_the_privilege_of_data_segments() {
        let load = |access_rights: u16, selector: u16, current: u8| {
            let mut cpu = Intel286::new();
            cpu.registers.machine_status = 1;
            cpu.registers.current_privilege_level = current;
            cpu.save_test_class(LOAD_CLASS);
            cpu.select_bank(0x03);
            cpu.protection.selector = selector;
            cpu.protection_test(
                TestOperand::Transfer(access_rights << 8),
                TestNumber::WithBank(0x10),
                TestInputs::AccessRights,
                TestEffect::MarkDescriptor,
            );
            cpu.sequencer.redirect.map(|redirect| redirect.target)
        };
        assert_eq!(load(0x93, 0x0010, 0), Some(0x4B1));
        assert_eq!(load(0xF3, 0x0013, 3), Some(0x4B1));
        assert_eq!(load(0x93, 0x0013, 3), None);
        assert_eq!(load(0x13, 0x0010, 0), Some(0x5F2));
    }

    #[test]
    fn rpl_from_cpl_writes_x1_and_the_rpl_latch() {
        let mut cpu = Intel286::new();
        cpu.registers.current_privilege_level = 2;
        cpu.protection_test(
            TestOperand::Transfer(0x0013),
            TestNumber::Fixed(0x24),
            TestInputs::Nothing,
            TestEffect::RplFromCpl,
        );
        assert_eq!(cpu.registers.read(Register::X1), 0x0012);
        assert_eq!(cpu.protection.requested_privilege, 2);
    }

    #[test]
    fn rpl_from_dpl_writes_x1_and_keeps_the_transfer() {
        let mut cpu = Intel286::new();
        cpu.registers.current_privilege_level = 3;
        cpu.registers.write(Register::X1, 0x9B0F);
        cpu.protection_test(
            TestOperand::Held,
            TestNumber::Fixed(0x25),
            TestInputs::Nothing,
            TestEffect::RplFromDpl,
        );
        assert_eq!(cpu.registers.read(Register::X1), 0x9B0C);
        assert_eq!(cpu.protection.requested_privilege, 0);
        assert_eq!(cpu.current_privilege_level(), 3);
    }

    #[test]
    fn column_027_loads_cpl_from_the_dpl_of_x1() {
        let mut cpu = Intel286::new();
        cpu.registers.machine_status = 1;
        cpu.registers.write(Register::X1, 0xF300);
        cpu.protection_test(
            TestOperand::Held,
            TestNumber::Fixed(0x27),
            TestInputs::Nothing,
            TestEffect::None,
        );
        assert_eq!(cpu.current_privilege_level(), 3);
    }

    /// Runs the call gate test of CALL far on the AR word of a gate in X1 at a CPL and with an
    /// RPL in the selector latch. Returns the redirect target and its delay.
    fn call_gate_redirect(access_rights: u16, current: u8, requested: u8) -> Option<(u16, u8)> {
        let mut cpu = Intel286::new();
        cpu.registers.machine_status = 1;
        cpu.registers.current_privilege_level = current;
        cpu.protection.selector = 0x0040 | u16::from(requested);
        cpu.registers.write(Register::X1, access_rights << 8);
        cpu.protection_test(
            TestOperand::Idle,
            TestNumber::Fixed(0x39),
            TestInputs::CallGate,
            TestEffect::None,
        );
        assert_eq!(cpu.stop_reason(), None);
        cpu.sequencer
            .redirect
            .map(|redirect| (redirect.target, redirect.words_left))
    }

    #[test]
    fn call_gate_test_checks_the_gate_dpl_against_cpl_and_rpl() {
        assert_eq!(call_gate_redirect(0xE4, 3, 3), Some((0x4C4, 3)));
        assert_eq!(call_gate_redirect(0xE4, 0, 0), Some((0x4C4, 3)));
        assert_eq!(call_gate_redirect(0x84, 3, 3), None);
        assert_eq!(call_gate_redirect(0xC4, 2, 3), None);
        assert_eq!(call_gate_redirect(0x64, 0, 0), Some((0x5F2, 3)));
        assert_eq!(call_gate_redirect(0xE5, 0, 0), Some((0x4C7, 3)));
    }

    /// Runs the DS test of the outer return at a CPL with an access rights byte in the DS
    /// cache and a DS selector of RPL 0. Returns true when the test redirects past the DS null.
    fn data_segment_kept(access_rights: u8, current: u8) -> bool {
        data_segment_kept_with_selector(access_rights, current, 0x0010)
    }

    /// Runs the DS test of the outer return at a CPL with an access rights byte in the DS
    /// cache and a DS selector. Returns true when the test redirects past the DS null.
    fn data_segment_kept_with_selector(access_rights: u8, current: u8, selector: u16) -> bool {
        let mut cpu = Intel286::new();
        cpu.registers.machine_status = 1;
        cpu.registers.current_privilege_level = current;
        cpu.registers.selectors[DescriptorBank::Ds.index()] = selector;
        cpu.registers.caches[DescriptorBank::Ds.index()].access_rights = access_rights;
        cpu.protection_test(
            TestOperand::Idle,
            TestNumber::Fixed(0x22),
            TestInputs::DataSegment(DescriptorBank::Ds),
            TestEffect::None,
        );
        cpu.sequencer.redirect.map(|redirect| redirect.target) == Some(0x5A1)
    }

    #[test]
    fn data_segment_test_keeps_segments_usable_at_the_new_level() {
        assert!(data_segment_kept(0xF3, 3));
        assert!(!data_segment_kept(0x93, 3));
        assert!(data_segment_kept(0x93, 0));
        assert!(data_segment_kept(0x9E, 3));
        assert!(!data_segment_kept(0x9A, 3));
        assert!(!data_segment_kept(0x98, 0));
        assert!(!data_segment_kept(0x00, 0));
    }

    #[test]
    fn data_segment_test_compares_the_dpl_with_the_selector_rpl() {
        assert!(data_segment_kept_with_selector(0xB3, 1, 0x0011));
        assert!(!data_segment_kept_with_selector(0xB3, 1, 0x0012));
        assert!(!data_segment_kept_with_selector(0xB3, 0, 0x0013));
        assert!(data_segment_kept_with_selector(0xF3, 1, 0x0013));
        assert!(data_segment_kept_with_selector(0x9E, 3, 0x0013));
        assert!(!data_segment_kept_with_selector(0x9A, 0, 0x0013));
    }

    #[test]
    fn fault_classes_select_their_entries() {
        let entry = |class: FaultClass| {
            let mut cpu = Intel286::new();
            cpu.registers.machine_status = 1;
            cpu.address_unit.fault_class = class;
            cpu.protection_test(
                TestOperand::Transfer(0),
                TestNumber::Fixed(0x2B),
                TestInputs::FaultClass,
                TestEffect::None,
            );
            cpu.sequencer.redirect.map(|redirect| redirect.target)
        };
        assert_eq!(entry(FaultClass::Segment), Some(0x5C6));
        assert_eq!(entry(FaultClass::Stack), Some(0x5D7));
        assert_eq!(entry(FaultClass::DescriptorTable), Some(0x5D1));
        assert_eq!(entry(FaultClass::InterruptTable), Some(0x5CC));
    }

    /// Gate type of an interrupt gate.
    const INTERRUPT_GATE: u16 = 0x06;
    /// Gate type of a trap gate.
    const TRAP_GATE: u16 = 0x07;
    /// Gate type of a task gate.
    const TASK_GATE: u16 = 0x05;
    /// Present bit of the AR word of a gate on the M bus.
    const GATE_PRESENT: u16 = 0x8000;
    /// Continuation of a trap gate: SET_LATCH5 before the descriptor load.
    const TRAP_GATE_ENTRY: u16 = 0x54C;
    /// Continuation of an interrupt gate: the descriptor load.
    const INTERRUPT_GATE_ENTRY: u16 = 0x54D;
    /// Entry of a task gate.
    const TASK_GATE_ENTRY: u16 = 0x4C7;
    /// Entry of the not present exception of a gate.
    const GATE_NOT_PRESENT_ENTRY: u16 = 0x5F6;
    /// Test number of the gate test of the exceptions (TST_IDT).
    const EXCEPTION_GATE_TEST: u8 = 0x20;
    /// Test number of the gate test of INT n, INT 3 and INTO (TST_IDT_PRIV).
    const SOFTWARE_GATE_TEST: u8 = 0x21;

    /// Runs a gate test at a privilege level on the AR word of a gate with a type, a DPL and
    /// the present bit. Returns the redirect target.
    fn gate_redirect(test: u8, gate_type: u16, gate_privilege: u16, present: bool) -> Option<u16> {
        let mut cpu = Intel286::new();
        cpu.registers.machine_status = 1;
        cpu.registers.current_privilege_level = 2;
        let present_bit = if present { GATE_PRESENT } else { 0 };
        cpu.protection_test(
            TestOperand::Transfer(present_bit | (gate_privilege << 13) | (gate_type << 8)),
            TestNumber::Fixed(test),
            TestInputs::Gate,
            TestEffect::None,
        );
        assert_eq!(cpu.stop_reason(), None);
        cpu.sequencer.redirect.map(|redirect| redirect.target)
    }

    #[test]
    fn gate_test_selects_the_entry_of_the_gate_type() {
        for test in [EXCEPTION_GATE_TEST, SOFTWARE_GATE_TEST] {
            assert_eq!(
                gate_redirect(test, INTERRUPT_GATE, 3, true),
                Some(INTERRUPT_GATE_ENTRY)
            );
            assert_eq!(
                gate_redirect(test, TRAP_GATE, 3, true),
                Some(TRAP_GATE_ENTRY)
            );
            assert_eq!(
                gate_redirect(test, TASK_GATE, 3, true),
                Some(TASK_GATE_ENTRY)
            );
            assert_eq!(
                gate_redirect(test, INTERRUPT_GATE, 3, false),
                Some(GATE_NOT_PRESENT_ENTRY)
            );
        }
    }

    #[test]
    fn gate_privilege_below_cpl_stops_only_the_software_interrupts() {
        for gate_type in [INTERRUPT_GATE, TRAP_GATE, TASK_GATE] {
            assert_eq!(gate_redirect(SOFTWARE_GATE_TEST, gate_type, 1, true), None);
            assert!(gate_redirect(EXCEPTION_GATE_TEST, gate_type, 1, true).is_some());
        }
        assert_eq!(
            gate_redirect(SOFTWARE_GATE_TEST, INTERRUPT_GATE, 1, false),
            None
        );
        assert_eq!(
            gate_redirect(EXCEPTION_GATE_TEST, INTERRUPT_GATE, 1, false),
            Some(GATE_NOT_PRESENT_ENTRY)
        );
    }

    #[test]
    fn gate_test_of_another_descriptor_type_has_no_redirect() {
        for descriptor_type in [0x00, 0x01, 0x04, 0x1A, 0x13] {
            assert_eq!(
                gate_redirect(EXCEPTION_GATE_TEST, descriptor_type, 0, true),
                None
            );
        }
    }

    #[test]
    fn violations_redirect_to_the_double_fault_and_the_shutdown_entry() {
        let violation = |cpu: &mut Intel286| {
            cpu.sequencer.redirect = None;
            cpu.protection_test(
                TestOperand::Transfer(0),
                TestNumber::Fixed(0x2F),
                TestInputs::Nothing,
                TestEffect::None,
            );
            cpu.sequencer.redirect.map(|redirect| redirect.target)
        };
        let mut cpu = Intel286::new();
        assert_eq!(violation(&mut cpu), None);
        assert_eq!(violation(&mut cpu), Some(DOUBLE_FAULT_ENTRY));
        assert_eq!(violation(&mut cpu), Some(SHUTDOWN_ENTRY));
    }
}
