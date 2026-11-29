#!/usr/bin/env python3
r"""Transpile the generated files of the microcoded VX0 core by Daniel Balsom to Rust.

Usage:
    python3 codegen/transpile_vx0.py codegen/microcode_dispatch.inc \
        codegen/microcode_tables.cpp codegen/microcode_conditions.inc \
        src/necvx0/microcode_generated.rs

The script reads the vendored, generated C++ files unchanged. Every token, identifier,
statement form and table line must be known to the closed grammar and symbol table
below. Anything else stops the script with an error and the source location.

C integer semantics: operands of the types bool, uint8_t and uint16_t promote to int,
int and unsigned mix as unsigned. A C int value is carried as a Rust u32 with wrapping
operations. That representation is bit-identical for + - * << & | ^ ~ == != and for
the conversion to an unsigned type. The sign-sensitive operations (>>, < <= > >=, / %
in int and the conversion of an int to a wider type) require an operand whose value the
script proves non-negative. Without that proof the script fails.
"""

import re
import sys

EXPECTED_BLOCKS = 848
EXPECTED_LABELS = 5134
DECODE_ENTRIES = 1024
XI_BANK_ROWS = 6
XI_BANK_COLUMNS = 8
DIRECTORY_ENTRIES = 2048
ROM_WORDS = 1024
NO_WORD = 0xFFFF


class TranspileError(Exception):
    pass


def fail(location, message):
    raise TranspileError("%s: %s" % (location, message))


TOKEN = re.compile(
    r"\s*(?:(?P<comment>//[ -~]*)|(?P<number>[0-9][A-Za-z0-9_]*)"
    r"|(?P<ident>[A-Za-z_][A-Za-z_0-9]*)"
    r"|(?P<op>::|==|!=|<=|>=|&&|\|\||<<|>>|--|\|=|&=|\^=|\+=|-=|[-+*&|^~!<>=?:;,(){}\[\]]))"
)


HEX_LITERAL = re.compile(r"0x[0-9a-fA-F]+[uU]?")
DECIMAL_LITERAL = re.compile(r"(?:0|[1-9][0-9]*)[uU]?")
OCTAL_LITERAL = re.compile(r"0[0-9]+[uU]?")


def number_kind(location, text):
    """Returns the token kind of a number literal. Fails on an octal or a malformed literal."""
    if HEX_LITERAL.fullmatch(text):
        return "hex"
    if DECIMAL_LITERAL.fullmatch(text):
        return "dec"
    if OCTAL_LITERAL.fullmatch(text):
        fail(location, "octal literal %r" % text)
    fail(location, "malformed number literal %r" % text)


class Token:
    def __init__(self, kind, text, line):
        self.kind = kind
        self.text = text
        self.line = line


def tokenize(path, first_line, lines):
    """Splits body lines into tokens. Fails on any unknown character and on any comment."""
    tokens = []
    for offset, line in enumerate(lines):
        number = first_line + offset
        position = 0
        stripped = line.rstrip()
        while position < len(stripped):
            match = TOKEN.match(stripped, position)
            if not match:
                fail("%s:%d" % (path, number), "unknown token at %r" % stripped[position:position + 20])
            kind = match.lastgroup
            if kind == "comment":
                fail("%s:%d" % (path, number), "comment inside a body")
            if kind == "number":
                kind = number_kind("%s:%d" % (path, number), match.group("number"))
                tokens.append(Token(kind, match.group("number"), number))
            else:
                tokens.append(Token(kind, match.group(kind), number))
            position = match.end()
    return tokens


# Rust precedence levels of the emitted code.
PRIMARY = 15
UNARY = 14
CAST = 13
SHIFT = 10
BIT_AND = 9
BIT_XOR = 8
BIT_OR = 7
COMPARE = 6
LOGIC_AND = 5
LOGIC_OR = 4
CONDITIONAL = 1

OPERATOR_PRECEDENCE = {
    "&": BIT_AND,
    "^": BIT_XOR,
    "|": BIT_OR,
    "<<": SHIFT,
    ">>": SHIFT,
    "==": COMPARE,
    "!=": COMPARE,
    "<": COMPARE,
    ">": COMPARE,
    "<=": COMPARE,
    ">=": COMPARE,
    "&&": LOGIC_AND,
    "||": LOGIC_OR,
}

UNSIGNED_WIDTH = {"u8": 8, "u16": 16, "u32": 32, "usize": 64}

# C type -> Rust type of its value. A C int value is carried as u32. A Reg enumerator is a
# register file index.
RUST_TYPE = {
    "bool": "bool",
    "int": "u32",
    "unsigned": "u32",
    "uint8_t": "u8",
    "uint16_t": "u16",
    "size_t": "usize",
    "reg": "usize",
    "operand": "Operand",
}

# Names the emitted Rust code uses itself, and the Rust keywords. A C++ local must not use them.
DISPATCH_ADDRESS = "address"
RESERVED_NAMES = {
    DISPATCH_ADDRESS, "u8", "u16", "u32", "usize", "i32", "bool",
    "abstract", "as", "async", "await", "become", "box", "break", "const", "continue", "crate", "do",
    "dyn", "else", "enum", "extern", "false", "final", "fn", "for", "gen", "if", "impl", "in", "let",
    "loop", "macro", "match", "mod", "move", "mut", "override", "priv", "pub", "ref", "return", "self",
    "Self", "static", "struct", "super", "trait", "true", "try", "type", "typeof", "unsafe", "unsized",
    "use", "virtual", "where", "while", "yield",
}

# C type -> bit length bound of its values.
C_TYPE_BITS = {"bool": 1, "uint8_t": 8, "uint16_t": 16}


class Expression:
    """A translated expression.

    ctype: C type after evaluation: bool, int, unsigned, uint8_t, uint16_t, size_t, reg, operand,
        enum:* or void.
    rtype: Rust type of the emitted code: bool, u8, u16, u32, i32, usize, literal, Operand, enum:* or unit.
    precedence: Rust precedence level of the emitted code.
    literal: the set of possible values when the expression consists of literals only.
    negative: a C int value that may be negative.
    bits: upper bound of the bit length of a non-negative integer value.
    mutating: the code calls a method that borrows self mutably.
    operator: top level binary or unary operator of the emitted code.
    kind: field, register or call for assignable places and calls.
    """

    def __init__(self, code, ctype, rtype, precedence, literal=None, negative=False, bits=32,
                 mutating=False, operator=None, kind=None):
        self.code = code
        self.ctype = ctype
        self.rtype = rtype
        self.precedence = precedence
        self.literal = literal
        self.negative = negative
        self.bits = bits
        self.mutating = mutating
        self.operator = operator
        self.kind = kind


def literal_code(value):
    return "0x%X" % value if value > 9 else str(value)


def literal_expression(value):
    return Expression(literal_code(value), "int", "literal", PRIMARY, literal={value},
                      bits=value.bit_length())


def is_enum(ctype):
    return ctype.startswith("enum:")


class SymbolTable:
    """The closed set of C++ names the generated VX0 code uses."""

    # field -> (C type, Rust place)
    FIELDS = {
        "endRequested": ("bool", "self.end_requested"),
        "op1": ("operand", "self.op1"),
        "op2": ("operand", "self.op2"),
        "opcode": ("uint8_t", "self.opcode"),
        "prefixCount": ("uint8_t", "self.prefix_count"),
        "wordSize": ("bool", "self.word_size"),
        "busyPin": ("bool", "self.busy_pin"),
    }

    # Reg enumerators that index the register file `r`.
    REGISTERS = {"ES", "CS", "SS", "DS", "IP", "IND", "OPR", "TA", "TB", "TC", "FLAGS", "LC", "AX", "CX",
                 "DX", "BX", "SP", "BP", "SI", "DI"}

    # uint16_t flag constant -> value
    FLAG_CONSTANTS = {"CF": 0x0001, "PF": 0x0004, "AF": 0x0010, "ZF": 0x0040, "SF": 0x0080, "TF": 0x0100,
                      "IF": 0x0200, "DF": 0x0400, "OF": 0x0800, "MF": 0x8000}

    # method -> (C return type, C parameter types with "type=default", Rust name, Rust receiver)
    # The receiver is "mut" for &mut self, "ref" for &self and "static" for an associated function.
    METHODS = {
        "readOperand": ("uint16_t", ["operand"], "read_operand", "mut"),
        "writeOperand": ("void", ["operand", "uint16_t"], "write_operand", "mut"),
        "evaluateAlu": ("uint16_t", [], "evaluate_alu", "mut"),
        "requestSlotReady": ("bool", [], "request_slot_ready", "mut"),
        "writeIndex": ("void", ["uint16_t"], "write_index", "mut"),
        "operandAccessReady": ("bool", [], "operand_access_ready", "mut"),
        "latchOprFromRead": ("void", [], "latch_opr_from_read", "mut"),
        "waitForQueue": ("void", ["unsigned"], "wait_for_queue", "mut"),
        "readPrefetchForMicrocode": ("uint8_t", [], "read_prefetch_for_microcode", "mut"),
        "microcodePrefetchBytes": ("size_t", [], "microcode_prefetch_bytes", "ref"),
        "jumpLocal": ("void", ["unsigned"], "jump_local", "mut"),
        "readOpr": ("uint16_t", [], "read_opr", "mut"),
        "requestRead": ("void", ["enum:Segment"], "request_read", "mut"),
        "requestWrite": ("void", ["enum:Segment", "unsigned=2"], "request_write", "mut"),
        "writeOpr": ("void", ["uint16_t"], "write_opr", "mut"),
        "commitAluFlags": ("void", [], "commit_alu_flags", "mut"),
        "jumpFar": ("void", ["uint16_t"], "jump_far", "mut"),
        "extendByte": ("uint16_t", ["uint16_t"], "extend_byte", "static"),
        "suspendPrefetch": ("void", [], "suspend_prefetch", "mut"),
        "prefetchFlushReady": ("bool", ["bool=true"], "prefetch_flush_ready", "mut"),
        "flushPrefetch": ("void", ["bool=false", "bool=false", "bool=true"], "flush_prefetch", "mut"),
        "readPc": ("uint16_t", [], "read_pc", "mut"),
        "writeByteReg": ("void", ["unsigned", "uint16_t"], "write_byte_reg", "mut"),
        "commitOperand": ("void", [], "commit_operand", "mut"),
        "readK": ("uint16_t", [], "read_k", "mut"),
        "aluZero": ("bool", [], "alu_zero", "ref"),
        "shortImmediate": ("bool", [], "short_immediate", "ref"),
        "swappedAccumulator": ("uint16_t", [], "swapped_accumulator", "ref"),
        "directionStep": ("uint16_t", [], "direction_step", "ref"),
        # The C++ parameter is unsigned. The generated code passes Reg enumerators only.
        "writeSegment": ("void", ["reg", "uint16_t", "bool=false"], "write_segment", "mut"),
        "interruptPending": ("bool", [], "interrupt_pending", "ref"),
        "repeatCondition": ("bool", ["bool"], "repeat_condition", "mut"),
        "writeFlags": ("void", ["uint16_t"], "write_flags", "mut"),
        "aluCarry": ("bool", [], "alu_carry", "ref"),
        "opcodeCondition": ("bool", [], "opcode_condition", "ref"),
        "model": ("enum:Model", [], "model", "ref"),
        "requestInterruptAcknowledge": ("void", [], "request_interrupt_acknowledge", "mut"),
        "nonnegativeResult": ("bool", [], "nonnegative_result", "ref"),
        "decrementLoopCounter": ("bool", [], "decrement_loop_counter", "mut"),
        "aluLess": ("bool", [], "alu_less", "ref"),
        "captureArithmeticSign": ("void", [], "capture_arithmetic_sign", "mut"),
        "selectInterruptVector": ("void", [], "select_interrupt_vector", "mut"),
        "requestOprLatch": ("void", [], "request_opr_latch", "mut"),
        "leaveEmulation": ("void", [], "leave_emulation", "mut"),
        "enterEmulation": ("void", [], "enter_emulation", "mut"),
        "deferInterrupt": ("void", [], "defer_interrupt", "mut"),
        "beginDecimalString": ("void", [], "begin_decimal_string", "mut"),
        "accumulateDecimalZero": ("void", [], "accumulate_decimal_zero", "mut"),
    }

    # template method -> (C parameter types, Rust name). Each takes the template arguments
    # <bool alu_repeat, bool writeFlags> and returns void.
    TEMPLATES = {
        "setupAlu": (["enum:Alu", "reg"], "setup_alu"),
        "setupDecodedAlu": (["reg"], "setup_decoded_alu"),
        "setupMul": (["reg"], "setup_mul"),
        "setupDiv": (["reg"], "setup_div"),
    }

    # enum scope -> (Rust path, allowed members)
    ENUMS = {
        "Alu": ("Alu", {"Add", "Or", "Adc", "Sbb", "And", "Sub", "Xor", "Cmp", "Rol", "Ror", "Rcl", "Rcr", "Shl",
                        "Shr", "Sar", "Rol12", "Div", "Mul", "AdjustDecimal", "AdjustAscii", "BitMask", "Inc",
                        "Dec", "Not", "Neg", "Inc2", "Dec2", "MulDiv", "Pass"}),
        "Segment": ("Segment", {"ES", "Io", "SS", "Default"}),
        "Model": ("NecVx0Model", {"V20", "V30"}),
    }

    # C declaration type -> C type
    DECLARATION_TYPES = {"uint16_t": "uint16_t", "bool": "bool", "unsigned": "unsigned"}

    # C functional cast -> C type
    CASTS = {"uint8_t": "uint8_t"}


class Statistics:
    """Counts the sign-sensitive sites by kind."""

    def __init__(self):
        self.sign_sensitive = {}

    def record(self, kind):
        self.sign_sensitive[kind] = self.sign_sensitive.get(kind, 0) + 1


class Parser:
    """Recursive-descent statement parser and precedence-climbing expression parser."""

    def __init__(self, path, tokens, statistics, receiver="mut"):
        self.path = path
        self.tokens = tokens
        self.index = 0
        self.scopes = [{}]
        self.statistics = statistics
        self.receiver = receiver

    def location(self, token=None):
        if token is None:
            if not self.tokens:
                return self.path
            token = self.tokens[min(self.index, len(self.tokens) - 1)]
        return "%s:%d" % (self.path, token.line)

    def peek(self, offset=0):
        position = self.index + offset
        return self.tokens[position].text if position < len(self.tokens) else None

    def take(self, expected=None):
        if self.index >= len(self.tokens):
            fail(self.location(), "unexpected end of body")
        token = self.tokens[self.index]
        if expected is not None and token.text != expected:
            fail(self.location(token), "expected %r, found %r" % (expected, token.text))
        self.index += 1
        return token

    def local(self, name):
        for scope in reversed(self.scopes):
            if name in scope:
                return scope[name]
        return None

    # statements

    def body(self):
        statements = []
        while self.index < len(self.tokens):
            statements += self.statement()
        return statements

    def block(self):
        if self.peek() != "{":
            fail(self.location(), "statement without braces")
        self.take("{")
        self.scopes.append({})
        statements = []
        while self.peek() != "}":
            if self.peek() is None:
                fail(self.location(), "missing '}'")
            statements += self.statement()
        self.take("}")
        self.scopes.pop()
        return statements

    def statement(self):
        if self.index >= len(self.tokens):
            fail(self.location(), "unexpected end of body")
        token = self.tokens[self.index]
        if token.text == "if":
            return self.if_statement()
        if token.text in ("break", "return"):
            self.take()
            self.take(";")
            return ["return;"]
        if token.text == "const":
            return self.declaration()
        if token.text == "(" and self.peek(1) == "void":
            return self.discard()
        if token.kind != "ident":
            fail(self.location(token), "unknown statement start %r" % token.text)
        lines = self.expression_statement()
        self.take(";")
        return lines

    def if_statement(self):
        self.take("if")
        self.take("(")
        condition = self.condition(self.expression(), self.location())
        self.take(")")
        lines = ["if %s {" % condition.code] + self.block()
        if self.peek() == "else":
            self.take("else")
            lines += ["} else {"] + self.block()
        return lines + ["}"]

    def discard(self):
        self.take("(")
        self.take("void")
        self.take(")")
        name = self.take()
        if self.local(name.text) is None or self.local(name.text).startswith("array:"):
            fail(self.location(name), "(void) of %r, which is no local" % name.text)
        self.take(";")
        return ["let _ = %s;" % name.text]

    def declaration(self):
        self.take("const")
        type_token = self.take()
        if type_token.text not in SymbolTable.DECLARATION_TYPES:
            fail(self.location(type_token), "unknown declaration type %r" % type_token.text)
        ctype = SymbolTable.DECLARATION_TYPES[type_token.text]
        name_token = self.take()
        name = name_token.text
        if name_token.kind != "ident" or not re.fullmatch(r"[a-z][a-z_]*", name):
            fail(self.location(name_token), "unsupported local name %r" % name)
        if self.local(name) is not None or name in SymbolTable.FIELDS or name in SymbolTable.METHODS:
            fail(self.location(name_token), "local %r shadows another name" % name)
        if name in RESERVED_NAMES:
            fail(self.location(name_token), "local %r collides with a name the script emits" % name)
        location = self.location(name_token)
        self.take("=")
        value = self.convert(self.expression(), ctype, location)
        self.take(";")
        self.scopes[-1][name] = ctype
        return ["let %s: %s = %s;" % (name, RUST_TYPE[ctype], value)]

    def expression_statement(self):
        location = self.location()
        target = self.unary()
        operator = self.peek()
        if operator in ("=", "|=", "&=", "^="):
            self.take()
            value = self.expression()
            return self.assign(target, operator, value, location)
        if operator is not None and operator.endswith("="):
            fail(location, "unsupported assignment operator %r" % operator)
        if target.kind != "call":
            fail(location, "expression statement without effect")
        return [target.code + ";"]

    def assign(self, target, operator, value, location):
        if target.kind not in ("field", "register"):
            fail(location, "assignment to a non-assignable expression")
        if operator == "=":
            return ["%s = %s;" % (target.code, self.convert(value, target.ctype, location))]
        if value.mutating:
            fail(location, "compound assignment %r with a mutating right side" % operator)
        rtype = RUST_TYPE[target.ctype]
        if value.rtype == rtype or (value.rtype == "literal" and rtype in UNSIGNED_WIDTH and
                                    self.literal_fits(value, rtype)):
            return ["%s %s %s;" % (target.code, operator, value.code)]
        combined = self.binary(target, operator[0], value, location)
        return ["%s = %s;" % (target.code, self.convert(combined, target.ctype, location))]

    # expressions

    def expression(self):
        location = self.location()
        condition = self.binary_level(0)
        if self.peek() != "?":
            return condition
        self.take("?")
        when_true = self.expression()
        self.take(":")
        when_false = self.expression()
        return self.conditional(condition, when_true, when_false, location)

    def conditional(self, condition, when_true, when_false, location):
        test = self.condition(condition, location)
        mutating = test.mutating or when_true.mutating or when_false.mutating
        if when_true.ctype == "bool" and when_false.ctype == "bool":
            code = "if %s { %s } else { %s }" % (test.code, when_true.code, when_false.code)
            return Expression(code, "bool", "bool", CONDITIONAL, mutating=mutating)
        ctype = self.arithmetic_type(when_true, when_false, location)
        if when_true.literal is not None and when_false.literal is not None:
            values = when_true.literal | when_false.literal
            code = "if %s { %s } else { %s }" % (test.code, when_true.code, when_false.code)
            return Expression(code, ctype, "literal", CONDITIONAL, literal=values,
                              negative=any(value < 0 for value in values),
                              bits=max(value.bit_length() for value in values), mutating=mutating)
        rtype = self.common_rust_type(when_true, when_false)
        code = "if %s { %s } else { %s }" % (test.code, self.represent(when_true, rtype, location)[0],
                                              self.represent(when_false, rtype, location)[0])
        return Expression(code, ctype, rtype, CONDITIONAL,
                          negative=ctype == "int" and (when_true.negative or when_false.negative),
                          bits=max(when_true.bits, when_false.bits), mutating=mutating)

    LEVELS = [["||"], ["&&"], ["|"], ["^"], ["&"], ["==", "!="], ["<", ">", "<=", ">="], ["<<", ">>"],
              ["+", "-"], ["*", "/", "%"]]

    def binary_level(self, level):
        if level == len(self.LEVELS):
            return self.unary()
        left = self.binary_level(level + 1)
        while self.peek() in self.LEVELS[level]:
            location = self.location()
            operator = self.take().text
            right = self.binary_level(level + 1)
            left = self.binary(left, operator, right, location)
        return left

    @staticmethod
    def promote(expression):
        if expression.ctype in ("bool", "uint8_t", "uint16_t", "int"):
            return "int"
        return expression.ctype

    def arithmetic_type(self, left, right, location):
        types = {self.promote(left), self.promote(right)}
        for ctype in types:
            if ctype not in ("int", "unsigned"):
                fail(location, "arithmetic on C type %s" % ctype)
        return "unsigned" if "unsigned" in types else "int"

    @staticmethod
    def literal_fits(expression, rtype):
        return all(0 <= value < (1 << UNSIGNED_WIDTH[rtype]) for value in expression.literal)

    def common_rust_type(self, left, right):
        """Returns the narrowest exact Rust type for a bitwise operation or a comparison."""
        for this, other in ((left, right), (right, left)):
            if this.rtype in ("u8", "u16") and other.rtype == "literal" and self.literal_fits(other, this.rtype):
                return this.rtype
        if left.rtype == right.rtype and left.rtype in ("u8", "u16", "u32"):
            return left.rtype
        return "u32"

    def represent(self, expression, rtype, location):
        """Returns (code, precedence, operator) of an integer expression in the Rust type `rtype`."""
        if expression.rtype == rtype:
            return expression.code, expression.precedence, expression.operator
        if expression.rtype == "literal":
            if rtype not in UNSIGNED_WIDTH or not self.literal_fits(expression, rtype):
                fail(location, "literal out of range of %s" % rtype)
            return expression.code, expression.precedence, expression.operator
        if expression.rtype == "bool" and rtype in ("u8", "u16", "u32"):
            return "%s::from(%s)" % (rtype, expression.code), PRIMARY, None
        if expression.rtype in ("u8", "u16") and rtype in UNSIGNED_WIDTH and \
                UNSIGNED_WIDTH[expression.rtype] < UNSIGNED_WIDTH[rtype]:
            return "%s::from(%s)" % (rtype, expression.code), PRIMARY, None
        fail(location, "cannot represent %s (%s) as %s" % (expression.rtype, expression.ctype, rtype))

    @staticmethod
    def wrap(code, precedence, minimum):
        return "(%s)" % code if precedence < minimum or precedence == CONDITIONAL else code

    def operand(self, expression, rtype, parent, location, right_side=False):
        code, precedence, operator = self.represent(expression, rtype, location)
        level = OPERATOR_PRECEDENCE[parent]
        required = level + 1 if (right_side or level == COMPARE) else level
        needs = precedence < required or precedence == CONDITIONAL
        if operator in OPERATOR_PRECEDENCE and operator != parent and level >= COMPARE:
            needs = True
        if precedence == CAST and parent in ("<", "<<") and not right_side:
            needs = True
        return "(%s)" % code if needs else code

    def require_non_negative(self, expression, kind, location):
        if self.promote(expression) != "int":
            return
        self.statistics.record(kind)
        if expression.negative or expression.bits > 31:
            fail(location, "sign-sensitive %s on an int operand without a proven sign" % kind)

    @staticmethod
    def require_sequenced(left, operator, right, location):
        """Fails when both operands of an unsequenced operator call a method that mutates self."""
        if left.mutating and right.mutating:
            fail(location, "both operands of the unsequenced operator %r call a mutating method" % operator)

    def binary(self, left, operator, right, location):
        mutating = left.mutating or right.mutating
        if operator not in ("&&", "||"):
            self.require_sequenced(left, operator, right, location)
        if operator in ("&&", "||"):
            level = OPERATOR_PRECEDENCE[operator]
            codes = []
            for side in (self.condition(left, location), self.condition(right, location)):
                needs = side.precedence < level or side.precedence == CONDITIONAL or \
                    (side.operator in ("&&", "||") and side.operator != operator)
                codes.append("(%s)" % side.code if needs else side.code)
            return Expression("%s %s %s" % (codes[0], operator, codes[1]), "bool", "bool", level,
                              mutating=mutating, operator=operator)
        if operator in ("==", "!=", "<", ">", "<=", ">="):
            return self.comparison(left, operator, right, location)
        if operator in ("/", "%"):
            fail(location, "operator %r is outside the supported grammar" % operator)
        ctype = self.arithmetic_type(left, right, location)
        if left.literal is not None and right.literal is not None and \
                len(left.literal) == 1 and len(right.literal) == 1 and operator in ("&", "|", "^", "<<"):
            a = next(iter(left.literal))
            b = next(iter(right.literal))
            if a < 0 or b < 0:
                fail(location, "constant operation on a negative literal")
            value = {"&": a & b, "|": a | b, "^": a ^ b, "<<": a << b}[operator]
            if value >= (1 << 31):
                fail(location, "constant operation exceeds int")
            level = OPERATOR_PRECEDENCE[operator]
            code = "%s %s %s" % (self.wrap(left.code, left.precedence, level), operator,
                                 self.wrap(right.code, right.precedence, level + 1))
            return Expression(code, ctype, "literal", level, literal={value}, bits=value.bit_length(),
                              operator=operator)
        if operator in ("<<", ">>"):
            if right.literal is None or len(right.literal) != 1:
                fail(location, "shift by a non-constant amount")
            amount = next(iter(right.literal))
            if not 0 <= amount < 16:
                fail(location, "shift amount %d out of range" % amount)
            if operator == ">>":
                self.require_non_negative(left, "right shift", location)
                rtype = left.rtype if left.rtype in ("u8", "u16", "u32") else "u32"
                code = "%s >> %d" % (self.operand(left, rtype, ">>", location), amount)
                return Expression(code, ctype, rtype, SHIFT, bits=max(left.bits - amount, 0),
                                  mutating=mutating, operator=">>")
            code = "%s << %d" % (self.operand(left, "u32", "<<", location), amount)
            bits = left.bits + amount
            return Expression(code, ctype, "u32", SHIFT, bits=min(bits, 32),
                              negative=ctype == "int" and (left.negative or bits > 31),
                              mutating=mutating, operator="<<")
        if operator in ("&", "|", "^"):
            rtype = self.common_rust_type(left, right)
            code = "%s %s %s" % (self.operand(left, rtype, operator, location), operator,
                                 self.operand(right, rtype, operator, location, True))
            if operator == "&":
                proven = [side.bits for side in (left, right) if not side.negative]
                bits = min(proven) if proven else 32
                negative = ctype == "int" and left.negative and right.negative
            else:
                bits = max(left.bits, right.bits)
                negative = ctype == "int" and (left.negative or right.negative)
            return Expression(code, ctype, rtype, OPERATOR_PRECEDENCE[operator], bits=bits,
                              negative=negative, mutating=mutating, operator=operator)
        if operator in ("+", "-", "*"):
            method = {"+": "wrapping_add", "-": "wrapping_sub", "*": "wrapping_mul"}[operator]
            if left.rtype == "literal":
                receiver = "%du32" % next(iter(left.literal)) if len(left.literal) == 1 else None
                if receiver is None:
                    fail(location, "conditional literal as method receiver")
            else:
                code, precedence, _ = self.represent(left, "u32", location)
                receiver = self.wrap(code, precedence, PRIMARY)
            argument = self.represent(right, "u32", location)[0]
            bits = {"+": max(left.bits, right.bits) + 1, "*": left.bits + right.bits, "-": 32}[operator]
            negative = ctype == "int" and (operator == "-" or left.negative or right.negative or bits > 31)
            return Expression("%s.%s(%s)" % (receiver, method, argument), ctype, "u32", PRIMARY,
                              bits=min(bits, 32), negative=negative, mutating=mutating)
        fail(location, "unsupported operator %r" % operator)

    def comparison(self, left, operator, right, location):
        self.require_sequenced(left, operator, right, location)
        mutating = left.mutating or right.mutating
        level = COMPARE
        if left.ctype == "bool" and right.ctype == "bool":
            if operator not in ("==", "!="):
                fail(location, "ordering comparison of bool values")
            code = "%s %s %s" % (self.wrap(left.code, left.precedence, level + 1), operator,
                                 self.wrap(right.code, right.precedence, level + 1))
            return Expression(code, "bool", "bool", level, mutating=mutating, operator=operator)
        if is_enum(left.ctype) or is_enum(right.ctype):
            if left.ctype != right.ctype or operator not in ("==", "!="):
                fail(location, "invalid enum comparison")
            return Expression("%s %s %s" % (left.code, operator, right.code), "bool", "bool", level,
                              mutating=mutating, operator=operator)
        if "size_t" in (left.ctype, right.ctype):
            this, other = (left, right) if left.ctype == "size_t" else (right, left)
            if this is not left or other.literal is None or len(other.literal) != 1 or \
                    min(other.literal) < 0:
                fail(location, "size_t is only compared against a non-negative literal on the right")
            return Expression("%s %s %s" % (this.code, operator, other.code), "bool", "bool", level,
                              mutating=mutating, operator=operator)
        ctype = self.arithmetic_type(left, right, location)
        if operator not in ("==", "!=") and ctype == "int":
            self.require_non_negative(left, "ordering comparison", location)
            self.require_non_negative(right, "ordering comparison", location)
        rtype = self.common_rust_type(left, right)
        code = "%s %s %s" % (self.operand(left, rtype, operator, location), operator,
                             self.operand(right, rtype, operator, location, True))
        return Expression(code, "bool", "bool", level, mutating=mutating, operator=operator)

    def condition(self, expression, location):
        """Converts an expression to bool, as a C condition does."""
        if expression.ctype == "bool":
            return expression
        if is_enum(expression.ctype) or expression.ctype in ("void", "operand", "reg"):
            fail(location, "%s used as condition" % expression.ctype)
        return self.comparison(expression, "!=", literal_expression(0), location)

    def unary(self):
        token = self.tokens[self.index] if self.index < len(self.tokens) else None
        if token is None:
            fail(self.location(), "unexpected end of expression")
        location = self.location(token)
        if token.text == "!":
            self.take()
            operand = self.condition(self.unary(), location)
            if operand.operator == "!=" and operand.code.endswith(" != 0"):
                return Expression(operand.code[:-len(" != 0")] + " == 0", "bool", "bool", COMPARE,
                                  mutating=operand.mutating, operator="==")
            return Expression("!" + self.wrap(operand.code, operand.precedence, UNARY), "bool", "bool",
                              UNARY, mutating=operand.mutating, operator="!")
        if token.text == "~":
            self.take()
            operand = self.unary()
            ctype = self.arithmetic_type(operand, operand, location)
            if operand.literal is not None:
                if len(operand.literal) != 1 or min(operand.literal) < 0:
                    fail(location, "complement of a negative or conditional literal")
                return Expression("!%su32" % literal_code(min(operand.literal)), ctype, "u32", UNARY,
                                  negative=ctype == "int")
            code, precedence, _ = self.represent(operand, "u32", location)
            return Expression("!" + self.wrap(code, precedence, UNARY), ctype, "u32", UNARY,
                              negative=ctype == "int", mutating=operand.mutating)
        if token.text == "-":
            self.take()
            operand = self.unary()
            if operand.literal is None or len(operand.literal) != 1 or operand.rtype != "literal":
                fail(location, "unary minus on a non-literal")
            value = -next(iter(operand.literal))
            return Expression(str(value), "int", "literal", UNARY, literal={value}, negative=True)
        if token.text == "(":
            self.take("(")
            inner = self.expression()
            self.take(")")
            return inner
        return self.primary()

    def arguments(self):
        self.take("(")
        values = []
        while self.peek() != ")":
            values.append(self.expression())
            if self.peek() == ",":
                self.take(",")
            elif self.peek() != ")":
                fail(self.location(), "expected ',' or ')'")
        self.take(")")
        return values

    def convert(self, expression, ctype, location):
        """Returns the code of `expression` converted to C type `ctype`, as C assignment does."""
        if is_enum(ctype) or is_enum(expression.ctype) or "operand" in (ctype, expression.ctype) or \
                "reg" in (ctype, expression.ctype):
            if expression.ctype != ctype:
                fail(location, "cannot convert %s to %s" % (expression.ctype, ctype))
            return expression.code
        if expression.ctype == "void":
            fail(location, "void value used")
        if ctype == "bool":
            return self.condition(expression, location).code
        if ctype == "size_t" or expression.ctype == "size_t":
            fail(location, "cannot convert %s to %s" % (expression.ctype, ctype))
        if ctype == "int":
            fail(location, "conversion to int")
        target = RUST_TYPE[ctype]
        width = UNSIGNED_WIDTH[target]
        if expression.rtype == "literal":
            truncated = {value & ((1 << width) - 1) for value in expression.literal}
            if truncated == expression.literal:
                return expression.code
            if len(truncated) != 1:
                fail(location, "conditional literal needs truncation")
            return literal_code(next(iter(truncated)))
        if expression.rtype == target:
            return expression.code
        if expression.rtype == "bool":
            return "%s::from(%s)" % (target, expression.code)
        if expression.rtype in ("u8", "u16") and UNSIGNED_WIDTH[expression.rtype] < width:
            return "%s::from(%s)" % (target, expression.code)
        if expression.rtype in ("u8", "u16", "u32"):
            return "%s as %s" % (self.wrap(expression.code, expression.precedence, CAST), target)
        fail(location, "cannot convert %s to %s" % (expression.rtype, ctype))

    def call(self, name, return_type, parameters, values, receiver, location, template=""):
        """Emits a call of runtime method `name` with C++ default arguments filled in."""
        if len(values) > len(parameters):
            fail(location, "too many arguments")
        if sum(value.mutating for value in values) > 1:
            fail(location, "two arguments call a mutating method in an unspecified order")
        converted = []
        mutating = receiver == "mut"
        for position, parameter in enumerate(parameters):
            ctype, _, default = parameter.partition("=")
            if position < len(values):
                value = values[position]
                if mutating and value.mutating:
                    fail(location, "mutating call inside the arguments of a mutating call")
                mutating = mutating or value.mutating
                converted.append(self.convert(value, ctype, location))
            elif default:
                converted.append(default)
            else:
                fail(location, "missing argument %d" % (position + 1))
        if mutating and self.receiver != "mut":
            fail(location, "mutating call in a function of a shared receiver")
        prefix = "Self::" if receiver == "static" else "self."
        return Expression("%s%s%s(%s)" % (prefix, name, template, ", ".join(converted)), return_type,
                          RUST_TYPE.get(return_type, return_type if is_enum(return_type) else "unit"), PRIMARY,
                          bits=C_TYPE_BITS.get(return_type, 32), mutating=mutating, kind="call")

    def primary(self):
        token = self.take()
        text = token.text
        location = self.location(token)
        if token.kind in ("hex", "dec"):
            unsigned = text[-1] in "uU"
            value = int(text.rstrip("uU"), 0)
            if value >= (1 << 31):
                fail(location, "literal outside the int range")
            if unsigned:
                fail(location, "unsigned literal suffix")
            return literal_expression(value)
        if token.kind != "ident":
            fail(location, "unexpected token %r" % text)
        if text in ("true", "false"):
            return Expression(text, "bool", "bool", PRIMARY, bits=1)
        if text in SymbolTable.CASTS:
            values = self.arguments()
            if len(values) != 1:
                fail(location, "%s() takes one argument" % text)
            argument = values[0]
            target = SymbolTable.CASTS[text]
            code = self.convert(argument, target, location)
            if argument.rtype == "literal":
                return literal_expression(int(code, 0))
            if argument.rtype == RUST_TYPE[target]:
                return argument
            return Expression(code, target, RUST_TYPE[target], CAST, bits=C_TYPE_BITS[target],
                              mutating=argument.mutating)
        if self.peek() == "::":
            if text not in SymbolTable.ENUMS:
                fail(location, "unknown scope %r" % text)
            self.take("::")
            member = self.take().text
            path, members = SymbolTable.ENUMS[text]
            if member not in members:
                fail(location, "unknown member %s::%s" % (text, member))
            return Expression("%s::%s" % (path, member), "enum:" + text, "enum:" + text, PRIMARY)
        local = self.local(text)
        if local is not None:
            return Expression(text, local, RUST_TYPE[local], PRIMARY, bits=C_TYPE_BITS.get(local, 32))
        if text in SymbolTable.FIELDS:
            ctype, place = SymbolTable.FIELDS[text]
            return Expression(place, ctype, RUST_TYPE[ctype], PRIMARY, bits=C_TYPE_BITS.get(ctype, 32),
                              kind="field")
        if text == "r":
            self.take("[")
            index = self.take()
            self.take("]")
            if index.text not in SymbolTable.REGISTERS:
                fail(location, "r index must be a Reg enumerator")
            return Expression("self.registers[%s]" % index.text, "uint16_t", "u16", PRIMARY, bits=16,
                              kind="register")
        if text in SymbolTable.REGISTERS:
            return Expression(text, "reg", "usize", PRIMARY)
        if text in SymbolTable.FLAG_CONSTANTS:
            value = SymbolTable.FLAG_CONSTANTS[text]
            return Expression(text, "uint16_t", "u16", PRIMARY, bits=value.bit_length())
        if text in SymbolTable.TEMPLATES:
            parameters, name = SymbolTable.TEMPLATES[text]
            self.take("<")
            flags = []
            for position in range(2):
                flag = self.take()
                if flag.text not in ("true", "false"):
                    fail(location, "template argument %r is no bool literal" % flag.text)
                flags.append(flag.text)
                self.take("," if position == 0 else ">")
            return self.call(name, "void", parameters, self.arguments(), "mut", location,
                             "::<%s>" % ", ".join(flags))
        if text in SymbolTable.METHODS:
            return_type, parameters, name, receiver = SymbolTable.METHODS[text]
            return self.call(name, return_type, parameters, self.arguments(), receiver, location)
        fail(location, "unknown identifier %r" % text)


def emit_lines(lines, depth):
    """Indents emitted statement lines, starting at `depth` levels of four spaces."""
    out = []
    for line in lines:
        if line.startswith("}"):
            depth -= 1
        out.append("    " * depth + line)
        if line.endswith("{"):
            depth += 1
    return out


class Block:
    def __init__(self, labels, comments, lines):
        self.labels = labels
        self.comments = comments
        self.lines = lines


def read_lines(path):
    with open(path, encoding="ascii") as file:
        lines = file.read().split("\n")
    if not lines or lines[-1] != "":
        fail(path, "missing final newline")
    lines.pop()
    return lines


def parse_dispatch(path, statistics):
    lines = read_lines(path)
    number = 0

    def location():
        return "%s:%d" % (path, number + 1)

    if lines[:1] != ["// Generated from NEC microcode. Do not edit."]:
        fail("%s:1" % path, "unexpected header %r" % lines[:1])
    number = 1
    blocks = []
    seen = set()
    comments = []
    labels = []
    while number < len(lines):
        line = lines[number]
        if line == "":
            if labels:
                fail(location(), "empty line between case label and body")
            number += 1
            continue
        if line.startswith("//"):
            if labels:
                fail(location(), "comment between case label and body")
            comments.append(line.rstrip())
            number += 1
            continue
        match = re.fullmatch(r"case (0x[0-9a-f]{4}):", line)
        if match:
            label = int(match.group(1), 16)
            if label in seen:
                fail(location(), "duplicate case 0x%04x" % label)
            if label >= 0x8000:
                fail(location(), "case 0x%04x outside the microcode address space" % label)
            seen.add(label)
            labels.append(label)
            number += 1
            continue
        if line == "{":
            if not labels:
                fail(location(), "body without case label")
            start = number + 1
            end = start
            while end < len(lines) and lines[end] != "}":
                if not lines[end].startswith("    ") and lines[end] != "":
                    fail("%s:%d" % (path, end + 1), "unexpected body indentation")
                end += 1
            if end == len(lines):
                fail(location(), "unterminated case body")
            tokens = tokenize(path, start + 1, lines[start:end])
            if len(tokens) < 2 or tokens[-2].text != "break" or tokens[-1].text != ";":
                fail("%s:%d" % (path, end), "case body does not end with break")
            body = Parser(path, tokens, statistics).body()
            body.pop()
            blocks.append(Block(labels, comments, body))
            comments = []
            labels = []
            number = end + 1
            continue
        fail(location(), "unknown line %r" % line)
    if labels or comments:
        fail(location(), "labels or comments after the last body")
    return blocks


CONDITIONS_HEADER = [
    "// OPC predicates resolved from the condition decoder PLA.",
    "bool opcodeCondition() const {",
]


def parse_conditions(path, statistics):
    """Parses `opcodeCondition()`: two declarations and a switch whose cases return a condition."""
    lines = read_lines(path)
    if lines[:2] != CONDITIONS_HEADER:
        fail("%s:1" % path, "unexpected header")
    while lines and lines[-1] == "":
        lines.pop()
    if lines[-1] != "}":
        fail("%s:%d" % (path, len(lines)), "missing closing brace")
    tokens = tokenize(path, 3, lines[2:-1])
    parser = Parser(path, tokens, statistics, receiver="ref")
    out = []
    while parser.peek() == "const":
        out += parser.declaration()
    parser.take("switch")
    parser.take("(")
    location = parser.location()
    selector = parser.expression()
    if selector.ctype != "unsigned" or selector.rtype != "u32":
        fail(location, "switch selector must be an unsigned local")
    parser.take(")")
    parser.take("{")
    out.append("match %s {" % selector.code)
    cases = set()
    while parser.peek() == "case":
        parser.take("case")
        label = parser.take()
        if label.kind != "dec" or int(label.text) in cases:
            fail(parser.location(label), "invalid or duplicate case %r" % label.text)
        cases.add(int(label.text))
        parser.take(":")
        parser.take("return")
        value = parser.condition(parser.expression(), parser.location())
        parser.take(";")
        out.append("%s => %s," % (label.text, value.code))
    parser.take("default")
    parser.take(":")
    parser.take("return")
    value = parser.condition(parser.expression(), parser.location())
    parser.take(";")
    out.append("_ => %s," % value.code)
    parser.take("}")
    if parser.index != len(tokens):
        fail(parser.location(), "unexpected tokens after the switch")
    if cases != set(range(len(cases))):
        fail(path, "case labels are not consecutive from 0")
    return out + ["}"]


def table_body(path, lines, header, element, count=None):
    """Parses the elements of the table that starts with `header`."""
    try:
        start = lines.index(header)
    except ValueError:
        fail(path, "missing table %r" % header)
    values = []
    number = start + 1
    while number < len(lines) and lines[number] != "};":
        match = re.fullmatch(element, lines[number])
        if not match:
            fail("%s:%d" % (path, number + 1), "unknown table line %r" % lines[number])
        values.append(match)
        number += 1
    if number == len(lines):
        fail("%s:%d" % (path, start + 1), "unterminated table")
    if count is not None and len(values) != count:
        fail("%s:%d" % (path, start + 1), "table has %d lines, expected %d" % (len(values), count))
    return values, start, number


# Debugger functions of the tables file. The script validates them and emits nothing.
DEBUG_FUNCTIONS = [
    "static uint16_t debugWordIndex(uint16_t address) {",
    "    if (address >= 0x8000) { return 0xffff; }",
    "    const auto base = columns[directory[address >> 4]][(address >> 2) & 3];",
    "    return base == 0xffff ? 0xffff : uint16_t(base + (address & 3));",
    "}",
    "",
    "const char* GeneratedCpu::microcodeDisassembly(uint16_t address) const {",
    "    const auto index = debugWordIndex(address & 0x7fff);",
    "    if (index == 0xffff) { return \"\"; }",
    "    if (model_ == Model::V20) {",
    "        switch (index) {",
    "        case 0x1dc: return \"1DC: A -> tmpC                      ---  IC=SUSP, EC=INTA, SR=None\";",
    "        case 0x1dd: return \"1DD: OPR -> A                       F--  --\";",
    "        case 0x1de: return \"1DE: AL:AH -> tmpBL                 ---  --\";",
    "        case 0x1df: return \"1DF: tmpC -> A                      ---  CALL INT (02) -> 7100 [Line 1E8]\";",
    "        default: break;",
    "        }",
    "    }",
    "    return disassembly[index];",
    "}",
    "",
    "uint16_t GeneratedCpu::microcodeListingLine(uint16_t address) const {",
    "    const auto index = debugWordIndex(address);",
    "    if (index == 0xffff) { return 0xffff; }",
    "    const unsigned gap = model_ == Model::V20 ? 0x1e0 : 0x1dc;",
    "    return uint16_t(index + (index >= gap ? 4 : 0));",
    "}",
    "",
    "} // namespace marty::nec",
]

TABLES_PREAMBLE = [
    "// Generated NEC V20/V30 tables. Do not edit.",
    '#include "GeneratedCpu.h"',
    "",
    "namespace marty::nec {",
    "using Cpu = GeneratedCpu;",
    "const GeneratedCpu::Model GeneratedCpu::defaultModel = GeneratedCpu::Model::V30;",
]

DECODE_FIELDS = ["word", "modrm", "read_ea", "write_ea", "direction", "accumulator", "segment", "miscellaneous"]
DECODE_KINDS = ["native", "0F", "8080", "ED"]


def parse_tables(path):
    lines = read_lines(path)
    consumed = set()

    def mark(start, end):
        consumed.update(range(start, end + 1))

    if lines[:len(TABLES_PREAMBLE)] != TABLES_PREAMBLE:
        fail("%s:1" % path, "unexpected preamble")
    mark(0, len(TABLES_PREAMBLE) - 1)

    rows, start, end = table_body(path, lines, "static const uint16_t columns[][4] = {",
                                  r"    \{([0-9]+), ([0-9]+), ([0-9]+), ([0-9]+)\},")
    columns = [[int(value) for value in row.groups()] for row in rows]
    for index, row in enumerate(columns):
        for value in row:
            if value != NO_WORD and (value >= ROM_WORDS or value % 4 != 0):
                fail("%s:%d" % (path, start + 2 + index), "column word %d out of range" % value)
    mark(start, end)

    rows, start, end = table_body(path, lines, "static const uint16_t directory[%d] = {" % DIRECTORY_ENTRIES,
                                  r"    ((?:[0-9]+, ){15}[0-9]+),", DIRECTORY_ENTRIES // 16)
    directory = []
    for index, row in enumerate(rows):
        for value in row.group(1).split(", "):
            if int(value) >= len(columns):
                fail("%s:%d" % (path, start + 2 + index), "directory entry %s out of range" % value)
            directory.append(int(value))
    mark(start, end)

    alu = SymbolTable.ENUMS["Alu"][1]
    rows, start, end = table_body(path, lines, "const Cpu::Alu GeneratedCpu::xiBanks[][8] = {",
                                  r"    \{((?:Cpu::Alu::[A-Za-z0-9]+, ){7}Cpu::Alu::[A-Za-z0-9]+)\},", XI_BANK_ROWS)
    xi_banks = []
    for index, row in enumerate(rows):
        members = [value[len("Cpu::Alu::"):] for value in row.group(1).split(", ")]
        for member in members:
            if member not in alu:
                fail("%s:%d" % (path, start + 2 + index), "unknown Alu member %r" % member)
        xi_banks.append(members)
    mark(start, end)

    entries, start, end = table_body(
        path, lines, "const Cpu::InstructionInfo GeneratedCpu::opcodeDecodeTable[%d] = {" % DECODE_ENTRIES,
        r"    \{(0x[0-9a-f]{4}), " + "(true|false), " * len(DECODE_FIELDS) +
        r"([0-9]+), ([0-9]+)\}, // (native|0F|8080|ED) ([0-9A-F]{2})", DECODE_ENTRIES)
    decode_table = []
    for index, entry in enumerate(entries):
        line = "%s:%d" % (path, start + 2 + index)
        groups = entry.groups()
        if DECODE_KINDS.index(groups[11]) != index // 256 or int(groups[12], 16) != index % 256:
            fail(line, "decode entry out of order")
        address = int(groups[0], 16)
        if address >= 0x8000:
            fail(line, "entry address outside the microcode address space")
        operation, bank = int(groups[9]), int(groups[10])
        if operation > 15 or bank >= XI_BANK_ROWS:
            fail(line, "group operation or XI bank out of range")
        decode_table.append((address, [value == "true" for value in groups[1:9]], operation, bank))
    mark(start, end)

    entries, start, end = table_body(path, lines, "static const char* const disassembly[%d] = {" % ROM_WORDS,
                                     r'    "([0-9A-F]{3}):[ -~]*",', ROM_WORDS)
    for index, entry in enumerate(entries):
        if int(entry.group(1), 16) != index:
            fail("%s:%d" % (path, start + 2 + index), "disassembly entry out of order")
    mark(start, end)

    if lines[end + 1:end + 2] != [""] or lines[end + 2:] != DEBUG_FUNCTIONS:
        fail("%s:%d" % (path, end + 2), "unexpected debugger functions")
    mark(end + 1, len(lines) - 1)

    for index, line in enumerate(lines):
        if index not in consumed and line.strip() != "":
            fail("%s:%d" % (path, index + 1), "unknown line %r" % line)

    return {"columns": columns, "directory": directory, "xi_banks": xi_banks, "decode_table": decode_table}


def word_index(tables, address):
    """Returns the ROM word of microcode address `address`, as `debugWordIndex` computes it."""
    base = tables["columns"][tables["directory"][address >> 4]][(address >> 2) & 3]
    return NO_WORD if base == NO_WORD else base + (address & 3)


def check_coverage(blocks, tables):
    labels = [label for block in blocks for label in block.labels]
    if len(blocks) != EXPECTED_BLOCKS:
        fail("dispatch", "found %d blocks, expected %d" % (len(blocks), EXPECTED_BLOCKS))
    if len(labels) != EXPECTED_LABELS:
        fail("dispatch", "found %d case labels, expected %d" % (len(labels), EXPECTED_LABELS))
    for label in labels:
        if word_index(tables, label) == NO_WORD:
            fail("dispatch", "case 0x%04x has no ROM word in the tables" % label)


def hex4(value):
    return "0x%04X" % value


def emit(blocks, conditions, tables):
    out = []
    out.append("//! Microcode words and decode tables of the NEC V20 and V30.")
    out.append("//!")
    out.append("//! Generated by `codegen/transpile_vx0.py` from the vendored files of the microcoded VX0")
    out.append("//! core by Daniel Balsom, `codegen/microcode_dispatch.inc`, `codegen/microcode_tables.cpp`")
    out.append("//! and `codegen/microcode_conditions.inc`. Do not edit.")
    out.append("")
    out.append("use super::*;")
    out.append("")

    out.append("/// ALU operation of every XI bank and operation field value.")
    out.append("pub(super) static XI_BANKS: [[Alu; %d]; %d] = [" % (XI_BANK_COLUMNS, XI_BANK_ROWS))
    for row in tables["xi_banks"]:
        out.append("[%s]," % ", ".join("Alu::" + member for member in row))
    out.append("];")
    out.append("")

    out.append("/// Decode entry of every native, 0F, 8080 and ED opcode.")
    out.append("pub(super) static OPCODE_DECODE_TABLE: [InstructionInfo; %d] = [" % DECODE_ENTRIES)
    for index, (address, flags, operation, bank) in enumerate(tables["decode_table"]):
        fields = ", ".join("%s: %s" % (name, "true" if value else "false") for name, value in zip(DECODE_FIELDS, flags))
        out.append("InstructionInfo { entry: %s, %s, group_operation: %d, xi_bank: %d }, // %s %02X" % (
            hex4(address), fields, operation, bank, DECODE_KINDS[index // 256], index % 256))
    out.append("];")
    out.append("")

    out.append("impl NecVx0 {")
    out.append("    /// Returns the OPC condition of the condition decoder PLA for the current opcode.")
    out.append("    pub(super) fn opcode_condition(&self) -> bool {")
    out += emit_lines(conditions, 2)
    out.append("    }")
    out.append("")
    out.append("    /// Executes the microcode word at `%s`." % DISPATCH_ADDRESS)
    out.append("    pub(super) fn execute_microcode(&mut self, %s: u16) {" % DISPATCH_ADDRESS)
    out.append("        match %s {" % DISPATCH_ADDRESS)
    for block in blocks:
        for comment in block.comments:
            out.append("            " + comment)
        out.append("            %s => {" % " | ".join(hex4(label) for label in block.labels))
        out += emit_lines(block.lines, 4)
        out.append("            }")
    out.append("            _ => {}")
    out.append("        }")
    out.append("    }")
    out.append("}")
    return "\n".join(out) + "\n"


def main(arguments):
    if len(arguments) != 5:
        sys.stderr.write(__doc__)
        return 2
    dispatch_path, tables_path, conditions_path, output_path = arguments[1:]
    statistics = Statistics()
    try:
        blocks = parse_dispatch(dispatch_path, statistics)
        conditions = parse_conditions(conditions_path, statistics)
        tables = parse_tables(tables_path)
        check_coverage(blocks, tables)
        rust = emit(blocks, conditions, tables)
        rust.encode("ascii")
    except TranspileError as error:
        sys.stderr.write("transpile_vx0: error: %s\n" % error)
        return 1
    except UnicodeError as error:
        sys.stderr.write("transpile_vx0: error: non-ASCII input or output: %s\n" % error)
        return 1
    with open(output_path, "w", encoding="ascii") as file:
        file.write(rust)
    print("transpile_vx0: %d blocks with %d case labels, every label maps to a ROM word"
          % (len(blocks), sum(len(block.labels) for block in blocks)))
    for kind, count in sorted(statistics.sign_sensitive.items()):
        print("transpile_vx0: %d sign-sensitive %s sites, all with a proven non-negative operand"
              % (count, kind))
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
