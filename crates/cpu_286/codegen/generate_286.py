#!/usr/bin/env python3
"""Generates the microcode file of the Harris 80C286 core from the vendored raw extraction data.

Usage, from the crate directory:

    python3 -I -B codegen/generate_286.py src/intel286/microcode_generated.rs

Inputs (all relative to this script):

    cmos/microcode_ROM_raw.txt   280 rows of 192 bits, the 80C286 microcode ROM
    cmos/PLA02_raw.txt           the instruction unit control PLA of the 80C286
    cmos/constant_ROM_raw.txt    the 32 entry constant ROM of the 80C286
    cmos/ROM01_raw.txt           the event entry point ROM of the 80C286
    cmos/PLA03_raw.txt           the protection test PLA of the 80C286
    nmos/PLA01_raw.txt           the entry point PLA of the N80286

The field semantics live in the tables of this script. Every entry carries a confidence state:
VERIFIED with the opcode files whose traces confirm it, or ASSUMED for a hypothesis. A field
value without an entry is unknown. The generated code reports assumed and unknown values through
counting hooks of the core. A deviation from the extracted bits is allowed only as an entry of
OVERRIDES with a reason.

The script also checks that every entry address the entry point PLA can produce is the start of
a routine in the ROM and prints the addresses that fail the check.
"""

import sys
from dataclasses import dataclass, field
from pathlib import Path

HERE = Path(__file__).resolve().parent

WORD_COUNT = 1536
WORD_BITS = 35
WORDS_PER_COLUMN = 8
ROM_COLUMNS = 192

FIELD_NAMES = ("MD", "MS", "RS", "CT", "AJ", "BC")
FIELD_ENUM = {
    "MD": "Field::MDestination",
    "MS": "Field::MSource",
    "RS": "Field::RSelect",
    "CT": "Field::Control",
    "AJ": "Field::AluJump",
    "BC": "Field::BusControl",
}

# Bit deviations from the extracted data. Each entry is a dictionary with the keys "target"
# (("ROM", address) or ("PLA01", term index) or ("PLA02", term index)), "field" (a name of
# FIELD_NAMES for the ROM, a name of PLA_TERM_FIELDS for a PLA term), "value" and "reason".
# apply_overrides rejects an entry with an unknown target, field or index or a value wider than
# its field.
OVERRIDES = []

# Fields of a decoded PLA term that an override may replace.
PLA_TERM_FIELDS = ("mask", "value", "output")


@dataclass(frozen=True)
class Verified:
    """A semantic that the traces of the listed opcode files of the pass list confirm."""

    files: tuple


@dataclass(frozen=True)
class Assumed:
    """A semantic that no passing test separates from an alternative. The counting hook of the
    core reports its execution."""

    note: str


ASSUMED = Assumed("untested by a trace")

# Confidence of every implemented field value. The key is (field, value, context). The context
# separates values whose meaning depends on other fields of the word.
ACCEPTANCE_REGISTER_FILES = ("90", "91", "92", "93", "94", "95", "96", "97")
ACCEPTANCE_IMMEDIATE_FILES = tuple("B%X" % low for low in range(16))
ACCEPTANCE_HALT_FILES = ("F4",)

# Opcode files of the pass list, grouped by instruction.
PUSH_FILES = ("06", "0E", "16", "1E", "50", "51", "52", "53", "54", "55", "56", "57", "68", "6A")
POP_FILES = tuple("5%X" % low for low in range(8, 16))
POP_SEGMENT_FILES = ("07", "17", "1F")
EXCHANGE_FILES = ("86", "87")
MOVE_MEMORY_FILES = ("89", "8C", "A0", "A1", "A2", "A3")
LEA_FILES = ("8D",)
XLAT_FILES = ("D7",)
LAHF_FILES = ("9F",)
LEAVE_FILES = ("C9",)
MOVE_LOAD_FILES = ("8A", "8B")
PUSH_MEMORY_FILES = ("FF.6",)
BINARY_REGISTER_FILES = (
    "00", "01", "02", "03", "08", "09", "0A", "0B", "10", "11", "12", "13", "18", "19", "1A", "1B",
    "20", "21", "22", "23", "28", "29", "2A", "2B", "30", "31", "32", "33",
)
BINARY_ACCUMULATOR_FILES = (
    "04", "05", "0C", "0D", "14", "15", "1C", "1D", "24", "25", "2C", "2D", "34", "35",
)
BINARY_IMMEDIATE_FILES = tuple(
    "%s.%d" % (opcode, operation) for opcode in ("80", "82", "83") for operation in range(7)
)
BINARY_FILES = BINARY_REGISTER_FILES + BINARY_ACCUMULATOR_FILES + BINARY_IMMEDIATE_FILES
COMPARE_IMMEDIATE_FILES = ("80.7", "82.7", "83.7")
COMPARE_TEST_FILES = (
    ("38", "39", "3A", "3B", "3C", "3D") + COMPARE_IMMEDIATE_FILES + ("84", "85", "A8", "A9", "F6.0", "F6.1")
)
INCREMENT_DECREMENT_FILES = (
    tuple("4%X" % low for low in range(16)) + ("FE.0", "FE.1", "FF.0", "FF.1")
)
UNARY_FILES = INCREMENT_DECREMENT_FILES + ("F6.3", "F7.2", "F7.3")
SHIFT_IMMEDIATE_FILES = tuple(
    "%s.%d" % (opcode, operation) for opcode in ("C0", "C1") for operation in range(8)
)
SHIFT_CL_FILES = (
    "D2.0", "D2.1", "D2.2", "D2.3", "D2.4", "D2.7", "D3.0", "D3.1", "D3.2", "D3.3", "D3.5",
    "D3.6", "D3.7",
)
SHIFT_COUNT_FILES = SHIFT_IMMEDIATE_FILES + SHIFT_CL_FILES
SHIFT_ONE_FILES = (
    "D0.0", "D0.1", "D0.2", "D0.3", "D0.4", "D0.5", "D0.6", "D0.7", "D1.0", "D1.1", "D1.2", "D1.3",
    "D1.4", "D1.5", "D1.6", "D1.7",
)
SHIFT_FILES = SHIFT_COUNT_FILES + SHIFT_ONE_FILES
ASCII_ADJUST_FILES = ("37", "3F")
DECIMAL_ADJUST_FILES = ("27", "2F")
FLAG_CONTROL_FILES = ("F5", "F8", "F9", "FA", "FB", "FC", "FD")
CBW_FILES = ("98",)
CWD_FILES = ("99",)
PUSHF_FILES = ("9C",)
POPF_FILES = ("9D",)
SAHF_FILES = ("9E",)
SALC_FILES = ("D6",)
# Files whose words take X9, the register of the immediate or the read operand, as the R
# operand of an ALU operation.
X9_OPERAND_FILES = (
    "02", "03", "04", "05", "0A", "0B", "0C", "0D", "12", "13", "14", "15", "1A", "1B", "1C", "1D",
    "22", "23", "24", "25", "2A", "2B", "2C", "2D", "33", "34", "35", "3B", "3C", "3D", "A8", "A9",
    "F6.0", "F6.1",
) + BINARY_IMMEDIATE_FILES + COMPARE_IMMEDIATE_FILES
PUSHA_FILES = ("60",)
POPA_FILES = ("61",)
RETURN_FAR_FILES = ("CA", "CB")
IRET_FILES = ("CF",)
CALL_NEAR_FILES = ("E8",)
JUMP_NEAR_FILES = ("E9",)
JUMP_FAR_INDIRECT_FILES = ("FF.5",)
CONDITIONAL_JUMP_FILES = tuple("7%X" % low for low in range(16))
LOOP_CONDITION_FILES = ("E0", "E1")
LOOP_FILES = LOOP_CONDITION_FILES + ("E2",)
JCXZ_FILES = ("E3",)
JUMP_SHORT_FILES = ("EB",)
ENTER_FILES = ("C8",)
INTERRUPT_FILES = ("CD",)
MULTIPLY_BYTE_FILES = ("F6.4", "F6.5")
MULTIPLY_WORD_FILES = ("F7.4", "F7.5")
MULTIPLY_FILES = MULTIPLY_BYTE_FILES + MULTIPLY_WORD_FILES
IMUL_IMMEDIATE_FILES = ("6B",)
AAM_FILES = ("D4",)
AAD_FILES = ("D5",)
COMPARE_STRING_FILES = ("A6", "A7")
SCAN_STRING_FILES = ("AE", "AF")
STRING_FILES = COMPARE_STRING_FILES + SCAN_STRING_FILES
LOAD_STRING_FILES = ("AC", "AD")
OUTPUT_STRING_FILES = ("6E",)
SOURCE_STRING_FILES = COMPARE_STRING_FILES + LOAD_STRING_FILES + OUTPUT_STRING_FILES
ALL_STRING_FILES = STRING_FILES + LOAD_STRING_FILES + OUTPUT_STRING_FILES
IN_IMMEDIATE_FILES = ("E4", "E5")
IN_DX_FILES = ("EC", "ED")
IN_FILES = IN_IMMEDIATE_FILES + IN_DX_FILES
OUTPUT_FILES = ("E6", "EE")
ESCAPE_FILES = ("D8",)
LENGTH_FAULT_FILES = (
    ("69", "9A", "C7", "EA", "F7.0", "F7.1") + tuple("81.%d" % operation for operation in range(8))
)
WAIT_FILES = ("9B",)
TRANSFER_SLIP_FILES = ("C2", "C3", "FF.2", "FF.4")
SINGLE_SLIP_FILES = ("88", "C6", "F6.2")
CONTROL_TRANSFER_FILES = (
    RETURN_FAR_FILES + IRET_FILES + CALL_NEAR_FILES + JUMP_NEAR_FILES + JUMP_FAR_INDIRECT_FILES
    + CONDITIONAL_JUMP_FILES + LOOP_FILES + JCXZ_FILES + JUMP_SHORT_FILES + ENTER_FILES
    + INTERRUPT_FILES
)
PASSING_FILES = (
    ACCEPTANCE_REGISTER_FILES + ACCEPTANCE_IMMEDIATE_FILES + ACCEPTANCE_HALT_FILES + PUSH_FILES
    + POP_FILES + POP_SEGMENT_FILES + EXCHANGE_FILES + MOVE_MEMORY_FILES + LEA_FILES + XLAT_FILES
    + LAHF_FILES + LEAVE_FILES + BINARY_FILES + COMPARE_TEST_FILES + UNARY_FILES + SHIFT_FILES
    + ASCII_ADJUST_FILES + DECIMAL_ADJUST_FILES + FLAG_CONTROL_FILES + CBW_FILES + CWD_FILES
    + PUSHF_FILES + POPF_FILES + SAHF_FILES + SALC_FILES + MOVE_LOAD_FILES + PUSH_MEMORY_FILES
    + PUSHA_FILES + POPA_FILES + CONTROL_TRANSFER_FILES + MULTIPLY_FILES + IMUL_IMMEDIATE_FILES
    + AAM_FILES + AAD_FILES + ALL_STRING_FILES + IN_FILES + OUTPUT_FILES + TRANSFER_SLIP_FILES
    + SINGLE_SLIP_FILES + ESCAPE_FILES + WAIT_FILES + LENGTH_FAULT_FILES
)

CONFIDENCE = {
    ("MD", 0x04, "register"): Verified(
        PUSH_FILES + POP_FILES + POP_SEGMENT_FILES + LEA_FILES + LEAVE_FILES + ("87", "89", "8C")
    ),
    ("MD", 0x05, "register"): Verified(LEAVE_FILES),
    ("MD", 0x09, "register"): Verified(
        POP_SEGMENT_FILES + LEA_FILES + LEAVE_FILES + ("87", "89", "8C")
    ),
    ("MD", 0x0D, "register"): Verified(
        POP_SEGMENT_FILES + LEA_FILES + LEAVE_FILES + ("87", "89", "8C")
    ),
    ("MD", 0x10, "register"): Verified(
        POP_SEGMENT_FILES + LEA_FILES + LEAVE_FILES + ("87", "89", "8C")
    ),
    ("MD", 0x1F, "none"): Verified(PASSING_FILES),
    ("MD", 0x20, "register"): Verified(XLAT_FILES),
    ("MD", 0x24, "register"): Verified(LAHF_FILES),
    ("MD", 0x2A, "register"): Verified(POP_SEGMENT_FILES),
    ("MD", 0x2D, "register"): Verified(ACCEPTANCE_REGISTER_FILES + EXCHANGE_FILES),
    ("MD", 0x2F, "register"): Verified(
        PUSH_FILES + POP_SEGMENT_FILES + EXCHANGE_FILES + LEA_FILES + LEAVE_FILES
        + ("89", "8C", "A2", "A3")
    ),
    ("MD", 0x31, "address"): Verified(
        POP_SEGMENT_FILES + LEA_FILES + LEAVE_FILES + ("87", "89", "8C")
    ),
    ("MD", 0x32, "address"): Verified(
        PUSH_FILES + POP_FILES + POP_SEGMENT_FILES + LEA_FILES + LEAVE_FILES + ("87", "89", "8C")
    ),
    ("MD", 0x34, "address"): Verified(PASSING_FILES),
    ("MD", 0x35, "address"): Verified(EXCHANGE_FILES + MOVE_MEMORY_FILES + XLAT_FILES),
    ("MD", 0x36, "address"): Verified(
        POP_SEGMENT_FILES + LEA_FILES + LEAVE_FILES + ("87", "89", "8C")
    ),
    ("MD", 0x3E, "register"): Verified(
        ACCEPTANCE_REGISTER_FILES + EXCHANGE_FILES + LEA_FILES + ("A0", "A1")
    ),
    ("MD", 0x3F, "register"): Verified(
        ACCEPTANCE_REGISTER_FILES + ACCEPTANCE_IMMEDIATE_FILES + POP_FILES + EXCHANGE_FILES
        + ("89", "8C")
    ),
    ("MS", 0x04, "source"): Verified(
        PUSH_FILES + POP_FILES + POP_SEGMENT_FILES + LEA_FILES + LEAVE_FILES + ("87", "89", "8C")
    ),
    ("MS", 0x05, "source"): Verified(LEAVE_FILES),
    ("MS", 0x09, "source"): Verified(
        POP_SEGMENT_FILES + LEA_FILES + LEAVE_FILES + ("87", "89", "8C")
    ),
    ("MS", 0x0D, "source"): Verified(
        POP_SEGMENT_FILES + LEA_FILES + LEAVE_FILES + ("87", "89", "8C")
    ),
    ("MS", 0x0E, "source"): Verified(
        POP_SEGMENT_FILES + LEA_FILES + LAHF_FILES + LEAVE_FILES + PUSHF_FILES
        + ("87", "89", "8C")
    ),
    ("MS", 0x10, "source"): Verified(
        POP_SEGMENT_FILES + LEA_FILES + LEAVE_FILES + ("87", "89", "8C")
    ),
    ("MS", 0x1F, "source"): Verified(
        POP_SEGMENT_FILES + LEA_FILES + LEAVE_FILES + ("87", "89", "8C")
    ),
    ("MS", 0x20, "source"): Verified(XLAT_FILES),
    ("MS", 0x2A, "source"): Verified(
        ACCEPTANCE_REGISTER_FILES + PUSH_FILES + POP_FILES + POP_SEGMENT_FILES + EXCHANGE_FILES
        + LEA_FILES + LEAVE_FILES + ("89", "8C")
    ),
    ("MS", 0x2C, "source"): Verified(ACCEPTANCE_IMMEDIATE_FILES + ESCAPE_FILES + ("68", "6A")),
    ("MS", 0x2D, "source"): Verified(ACCEPTANCE_REGISTER_FILES + EXCHANGE_FILES),
    ("MS", 0x30, "source"): Verified(
        POP_FILES + POP_SEGMENT_FILES + EXCHANGE_FILES + LEA_FILES + XLAT_FILES + LEAVE_FILES
        + ("89", "8C", "A0", "A1")
    ),
    ("MS", 0x35, "source"): Verified(LEA_FILES),
    ("MS", 0x3B, "source"): Verified(EXCHANGE_FILES + MOVE_MEMORY_FILES + LEA_FILES),
    ("MS", 0x3D, "source"): Verified(("06", "0E", "16", "1E", "8C")),
    ("MS", 0x3E, "source"): Verified(
        ACCEPTANCE_REGISTER_FILES + EXCHANGE_FILES
        + ("50", "51", "52", "53", "54", "55", "56", "57")
    ),
    ("MS", 0x3F, "source"): Verified(EXCHANGE_FILES + ("89", "A2", "A3")),
    ("RS", 0x03, "operand"): Verified(XLAT_FILES),
    ("RS", 0x1D, "operand"): Verified(ACCEPTANCE_REGISTER_FILES + EXCHANGE_FILES),
    ("RS", 0x1F, "operand"): Verified(EXCHANGE_FILES + MOVE_MEMORY_FILES + LEA_FILES),
    ("RS", 0x21, "operand"): Verified(POP_SEGMENT_FILES + LEAVE_FILES + ("87", "89", "8C")),
    ("RS", 0x22, "operand"): Verified(PASSING_FILES),
    ("RS", 0x31, "operand"): Verified(
        POP_SEGMENT_FILES + LEA_FILES + LEAVE_FILES + ("87", "89", "8C")
    ),
    ("RS", 0x37, "operand"): Verified(
        PUSH_FILES + POP_SEGMENT_FILES + LEA_FILES + LEAVE_FILES + ("87", "89", "8C")
    ),
    ("RS", 0x3B, "internal"): Verified(LEA_FILES),
    ("RS", "offset", "jump"): Verified(PASSING_FILES),
    ("RS", "segment", "descriptor"): Verified(
        POP_SEGMENT_FILES + LEA_FILES + LEAVE_FILES + ("87", "89", "8C")
    ),
    ("CT", 0x00, "control"): Verified(
        ACCEPTANCE_REGISTER_FILES + ACCEPTANCE_IMMEDIATE_FILES + PUSH_FILES + POP_FILES
        + POP_SEGMENT_FILES + EXCHANGE_FILES + MOVE_MEMORY_FILES + LEA_FILES + XLAT_FILES
        + LAHF_FILES + LEAVE_FILES
    ),
    ("CT", 0x02, "address"): Verified(
        POP_SEGMENT_FILES + LEA_FILES + LEAVE_FILES + ("87", "89", "8C")
    ),
    ("CT", 0x05, "address"): Verified(
        POP_FILES + POP_SEGMENT_FILES + LEA_FILES + LEAVE_FILES + ("87", "89", "8C")
    ),
    ("CT", 0x06, "address"): Verified(
        PUSH_FILES + POP_SEGMENT_FILES + EXCHANGE_FILES + MOVE_MEMORY_FILES + LEA_FILES
        + XLAT_FILES + LEAVE_FILES
    ),
    ("CT", 0x0A, "address"): Verified(
        POP_SEGMENT_FILES + LEA_FILES + LEAVE_FILES + ("87", "89", "8C")
    ),
    ("CT", 0x0D, "control"): Verified(
        POP_SEGMENT_FILES + LEA_FILES + LEAVE_FILES + ("87", "89", "8C")
    ),
    ("CT", 0x0E, "address"): Verified(PASSING_FILES),
    ("CT", 0x13, "control"): Verified(PASSING_FILES),
    ("CT", 0x17, "control"): Verified(PASSING_FILES),
    ("CT", 0x18, "control"): Verified(POP_SEGMENT_FILES),
    ("CT", 0x1C, "control"): Verified(LEA_FILES),
    ("CT", 0x1F, "control"): Verified(
        ACCEPTANCE_REGISTER_FILES + ACCEPTANCE_IMMEDIATE_FILES + PUSH_FILES + POP_FILES
        + POP_SEGMENT_FILES + EXCHANGE_FILES + MOVE_MEMORY_FILES + LEA_FILES + XLAT_FILES
        + LAHF_FILES + LEAVE_FILES
    ),
    ("AJ", 0x08, "alu"): Verified(
        PUSH_FILES + POP_FILES + POP_SEGMENT_FILES + LEA_FILES + LEAVE_FILES + ("87", "89", "8C")
    ),
    ("AJ", 0x10, "alu"): Verified(("89",)),
    ("AJ", 0x11, "alu"): Verified(
        ACCEPTANCE_REGISTER_FILES + POP_SEGMENT_FILES + EXCHANGE_FILES + LEA_FILES + LEAVE_FILES
        + ESCAPE_FILES + ("89", "8C")
    ),
    ("AJ", 0x14, "alu"): Verified(POP_SEGMENT_FILES + LEA_FILES + LEAVE_FILES + ("87", "89", "8C")),
    ("AJ", 0x22, "action"): Verified(
        POP_SEGMENT_FILES + LEA_FILES + LEAVE_FILES + ("87", "89", "8C")
    ),
    ("AJ", 0x23, "action"): Verified(
        POP_SEGMENT_FILES + LEA_FILES + LEAVE_FILES + ("87", "89", "8C")
    ),
    ("AJ", 0x2C, "action"): Verified(POP_SEGMENT_FILES + LEAVE_FILES + ("87", "89", "8C")),
    ("AJ", 0x2D, "action"): Verified(LEA_FILES + ("8C",)),
    ("AJ", 0x3C, "none"): Verified(PASSING_FILES),
    ("AJ", 0x3F, "jump"): Verified(
        POP_SEGMENT_FILES + LEA_FILES + LEAVE_FILES + ("87", "89", "8C")
    ),
    ("AJ", 0x59, "jump"): Verified(
        POP_SEGMENT_FILES + LEA_FILES + LEAVE_FILES + ("87", "89", "8C")
    ),
    ("AJ", 0x5A, "jump"): Verified(PASSING_FILES),
    ("BC", 0x00, "bus"): Verified(PASSING_FILES),
    ("BC", 0x02, "bus"): Verified(POP_FILES + XLAT_FILES + ("A0", "A1")),
    ("BC", 0x04, "bus"): Verified(LEA_FILES + ("8C",)),
    ("BC", 0x08, "bus"): Verified(POP_SEGMENT_FILES + LEA_FILES + LEAVE_FILES + ("87", "89", "8C")),
    ("BC", 0x0B, "bus"): Verified(
        POP_FILES + POP_SEGMENT_FILES + EXCHANGE_FILES + LEA_FILES + XLAT_FILES + LEAVE_FILES
        + ("89", "8C", "A0", "A1")
    ),
    ("BC", 0x0C, "bus"): Verified(PASSING_FILES),
    ("BC", 0x0E, "bus"): Verified(EXCHANGE_FILES),
    ("BC", 0x0F, "bus"): Verified(POP_SEGMENT_FILES + EXCHANGE_FILES + LEAVE_FILES + ("89", "8C")),
    ("BC", 0x13, "bus"): Verified(POP_SEGMENT_FILES + LEA_FILES + LEAVE_FILES + ("87", "89", "8C")),
    ("BC", 0x14, "bus"): Verified(PASSING_FILES),
    ("BC", 0x15, "bus"): Verified(
        POP_FILES + POP_SEGMENT_FILES + EXCHANGE_FILES + LEA_FILES + XLAT_FILES + LEAVE_FILES
        + ("89", "8C", "A0", "A1")
    ),
    ("BC", 0x1E, "bus"): Verified(
        PUSH_FILES + POP_SEGMENT_FILES + EXCHANGE_FILES + LEA_FILES + LEAVE_FILES
        + ("89", "8C", "A2", "A3")
    ),
    ("MD", 0x00, "register"): Verified(ASCII_ADJUST_FILES),
    ("MD", 0x02, "register"): Verified(CWD_FILES),
    ("MD", 0x0E, "register"): Verified(POPF_FILES),
    ("MD", 0x1C, "register"): Verified(ASCII_ADJUST_FILES + DECIMAL_ADJUST_FILES),
    ("MD", 0x2E, "register"): Verified(SAHF_FILES),
    ("MD", 0x3D, "register"): Verified(SHIFT_COUNT_FILES),
    ("MS", 0x00, "source"): Verified(ASCII_ADJUST_FILES + CWD_FILES),
    ("MS", 0x01, "source"): Verified(SHIFT_CL_FILES),
    ("MS", 0x1D, "source"): Verified(SALC_FILES),
    ("MS", 0x24, "source"): Verified(SAHF_FILES),
    ("MS", 0x2B, "source"): Verified(CBW_FILES + CWD_FILES),
    ("RS", 0x0A, "operand"): Verified(X9_OPERAND_FILES),
    ("AJ", 0x00, "alu"): Verified(BINARY_FILES),
    ("AJ", 0x01, "alu"): Verified(UNARY_FILES),
    ("AJ", 0x02, "alu"): Verified(SHIFT_FILES),
    ("AJ", 0x03, "alu"): Verified(COMPARE_TEST_FILES),
    ("AJ", 0x04, "action"): Verified(FLAG_CONTROL_FILES),
    ("AJ", 0x0A, "alu"): Verified(ASCII_ADJUST_FILES),
    ("AJ", 0x0B, "alu"): Verified(DECIMAL_ADJUST_FILES),
    ("AJ", 0x3B, "action"): Verified(SHIFT_COUNT_FILES),
    ("AJ", 0x44, "condition"): Verified(SHIFT_COUNT_FILES),
    ("AJ", 0x5D, "condition"): Verified(SALC_FILES),
    ("BC", 0x03, "bus"): Verified(SHIFT_COUNT_FILES),
    ("MD", 0x1F, "keep"): Verified(PUSHA_FILES + POPA_FILES + RETURN_FAR_FILES),
    ("MD", 0x0E, "keep"): Verified(IRET_FILES),
    ("MD", 0x10, "keep"): Verified(POPA_FILES),
    ("MD", 0x3C, "keep"): Verified(POPA_FILES),
    ("MD", 0x11, "register"): Verified(RETURN_FAR_FILES),
    ("MD", 0x18, "register"): Verified(CALL_NEAR_FILES),
    ("MD", 0x3C, "register"): Verified(POPA_FILES),
    ("MS", 0x07, "source"): Verified(PUSHA_FILES),
    ("MS", 0x18, "source"): Verified(CALL_NEAR_FILES),
    ("MS", 0x2E, "source"): Verified(CALL_NEAR_FILES + JUMP_NEAR_FILES),
    ("MS", 0x3C, "source"): Verified(PUSHA_FILES),
    ("RS", 0x09, "operand"): Verified(CALL_NEAR_FILES + JUMP_NEAR_FILES),
    ("RS", 0x0B, "operand"): Verified(RETURN_FAR_FILES),
    ("RS", 0x0E, "operand"): Assumed(
        "X5 on the R bus, after 0A X9 and 0B X8 in the order of the M bus numbers; RETF 585 adds "
        "the immediate to X5, the SP of 57E"),
    ("RS", 0x24, "operand"): Verified(IRET_FILES),
    ("RS", 0x26, "operand"): Verified(PUSHA_FILES + IRET_FILES),
    ("RS", 0x27, "operand"): Verified(POPA_FILES),
    ("RS", 0x2F, "operand"): Verified(POPA_FILES),
    ("RS", 0x3C, "operand"): Verified(PUSHA_FILES),
    ("RS", "displacement", "address"): Verified(
        EXCHANGE_FILES + MOVE_MEMORY_FILES + LEA_FILES + JUMP_FAR_INDIRECT_FILES
    ),
    ("AJ", 0x3A, "alu"): Verified(PUSHA_FILES + POPA_FILES),
    ("AJ", 0x45, "condition"): Verified(PUSHA_FILES),
    ("AJ", 0x40, "condition"): Verified(JCXZ_FILES),
    ("AJ", 0x41, "condition"): Verified(CONDITIONAL_JUMP_FILES),
    ("AJ", 0x42, "condition"): Verified(("E2",)),
    ("AJ", 0x43, "condition"): Verified(LOOP_CONDITION_FILES),
    ("AJ", 0x43, "repeat prefix"): Assumed(
        "JLOOPX of the compare string exit 178: REPE continues on a set ZF and REPNE on a clear "
        "one, [PRM] p.B-93; a repeat prefix also selects the value of LOOPE and LOOPNE"),
    ("AJ", 0x0C, "alu"): Verified(ENTER_FILES),
    ("MD", 0x01, "register"): Verified(LOOP_FILES),
    ("RS", 0x20, "operand"): Verified(LOOP_FILES),
    ("MD", 0x12, "register"): Verified(ENTER_FILES),
    ("MD", 0x16, "register"): Verified(ENTER_FILES),
    ("MS", 0x11, "source"): Verified(ENTER_FILES),
    ("MS", 0x12, "source"): Verified(ENTER_FILES),
    ("BC", 0x01, "bus"): Verified(LOOP_FILES + CONDITIONAL_JUMP_FILES + JCXZ_FILES),
    ("BC", 0x09, "bus"): Verified(PUSH_MEMORY_FILES + ENTER_FILES),
    ("BC", 0x16, "bus"): Verified(PUSH_MEMORY_FILES + ENTER_FILES),
    ("AJ", 0x09, "alu"): Verified(AAM_FILES + AAD_FILES),
    ("AJ", 0x17, "alu"): Verified(MULTIPLY_FILES + IMUL_IMMEDIATE_FILES),
    ("AJ", 0x1B, "alu"): Verified(MULTIPLY_FILES + AAD_FILES),
    ("AJ", 0x1C, "alu"): Verified(IMUL_IMMEDIATE_FILES),
    ("RS", 0x00, "operand"): Verified(MULTIPLY_WORD_FILES),
    ("RS", 0x10, "operand"): Verified(MULTIPLY_BYTE_FILES + AAD_FILES),
    ("RS", 0x14, "operand"): Verified(AAD_FILES),
    ("RS", 0x28, "operand"): Verified(MULTIPLY_WORD_FILES + IMUL_IMMEDIATE_FILES),
    ("MD", 0x08, "register"): Assumed("ES selector, written with ES.LOWER in 074"),
    ("MD", 0x0A, "register"): Assumed("SS selector"),
    ("MD", 0x0B, "register"): Assumed("DS selector, written with DS.LOWER in 06D"),
    ("MD", 0x0C, "register"): Assumed("LDTR selector, written by reset word 005 and LLDT"),
    ("MD", 0x0F, "register"): Assumed("TR selector, written by reset word 006 and LTR"),
    ("MS", 0x0C, "source"): Assumed("LDTR selector, read by SLDT"),
    ("MS", 0x0F, "source"): Assumed("TR selector, read by STR"),
    ("MD", 0x17, "register"): Assumed(
        "MSW: LMSW writes bits 3 to 0 and cannot clear PE, [PRM] LMSW"),
    ("MD", 0x1B, "register"): Assumed(
        "SELECTOR: the selector latch and X0; 357 writes X0 to SEG_OP and 5D6 forms the error "
        "code from X0"),
    ("MS", 0x1B, "source"): Assumed(
        "SELECTOR: X0 with RPL and TI cleared, the descriptor offset of ADDR_DESC and the gate "
        "offset of 542; 541 writes X0 alone before the read of 542"),
    ("MD", 0x37, "address"): Assumed(
        "ADDR_DESC: the GDT or, with TI set in the selector latch, the LDT; word transfers"),
    ("MD", 0x31, "register"): Assumed(
        "no effect outside an address control; 231 writes ONES next to the {2B} cache field"),
    ("MD", 0x39, "register"): Assumed(
        "FLUSH39: drops the data of the completed reads and of the outstanding reads; ONES -> {39} with BIU_READ {37} runs only in the fault words 5C1 and 5E3, "
        "where outstanding bus work ends"),
    ("MD", 0x34, "register"): Assumed(
        "FLUSH34: the flush of FLUSH39 outside an address control; ONES -> {34} with BIU_READ "
        "{37} runs only at reset word 014 and in the exit 3E8 of a null selector test"),
    ("MS", "any", "discarded"): Assumed("a transfer to NONE without an ALU input has no effect"),
    ("RS", 0x2B, "descriptor"): Assumed(
        "{2B}: the prefetch limit; the prefetcher checks the CS cache limit, which every reached "
        "write of {2B} matches: ONES at reset word 00B and in real mode, the limit of the new CS "
        "at 550"),
    ("RS", 0x37, "internal"): Assumed(
        "{37}: no effect of its own; it occurs only next to FLUSH34 and FLUSH39"),
    ("RS", "bank", "select"): Assumed(
        "descriptor bank of SELECT: 00 to 07 in the cache order, {0C} the CS cache (JMP far "
        "writes no other CS field before its FETCH), {18} the bank of SEG_OP"),
    ("RS", "task link bank", "select"): Assumed(
        "SELECT {08} of the task return (575) latches the TR cache: the pass column 086 of its "
        "test 18 matches a busy TSS and leads to the cache write of 4B2"),
    ("RS", "stack bank", "select"): Assumed(
        "SELECT {0A} of the outer return (597) latches the SS cache: the C terms of the SS "
        "columns 082 and 088 recur in the columns 081 and 092 of test 1A"),
    ("RS", "new stack bank", "select"): Assumed(
        "SELECT {0E} of the inner transfer (4FF) latches the new stack cache: the descriptor "
        "load writes it, the pushes of 503 to 52B use it, and the parameter reads of 50C use the "
        "old SS cache; COMMIT_STACK copies it into SS"),
    ("CT", 0x03, "control"): Assumed(
        "COMMIT_STACK: copies the new stack cache into the SS cache, 517 and 52D after the last "
        "push on the new stack"),
    ("AJ", 0x30, "action"): Assumed(
        "SET_LATCH0: condition latch 0 at the TSS addresses 469, 4FC and 56A; the fault words "
        "5D2, 5D8 and 5F1 then take the #TS entry 5ED"),
    ("AJ", 0x50, "condition"): Assumed(
        "a less result or condition latch 0: 34A of ENTER, and the #TS jumps of the fault words "
        "5D2, 5D8 and 5F1 between a TSS address and END_RECOVERY"),
    ("MD", 0x38, "address"): Assumed(
        "ADDR_TSS: the TR cache as a descriptor table with word transfers; a limit fault takes "
        "the descriptor table entry 5D1, and 4FD names TR in X0"),
    ("RS", 0x0C, "operand"): Assumed(
        "X7 on the R bus: 59E adds the SP of the outer return, which 597 loads into X7"),
    ("RS", "gate bank", "select"): Assumed(
        "SELECT {09} of the gate entry 54D latches the CS cache: the descriptor load of 4A6 "
        "loads the selector of the gate, and its test 19 shares the CS columns 055 and 056 with "
        "test 11"),
    ("RS", "call bank", "select"): Assumed(
        "SELECT {0D} of CALL far (1CB, 4DD) latches the CS cache: its PTOVRR test 1D differs from "
        "the JMP far test 1C in C0 only, and the columns 011 to 014 of both load CS"),
    ("RS", "cache", "descriptor"): Assumed(
        "cache field of the bank layout: LOWER base 15-0, UPPER base 23-16 and access rights, "
        "LIMIT; a real mode LOWER write of a segment bank loads the value times 16, and a real "
        "mode UPPER write of a segment bank writes the access rights only, reset word 007"),
    ("RS", "selected", "descriptor"): Assumed(
        "field of the bank that the last SELECT latched (LGDT, LIDT and the descriptor load)"),
    ("RS", "cache", "internal"): Assumed(
        "BIU_READ of a cache field of the bank layout, the SS.UPPER read of the stack fault entry "
        "5D9"),
    ("RS", "selected", "internal"): Assumed(
        "BIU_READ of a field of the bank that the last SELECT latched (SGDT and SIDT)"),
    ("CT", 0x04, "control"): Assumed(
        "BIU_READ: the RS field names the internal field, no effect of its own"),
    ("CT", 0x08, "control"): Assumed("SELECT: latches a descriptor bank"),
    ("CT", 0x1B, "control"): Assumed(
        "ABORT_STACK? of the fault entry 5E2: no effect of its own, JNREC at 5E4 decides the "
        "stack recovery"),
    ("CT", 0x1D, "control"): Assumed("RNI with a descriptor cache write"),
    ("CT", 0x0F, "control"): Assumed(
        "{0F}: a descriptor cache write without the request wait of DESC_WR, the reset words 009 "
        "to 00E"),
    ("AJ", 0x2A, "action"): Assumed("{2A}: no effect"),
    ("AJ", 0x36, "action"): Assumed(
        "STACK_REC_EN: in protected mode arms the stack recovery, and the first arming of an "
        "instruction copies SP before the write of the word into X3; the fault entry 5E6 writes "
        "X3 back to SP. POP Sreg (361) writes SP before the descriptor load, and [PRM] p.11-1 "
        "keeps the state of a not present fault. No effect in real mode"),
    ("AJ", 0x38, "action"): Assumed(
        "END_RECOVERY: ends the fault states that AJ 36 and AJ 30 start, the stack recovery and "
        "condition latch 0; ENTER (311), the #GP(0) exit 4F1, the end of the task segment loads "
        "(49D) and the first push on the new stack of an inner transfer (503)"),
    ("AJ", 0x46, "condition"): Assumed(
        "jumps while an execution unit transfer is in the bus unit; no passing test separates "
        "it from a condition that never holds"),
    ("AJ", 0x54, "condition"): Assumed(
        "condition latch 4 clear: COUNT_REC_EN (34) sets the latch and {2E} clears it, as "
        "SET_LATCH5 (35) and CLEAR_LATCH5 (2F) do for JLATCH5 (55). The fault dispatch 5BB skips "
        "the CX restore without an armed count, and 46A saves the outgoing task, [PRM] p.8-5"),
    ("AJ", 0x56, "condition"): Verified(ALL_STRING_FILES),
    ("AJ", 0x48, "condition"): Assumed("count equals 1, or count at most 1"),
    ("AJ", 0x49, "condition"): Assumed("count differs from 1, or count greater than 1"),
    ("AJ", 0x4A, "condition"): Assumed("count differs from 2, or count greater than 2"),
    ("AJ", 0x60, "action"): Assumed("PTSAV0: latches test class 0, the segment register loads"),
    ("AJ", 0x61, "action"): Assumed("PTSAV1: latches test class 1"),
    ("AJ", 0x62, "action"): Assumed("PTSAV2: latches test class 2"),
    ("AJ", 0x63, "action"): Assumed("PTSAV3: latches test class 3"),
    ("AJ", 0x67, "action"): Assumed("PTSAV7: latches test class 7, the far control transfers"),
    ("AJ", 0x08, "word width"): Assumed(
        "ADD at word width also in a byte instruction: COUNT_TMP + 1 of 176 and 190 feeds JLOOPX "
        "at 178, and that of 1B0 goes to CX at 1B1"),
    ("AJ", 0x07, "alu"): Assumed(
        "AND of M and R at word width: the error code X0 & FFFC of 5D6, also after EA, whose "
        "width bit is clear"),
    ("AJ", 0x37, "action"): Assumed(
        "{37} of the fault entry 5DF: no effect"),
    ("AJ", 0x39, "action"): Assumed("SET_ERROR_CODE_FLAG: latches that the entry pushes X4"),
    ("AJ", 0x28, "action"): Assumed(
        "CLEAR_ZF: clears ZF, the exits 3E1 and 3E9 of a failed LAR, LSL, VERR, VERW or ARPL test, "
        "[PRM] p.8-60"),
    ("AJ", 0x29, "action"): Assumed(
        "SET_ZF: sets ZF, the exits 3E4, 3F1 and 3FA of a passed LAR, LSL, VERR, VERW or ARPL test"),
    ("AJ", 0x58, "jump"): Assumed(
        "jumps when CPL is not 0: it guards LGDT, LIDT, LLDT, LTR, LMSW, CLTS, HLT, STOREALL "
        "and LOADALL, which [PRM] allows at CPL 0 and in real mode"),
    ("BC", 0x07, "bus"): Assumed(
        "LOCK_RELEASE: closes an open locked sequence without a transfer, 4AF after a failed "
        "descriptor test"),
    ("BC", 0x1D, "bus"): Assumed("{0B} followed by M_RD in one word, 4AC of the descriptor load"),
    ("BC", 0x17, "bus"): Assumed(
        "M_RD_PROBE: a memory read whose limit violation runs no cycle and raises the event of "
        "event ROM row 6 (entry 3E5), the descriptor reads 3DA and 3DC of LAR, LSL, VERR and "
        "VERW. 3DA and 3DC are the only BC 17 words, and only the event ROM reaches 3E5, whose "
        "path restarts the fetch at IP_NEXT and ends in CLEAR_ZF at 3E9; [PRM] p.8-60 'Selector "
        "operands cannot cause protection exceptions'. The entry clock follows the timing of a "
        "failed LIMIT_CHECK, fitted to D8: the next clock discards its word and the entry word "
        "runs in the clock after"),
    ("BC", 0x0D, "bus"): Assumed("no bus action"),
    ("BC", 0x0A, "bus"): Verified(ESCAPE_FILES),
    ("BC", 0x05, "bus"): Verified(ESCAPE_FILES),
    ("BC", 0x06, "bus"): Assumed(
        "LIMIT_CHECK_WR: LIMIT_CHECK for a write. The ESC forms that store to memory take 2A4 and "
        "2A5 in the place of 295 and 296, and [PRM] gives them the faults of a write"),
    ("AJ", 0x1B, "single pass"): Assumed(
        "task switch words 484, 485: they shift CS bits 1 and 0 into X2 bits 15 and 14, one bit "
        "above the DPL field that test 27 reads at 487; the signed form is open"),
    ("AJ", 0x1D, "alu"): Assumed("DIV_LAST: unsigned trial in D4, signed trial untested"),
    ("AJ", 0x1F, "alu"): Assumed("DIV_STEP: unsigned trial in D4, signed trial untested"),
    ("AJ", 0x18, "alu"): Assumed("first IDIV pass: latches the operand signs, no quotient bit"),
    ("AJ", 0x19, "alu"): Assumed("IDIV zero correction of a zero remainder"),
    ("AJ", 0x1A, "alu"): Assumed("IDIV quotient sign and quotient range check"),
    ("RS", 0x1C, "operand"): Assumed("REG_OP0 on the R bus, read only by DIV and IDIV"),
    ("MD", 0x30, "address"): Verified(STRING_FILES),
    ("MD", 0x06, "register"): Verified(SOURCE_STRING_FILES),
    ("MD", 0x07, "register"): Verified(STRING_FILES),
    ("MS", 0x02, "source"): Verified(IN_DX_FILES + OUTPUT_STRING_FILES),
    ("MS", 0x06, "source"): Verified(SOURCE_STRING_FILES),
    ("MS", 0x07, "source"): Verified(STRING_FILES),
    ("CT", 0x10, "control"): Verified(ALL_STRING_FILES),
    ("CT", 0x10, "interrupt"): Assumed(
        "interrupt test of the string exits 15F, 174, 18D, 19D, 1AC, 325 and 335: the RNI fires "
        "without a pending NMI, INTR or armed single step trap, else the next two words write "
        "the IP of the first byte and end the instruction, [PRM] p.B-93 REP. The trap counts as "
        "an internal interrupt, [PRM] p.9-14; no suite test holds a pending interrupt or TF"),
    ("CT", 0x15, "address"): Verified(STRING_FILES + LOAD_STRING_FILES),
    ("AJ", 0x05, "alu"): Verified(ALL_STRING_FILES),
    ("AJ", 0x0D, "alu"): Verified(STRING_FILES),
    ("AJ", 0x2E, "action"): Verified(ALL_STRING_FILES),
    ("AJ", 0x34, "action"): Verified(ALL_STRING_FILES),
    ("AJ", 0x4B, "condition"): Verified(STRING_FILES),
    ("AJ", 0x4B, "interrupt"): Assumed(
        "exit of the loop on a pending NMI, INTR or armed single step trap, [PRM] p.B-93 and "
        "p.9-14: no suite test holds one"),
    ("AJ", 0x47, "condition"): Verified(LOAD_STRING_FILES + OUTPUT_STRING_FILES),
    ("AJ", 0x47, "interrupt"): Assumed(
        "exit of the loop on a pending NMI, INTR or armed single step trap, [PRM] p.B-93 and "
        "p.9-14: no suite test holds one"),
    ("AJ", 0x45, "after count step"): Verified(OUTPUT_STRING_FILES),
    ("AJ", 0x44, "after count step"): Assumed(
        "JCNTZ after COUNT_STEP in word 1A9 of REP STOS: no passing file executes it"),
    ("BC", 0x11, "bus"): Verified(IN_FILES),
    ("BC", 0x12, "bus"): Verified(OUTPUT_STRING_FILES),
    ("BC", 0x1A, "bus"): Verified(OUTPUT_FILES),
    ("MS", 0x17, "source"): Assumed("MSW: SMSW and the input of the processor extension tests"),
    ("MS", 0x3A, "source"): Verified(ESCAPE_FILES),
    ("MD", 0x2C, "register"): Assumed("{2C}: no effect without an operand transfer of the data channel"),
    ("MD", 0x35, "register"): Assumed("{35} of a DESC_WR word: no effect without an operand transfer"),
    ("RS", 0x19, "internal"): Assumed("{19}: the value reaches only the descriptor field {27}"),
    ("RS", 0x23, "descriptor"): Assumed("{23}: no effect without an operand transfer of the data channel"),
    ("RS", 0x27, "descriptor"): Assumed("{27}: no effect without an operand transfer of the data channel"),
    ("AJ", 0x6B, "protection test"): Assumed(
        "PTGEN: a test of PLA03; every test passes with the MSW FFF0 of the suite, the fault "
        "redirect is untested"),
    ("AJ", 0x6E, "protection test"): Assumed("PTSELE: a test of PLA03"),
    ("AJ", 0x69, "protection test"): Assumed("PTEXEC: a test of PLA03"),
    ("AJ", 0x68, "protection test"): Assumed(
        "PTOVRR: a test of PLA03 whose number ORs the SELECT latch into the RS field"),
    ("RS", 0x28, "protection test"): Assumed(
        "ESC test of the memory forms: 2D5 on EM or TS, else 289 or 28A by C15"),
    ("RS", 0x29, "protection test"): Assumed("ESC test of the register forms: 2D5 on EM or TS"),
    ("RS", 0x2A, "protection test"): Assumed("WAIT test: 2D5 on MP and TS"),
    ("RS", 0x00, "protection test"): Assumed("selector test of JMP far: 5D1 on a null selector"),
    ("RS", 0x09, "protection test"): Assumed(
        "selector test of the segment loads: 359 on a null selector for ES and DS, 5D1 on a "
        "null selector or an RPL other than CPL for SS"),
    ("RS", 0x2F, "protection test"): Assumed("{2F}: no input and no redirect"),
    ("RS", 0x10, "protection test"): Assumed(
        "descriptor test of a load: 4B1 on a valid descriptor (4B2 for LLDT), else a fault "
        "entry; the outputs Q1 to Q3 of the firing terms mark the AR word on the M bus, and 4B1 "
        "writes it back"),
    ("RS", 0x24, "protection test"): Assumed(
        "RPL_FROM_CPL: the test value with the RPL replaced by CPL, [PRM] JMP"),
    ("RS", 0x2B, "protection test"): Assumed(
        "fault class test of the fault dispatch 5C4: 5C6, 5D1, 5D7 or 5CC by the class"),
    ("RS", 0x0F, "protection test"): Assumed("{0F}: redirects to the #GP(0) entry 5C6"),
    ("AJ", 0x4E, "condition"): Assumed("BUSY# is inactive in every test of the suite"),
    ("AJ", 0x5E, "condition"): Assumed("ERROR# is inactive in every test of the suite"),
    ("AJ", 0x5F, "condition"): Assumed(
        "JNINTR: jumps without a pending NMI or an INTR with IF set; the single step trap does "
        "not count. Reset word 00D and the loops of the BUSY# wait"),
    ("CT", 0x07, "control"): Assumed(
        "UNBLOCK_NMI: ends the NMI mask of the NMI entry. Word 25F of IRET is the only CT 07 "
        "word, and [PRM] p.9-3 masks NMI until the next IRET"),
    ("CT", 0x18, "inhibit"): Assumed(
        "the RNI of a load of SS blocks NMI, INTR and the single step trap at the end of the "
        "instruction, [PRM] p.8-73 and p.8-83; the gate on SS is assumed"),
    ("CT", 0x1D, "inhibit"): Assumed(
        "the RNI of a load of SS blocks NMI, INTR and the single step trap at the end of the "
        "instruction, [PRM] p.8-73 and p.8-83; the gate on SS is assumed"),
    ("BC", 0x10, "bus"): Assumed(
        "INTA: an interrupt acknowledge cycle at the address of the address unit, locked while "
        "the lock is open, [HAR] p.37 Figure 29; the vector is the low byte of the second cycle. "
        "BHE inactive is assumed"),
    ("AJ", 0x12, "alu"): Assumed("{12}: the result reaches only {2C}, the flags stay"),
    ("AJ", 0x2B, "action"): Assumed("{2B}: no effect"),
    ("AJ", 0x31, "action"): Assumed(
        "condition latch 1 of the ESC register forms; the D8 register forms jump at 29B on the "
        "greater result of 2B6 as well"),
    ("AJ", 0x33, "action"): Assumed(
        "condition latch 3: the interrupt entry 541 sets it for every interrupt and exception"),
    ("AJ", 0x21, "action"): Assumed(
        "SET_NT: sets NT in the incoming FLAGS of CALL and INT at 47C, [PRM] Table 8-2, and "
        "restores NT at 572 after the task return stores the cleared copy"),
    ("AJ", 0x25, "action"): Assumed("SET_TS: sets TS in MSW at 48B of every task switch, [PRM]"),
    ("AJ", 0x24, "action"): Assumed("{24} of 427 at the end of the STOREALL stores: no effect"),
    ("AJ", 0x26, "action"): Assumed("{26} of the LOADALL word 444: no effect"),
    ("AJ", 0x27, "action"): Assumed("{27} of 412 and 415 at the start of STOREALL: no effect"),
    ("RS", 0x37, "descriptor"): Assumed(
        "{37} of 412, 415 and 42B at the start of STOREALL and LOADALL: no effect"),
    ("RS", "indexed", "descriptor"): Assumed(
        "INDEXED_CACHE of LOADALL: the cache field 17 minus the count in the bank layout, ES.LOWER "
        "at count 17 to TR.LIMIT at count 0, written with the raw value in both modes; STOREALL "
        "falls through into LOADALL, which then restores the stored caches"),
    ("RS", "indexed", "internal"): Assumed(
        "BIU_READ INDEXED_CACHE of STOREALL: the field of the count after the COUNT_STEP of the "
        "same word, ES.LOWER at 0836 to TR.LIMIT at 0864 for the counts 17 to 0"),
    ("CT", 0x09, "address"): Assumed(
        "ADDR_ADD_STEP: the M bus value plus the second input buffer, the next STOREALL address "
        "after the address that 41D reads"),
    ("RS", 0x2C, "protection test"): Assumed(
        "DS test of LOADALL: no redirect; the core does not model the outputs of its columns "
        "089 to 091"),
    ("RS", 0x2D, "protection test"): Assumed(
        "ES test of LOADALL: no redirect; the core does not model the outputs of its columns "
        "048 to 050"),
    ("AJ", 0x4C, "condition"): Assumed(
        "condition latches 2 and 3, set together by the exception entry 53C to 541 and by the "
        "INTR entry 238 that continues at 53D: 45F stores the IP of the interrupted "
        "instruction, else IP_NEXT, as 558 and 560 push them"),
    ("AJ", 0x4D, "condition"): Assumed(
        "JSTSKL: neither condition latch 2 (CALL 4D8, exceptions 53C) nor latch 3 (541) is set: "
        "JMP and IRET skip the back link at 46F and clear the old busy bit at 479, [PRM] Table "
        "8-2"),
    ("RS", 0x04, "protection test"): Assumed(
        "DS selector test of the task switch: 4BD skips the load of a null selector"),
    ("RS", 0x05, "protection test"): Assumed(
        "LDT selector test of the task switch: 5D1 for TI set, 4BD skips the load of a null "
        "selector"),
    ("RS", 0x06, "protection test"): Assumed(
        "ES selector test of the task switch: 4BD skips the load of a null selector"),
    ("RS", 0x30, "protection test"): Assumed(
        "descriptor test of VERR, VERW and the task gate: with TR latched, test 37 at 4CD "
        "redirects an available TSS to 469 with Q2 and Q3, which mark it busy"),
    ("AJ", 0x35, "action"): Assumed("condition latch 5: no test sets it"),
    ("AJ", 0x51, "condition"): Assumed(
        "greater result or condition latch 1: BOUND (62) and the ESC words 29B and 2CD"),
    ("AJ", 0x53, "condition"): Assumed("condition latch 3: the not taken exit of 293 in D8"),
    ("AJ", 0x55, "condition"): Assumed("condition latch 5: the not taken exit of 297 in D8"),
    ("AJ", 0x20, "action"): Assumed(
        "CLEAR_NT: clears NT at the end of the interrupt and trap gate entry, [PRM] INT"),
    ("AJ", 0x2F, "action"): Assumed(
        "CLEAR_LATCH5: the exception path word 545 clears the latch of the trap gate before the "
        "gate test sets it at 54C. Every exception and every fault inside a delivery passes 545, "
        "and no word between 545 and 54C reads latch 5. AJ 2F relates to SET_LATCH5 (35) as {2E} "
        "to COUNT_REC_EN (34)"),
    ("AJ", 0x32, "action"): Assumed(
        "condition latch 2: the exception entry 53C sets it, INT n, INT 3 and INTO enter at 53D "
        "and 53E without it"),
    ("AJ", 0x52, "condition"): Assumed(
        "condition latch 2 clear: the software interrupt paths of 543 and 556 and the error code "
        "without the EXT bit at 5E9, [PRM] INT"),
    ("AJ", 0x57, "condition"): Assumed(
        "JERRC: the error code flag is set, and 558 continues with the push of X4 at 568"),
    ("AJ", 0x6F, "protection test"): Assumed("PTF: a test of PLA03 on the AR word of a gate"),
    ("RS", 0x20, "protection test"): Assumed(
        "TST_IDT, the gate test of the exceptions: 54D for an interrupt gate, 54C for a trap "
        "gate, 4C7 for a task gate and 5F6 for a gate that is not present"),
    ("RS", 0x21, "protection test"): Assumed(
        "TST_IDT_PRIV, the gate test of INT n, INT 3 and INTO: the redirects of TST_IDT when the "
        "gate DPL is at least CPL, else none"),
    ("AJ", 0x6C, "protection test"): Assumed(
        "CHECK_DS: a test of PLA03 on the DS cache at the CPL of the outer return"),
    ("AJ", 0x6D, "protection test"): Assumed(
        "CHECK_ES: a test of PLA03 on the ES cache at the CPL of the outer return"),
    ("RS", 0x22, "protection test"): Assumed(
        "DS test of the outer return: 5A1 replaces the DS null of 5A0 when DS is valid at the "
        "new CPL, [PRM] RETF"),
    ("RS", 0x23, "protection test"): Assumed(
        "ES test of the outer return: 5A5 replaces the ES null of 5A4 when ES is valid at the "
        "new CPL, [PRM] RETF"),
    ("RS", 0x38, "protection test"): Assumed(
        "gate test of JMP far: 4C1 for a call gate, 4C7 for a task gate, 465 for an available "
        "TSS with Q2 and Q3, which mark it busy, 5F2 and 5F0 for those not present, [PRM] JMP"),
    ("RS", 0x39, "protection test"): Assumed(
        "gate test of CALL far: 4C4 for a call gate, else the redirects of the JMP test, [PRM] "
        "CALL"),
    ("RS", 0x25, "protection test"): Assumed(
        "RPL_FROM_DPL: X1 with the RPL replaced by its DPL, the TSS stack slot of 4F8"),
    ("RS", 0x03, "protection test"): Assumed(
        "stack selector test: 5D1 on a null selector or an RPL other than the RPL latch, [PRM] "
        "CALL and RETF"),
    ("RS", 0x27, "protection test"): Assumed(
        "LOAD_CPL: column 027 drives Q1 and Q4, which load CPL from the DPL of X1"),
    ("AJ", 0x5B, "condition"): Assumed(
        "JNT of the protected mode IRET at 57A: taken with NT set to 56A, the start of the "
        "TSS save of a task switch"),
}

GENERAL_REGISTERS = ("Ax", "Cx", "Dx", "Bx", "Sp", "Bp", "Si", "Di")
INTERNAL_REGISTERS = {
    0x10: "X9",
    0x11: "X8",
    0x12: "X7",
    0x13: "X6",
    0x14: "X5",
    0x15: "X4",
    0x16: "X3",
    0x18: "X2",
    0x19: "X1",
    0x1A: "X0",
}
SEGMENT_REGISTERS = {0x08: "Es", 0x09: "Cs", 0x0A: "Ss", 0x0B: "Ds"}

# M-bus sources: value -> (Rust expression of MBusSource, mnemonic).
M_SOURCES = {}
for index, name in enumerate(GENERAL_REGISTERS):
    M_SOURCES[index] = ("MBusSource::Register(Register::%s)" % name, name.upper())
for value, name in INTERNAL_REGISTERS.items():
    M_SOURCES[value] = ("MBusSource::Register(Register::%s)" % name, name)
for value, name in SEGMENT_REGISTERS.items():
    M_SOURCES[value] = ("MBusSource::Selector(SegmentRegister::%s)" % name, name.upper())
M_SOURCES.update(
    {
        0x0C: ("MBusSource::LocalTableSelector", "LDTR"),
        0x0D: ("MBusSource::InstructionPointer", "IP"),
        0x0E: ("MBusSource::Flags", "FLAGS"),
        0x0F: ("MBusSource::TaskRegisterSelector", "TR"),
        0x1B: ("MBusSource::SelectorIndex", "SELECTOR"),
        0x1D: ("MBusSource::Zero", "ZERO"),
        0x1F: ("MBusSource::Ones", "ONES"),
        0x20: ("MBusSource::Register(Register::Al)", "AL"),
        0x24: ("MBusSource::Register(Register::Ah)", "AH"),
        0x2A: ("MBusSource::Sigma", "SIGMA"),
        0x2B: ("MBusSource::SignResult", "SIGN_RESULT"),
        0x2C: ("MBusSource::InstructionData", "INST_DATA"),
        0x2D: ("MBusSource::CountTemporary", "COUNT_TMP"),
        0x2E: ("MBusSource::NextInstructionPointer", "IP_NEXT"),
        0x17: ("MBusSource::MachineStatus", "MSW"),
        0x30: ("MBusSource::OperandRead", "OPR_R"),
        0x35: ("MBusSource::BusUnitData", "BIU_DATA"),
        0x3A: ("MBusSource::OperandSegmentSelector", "EA_SEG"),
        0x3B: ("MBusSource::BaseIndexSum", "EA_INPUT"),
        0x3C: ("MBusSource::IndexedRegister", "INDEXED_REG"),
        0x3D: ("MBusSource::SegmentOperand", "SEG_OP"),
        0x3E: ("MBusSource::RegisterOperand0", "REG_OP0"),
        0x3F: ("MBusSource::RegisterOperand1", "REG_OP1"),
    }
)
# M-bus sources that hold one byte. An address control fed by one makes the transfer a byte.
BYTE_SOURCES = (0x20, 0x24)
EFFECTIVE_ADDRESS_SOURCE = 0x3B

# M-bus register destinations: value -> (Rust expression of MBusDestination, mnemonic).
M_DESTINATIONS = {}
for index, name in enumerate(GENERAL_REGISTERS):
    M_DESTINATIONS[index] = ("MBusDestination::Register(Register::%s)" % name, name.upper())
for value, name in INTERNAL_REGISTERS.items():
    M_DESTINATIONS[value] = ("MBusDestination::Register(Register::%s)" % name, name)
M_DESTINATIONS.update(
    {
        0x08: ("MBusDestination::Selector(SegmentRegister::Es)", "ES"),
        0x09: ("MBusDestination::Selector(SegmentRegister::Cs)", "CS"),
        0x0A: ("MBusDestination::Selector(SegmentRegister::Ss)", "SS"),
        0x0B: ("MBusDestination::Selector(SegmentRegister::Ds)", "DS"),
        0x0C: ("MBusDestination::LocalTableSelector", "LDTR"),
        0x0D: ("MBusDestination::InstructionPointer", "IP"),
        0x0E: ("MBusDestination::Flags", "FLAGS"),
        0x0F: ("MBusDestination::TaskRegisterSelector", "TR"),
        0x17: ("MBusDestination::MachineStatus", "MSW"),
        0x1B: ("MBusDestination::SelectorLatch", "SELECTOR"),
        0x1C: ("MBusDestination::Register(Register::AdjustTemporary)", "TMP1C"),
        0x20: ("MBusDestination::Register(Register::Al)", "AL"),
        0x24: ("MBusDestination::Register(Register::Ah)", "AH"),
        0x2A: ("MBusDestination::SegmentOperand", "SEG_OP"),
        0x2D: ("MBusDestination::CountTemporary", "COUNT_TMP"),
        0x2E: ("MBusDestination::FlagsLow", "FLAGS_LOW"),
        0x2F: ("MBusDestination::OperandWrite", "OPR_W"),
        0x3C: ("MBusDestination::IndexedRegister", "INDEXED_REG"),
        0x3D: ("MBusDestination::ShiftCount", "COUNT_LOAD"),
        0x3E: ("MBusDestination::RegisterOperand1", "REG_OP1"),
        0x3F: ("MBusDestination::RegisterOperand0", "REG_OP0"),
    }
)
# Number of M-bus registers that INDEXED_REG reaches: the count register gives the MS or MD
# value, from 00 (AX) to 1A (X0).
INDEXED_REGISTER_COUNT = 0x1B

# M-bus destinations without an effect in real mode: value -> mnemonic.
INERT_DESTINATIONS = {0x2C: "{2C}", 0x31: "{31}", 0x35: "{35}"}
# M-bus destinations that flush the outstanding bus unit work: value -> mnemonic.
FLUSH_DESTINATIONS = {0x34: "FLUSH34", 0x39: "FLUSH39"}
NO_DESTINATION = 0x1F
NO_SOURCE = 0x1F
# M-bus destinations of a protection test word that load the TEST REGISTER 242 of [P484] FIG. 3:
# X1 and SELECTOR. Every test word with an operand writes one of them, except 4F3, 4EF and 59A,
# whose tests read X1.
TEST_REGISTER_DESTINATIONS = (0x19, 0x1B)

# M-bus destinations of the address unit: value -> (Rust expression of AddressBase, mnemonic).
ADDRESS_DESTINATIONS = {
    0x31: ("AddressBase::CodePointer", "CODE_PTR"),
    0x32: ("AddressBase::Stack", "OFFSET_SS"),
    0x34: ("AddressBase::Absolute", "ADDR_ABS"),
    0x35: ("AddressBase::Operand", "OFFSET_OP"),
    0x36: ("AddressBase::InterruptTable", "OFFSET_IDT"),
    0x37: ("AddressBase::DescriptorTable", "ADDR_DESC"),
    0x38: ("AddressBase::TaskState", "ADDR_TSS"),
    0x30: ("AddressBase::Extra", "OFFSET_ES"),
}

# Address controls of the Control field: value -> (mnemonic, uses M, uses R, offset template).
# An MD value outside ADDRESS_DESTINATIONS keeps the segment of the previous address, and a
# register destination among them takes the M bus as in a word without an address control.
# The template of ADDR_ADD names its second input buffer `{second}`.
ADDRESS_CONTROLS = {
    0x02: ("ADDR_ADVANCE", False, False, "self.advance_address()"),
    0x05: ("ADDR_SRC", True, False, "m_bus"),
    0x06: ("ADDR_ADD", True, True, "self.add_address(m_bus, {second})"),
    0x0A: ("ADDR_STEP", False, True, "self.step_address(r_bus)"),
    0x0E: ("ADDR_RS", False, True, "r_bus"),
    0x09: ("ADDR_ADD_STEP", True, False, "self.add_address_step(m_bus)"),
}
ADDRESS_ADD = 0x06
# Control values that add RNI_IF_TAKEN to an address control: value -> address control.
RUN_NEXT_IF_TAKEN_ADDRESS_CONTROLS = {0x15: 0x05}
# Second input buffer of ADDR_ADD when the RS field selects no R bus operand: the displacement
# field of the decoded instruction.
DISPLACEMENT_INPUT = "self.displacement_field()"

# R-bus operands outside the constant range: value -> (Rust expression of RBusSource, mnemonic).
R_OPERANDS = {
    0x00: ("RBusSource::Register(Register::Ax)", "AX"),
    0x03: ("RBusSource::Register(Register::Bx)", "BX"),
    0x04: ("RBusSource::Register(Register::Sp)", "SP"),
    0x09: ("RBusSource::DisplacementField", "IMM"),
    0x0A: ("RBusSource::Register(Register::X9)", "X9"),
    0x0B: ("RBusSource::Register(Register::X8)", "X8"),
    0x0C: ("RBusSource::Register(Register::X7)", "X7"),
    0x0E: ("RBusSource::Register(Register::X5)", "X5"),
    0x10: ("RBusSource::Register(Register::Al)", "AL"),
    0x14: ("RBusSource::Register(Register::Ah)", "AH"),
    0x1C: ("RBusSource::RegisterOperand0", "REG_OP0"),
    0x1D: ("RBusSource::RegisterOperand1", "REG_OP1"),
    0x1F: ("RBusSource::Zero", "ZERO"),
}
FIRST_CONSTANT_SELECT = 0x20
UNUSED_R_SELECT = 0x1F

# Descriptor cache banks in cache order: (Rust name of DescriptorBank, mnemonic). The bank n
# holds LOWER, UPPER and LIMIT at the RS values 20 + 4n, 21 + 4n and 22 + 4n. The microcode gives
# this RS layout: the reset words 001 to 005 write ES, DS, SS and IDTR, SGDT and SIDT select the
# banks 4 and 6, and the STOREALL loop at 41C counts the 24 fields. [P484] col. 16, l. 66 - col.
# 17, l. 6 gives the fields of a segment cache entry, and the model has no V field.
CACHE_BANKS = (
    ("Es", "ES"), ("Cs", "CS"), ("Ss", "SS"), ("Ds", "DS"), ("GlobalTable", "GDTR"),
    ("LocalTable", "LDTR"), ("InterruptTable", "IDTR"), ("TaskState", "TR"),
)
CACHE_PARTS = ("Lower", "Upper", "Limit")
FIRST_CACHE_FIELD = 0x20
# Number of segment register banks at the start of CACHE_BANKS.
SEGMENT_BANK_COUNT = 4

# Descriptor cache fields of a descriptor write: value -> (Rust expression of DescriptorField,
# mnemonic, confidence key).
DESCRIPTOR_FIELDS = {
    0x10: ("DescriptorField::Selected(CachePart::Lower)", "SELECTED.LOWER", "selected"),
    0x11: ("DescriptorField::Selected(CachePart::Upper)", "SELECTED.UPPER", "selected"),
    0x12: ("DescriptorField::Selected(CachePart::Limit)", "SELECTED.LIMIT", "selected"),
    0x18: ("DescriptorField::SegmentOperand", "SEGMENT", "segment"),
    0x23: ("DescriptorField::Inert", "{23}", 0x23),
    0x27: ("DescriptorField::Inert", "{27}", 0x27),
    0x2B: ("DescriptorField::Inert", "{2B}", 0x2B),
    0x33: ("DescriptorField::IndexedCache", "INDEXED_CACHE", "indexed"),
    0x37: ("DescriptorField::Inert", "{37}", 0x37),
}
for bank_index, (bank_name, bank_mnemonic) in enumerate(CACHE_BANKS):
    for part_index, part_name in enumerate(CACHE_PARTS):
        DESCRIPTOR_FIELDS[FIRST_CACHE_FIELD + 4 * bank_index + part_index] = (
            "DescriptorField::Bank(DescriptorBank::%s, CachePart::%s)" % (bank_name, part_name),
            "%s.%s" % (bank_mnemonic, part_name.upper()),
            "segment" if part_name == "Lower" and bank_index < SEGMENT_BANK_COUNT else "cache",
        )

# Banks of SELECT: value -> (Rust statement, mnemonic, confidence key). The latch holds the RS
# value, and SEGMENT latches the number of the SEG_OP segment register.
SELECT_BANKS = {0x18: ("self.select_segment_operand_bank();", "SEGMENT", "bank")}
for bank_index, (_, bank_mnemonic) in enumerate(CACHE_BANKS):
    SELECT_BANKS[bank_index] = ("self.select_bank(0x%02X);" % bank_index, bank_mnemonic, "bank")
SELECT_BANKS[0x0C] = ("self.select_bank(0x0C);", "{0C}", "bank")
SELECT_BANKS[0x0D] = ("self.select_bank(0x0D);", "{0D}", "call bank")
SELECT_BANKS[0x09] = ("self.select_bank(0x09);", "{09}", "gate bank")
SELECT_BANKS[0x0A] = ("self.select_bank(0x0A);", "{0A}", "stack bank")
SELECT_BANKS[0x0E] = ("self.select_bank(0x0E);", "{0E}", "new stack bank")
SELECT_BANKS[0x08] = ("self.select_bank(0x08);", "{08}", "task link bank")
# Cache bank of a SELECT latch value: latch value -> Rust name of DescriptorBank.
SELECT_LATCH_BANKS = {bank_index: bank_name for bank_index, (bank_name, _) in enumerate(CACHE_BANKS)}
SELECT_LATCH_BANKS[0x0C] = "Cs"
SELECT_LATCH_BANKS[0x0D] = "Cs"
SELECT_LATCH_BANKS[0x09] = "Cs"
SELECT_LATCH_BANKS[0x0A] = "Ss"
SELECT_LATCH_BANKS[0x0E] = "NewStack"
SELECT_LATCH_BANKS[0x08] = "TaskState"
SELECT_LATCH_VALUES = 32

# Internal fields of BIU_READ: value -> (Rust statement or None, mnemonic, confidence key).
INTERNAL_FIELDS = {
    0x3B: ("self.read_address_offset();", "ADDRESS", 0x3B),
    0x37: (None, "{37}", 0x37),
    0x19: (None, "{19}", 0x19),
    0x33: ("self.read_indexed_cache_field();", "INDEXED_CACHE", "indexed"),
    0x10: ("self.read_selected_field(CachePart::Lower);", "SELECTED.LOWER", "selected"),
    0x11: ("self.read_selected_field(CachePart::Upper);", "SELECTED.UPPER", "selected"),
    0x12: ("self.read_selected_field(CachePart::Limit);", "SELECTED.LIMIT", "selected"),
}
for bank_index, (bank_name, bank_mnemonic) in enumerate(CACHE_BANKS):
    for part_index, part_name in enumerate(CACHE_PARTS):
        INTERNAL_FIELDS[FIRST_CACHE_FIELD + 4 * bank_index + part_index] = (
            "self.read_bank_field(DescriptorBank::%s, CachePart::%s);" % (bank_name, part_name),
            "%s.%s" % (bank_mnemonic, part_name.upper()), "cache")

# ALU functions of the AluJump field and the count load from the R bus: value -> (Rust
# statement template, mnemonic, uses M, uses R). AND and ADD work on words, and every other ALU
# function works at the width of the instruction. BINARY_OP, CMP_TEST, UNARY_OP, the adjusts
# and BIT_CONTROL select their operation from the operation field and the opcode register
# field (fitted).
ALU_FUNCTIONS = {
    0x07: ("self.alu_and(m_bus, r_bus);", "AND", True, True),
    0x00: ("self.alu_binary(m_bus, r_bus, self.instruction_width());", "BINARY_OP", True, True),
    0x01: ("self.alu_unary(m_bus, self.instruction_width());", "UNARY_OP", True, False),
    0x02: ("self.alu_shift_rotate(m_bus, self.instruction_width());", "SHIFT_ROTATE", True, False),
    0x03: ("self.alu_compare_test(m_bus, r_bus, self.instruction_width());", "CMP_TEST", True, True),
    0x05: ("self.alu_string_step(m_bus, self.instruction_width());", "STRING_STEP", True, False),
    0x08: ("self.alu_add(m_bus, r_bus);", "ADD", True, True),
    0x09: ("self.alu_add_carry_to_overflow(m_bus, r_bus, self.instruction_width());",
           "ADD_CARRY_OF", True, True),
    0x0A: ("self.alu_ascii_adjust(m_bus);", "ASCII_ADJUST", True, False),
    0x0B: ("self.alu_decimal_adjust(m_bus);", "DECIMAL_ADJUST", True, False),
    0x0C: ("self.alu_subtract(m_bus, r_bus, self.instruction_width());", "SUB", True, True),
    0x0D: ("self.alu_compare(m_bus, r_bus, self.instruction_width());", "CMP", True, True),
    0x10: ("self.set_sigma(m_bus, self.instruction_width());", "PASS", True, False),
    0x11: ("self.pass_keeping_flags(r_bus);", "PASS_B", False, True),
    0x12: ("self.pass_keeping_flags(m_bus);", "{12}", True, False),
    0x14: ("self.set_sigma(m_bus << 1, self.instruction_width());", "SHL1", True, False),
    0x17: ("self.multiply_divide_flags(m_bus, self.instruction_width());", "MULDIV_FLAGS",
           True, False),
    0x18: ("self.divide_first_signed(m_bus, r_bus, self.instruction_width());", "IDIV_FIRST",
           True, True),
    0x19: ("self.divide_zero_correction(m_bus, r_bus, self.instruction_width());",
           "IDIV_ZERO_FIX", True, True),
    0x1A: ("self.quotient_sign(m_bus, self.instruction_width());", "QUOTIENT_SIGN", True,
           False),
    0x1B: ("self.multiply_step(m_bus, r_bus, self.instruction_signed(), self.instruction_width());",
           "MUL_STEP", True, True),
    0x1C: ("self.multiply_step(m_bus, r_bus, true, self.instruction_width());", "IMUL_STEP",
           True, True),
    0x1D: ("self.divide_last_step(m_bus, r_bus, self.instruction_width());", "DIV_LAST",
           True, True),
    0x1F: ("self.divide_step(m_bus, r_bus, self.instruction_width());", "DIV_STEP", True, True),
    0x3A: ("self.load_count(r_bus);", "LDCNTR", False, True),
}
# Actions of the AluJump field that leave SIGMA unchanged: value -> (Rust statement or None,
# mnemonic).
AJ_ACTIONS = {
    0x04: ("self.alu_flag_control();", "BIT_CONTROL"),
    0x3B: ("self.count_step();", "COUNT_STEP"),
    0x22: ("self.clear_flags(TRAP_FLAG);", "CLEAR_TF"),
    0x23: ("self.clear_flags(INTERRUPT_FLAG);", "CLEAR_IF"),
    0x2A: (None, "{2A}"),
    0x2B: (None, "{2B}"),
    0x2F: ("self.clear_condition_latch(5);", "CLEAR_LATCH5"),
    0x30: ("self.set_condition_latch(0);", "SET_LATCH0"),
    0x20: ("self.clear_flags(NESTED_TASK_FLAG);", "CLEAR_NT"),
    0x21: ("self.set_flags(NESTED_TASK_FLAG);", "SET_NT"),
    0x25: ("self.set_task_switched();", "SET_TS"),
    0x24: (None, "{24}"),
    0x26: (None, "{26}"),
    0x27: (None, "{27}"),
    0x2C: ("self.enter_exception();", "{2C}"),
    0x2D: ("self.enter_exception();", "{2D}"),
    0x2E: ("self.end_count_recovery();", "{2E}"),
    0x31: ("self.set_condition_latch(1);", "SET_LATCH1"),
    0x32: ("self.set_condition_latch(2);", "SET_LATCH2"),
    0x33: ("self.set_condition_latch(3);", "SET_LATCH3"),
    0x35: ("self.set_condition_latch(5);", "SET_LATCH5"),
    0x34: ("self.enable_count_recovery();", "COUNT_REC_EN"),
    0x36: ("self.enable_stack_recovery();", "STACK_REC_EN"),
    0x37: (None, "{37}"),
    0x38: ("self.end_recovery();", "END_RECOVERY"),
    0x39: ("self.set_error_code_flag();", "SET_ERROR_CODE_FLAG"),
    0x28: ("self.write_zero_flag(false);", "CLEAR_ZF"),
    0x29: ("self.write_zero_flag(true);", "SET_ZF"),
    0x60: ("self.save_test_class(0);", "PTSAV0"),
    0x61: ("self.save_test_class(1);", "PTSAV1"),
    0x62: ("self.save_test_class(2);", "PTSAV2"),
    0x63: ("self.save_test_class(3);", "PTSAV3"),
    0x67: ("self.save_test_class(7);", "PTSAV7"),
}
# Actions that read a register before the word writes it.
ACTIONS_BEFORE_WRITES = (0x36,)

# Words of the protection test PLA (PLA03): AJ value -> (mnemonic, numbering). The test number
# of a "fixed" word is its RS field. A "bank" word ORs the SELECT latch into the RS field: JMP far
# latches {0C} and tests 1C, MOV DS latches 03 and tests 13. [P484] FIG. 3 feeds the TEST PLA
# 240 from the TEST REGISTER 242, which the M bus and IMM load, and from the PRIVILEGE LEVEL
# LOGIC 246.
PROTECTION_TEST_WORDS = {
    0x68: ("PTOVRR", "bank"),
    0x69: ("PTEXEC", "fixed"),
    0x6A: ("PT6A", "fixed"),
    0x6B: ("PTGEN", "fixed"),
    0x6C: ("CHECK_DS", "fixed"),
    0x6D: ("CHECK_ES", "fixed"),
    0x6E: ("PTSELE", "fixed"),
    0x6F: ("PTF", "fixed"),
}
# Tests of the protection test words: (AJ value, RS value) -> (Rust expression of TestInputs,
# Rust expression of TestEffect, mnemonic). The inputs name the source of C6 to C15.
PROTECTION_TESTS = {
    (0x6B, 0x28): ("TestInputs::MachineStatus", "TestEffect::None", "TST_ESC28"),
    (0x6B, 0x29): ("TestInputs::MachineStatus", "TestEffect::None", "TST_ESC"),
    (0x6B, 0x2A): ("TestInputs::MachineStatus", "TestEffect::None", "TST_WAIT"),
    (0x6E, 0x00): ("TestInputs::Selector", "TestEffect::None", "TST_SEL_CS"),
    (0x6E, 0x09): ("TestInputs::Selector", "TestEffect::None", "TST_SEL_SEG"),
    (0x6E, 0x0A): ("TestInputs::Selector", "TestEffect::None", "TST_SEL_LDS"),
    (0x6E, 0x07): ("TestInputs::Selector", "TestEffect::None", "TST_SEL_LDT"),
    (0x6E, 0x02): ("TestInputs::Selector", "TestEffect::None", "TST_SEL_RET"),
    (0x6E, 0x01): ("TestInputs::Selector", "TestEffect::None", "TST_SEL_TR"),
    (0x6E, 0x04): ("TestInputs::Selector", "TestEffect::None", "TST_SEL_TASK_DS"),
    (0x6E, 0x05): ("TestInputs::Selector", "TestEffect::None", "TST_SEL_TASK_LDT"),
    (0x6E, 0x06): ("TestInputs::Selector", "TestEffect::None", "TST_SEL_TASK_ES"),
    (0x6E, 0x2E): ("TestInputs::Selector", "TestEffect::None", "TST_RPL_SOURCE"),
    (0x6A, 0x08): ("TestInputs::RequestedPrivilege", "TestEffect::None", "TST_SEL_VERIFY"),
    (0x6A, 0x26): ("TestInputs::RequestedPrivilege", "TestEffect::RaiseRpl", "TST_RPL"),
    (0x68, 0x30): ("TestInputs::AccessRights", "TestEffect::MarkDescriptor", "TST_VERIFY"),
    (0x6E, 0x0B): ("TestInputs::Selector", "TestEffect::None", "TST_SEL_LES"),
    (0x6E, 0x2F): ("TestInputs::Nothing", "TestEffect::None", "{2F}"),
    (0x68, 0x10): ("TestInputs::AccessRights", "TestEffect::MarkDescriptor", "TST_LOAD"),
    (0x69, 0x0F): ("TestInputs::Nothing", "TestEffect::None", "TST_GP"),
    (0x69, 0x24): ("TestInputs::Nothing", "TestEffect::RplFromCpl", "RPL_FROM_CPL"),
    (0x69, 0x2B): ("TestInputs::FaultClass", "TestEffect::None", "TST_FAULT"),
    (0x69, 0x27): ("TestInputs::Nothing", "TestEffect::None", "LOAD_CPL"),
    (0x69, 0x2C): ("TestInputs::AccessRights", "TestEffect::None", "TST_LOADALL_DS"),
    (0x69, 0x2D): ("TestInputs::AccessRights", "TestEffect::None", "TST_LOADALL_ES"),
    (0x69, 0x25): ("TestInputs::Nothing", "TestEffect::RplFromDpl", "RPL_FROM_DPL"),
    (0x69, 0x38): ("TestInputs::CallGate", "TestEffect::MarkDescriptor", "TST_GATE_JMP"),
    (0x69, 0x39): ("TestInputs::CallGate", "TestEffect::MarkDescriptor", "TST_GATE_CALL"),
    (0x6A, 0x03): ("TestInputs::RequestedPrivilege", "TestEffect::None", "TST_SEL_STACK"),
    (0x6C, 0x22): ("TestInputs::DataSegment(DescriptorBank::Ds)", "TestEffect::None", "TST_DS"),
    (0x6D, 0x23): ("TestInputs::DataSegment(DescriptorBank::Es)", "TestEffect::None", "TST_ES"),
    (0x6A, 0x2F): ("TestInputs::Nothing", "TestEffect::None", "{2F}"),
    (0x6F, 0x20): ("TestInputs::Gate", "TestEffect::None", "TST_IDT"),
    (0x6F, 0x21): ("TestInputs::Gate", "TestEffect::None", "TST_IDT_PRIV"),
}
# Meaning of the inputs of PLA03: (inputs, source, meaning, confidence or None for an open
# point). The open point entries list the inputs without a meaning. A term that tests an input
# without a meaning stops the core when its other inputs match. The test value is the M bus value
# of a test word that writes X1 or SELECTOR, else X1.
PROTECTION_INPUTS = (
    ("C0-C5", "every source", "test number, bit i on Ci",
     Assumed("the reverse of the upstream bit order; it gives the redirects of the ESC, WAIT and "
             "descriptor load routines")),
    ("C6, C7, C8", "MachineStatus", "MP, EM and TS of the test value, complemented",
     Assumed("[PRM] p.8-10 and p.10-5: ESC faults on EM or TS, WAIT on MP and TS")),
    ("C15", "MachineStatus", "the segment of the memory operand is an expand down data segment",
     Assumed("together with the redirect delay of 4 words; the columns 100 and 101 differ only in "
             "C15. The passed test of 272, 276 and 27A reaches 289 in their fourth word with C15 "
             "clear. 289 loads the segment limit into X8 as the last offset of the operand, and "
             "C15 set skips it and keeps the FFFF of an expand down segment, [PRM] p.7-7")),
    ("C6-C10", "AccessRights", "AR bits 0 to 4 (A, R/W, C/ED, E, S) of the test value high byte, "
     "complemented",
     Assumed("[PRM] descriptor rules; the LLDT and LTR columns of 15 and 17 match the types 2 and "
             "1")),
    ("C11", "AccessRights", "AR bit 7 (P)", Assumed("[PRM] not present faults")),
    ("C14", "AccessRights, class 0 and 1", "RPL of the selector latch equals CPL",
     Assumed("[PRM] MOV SS")),
    ("C15", "AccessRights, class 0", "SS bank: DPL differs from CPL; other banks: DPL below "
     "the greater of CPL and RPL", Assumed("[PRM] MOV Sreg; the greater of CPL and RPL is the "
                                           "EPL of [P484] col. 32, l. 15-18")),
    ("C15", "AccessRights, class 1", "DPL below the greater of CPL and RPL",
     Assumed("[PRM] LDS, LES, LAR, LSL, VERR and VERW; LSL latches the SS bank for its test "
             "number 32, and the SS rule of class 0 would reject the segments of DPL 3 at CPL 0 "
             "that [PRM] LSL accepts")),
    ("C14", "AccessRights, class 3", "DPL equals RPL", Assumed("[PRM] RETF")),
    ("C15", "AccessRights, class 3", "DPL above RPL", Assumed("[PRM] RETF")),
    ("C13", "AccessRights, class 7", "RPL of the selector latch above CPL",
     Assumed("[PRM] JMP far")),
    ("C14", "AccessRights, class 7", "DPL equals CPL", Assumed("[PRM] JMP far")),
    ("C15", "AccessRights, class 7", "DPL above CPL", Assumed("[PRM] JMP far")),
    ("C9", "Selector", "the SELECT latch names a bank other than SS",
     Assumed("[PRM] MOV Sreg: a null selector faults only for SS")),
    ("C10", "Selector", "TI of the test value, complemented",
     Assumed("[PRM] LLDT and LTR: a selector with TI set faults")),
    ("C11", "Selector", "null selector: index and TI of the test value 0",
     Assumed("[PRM] null selectors")),
    ("C14", "Selector", "RPL of the test value equals CPL",
     Assumed("[PRM] MOV SS and RETF")),
    ("C15", "Selector", "RPL of the test value below CPL",
     Assumed("[PRM] RETF: RPL below CPL faults (column 095), RPL above CPL returns to an outer "
             "level (column 093)")),
    ("RPL latch", "Selector", "a Selector test whose firing terms drive Q3 latches the RPL of "
     "the test value",
     Assumed("ARPL: 3EB latches the RPL of the source, and 3EE compares the destination; the "
             "LDT test 05 of the task switch at 48E drives no Q3 and keeps the CS RPL of test 2E "
             "for the SS test 03 at 491")),
    ("C11", "RequestedPrivilege", "null selector: index and TI of the test value 0",
     Assumed("[PRM] LAR, LSL, VERR and VERW of a null selector give ZF 0")),
    ("C14", "RequestedPrivilege", "RPL of the test value equals the RPL latch",
     Assumed("[PRM] ARPL; column 103 needs C14 clear with C15 set")),
    ("C15", "RequestedPrivilege", "RPL of the test value below the RPL latch",
     Assumed("[PRM] ARPL: the passed test adjusts the RPL and sets ZF")),
    ("C6-C10", "Gate", "AR bits 0 to 4 of the test value high byte, complemented",
     Assumed("[PRM] INT; the columns of the tests 20 and 21 match the gate types 5, 6 and 7")),
    ("C11", "Gate", "AR bit 7 (P)", Assumed("[PRM] INT: #NP of a gate that is not present")),
    ("C15", "Gate", "DPL of the gate below CPL",
     Assumed("[PRM] INT: INT n faults on a gate DPL below CPL, and the exception columns of test "
             "20 match both values")),
    ("C6-C11", "CallGate", "AR bits 0 to 4 and 7 of the test value high byte, as for "
     "AccessRights", Assumed("[PRM] CALL and JMP; the columns of the tests 38 and 39 match the "
                             "gate type 4")),
    ("C15", "CallGate", "DPL of the gate below the greater of CPL and the RPL of the selector "
     "latch", Assumed("[PRM] CALL and JMP: #GP(gate selector) for a gate DPL below CPL or RPL")),
    ("C15", "DataSegment", "the cache of DS or ES holds a data or non-conforming code segment "
     "with a DPL below the greater of CPL and the RPL of its selector",
     Assumed("[PRM] RETF and IRET to an outer level load a null selector into such a register")),
    ("RPL latch", "effects RaiseRpl, RplFromCpl and RplFromDpl", "the RPL that the effect "
     "writes into X1", Assumed("the stack selector test 03 at 502 compares the RPL of the TSS "
                               "stack selector with the new CPL that test 25 at 4F3 writes")),
    ("C6-C9, C11", "FaultClass", "class of the last address unit fault: segment C11, stack C6 "
     "and C8, descriptor table C7, interrupt table C6",
     Assumed("[PRM] #GP(0), #SS(0) and #GP(selector) of the violations")),
    ("C9-C14", "MachineStatus", "unknown", None),
    ("C12", "AccessRights", "unknown", None),
    ("C13", "AccessRights, class 0 and 1", "unknown", None),
    ("C13-C15", "AccessRights, classes other than 0, 1, 3 and 7", "unknown", None),
    ("C13", "AccessRights, class 3", "unknown", None),
    ("C6-C10, C12, C13", "RequestedPrivilege", "unknown", None),
    ("C6-C8, C12, C13", "Selector", "unknown", None),
    ("C10, C12-C15", "FaultClass", "unknown", None),
    ("C12-C14", "Gate", "unknown", None),
    ("C12-C14", "CallGate", "unknown", None),
    ("C6-C14", "DataSegment", "unknown", None),
    ("C6-C15", "Nothing", "unknown", None),
)
# Meaning of the outputs of PLA03: (outputs, meaning, confidence or None for an open point).
PROTECTION_OUTPUTS = (
    ("Q1-Q3", "mark of the descriptor at a test with MarkDescriptor: Q1 the accessed bit, Q2 "
     "and Q3 without Q1 the busy bit", Assumed(
         "Q1 is set in every pass column to 4B1 of a segment load (011, 013, 038, 040, 042, 055, "
         "056, 087, 088, 092, 106, 108 and 110); the LTR column 026 drives Q2 and Q3 without "
         "Q1, and the LLDT column 051 drives none")),
    ("Q0", "protection violation: the second violation of an instruction enters the double "
     "fault entry and the third the shutdown entry in place of the redirect",
     Assumed("[P849] col. 8, l. 39-40 gives the shutdown at the third protection violation of an "
             "instruction; Q0 is set in the fault columns and clear in the continuation columns "
             "and in the columns of the exception 7")),
    ("Q1-Q4", "Q1 and Q4 with Q2 and Q3 clear: load CPL from the DPL of the test value",
     Assumed("the columns 027 (test 27 at 487, 59A and 5DA), 087 (test 1E of the new stack load "
             "of an inner transfer) and 088 (test 12 of MOV SS) drive these outputs; the stack "
             "DPL equals the new CPL in [PRM] CALL, INT, RETF and IRET, and column 092 of the "
             "outer stack test 1A lacks Q4")),
    ("Q4", "other combinations, and Q3 of column 059: unknown, without an effect in the model",
     None),
    ("Q5", "redirect enable of all firing terms",
     Assumed("set in every column with a redirect address except column 074, whose address "
             "bit 001 turns the target 54C of column 073 into 54D for an interrupt gate")),
    ("Q6-Q16", "redirect address, Q6 most significant, the OR of all firing terms",
     Assumed("the addresses carry the upstream labels of the fault and load entries")),
)

# Conditional short jumps: value -> (Rust condition expression, mnemonic).
JUMP_CONDITIONS = {
    0x40: ("!self.sigma_zero()", "JNZ_SIGMA"),
    0x41: ("!self.instruction_condition()", "JNCOND"),
    0x42: ("self.sigma_zero()", "JZ_SIGMA"),
    0x43: ("self.loop_exit_condition()", "JLOOPX"),
    0x44: ("self.count_is(0)", "JCNTZ"),
    0x45: ("!self.count_is(0)", "JCNTNZ"),
    0x47: ("!self.count_is(0) && !self.string_event_pending()", "JCNZNI"),
    0x48: ("self.count_is(1)", "JCNT1"),
    0x49: ("!self.count_is(1)", "JCNTN1"),
    0x4A: ("!self.count_is(2)", "JCNTN2"),
    0x4B: ("self.repeat_continues() && !self.string_event_pending()", "JLOOPNI"),
    0x4C: ("self.condition_latch(2) && self.condition_latch(3)", "JEXCEPTION"),
    0x4D: ("!self.condition_latch(2) && !self.condition_latch(3)", "JSTSKL"),
    0x50: ("self.sigma_less() || self.condition_latch(0)", "JL_OR_LATCH0"),
    0x51: ("self.sigma_greater() || self.condition_latch(1)", "JG_OR_LATCH1"),
    0x53: ("self.condition_latch(3)", "JLATCH3"),
    0x55: ("self.condition_latch(5)", "JLATCH5"),
    0x52: ("!self.condition_latch(2)", "JNLATCH2"),
    0x57: ("self.error_code_flag()", "JERRC"),
    0x4E: ("!self.extension_busy()", "JNBUSY"),
    0x5E: ("self.extension_error()", "JERROR"),
    0x5F: ("!self.interrupt_request_pending()", "JNINTR"),
    0x5C: ("!self.overflow_flag()", "JNO"),
    0x5B: ("self.nested_task_flag()", "JNT"),
    0x5D: ("self.carry_flag()", "JC"),
    0x46: ("self.execution_transfer_in_bus_unit()", "JBUSY"),
    0x54: ("!self.count_recovery_pending()", "JNLATCH4"),
    0x56: ("!self.recovery_pending()", "JNREC"),
}
NO_ALU_JUMP = 0x3C

# Bus control value that repeats the word while the loop counter runs.
ALU_ITERATE = 0x03
# ALU functions whose words without ALU_ITERATE carry the confidence context "single pass".
SINGLE_PASS_CONTEXT_FUNCTIONS = (0x1B,)
# ADD words of the string exits whose sum needs word width in a byte instruction. They also carry
# the confidence context "word width".
WORD_WIDTH_ADD_WORDS = (0x176, 0x190, 0x1B0)

# AJ value of COUNT_STEP.
COUNT_STEP = 0x3B

# JLOOPX words of the repeated compare strings. They carry the confidence context
# "repeat prefix".
STRING_LOOP_EXIT_WORDS = (0x178,)

# Jump conditions that test the count register. Right after a COUNT_STEP word they carry the
# confidence context "after count step".
COUNT_TEST_CONDITIONS = (0x44, 0x45, 0x47, 0x48, 0x49, 0x4A, 0x4B)

# Controls and jump conditions that also test for a pending interrupt. The interrupt part
# carries the confidence context "interrupt".
INTERRUPT_TEST_CONTROLS = (0x10,)
INTERRUPT_TEST_CONDITIONS = (0x47, 0x4B)
# RNI controls of the segment register loads. The interrupt inhibit after a load of SS carries
# the confidence context "inhibit".
EVENT_INHIBIT_CONTROLS = (0x18, 0x1D)

# Ending of a guard statement that leaves the microword handler.
EARLY_RETURN_SUFFIX = " {\nreturn;\n}"

# Bus control values that use the address unit: INTA, IO_RD, IO_WR_FWD, FETCH, HLT_SD, M_RD,
# M_WR_FWD, IO_WR, {0B} M_RD and M_WR.
ADDRESS_UNIT_BUS_CONTROLS = (0x10, 0x11, 0x12, 0x13, 0x14, 0x15, 0x16, 0x17, 0x1A, 0x1D, 0x1E)
# Internal field of BIU_READ that reads the address unit.
ADDRESS_FIELD = 0x3B

# Jumps of the AluJump field.
SHORT_JUMP_UNCONDITIONAL = 0x5A
LONG_JUMP = 0x3F
LONG_JUMP_PRIVILEGED = 0x58
LONG_JUMP_PROTECTED = 0x59
MICRO_CALL = 0x3E
MICRO_RETURN = 0x3D
FIRST_SHORT_JUMP = 0x40
LAST_SHORT_JUMP = 0x5F

# Control field values outside the address controls: value -> (Rust statement or None, mnemonic,
# role of the RS field: None, "descriptor", "select" or "internal").
CONTROLS = {
    0x00: (None, None, None),
    0x03: ("self.commit_new_stack();", "COMMIT_STACK", None),
    0x04: (None, "BIU_READ", "internal"),
    0x07: ("self.unblock_nmi();", "UNBLOCK_NMI", None),
    0x08: (None, "SELECT", "select"),
    0x0D: (None, "DESC_WR", "descriptor"),
    0x0F: (None, "{0F} DESC_WR", "descriptor"),
    0x10: ("if !self.string_event_pending() {\nself.run_next_instruction_unless_taken();\n}",
           "RNI", None),
    0x13: ("self.mark_last_transfer();", "LAST", None),
    0x17: ("self.run_next_instruction_if_taken();", "RNI_IF_TAKEN", None),
    0x18: ("self.inhibit_events_after_stack_load();\nself.run_next_instruction_unless_taken();",
           "RNI", None),
    0x1B: (None, "ABORT_STACK?", None),
    0x1C: ("self.run_next_instruction_unless_taken();", "RNI BIU_READ", "internal"),
    0x1D: ("self.inhibit_events_after_stack_load();\nself.run_next_instruction_unless_taken();",
           "RNI DESC_WR", "descriptor"),
    0x1F: ("self.run_next_instruction_unless_taken();", "RNI", None),
}
UNCONDITIONAL_RUN_NEXT_CONTROLS = (0x1F, 0x18, 0x1D, 0x1C, 0x10)
# RNI controls whose words the traces show after a word with a jump. The other RNI controls
# never follow a word with a jump in the ROM, and the polarity rule never decides them.
POLARITY_TESTED_RUN_NEXT_CONTROLS = (0x1F, 0x10)
# Control values with a descriptor write: DESC_WR and RNI DESC_WR. Such a word waits while an
# execution unit request waits in the request latch (fitted, reached by CALL far).
DESCRIPTOR_WRITE_CONTROLS = (0x0D, 0x1D)
DESCRIPTOR_WRITE_STALL = "self.stall_while_request_pending()"
# Stall of an address computation and of a request other than a read while the second half of
# a forwarded write runs whose read cycle had not completed at its request (fitted, reached by
# ENTER, MOVSW, INSW and OUTSW).
FORWARDED_SECOND_HALF_STALL = "self.stall_while_forwarded_second_half()"
# Bus control values with a request other than a read: IO_WR_FWD, HLT_SD, M_WR_FWD, IO_WR and
# M_WR. HLT_SD of HLT is verified by OUTSW (6F). The traces do not separate the writes.
FORWARDED_SECOND_HALF_BUS_CONTROLS = (0x12, 0x14, 0x16, 0x1A, 0x1E)
RUN_NEXT_IF_TAKEN = 0x17
# Control values with a conditional RNI: RNI_IF_TAKEN and ADDR_SRC with RNI_IF_TAKEN.
RUN_NEXT_IF_TAKEN_CONTROLS = (RUN_NEXT_IF_TAKEN, 0x15)
# Bus control value that restarts the code fetch at the code pointer.
FETCH = 0x13
# Statement of FETCH in a word with a conditional RNI (fitted): the restart runs only when the
# RNI does not fire. The rule applies to the words 1F7, 1FD, 205 and 20A of Jcc, LOOPE, LOOPNE,
# LOOP and JCXZ.
CONDITIONAL_FETCH_STATEMENT = (
    "if !self.run_next_instruction_if_taken() {\nself.restart_code_fetch_at_pointer();\n}")

# Bus control field: value -> (stall check or None, statement or None, mnemonic).
BUS_CONTROLS = {
    0x00: (None, None, None),
    0x01: (None, "self.resume_prefetch();", "RESUME"),
    0x02: ("self.stall_until_read_in_last_transfer()", None, "BUS_SYNC"),
    0x03: (None, None, "ALU_ITERATE"),
    0x04: (None, "self.select_word_mode();", "WORD_MODE"),
    0x05: (None, "self.check_word_limit(Access::Read);", "LIMIT_CHECK"),
    0x06: (None, "self.check_word_limit(Access::Write);", "LIMIT_CHECK_WR"),
    0x07: (None, "self.release_lock();", "LOCK_RELEASE"),
    0x08: ("self.stall_until_read_data()", "self.consume_read();", "{08}"),
    0x09: ("self.stall_until_read_data()", "self.consume_read();", "READ_ACK"),
    0x0A: ("self.stall_until_transfer_in_last_cycle()", None, "WRITE_SYNC"),
    0x0B: ("self.stall_until_read_data()", "self.consume_read();", "{0B}"),
    0x0C: (None, "self.inhibit_prefetch();", "INHIBIT"),
    0x0D: (None, None, None),
    0x0E: (None, "self.begin_lock();", "LOCK_BEGIN"),
    0x0F: (None, "self.end_lock();", "LOCK_END"),
    0x10: ("self.stall_while_request_pending()", "self.request_interrupt_acknowledge();", "INTA"),
    0x11: ("self.stall_while_request_pending()",
           "self.request_transfer(BusStatus::IoRead, TransferData::None);", "IO_RD"),
    0x12: ("self.stall_while_request_pending()",
           "self.request_transfer(BusStatus::IoWrite, TransferData::OperandRead);",
           "IO_WR_FWD"),
    0x13: (None, "self.restart_code_fetch_at_pointer();", "FETCH"),
    0x14: ("self.stall_while_request_pending()",
           "self.request_bus_cycle(BusStatus::HaltOrShutdown);", "HLT_SD"),
    0x15: ("self.stall_while_request_pending()",
           "self.request_transfer(BusStatus::MemoryRead, TransferData::None);", "M_RD"),
    0x16: ("self.stall_while_request_pending()",
           "self.request_transfer(BusStatus::MemoryWrite, TransferData::OperandRead);",
           "M_WR_FWD"),
    0x1A: ("self.stall_while_request_pending()",
           "self.request_transfer(BusStatus::IoWrite, TransferData::OperandWrite);", "IO_WR"),
    0x17: ("self.stall_while_request_pending()", "self.request_probe_read();", "M_RD_PROBE"),
    0x1D: ("self.stall_until_read_data() || self.stall_while_request_pending()",
           "self.consume_read();\nself.request_transfer(BusStatus::MemoryRead, TransferData::None);",
           "{0B} M_RD"),
    0x1E: ("self.stall_while_request_pending()",
           "self.request_transfer(BusStatus::MemoryWrite, TransferData::OperandWrite);",
           "M_WR"),
}


def read_bits(path):
    """Returns the non-empty lines of a raw bit file with the white space removed."""
    return ["".join(line.split()) for line in path.read_text().splitlines() if line.strip()]


def extract_words(rows):
    """Returns the 1536 words of the raw ROM array in address order.

    The 280 rows form 35 groups of eight rows, one group per bit, bit 0 at the top. Word
    addresses advance through the eight row positions of a column, starting at the right-most
    column. A present transistor reads as 1 in the raw file and as 0 in the word.
    """
    assert len(rows) == WORD_BITS * WORDS_PER_COLUMN, len(rows)
    assert all(len(row) == ROM_COLUMNS for row in rows)
    words = []
    for column in range(ROM_COLUMNS - 1, -1, -1):
        for row_position in range(WORDS_PER_COLUMN):
            word = 0
            for bit in range(WORD_BITS):
                raw = rows[bit * WORDS_PER_COLUMN + row_position][column]
                if raw == "0":
                    word |= 1 << bit
            words.append(word)
    assert len(words) == WORD_COUNT
    return words


# Position of every field in a microword: name -> (shift, mask).
FIELD_LAYOUT = {
    "MD": (29, 0x3F),
    "MS": (23, 0x3F),
    "RS": (17, 0x3F),
    "CT": (12, 0x1F),
    "AJ": (5, 0x7F),
    "BC": (0, 0x1F),
}


def word_fields(word):
    """Splits a 35-bit word into MD, MS, RS, CT, AJ and BC."""
    return {name: (word >> shift) & mask for name, (shift, mask) in FIELD_LAYOUT.items()}


def decode_pla01(rows):
    """Decodes the N80286 entry point PLA into (mask, value, output) terms of both banks.

    Each bank has 24 input rows (12 inputs, one row pair each) and 11 output rows over 132
    columns. Bank A holds rows 0-23 and outputs 24-34, bank B outputs 35-45 and inputs 46-69.
    The first row of a pair matches 1 for even inputs and 0 for odd inputs. Inputs 0 and 2
    have the opposite polarity. Input 0 is the most significant bit of the 12-bit match.
    """
    assert len(rows) == 70 and all(len(row) == 132 for row in rows)
    banks = ((rows[0:24], rows[24:35]), (rows[46:70], rows[35:46]))
    terms = []
    for bank_index, (inputs, outputs) in enumerate(banks):
        for column in range(132):
            output = 0
            for row in outputs:
                output = (output << 1) | int(row[column])
            mask = 0
            value = 0
            for index in range(12):
                first = inputs[2 * index][column] == "1"
                second = inputs[2 * index + 1][column] == "1"
                first_matches_one = index % 2 == 0
                if index in (0, 2):
                    first_matches_one = not first_matches_one
                assert not (first and second)
                bit = 1 << (11 - index)
                if first or second:
                    mask |= bit
                    if first == first_matches_one:
                        value |= bit
            if output != 0:
                terms.append({"name": "%s%03d" % ("AB"[bank_index], column), "mask": mask,
                              "value": value, "output": output})
    return terms


def decode_pla02(rows):
    """Decodes the 80C286 instruction unit control PLA into (mask, value, output) terms.

    Rows 0-10 are the outputs O0-O10 and rows 11-40 the input pairs I0-I14 over 121 columns.
    A connection in the first row of a pair matches 0, in the second row 1. The match is
    ordered E Q4 Q3 Q2 Q1 Q0 D B7 B6 B5 B4 B3 B2 B1 B0 from the most significant bit.
    """
    outputs = rows[0:11]
    inputs = rows[11:41]
    assert all(len(row) == 121 for row in outputs + inputs)
    order = (0, 1, 3, 5, 7, 9, 13, 11, 2, 4, 6, 8, 10, 12, 14)
    terms = []
    for column in range(121):
        output = 0
        for bit, row in enumerate(outputs):
            if row[column] == "1":
                output |= 1 << bit
        mask = 0
        value = 0
        for position, pair in enumerate(order):
            first = inputs[2 * pair][column] == "1"
            second = inputs[2 * pair + 1][column] == "1"
            assert not (first and second)
            bit = 1 << (14 - position)
            if first or second:
                mask |= bit
                if second:
                    value |= bit
        if output != 0:
            terms.append({"name": "%03d" % column, "mask": mask, "value": value,
                          "output": output})
    return terms


# Inputs and outputs of the protection test PLA.
PLA03_INPUTS = 16
PLA03_OUTPUTS = 17
PLA03_COLUMNS = 117
# Output rows of the redirect: Q5 enables it and Q6-Q16 hold the address.
PLA03_REDIRECT_ENABLE = 5
PLA03_FIRST_ADDRESS_OUTPUT = 6
# Column 0 tests no input and drives Q4 to Q16 (redirect 7FF). Its role is unknown, and the
# decoder leaves it out.
PLA03_EXCLUDED_COLUMNS = (0,)


def decode_pla03(rows):
    """Decodes the 80C286 protection test PLA into (mask, value, outputs) terms.

    Row 0 is the F row, whose role is unknown. Rows 1-32 are the input pairs C0-C15 and rows
    33-49 the outputs Q0-Q16 over 117 columns. A connection in the first row of a pair matches
    0, in the second row 1. Input Ci is bit i of the match.
    """
    assert len(rows) == 1 + 2 * PLA03_INPUTS + PLA03_OUTPUTS
    assert all(len(row) == PLA03_COLUMNS for row in rows)
    flags = rows[0]
    inputs = rows[1:1 + 2 * PLA03_INPUTS]
    outputs = rows[1 + 2 * PLA03_INPUTS:]
    terms = []
    for column in range(PLA03_COLUMNS):
        output = "".join(row[column] for row in outputs)
        if column in PLA03_EXCLUDED_COLUMNS or "1" not in output:
            continue
        mask = 0
        value = 0
        for index in range(PLA03_INPUTS):
            first = inputs[2 * index][column] == "1"
            second = inputs[2 * index + 1][column] == "1"
            assert not (first and second)
            if first or second:
                mask |= 1 << index
                if second:
                    value |= 1 << index
        terms.append({"column": column, "flag": flags[column], "mask": mask, "value": value,
                      "actions": output[:PLA03_REDIRECT_ENABLE],
                      "enable": output[PLA03_REDIRECT_ENABLE] == "1",
                      "address": int(output[PLA03_FIRST_ADDRESS_OUTPUT:], 2)})
    return terms


def decode_constant_rom(rows):
    """Decodes the 32 constants. Entry r * 4 + k uses column p * 4 + k of row r for bit
    SHUFFLE[p]."""
    shuffle = (15, 7, 14, 6, 13, 5, 12, 4, 11, 3, 10, 2, 9, 1, 8, 0)
    assert len(rows) == 8 and all(len(row) == 64 for row in rows)
    constants = []
    for row in rows:
        for column_offset in range(4):
            value = 0
            for position in range(16):
                if row[position * 4 + column_offset] == "1":
                    value |= 1 << shuffle[position]
            constants.append(value)
    return constants


def decode_event_rom(rows):
    """Decodes the 11 event entry points. Each row holds the inverted 11-bit address."""
    assert len(rows) == 11 and all(len(row) == 11 for row in rows)
    return [int(row, 2) ^ 0x7FF for row in rows]


def evaluate(terms, inputs):
    """Returns the OR of the outputs of all terms that match the inputs."""
    output = 0
    for term in terms:
        if inputs & term["mask"] == term["value"]:
            output |= term["output"]
    return output


def apply_overrides(words, entry_terms, decode_terms):
    """Applies OVERRIDES and returns the list of applied descriptions. Raises ValueError for an
    entry with an unknown target, field or index or a value wider than its ROM field."""
    applied = []
    for override in OVERRIDES:
        kind, index = override["target"]
        field_name = override["field"]
        value = override["value"]
        if kind == "ROM":
            if field_name not in FIELD_LAYOUT:
                raise ValueError("unknown ROM field %r" % (field_name,))
            if not 0 <= index < WORD_COUNT:
                raise ValueError("ROM address %r outside the ROM" % (index,))
            shift, mask = FIELD_LAYOUT[field_name]
            if value & ~mask:
                raise ValueError("value %X wider than the ROM field %s" % (value, field_name))
            words[index] = (words[index] & ~(mask << shift)) | (value << shift)
        elif kind in ("PLA01", "PLA02"):
            terms = entry_terms if kind == "PLA01" else decode_terms
            if field_name not in PLA_TERM_FIELDS:
                raise ValueError("unknown PLA term field %r" % (field_name,))
            if not 0 <= index < len(terms):
                raise ValueError("%s term %r outside the PLA" % (kind, index))
            terms[index][field_name] = value
        else:
            raise ValueError("unknown override target %r" % (kind,))
        applied.append("%s %03X %s = %X: %s" % (kind, index, override["field"],
                                                 override["value"], override["reason"]))
    return applied


# Row of the event ROM with the entry point of the address unit faults (FAULT_DISPATCH).
FAULT_DISPATCH_ROW = 8
# Row of the event ROM with the entry point of the divide error (DIV_ERROR).
DIVIDE_ERROR_ROW = 6
# Row of the event ROM with the entry point of a violating M_RD_PROBE (assumed).
PROBE_VIOLATION_ROW = 5
# Row of the event ROM with the entry point of the double fault.
DOUBLE_FAULT_ROW = 9
# Row of the event ROM with the entry point of the shutdown.
SHUTDOWN_ROW = 10
# Row of the event ROM with the entry point of the INTR acknowledge.
INTERRUPT_ACKNOWLEDGE_ROW = 0
# Row of the event ROM with the entry point of the NMI.
NMI_ROW = 2
# Row of the event ROM with the entry point of the single step trap.
SINGLE_STEP_ROW = 4

MODRM_STATES = (0x02, 0x03, 0x10, 0x11, 0x12, 0x13, 0x1C, 0x1D)


def decode_state_bits(state):
    """Returns Q4..Q0 of a state code F (F = Q0 Q1 Q2 Q3 Q4 from the most significant bit)."""
    bits = 0
    for index in range(5):
        if state & (1 << (4 - index)):
            bits |= 1 << index
    return bits


def next_state(output):
    """Returns the next state F of the outputs O6..O10 (O6 is the most significant bit)."""
    state = 0
    for bit in range(6, 11):
        state = (state << 1) | ((output >> bit) & 1)
    return state


# Number of state codes F of the instruction unit control PLA.
DECODE_STATE_COUNT = 32
# Number of values of a code byte.
BYTE_VALUES = 256
# Number of inputs of the entry point PLA.
ENTRY_PLA_INPUT_BITS = 12


def is_direct_displacement(byte):
    """Returns 1 when a byte read as a ModR/M byte selects a direct address (mode 0, r/m 6),
    the input D of the instruction unit control PLA, else 0."""
    return int(byte >> 6 == 0 and byte & 7 == 6)


def decode_table(decode_terms):
    """Returns the outputs of the instruction unit control PLA for every index `E F4..F0
    B7..B0`, first bit most significant: the escape latch, the state code F and the byte. The
    input D follows from the byte."""
    table = []
    for escape in (0, 1):
        for state in range(DECODE_STATE_COUNT):
            for byte in range(BYTE_VALUES):
                inputs = ((escape << 14) | (decode_state_bits(state) << 9)
                          | (is_direct_displacement(byte) << 8) | byte)
                table.append(evaluate(decode_terms, inputs))
    return table


def entry_table(entry_terms):
    """Returns the outputs of the entry point PLA for every 12-bit input."""
    return [evaluate(entry_terms, inputs) for inputs in range(1 << ENTRY_PLA_INPUT_BITS)]


def entry_addresses(entry_terms, decode_terms):
    """Returns every microcode address the entry point PLA can produce for a complete
    instruction, mapped to one example instruction."""
    found = {}
    for escape in (0, 1):
        for opcode in range(256):
            pla02_inputs = (escape << 14) | (decode_state_bits(0) << 9) | opcode
            state = next_state(evaluate(decode_terms, pla02_inputs))
            if state == 0x01:
                continue
            for not_repeat in (1, 0):
                for protected in (0, 1):
                    opcode_pass = (escape << 10) | (not_repeat << 9) | (protected << 8) | opcode
                    output = evaluate(entry_terms, opcode_pass)
                    label = "%s%02X%s%s" % ("0F " if escape else "", opcode,
                                            "" if not_repeat else " REP",
                                            " PE" if protected else "")
                    if state not in MODRM_STATES:
                        found.setdefault(output, label)
                        continue
                    selector = output & 0x3F
                    for memory in (0, 1):
                        for reg in range(8):
                            feedback = (
                                (1 << 11) | (escape << 10) | ((1 - (selector & 1)) << 9)
                                | (memory << 8) | (((selector >> 5) & 1) << 7)
                                | (((selector >> 4) & 1) << 6) | (reg << 3)
                                | (((selector >> 3) & 1) << 2) | (((selector >> 2) & 1) << 1)
                                | ((selector >> 1) & 1)
                            )
                            address = evaluate(entry_terms, feedback)
                            found.setdefault(address, "%s /%d %s" % (
                                label, reg, "memory" if memory else "register"))
    return found


def routine_starts(words):
    """Returns the addresses that no fall through reaches.

    A word follows its predecessor unless the word two places before it holds an unconditional
    RNI or an unconditional jump or return: then the predecessor is the delay word and control
    leaves the sequence after it.
    """
    starts = {0}
    for address in range(2, WORD_COUNT):
        fields = word_fields(words[address - 2])
        if fields["CT"] in UNCONDITIONAL_RUN_NEXT_CONTROLS or fields["AJ"] in (
            SHORT_JUMP_UNCONDITIONAL, LONG_JUMP, MICRO_RETURN
        ):
            starts.add(address)
    return starts


def signed_offset(value):
    """Returns the signed value of a 6-bit jump offset."""
    return value - 64 if value & 0x20 else value


def jump_target(address, fields):
    """Returns the target of the jump, call or return of a word, -1 for a micro return and None
    for a word without one."""
    aj = fields["AJ"]
    if aj == SHORT_JUMP_UNCONDITIONAL or aj in JUMP_CONDITIONS or (
            FIRST_SHORT_JUMP <= aj <= LAST_SHORT_JUMP):
        return address + 1 + signed_offset(fields["RS"])
    if aj in (LONG_JUMP, LONG_JUMP_PRIVILEGED, LONG_JUMP_PROTECTED, MICRO_CALL):
        return (fields["MS"] << 6) | fields["RS"]
    if aj == MICRO_RETURN:
        return -1
    return None


def jumps_in_run_next_delay_words(words):
    """Returns the descriptions of the RNI delay words that hold a jump, call or return.

    An unconditional RNI fires when the word before it took no jump, and its delay word is the
    next word in address order. A conditional RNI fires when the word before it took its jump,
    and its delay word is the jump target.
    """
    found = []
    for address in range(1, WORD_COUNT - 1):
        fields = word_fields(words[address])
        previous = jump_target(address - 1, word_fields(words[address - 1]))
        if jump_target(address, fields) is not None and (
                fields["CT"] in UNCONDITIONAL_RUN_NEXT_CONTROLS
                or fields["CT"] in RUN_NEXT_IF_TAKEN_CONTROLS):
            found.append("%03X holds an RNI and a jump" % address)
        if fields["CT"] in UNCONDITIONAL_RUN_NEXT_CONTROLS:
            if jump_target(address + 1, word_fields(words[address + 1])) is not None:
                found.append("%03X RNI, delay word %03X" % (address, address + 1))
        elif fields["CT"] in RUN_NEXT_IF_TAKEN_CONTROLS:
            if previous is None or previous < 0:
                found.append("%03X conditional RNI without a jump target before it" % address)
            elif jump_target(previous, word_fields(words[previous])) is not None:
                found.append("%03X conditional RNI, delay word %03X" % (address, previous))
    return found


def run_next_polarity_report(words, entries, events):
    """Returns the descriptions of the RNI words that the polarity rule affects without a trace.

    The rule fires an unconditional RNI only when the word before took no jump. A return
    counts as no jump. An RNI word after a word with an unconditional jump or call never fires
    when no jump, entry point or event entry reaches it. An RNI control outside
    POLARITY_TESTED_RUN_NEXT_CONTROLS after a word with a jump has an untested polarity.
    """
    reached = set(entries) | set(events)
    for address in range(WORD_COUNT):
        target = jump_target(address, word_fields(words[address]))
        if target is not None and target >= 0:
            reached.add(target)
    unconditional = (SHORT_JUMP_UNCONDITIONAL, LONG_JUMP, MICRO_CALL)
    found = []
    for address in range(1, WORD_COUNT):
        fields = word_fields(words[address])
        if fields["CT"] not in UNCONDITIONAL_RUN_NEXT_CONTROLS:
            continue
        before = word_fields(words[address - 1])
        if before["AJ"] in unconditional and address not in reached:
            found.append("%03X never fires after %03X" % (address, address - 1))
        elif (fields["CT"] not in POLARITY_TESTED_RUN_NEXT_CONTROLS
              and jump_target(address - 1, before) is not None):
            found.append("%03X CT %02X after the jump word %03X" % (address, fields["CT"],
                                                                     address - 1))
    return found


@dataclass
class WordPlan:
    """The generated statements and the reached field values of one microword."""

    address: int
    fields: dict
    unknown: list = field(default_factory=list)
    assumed: list = field(default_factory=list)
    statements: list = field(default_factory=list)
    names: list = field(default_factory=list)

    def confidence(self, field_name, value, context):
        """Records an implemented value under its confidence state."""
        state = CONFIDENCE.get((field_name, value, context), ASSUMED)
        if isinstance(state, Assumed):
            reported = (field_name, self.fields[field_name])
            if reported not in self.assumed:
                self.assumed.append(reported)

    def reject(self, field_name):
        """Records a value without a semantic."""
        reported = (field_name, self.fields[field_name])
        if reported not in self.unknown:
            self.unknown.append(reported)


def plan_word(address, word, constants, after_count_step):
    """Builds the plan of one microword. `after_count_step` is true when the word before runs
    COUNT_STEP.

    Every field value must be claimed by a role with a semantic: an M-bus transfer, an ALU
    input, an address control, a descriptor field, a jump target or a bus action. The unused
    values NONE (MD 1F), ONES (MS 1F) and ZERO (RS 1F) need no role. A value without a role or
    without a semantic in its role is rejected.
    """
    fields = word_fields(word)
    plan = WordPlan(address, fields)
    md, ms, rs, ct, aj, bc = (fields[name] for name in FIELD_NAMES)

    uses_m = False
    uses_r = False
    ms_claimed = False
    rs_claimed = False
    stall_checks = []
    alu_statement = None
    test_statement = None
    write_statements = []
    control_statements = []
    sequence_statements = []
    bus_statements = []

    is_long_transfer = aj in (LONG_JUMP, LONG_JUMP_PRIVILEGED, LONG_JUMP_PROTECTED, MICRO_CALL)
    if aj == NO_ALU_JUMP:
        plan.confidence("AJ", aj, "none")
    elif aj in ALU_FUNCTIONS:
        template, mnemonic, alu_uses_m, alu_uses_r = ALU_FUNCTIONS[aj]
        single_pass = aj in SINGLE_PASS_CONTEXT_FUNCTIONS and bc != ALU_ITERATE
        plan.confidence("AJ", aj, "single pass" if single_pass else "alu")
        if address in WORD_WIDTH_ADD_WORDS:
            plan.confidence("AJ", aj, "word width")
        alu_statement = template
        uses_m |= alu_uses_m
        uses_r |= alu_uses_r
        plan.names.append(mnemonic)
    elif aj in AJ_ACTIONS:
        statement, mnemonic = AJ_ACTIONS[aj]
        plan.confidence("AJ", aj, "action")
        if statement and aj in ACTIONS_BEFORE_WRITES:
            alu_statement = statement
        elif statement:
            write_statements.append(statement)
        plan.names.append(mnemonic)
    elif aj in PROTECTION_TEST_WORDS:
        word_mnemonic, numbering = PROTECTION_TEST_WORDS[aj]
        rs_claimed = True
        if (aj, rs) in PROTECTION_TESTS:
            inputs, effect, mnemonic = PROTECTION_TESTS[(aj, rs)]
            plan.confidence("AJ", aj, "protection test")
            plan.confidence("RS", rs, "protection test")
            number = "TestNumber::%s(0x%02X)" % ("WithBank" if numbering == "bank" else "Fixed", rs)
            if md in TEST_REGISTER_DESTINATIONS:
                operand = "TestOperand::Transfer(m_bus)"
                uses_m = True
            elif md == NO_DESTINATION and ms == NO_SOURCE:
                operand = "TestOperand::Idle"
            else:
                operand = "TestOperand::Held"
            test_statement = "self.protection_test(%s, %s, %s, %s);" % (
                operand, number, inputs, effect)
            plan.names.append("%s %s" % (word_mnemonic, mnemonic))
        else:
            plan.reject("RS")
    elif aj == SHORT_JUMP_UNCONDITIONAL:
        target = address + 1 + signed_offset(rs)
        rs_claimed = True
        plan.confidence("AJ", aj, "jump")
        plan.confidence("RS", "offset", "jump")
        sequence_statements.append("self.jump(0x%03X);" % target)
        plan.names.append("JMP %03X" % target)
    elif aj in JUMP_CONDITIONS:
        condition, mnemonic = JUMP_CONDITIONS[aj]
        target = address + 1 + signed_offset(rs)
        rs_claimed = True
        delayed_test = after_count_step and aj in COUNT_TEST_CONDITIONS
        if delayed_test:
            plan.confidence("AJ", aj, "after count step")
        elif address in STRING_LOOP_EXIT_WORDS:
            plan.confidence("AJ", aj, "repeat prefix")
        else:
            plan.confidence("AJ", aj, "condition")
        if aj in INTERRUPT_TEST_CONDITIONS:
            plan.confidence("AJ", aj, "interrupt")
        plan.confidence("RS", "offset", "jump")
        sequence_statements.append("if %s {\nself.jump(0x%03X);\n}" % (condition, target))
        plan.names.append("%s %03X" % (mnemonic, target))
    elif is_long_transfer:
        target = (ms << 6) | rs
        ms_claimed = True
        rs_claimed = True
        plan.confidence("AJ", aj, "jump")
        if aj == LONG_JUMP:
            sequence_statements.append("self.jump(0x%03X);" % target)
            plan.names.append("LJMP %03X" % target)
        elif aj == LONG_JUMP_PRIVILEGED:
            sequence_statements.append(
                "if self.current_privilege_level() != 0 {\nself.jump(0x%03X);\n}" % target)
            plan.names.append("LJMP_CPL %03X" % target)
        elif aj == LONG_JUMP_PROTECTED:
            sequence_statements.append(
                "if self.protected_mode() {\nself.jump(0x%03X);\n}" % target)
            plan.names.append("LJMPP %03X" % target)
        else:
            sequence_statements.append("self.call(0x%03X);" % target)
            plan.names.append("CALL %03X" % target)
    elif aj == MICRO_RETURN:
        plan.confidence("AJ", aj, "jump")
        sequence_statements.append("self.micro_return();")
        plan.names.append("RET")
    else:
        plan.reject("AJ")
        if FIRST_SHORT_JUMP <= aj <= LAST_SHORT_JUMP:
            rs_claimed = True

    address_control = ADDRESS_CONTROLS.get(RUN_NEXT_IF_TAKEN_ADDRESS_CONTROLS.get(ct, ct))
    address_register_write = False
    rs_role = None
    if address_control:
        mnemonic, control_uses_m, control_uses_r, offset = address_control
        plan.confidence("CT", ct, "address")
        if ct in RUN_NEXT_IF_TAKEN_ADDRESS_CONTROLS:
            control_statements.append(CONTROLS[RUN_NEXT_IF_TAKEN][0])
            plan.names.append(CONTROLS[RUN_NEXT_IF_TAKEN][1])
        uses_m |= control_uses_m
        if ct == ADDRESS_ADD:
            if rs_claimed or rs == UNUSED_R_SELECT:
                offset = offset.format(second=DISPLACEMENT_INPUT)
                plan.confidence("RS", "displacement", "address")
            else:
                offset = offset.format(second="r_bus")
                uses_r = True
        else:
            uses_r |= control_uses_r
        if md in ADDRESS_DESTINATIONS:
            base, base_mnemonic = ADDRESS_DESTINATIONS[md]
            plan.confidence("MD", md, "address")
        else:
            base, base_mnemonic = "AddressBase::Unchanged", "KEEP"
            plan.confidence("MD", md, "keep")
            address_register_write = md != NO_DESTINATION
        write_statements.append("let offset = %s;" % offset)
        write_statements.append("self.load_address(%s, offset);" % base)
        if control_uses_m and ms == EFFECTIVE_ADDRESS_SOURCE:
            write_statements.append("self.occupy_for_effective_address();")
        if control_uses_m and ms in BYTE_SOURCES:
            write_statements.append("self.select_byte_transfer();")
        plan.names.append("%s %s" % (mnemonic, base_mnemonic))
    elif ct in CONTROLS:
        statement, mnemonic, rs_role = CONTROLS[ct]
        plan.confidence("CT", ct, "control")
        if ct in INTERRUPT_TEST_CONTROLS:
            plan.confidence("CT", ct, "interrupt")
        if ct in EVENT_INHIBIT_CONTROLS:
            plan.confidence("CT", ct, "inhibit")
        if statement:
            control_statements.append(statement)
        if mnemonic:
            plan.names.append(mnemonic)
    else:
        plan.reject("CT")

    if rs_role == "descriptor":
        if rs in DESCRIPTOR_FIELDS:
            expression, mnemonic, key = DESCRIPTOR_FIELDS[rs]
            plan.confidence("RS", key, "descriptor")
            write_statements.append("self.write_descriptor(%s, m_bus);" % expression)
            uses_m = True
            plan.names.append("%s <- %s" % (mnemonic, M_SOURCES.get(ms, ("", "?"))[1]))
        else:
            plan.reject("RS")
        rs_claimed = True
    elif rs_role == "select":
        if rs in SELECT_BANKS:
            statement, mnemonic, key = SELECT_BANKS[rs]
            plan.confidence("RS", key, "select")
            write_statements.append(statement)
            plan.names.append(mnemonic)
        else:
            plan.reject("RS")
        rs_claimed = True
    elif rs_role == "internal":
        if rs in INTERNAL_FIELDS:
            statement, mnemonic, key = INTERNAL_FIELDS[rs]
            plan.confidence("RS", key, "internal")
            if statement:
                write_statements.append(statement)
            plan.names.append(mnemonic)
        else:
            plan.reject("RS")
        rs_claimed = True

    if address_control is None or address_register_write:
        if md == NO_DESTINATION:
            plan.confidence("MD", md, "none")
        elif md in M_DESTINATIONS:
            expression, mnemonic = M_DESTINATIONS[md]
            plan.confidence("MD", md, "register")
            write_statements.insert(0, "self.write_m_bus(%s, m_bus);" % expression)
            uses_m = True
            plan.names.append("%s <- %s" % (mnemonic, M_SOURCES.get(ms, ("", "?"))[1]))
        elif md in INERT_DESTINATIONS:
            plan.confidence("MD", md, "register")
            plan.names.append("%s <- %s" % (INERT_DESTINATIONS[md], M_SOURCES.get(ms, ("", "?"))[1]))
            ms_claimed = True
        elif md in FLUSH_DESTINATIONS:
            plan.confidence("MD", md, "register")
            write_statements.append("self.flush_bus_unit_work();")
            plan.names.append("%s <- %s" % (FLUSH_DESTINATIONS[md], M_SOURCES.get(ms, ("", "?"))[1]))
            ms_claimed = True
        else:
            plan.reject("MD")

    m_source_expression = None
    if uses_m:
        if ms in M_SOURCES:
            m_source_expression = M_SOURCES[ms][0]
            plan.confidence("MS", ms, "source")
        else:
            plan.reject("MS")
    elif ms != NO_SOURCE and not ms_claimed:
        if md == NO_DESTINATION and address_control is None and ms in M_SOURCES:
            plan.confidence("MS", "any", "discarded")
        else:
            plan.reject("MS")

    r_source_expression = None
    if uses_r:
        if rs_claimed:
            plan.reject("RS")
        elif rs in R_OPERANDS:
            r_source_expression, mnemonic = R_OPERANDS[rs]
            plan.confidence("RS", rs, "operand")
            plan.names.append("R=%s" % mnemonic)
        elif rs >= FIRST_CONSTANT_SELECT:
            constant = constants[(rs & 0x1F) ^ 3]
            r_source_expression = "RBusSource::Constant(0x%04X)" % constant
            plan.confidence("RS", rs, "operand")
            plan.names.append("R=%04X" % constant)
        else:
            plan.reject("RS")
    elif rs != UNUSED_R_SELECT and not rs_claimed:
        plan.reject("RS")

    if bc in BUS_CONTROLS:
        stall, statement, mnemonic = BUS_CONTROLS[bc]
        plan.confidence("BC", bc, "bus")
        if stall:
            stall_checks.append(stall)
        if bc == FETCH and ct == RUN_NEXT_IF_TAKEN:
            control_statements.remove(CONTROLS[RUN_NEXT_IF_TAKEN][0])
            statement = CONDITIONAL_FETCH_STATEMENT
        if statement:
            bus_statements.append(statement)
        if mnemonic:
            plan.names.append(mnemonic)
    else:
        plan.reject("BC")

    if plan.unknown:
        return plan

    if ct in DESCRIPTOR_WRITE_CONTROLS:
        stall_checks.append(DESCRIPTOR_WRITE_STALL)
    if (address_control or bc in ADDRESS_UNIT_BUS_CONTROLS
            or (rs_role == "internal" and rs == ADDRESS_FIELD)):
        stall_checks.insert(0, "self.stall_while_address_unit_busy()")
    if address_control or bc in FORWARDED_SECOND_HALF_BUS_CONTROLS:
        stall_checks.insert(0, FORWARDED_SECOND_HALF_STALL)
    for check in stall_checks:
        plan.statements.append("if %s%s" % (check, EARLY_RETURN_SUFFIX))
    for field_name, value in plan.assumed:
        plan.statements.append("self.assumed_field_value(%s, 0x%02X);"
                               % (FIELD_ENUM[field_name], value))
    if uses_m:
        plan.statements.append("let m_bus = self.read_m_bus(%s);" % m_source_expression)
    if uses_r:
        plan.statements.append("let r_bus = self.read_r_bus(%s);" % r_source_expression)
    if alu_statement:
        plan.statements.append(alu_statement)
    plan.statements.extend(write_statements)
    # The M-bus write precedes the protection test of the same word. A FLAGS write then uses
    # the CPL before a CPL load of the test, as at 59A (assumed).
    if test_statement:
        plan.statements.append(test_statement)
    if bc == ALU_ITERATE:
        plan.statements.append("if self.iterate_alu()%s" % EARLY_RETURN_SUFFIX)
    plan.statements.extend(control_statements)
    plan.statements.extend(sequence_statements)
    plan.statements.extend(bus_statements)
    last = plan.statements[-1] if plan.statements else ""
    if last.startswith("if ") and last.endswith(EARLY_RETURN_SUFFIX):
        plan.statements[-1] = "%s;" % last[len("if "):-len(EARLY_RETURN_SUFFIX)]
    return plan


def rust_array_u16(values):
    """Formats a list of 16-bit values for a Rust array literal."""
    return ", ".join("0x%04X" % value for value in values)


def confidence_text(state):
    """Returns the text of a confidence state for a generated doc comment."""
    if state is None:
        return "open point"
    if isinstance(state, Verified):
        return "verified by %s" % ", ".join(state.files)
    return "assumed, %s" % state.note


def emit(words, entry_terms, decode_terms, protection_terms, constants, events,
         applied_overrides):
    """Returns the text of the generated Rust file."""
    lines = []
    out = lines.append
    out("//! PLA tables, PLA terms and microword handlers of the Harris 80C286.")
    out("//!")
    out("//! Generated by `codegen/generate_286.py` from the vendored raw extraction data in")
    out("//! `codegen/cmos` and `codegen/nmos`. Do not edit.")
    out("//!")
    if applied_overrides:
        out("//! Overrides of the extracted bits:")
        for description in applied_overrides:
            out("//! - %s" % description)
    else:
        out("//! Overrides of the extracted bits: none.")
    out("//!")
    out("//! Assumed field values:")
    for (field_name, value, context), state in CONFIDENCE.items():
        if isinstance(state, Assumed):
            shown = "%02X" % value if isinstance(value, int) else value
            out("//! - %s %s (%s): %s" % (field_name, shown, context, state.note))
    out("//! - other implemented values without a confidence entry: %s" % ASSUMED.note)
    out("")
    out("use super::*;")
    out("")
    entry_outputs = entry_table(entry_terms)
    out("/// Outputs of the entry point PLA, indexed by its 12-bit input: `0 E !REP PE OP7..OP0`")
    out("/// for the opcode pass and `1 E !S0 M S5 S4 R2 R1 R0 S3 S2 S1` for the ModR/M pass,")
    out("/// first bit most significant.")
    out("pub(super) static ENTRY_PLA_TABLE: [u16; %d] = [%s];"
        % (len(entry_outputs), rust_array_u16(entry_outputs)))
    out("")
    decode_outputs = decode_table(decode_terms)
    out("/// Outputs of the instruction unit control PLA, indexed by `E F4..F0 B7..B0`, first bit")
    out("/// most significant: the escape latch, the state code F and the byte. Bit n is output On.")
    out("pub(super) static DECODE_PLA_TABLE: [u16; %d] = [%s];"
        % (len(decode_outputs), rust_array_u16(decode_outputs)))
    out("")
    out("/// Terms of the entry point PLA as (mask, match, output) over the input of")
    out("/// `ENTRY_PLA_TABLE`.")
    out("#[cfg(test)]")
    out("pub(super) static ENTRY_PLA_TERMS: [PlaTerm; %d] = [" % len(entry_terms))
    for term in entry_terms:
        out("PlaTerm { mask: 0x%03X, value: 0x%03X, output: 0x%03X }, // %s"
            % (term["mask"], term["value"], term["output"], term["name"]))
    out("];")
    out("")
    out("/// Terms of the instruction unit control PLA as (mask, match, output). The 15-bit")
    out("/// input is `E Q4 Q3 Q2 Q1 Q0 D B7..B0`, first bit most significant. Output bit n is On.")
    out("#[cfg(test)]")
    out("pub(super) static DECODE_PLA_TERMS: [PlaTerm; %d] = [" % len(decode_terms))
    for term in decode_terms:
        out("PlaTerm { mask: 0x%04X, value: 0x%04X, output: 0x%03X }, // %s"
            % (term["mask"], term["value"], term["output"], term["name"]))
    out("];")
    out("")
    out("/// Terms of the protection test PLA (PLA03) as (mask, match, outputs). Input Ci is bit")
    out("/// i of the match. The comment names the column, the F row and Q0-Q4. The role of the F")
    out("/// row is an open point. Column 000 tests no input and drives Q4 to Q16, its role is an")
    out("/// open point and the table leaves it out.")
    out("///")
    out("/// Inputs:")
    for inputs, source, meaning, state in PROTECTION_INPUTS:
        out("/// - %s (%s): %s; %s." % (inputs, source, meaning, confidence_text(state)))
    out("///")
    out("/// Outputs:")
    for outputs, meaning, state in PROTECTION_OUTPUTS:
        out("/// - %s: %s; %s." % (outputs, meaning, confidence_text(state)))
    out("pub(super) static PROTECTION_PLA_TERMS: [ProtectionTerm; %d] = [" % len(protection_terms))
    for term in protection_terms:
        outputs = sum(int(bit) << index for index, bit in enumerate(term["actions"]))
        out("ProtectionTerm { mask: 0x%04X, value: 0x%04X, outputs: 0b%s, redirect_enable: %s, "
            "redirect_address: 0x%03X }, // %03d F%s Q%s"
            % (term["mask"], term["value"], format(outputs, "05b"),
               "true" if term["enable"] else "false", term["address"], term["column"],
               term["flag"], term["actions"]))
    out("];")
    out("")
    out("/// M-bus source of INDEXED_REG for each count, the register of the same MS value.")
    out("pub(super) static INDEXED_SOURCES: [MBusSource; %d] = [" % INDEXED_REGISTER_COUNT)
    for value in range(INDEXED_REGISTER_COUNT):
        out("%s, // %s" % M_SOURCES[value])
    out("];")
    out("")
    out("/// M-bus destination of INDEXED_REG for each count, the register of the same MD value.")
    out("pub(super) static INDEXED_DESTINATIONS: [MBusDestination; %d] = ["
        % INDEXED_REGISTER_COUNT)
    for value in range(INDEXED_REGISTER_COUNT):
        out("%s, // %s" % M_DESTINATIONS[value])
    out("];")
    out("")
    out("/// Cache bank of each value of the SELECT latch, None for a value without a known bank.")
    out("pub(super) static SELECT_LATCH_BANKS: [Option<DescriptorBank>; %d] = ["
        % SELECT_LATCH_VALUES)
    for value in range(SELECT_LATCH_VALUES):
        bank = SELECT_LATCH_BANKS.get(value)
        out("%s, // %02X" % ("None" if bank is None else "Some(DescriptorBank::%s)" % bank, value))
    out("];")
    out("")
    out("/// Event entry point of the address unit faults, row %d of the event ROM."
        % (FAULT_DISPATCH_ROW + 1))
    out("pub(super) const FAULT_DISPATCH_ENTRY: u16 = 0x%03X;" % events[FAULT_DISPATCH_ROW])
    out("")
    out("/// Event entry point of the divide error, row %d of the event ROM."
        % (DIVIDE_ERROR_ROW + 1))
    out("pub(super) const DIVIDE_ERROR_ENTRY: u16 = 0x%03X;" % events[DIVIDE_ERROR_ROW])
    out("")
    out("/// Event entry point of a violating M_RD_PROBE, row %d of the event ROM (assumed)."
        % (PROBE_VIOLATION_ROW + 1))
    out("pub(super) const PROBE_VIOLATION_ENTRY: u16 = 0x%03X;" % events[PROBE_VIOLATION_ROW])
    out("")
    out("/// Event entry point of the double fault, row %d of the event ROM."
        % (DOUBLE_FAULT_ROW + 1))
    out("pub(super) const DOUBLE_FAULT_ENTRY: u16 = 0x%03X;" % events[DOUBLE_FAULT_ROW])
    out("")
    out("/// Event entry point of the shutdown, row %d of the event ROM." % (SHUTDOWN_ROW + 1))
    out("pub(super) const SHUTDOWN_ENTRY: u16 = 0x%03X;" % events[SHUTDOWN_ROW])
    out("")
    out("/// Event entry point of the INTR acknowledge, row %d of the event ROM."
        % (INTERRUPT_ACKNOWLEDGE_ROW + 1))
    out("pub(super) const INTERRUPT_ACKNOWLEDGE_ENTRY: u16 = 0x%03X;"
        % events[INTERRUPT_ACKNOWLEDGE_ROW])
    out("")
    out("/// Event entry point of the NMI, row %d of the event ROM." % (NMI_ROW + 1))
    out("pub(super) const NMI_ENTRY: u16 = 0x%03X;" % events[NMI_ROW])
    out("")
    out("/// Event entry point of the single step trap, row %d of the event ROM."
        % (SINGLE_STEP_ROW + 1))
    out("pub(super) const SINGLE_STEP_ENTRY: u16 = 0x%03X;" % events[SINGLE_STEP_ROW])
    out("")
    out("impl Intel286 {")
    out("    /// Executes the microword at `address` for one clock.")
    out("    pub(super) fn execute_microword(&mut self, address: u16) {")
    out("        match address {")
    for address, word in enumerate(words):
        after_count_step = address > 0 and word_fields(words[address - 1])["AJ"] == COUNT_STEP
        plan = plan_word(address, word, constants, after_count_step)
        fields = plan.fields
        out("            // %03X: MD %02X MS %02X RS %02X CT %02X AJ %02X BC %02X%s" % (
            address, fields["MD"], fields["MS"], fields["RS"], fields["CT"], fields["AJ"],
            fields["BC"], ("  " + "; ".join(plan.names)) if plan.names else ""))
        if plan.unknown:
            values = ", ".join("(%s, 0x%02X)" % (FIELD_ENUM[name], value)
                               for name, value in plan.unknown)
            out("            0x%03X => self.unknown_field_values(0x%03X, &[%s])," % (
                address, address, values))
        elif plan.statements:
            out("            0x%03X => {" % address)
            for statement in plan.statements:
                out(statement)
            out("            }")
        else:
            out("            0x%03X => {}" % address)
    out("            _ => self.unimplemented(UnimplementedPath::MicrocodeAddress),")
    out("        }")
    out("    }")
    out("}")
    return "\n".join(lines) + "\n"


def main():
    if len(sys.argv) != 2:
        sys.stderr.write("usage: generate_286.py <output.rs>\n")
        sys.exit(2)
    words = extract_words(read_bits(HERE / "cmos" / "microcode_ROM_raw.txt"))
    entry_terms = decode_pla01(read_bits(HERE / "nmos" / "PLA01_raw.txt"))
    decode_terms = decode_pla02(read_bits(HERE / "cmos" / "PLA02_raw.txt"))
    constants = decode_constant_rom(read_bits(HERE / "cmos" / "constant_ROM_raw.txt"))
    events = decode_event_rom(read_bits(HERE / "cmos" / "ROM01_raw.txt"))
    protection_terms = decode_pla03(read_bits(HERE / "cmos" / "PLA03_raw.txt"))
    applied = apply_overrides(words, entry_terms, decode_terms)

    starts = routine_starts(words)
    entries = entry_addresses(entry_terms, decode_terms)
    failing = sorted(address for address in entries if address not in starts)
    print("entry addresses: %d, outside routine starts: %d" % (len(entries), len(failing)))
    for address in failing:
        print("  entry %03X (%s)" % (address, entries[address]))
    failing_events = [address for address in events if address not in starts]
    print("event entry points: %s, outside routine starts: %s" % (
        " ".join("%03X" % address for address in events),
        " ".join("%03X" % address for address in failing_events) or "none"))
    delay_jumps = jumps_in_run_next_delay_words(words)
    if delay_jumps:
        sys.stderr.write("RNI delay words with a jump: %s\n" % ", ".join(delay_jumps))
        sys.exit(1)
    print("RNI delay words with a jump: none")
    print("RNI words outside the tested polarity: %s" % (
        ", ".join(run_next_polarity_report(words, entries, events)) or "none"))

    Path(sys.argv[1]).write_text(emit(words, entry_terms, decode_terms, protection_terms,
                                      constants, events, applied))


if __name__ == "__main__":
    main()
