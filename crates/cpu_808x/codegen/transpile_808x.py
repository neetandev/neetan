#!/usr/bin/env python3
r"""Transpile the generated files of the microcoded 808X core by Daniel Balsom to Rust.

Usage:
    python3 codegen/transpile_808x.py codegen/microcode_dispatch.inc \
        codegen/microcode_tables.cpp src/intel808x/microcode_generated.rs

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

EXPECTED_ARMS = 459
TABLE_SLOTS = 512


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
    """Splits body lines into tokens and trailing comments. Fails on any unknown character."""
    tokens = []
    comments = {}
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
                if not tokens or tokens[-1].line != number:
                    fail("%s:%d" % (path, number), "comment line inside a case body")
                comments[number] = match.group(kind).rstrip()
            elif kind == "number":
                tokens.append(Token(number_kind("%s:%d" % (path, number), match.group(kind)), match.group(kind),
                                    number))
            else:
                tokens.append(Token(kind, match.group(kind), number))
            position = match.end()
    return tokens, comments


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

# C type -> Rust type of its value. A C int value is carried as u32.
RUST_TYPE = {
    "bool": "bool",
    "int": "u32",
    "unsigned": "u32",
    "uint8_t": "u8",
    "uint16_t": "u16",
    "size_t": "usize",
}

# Names the emitted Rust code uses itself, and the Rust keywords. A C++ local must not use them.
HOISTED_ARGUMENT = "argument"
DISPATCH_ID = "id"
RESERVED_NAMES = {
    HOISTED_ARGUMENT, DISPATCH_ID,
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

    ctype: C type after evaluation: bool, int, unsigned, uint8_t, uint16_t, size_t, enum:* or array:*.
    rtype: Rust type of the emitted code: bool, u8, u16, u32, i32, usize, literal, enum:* or unit.
    precedence: Rust precedence level of the emitted code.
    literal: the set of possible values when the expression consists of literals only.
    negative: a C int value that may be negative.
    bits: upper bound of the bit length of a non-negative integer value.
    mutating: the code calls a method that borrows self mutably.
    operator: top level binary or unary operator of the emitted code.
    kind: field, register, accessor or call for assignable places and calls.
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
        self.setter = None


def literal_code(value):
    return "0x%X" % value if value > 9 else str(value)


def literal_expression(value):
    return Expression(literal_code(value), "int", "literal", PRIMARY, literal={value},
                      bits=value.bit_length())


def is_enum(ctype):
    return ctype.startswith("enum:")


class SymbolTable:
    """The closed set of C++ names the generated 808X dispatch uses."""

    # field -> (C type, Rust place)
    FIELDS = {
        "microcode_pointer_": ("uint16_t", "self.microcode_pointer"),
        "microcode_return_": ("uint16_t", "self.microcode_return"),
        "state_": ("enum:MicrocodeState", "self.state"),
        "skip_rni_": ("bool", "self.skip_rni"),
        "nx_": ("bool", "self.nx"),
        "rni_": ("bool", "self.rni"),
        "in_instruction_": ("bool", "self.in_instruction"),
        "carry_latch_": ("bool", "self.carry_latch"),
        "alu_": ("enum:AluOp", "self.alu"),
        "alu_input_": ("enum:AluInput", "self.alu_input"),
        "opcode_": ("uint8_t", "self.opcode"),
        "mod_rm_": ("uint8_t", "self.mod_rm"),
        "group_": ("unsigned", "self.group"),
        "queue_bytes_": ("size_t", "self.queue_bytes"),
        "counter_": ("int", "self.counter"),
        "word_size_": ("bool", "self.word_size"),
        "f1_": ("bool", "self.f1"),
        "repne_": ("bool", "self.repne"),
        "super_zero_": ("bool", "self.super_zero"),
        "m_is_m_": ("bool", "self.m_is_m"),
        "use_memory_": ("bool", "self.use_memory"),
        "interrupt_pending_": ("bool", "self.interrupt_pending"),
        "test_pin_": ("bool", "self.test_pin"),
        "intr_entry_": ("uint16_t", "self.intr_entry"),
    }

    # accessor -> (C type, argument count, Rust getter, Rust setter)
    ACCESSORS = {
        "tmpa": ("uint16_t", 0, "tmpa", "set_tmpa"),
        "tmpb": ("uint16_t", 0, "tmpb", "set_tmpb"),
        "ind": ("uint16_t", 0, "ind", "set_ind"),
        "opr": ("uint16_t", 0, "opr", "set_opr"),
        "pc": ("uint16_t", 0, "pc", "set_pc"),
        "flags": ("uint16_t", 0, "flags", "set_flags"),
        "rw": ("uint16_t", 1, "rw", "set_rw"),
        "rb": ("uint8_t", 1, "rb", "set_rb"),
        "sr": ("uint16_t", 1, "sr", "set_sr"),
    }

    # method -> (C return type, C parameter types, Rust name, borrows self mutably)
    METHODS = {
        "mc_read_m": ("uint16_t", [], "mc_read_m", False),
        "mc_read_r": ("uint16_t", [], "mc_read_r", False),
        "mc_write_m": ("void", ["unsigned"], "mc_write_m", True),
        "mc_write_r": ("void", ["unsigned"], "mc_write_r", True),
        "queueRead": ("uint8_t", ["enum:QueueReadState"], "queue_read", True),
        "doALU": ("uint16_t", [], "do_alu", True),
        "getAluCF": ("bool", [], "get_alu_cf", False),
        "updateFlags": ("void", [], "update_flags", True),
        "readFlags": ("void", [], "read_flags", True),
        "mc_bus": ("void", ["bool", "bool", "bool", "uint8_t", "uint8_t"], "mc_bus", True),
        "startWriteRniDDP0": ("void", [], "start_write_rni_ddp0", True),
        "suspendPrefetch": ("void", [], "suspend_prefetch", True),
        "flushQueue": ("void", [], "flush_queue", True),
        "correctPC": ("void", [], "correct_pc", True),
        "setInternalCarry": ("void", ["bool"], "set_internal_carry", True),
    }

    # constant -> (C type, Rust expression)
    CONSTANTS = {
        "groupInitialEARead": ("unsigned", "GROUP_INITIAL_EA_READ"),
        "groupEffectiveAddress": ("unsigned", "GROUP_EFFECTIVE_ADDRESS"),
        "groupAddSubBooleanRotate": ("unsigned", "GROUP_ADD_SUB_BOOLEAN_ROTATE"),
        "groupLoadRegisterImmediate": ("unsigned", "GROUP_LOAD_REGISTER_IMMEDIATE"),
        "groupMicrocodePointerFromOpcode": ("unsigned", "GROUP_MICROCODE_POINTER_FROM_OPCODE"),
        "groupF1ZZFromPrefix": ("unsigned", "GROUP_F1_ZZ_FROM_PREFIX"),
        "stateSingleCycleWait": ("enum:MicrocodeState", "MicrocodeState::SingleCycleWait"),
        "stateWaitingForQueueData": ("enum:MicrocodeState", "MicrocodeState::WaitingForQueueData"),
    }

    # enum scope -> allowed members
    ENUMS = {
        "AluOp": {"ADD", "ADC", "AND", "CMP", "COM1", "DEC", "DEC2", "INC", "INC2", "LRCY", "NEG",
                  "PASS", "RRCY", "SUBT"},
        "AluInput": {"TmpA", "TmpB", "TmpC"},
        "QueueReadState": {"SubsequentByte"},
    }

    # C declaration type -> C type
    DECLARATION_TYPES = {"uint32_t": "unsigned", "bool": "bool"}

    # register file slots the code addresses directly
    REGISTER_COUNT = 32


class Statistics:
    """Counts the sign-sensitive sites by kind."""

    def __init__(self):
        self.sign_sensitive = {}

    def record(self, kind):
        self.sign_sensitive[kind] = self.sign_sensitive.get(kind, 0) + 1


class Parser:
    """Recursive-descent statement parser and precedence-climbing expression parser."""

    def __init__(self, path, tokens, comments, statistics):
        self.path = path
        self.tokens = tokens
        self.comments = dict(comments)
        self.index = 0
        self.locals = {}
        self.statistics = statistics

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

    def trailing_comment(self, token):
        comment = self.comments.pop(token.line, None)
        return " " + comment if comment else ""

    def finish(self):
        if self.comments:
            line = min(self.comments)
            fail("%s:%d" % (self.path, line), "comment without a statement end on its line")

    # statements

    def body(self):
        statements = []
        while self.index < len(self.tokens):
            statements += self.statement()
        self.finish()
        return statements

    def block(self):
        if self.peek() != "{":
            return self.statement()
        self.take("{")
        statements = []
        while self.peek() != "}":
            if self.peek() is None:
                fail(self.location(), "missing '}'")
            statements += self.statement()
        self.take("}")
        return statements

    def statement(self):
        if self.index >= len(self.tokens):
            fail(self.location(), "unexpected end of body")
        token = self.tokens[self.index]
        if token.text == "if":
            return self.if_statement()
        if token.text in ("break", "goto"):
            self.take()
            if token.text == "goto":
                label = self.take()
                if label.text != "microcodeDone":
                    fail(self.location(label), "unknown label %r" % label.text)
            semicolon = self.take(";")
            return ["return;" + self.trailing_comment(semicolon)]
        if token.text == "const":
            return self.declaration()
        if token.kind != "ident" and token.text != "--":
            fail(self.location(token), "unknown statement start %r" % token.text)
        lines = self.expression_statement()
        semicolon = self.take(";")
        lines[-1] += self.trailing_comment(semicolon)
        return lines

    def if_statement(self):
        self.take("if")
        self.take("(")
        condition = self.condition(self.expression(), self.location())
        self.take(")")
        lines = ["if %s {" % condition.code] + self.block()
        if self.peek() == "else":
            self.take("else")
            if self.peek() == "if":
                nested = self.if_statement()
                return lines + ["} else " + nested[0]] + nested[1:]
            lines += ["} else {"] + self.block()
        return lines + ["}"]

    def declaration(self):
        self.take("const")
        type_token = self.take()
        if type_token.text not in SymbolTable.DECLARATION_TYPES:
            fail(self.location(type_token), "unknown declaration type %r" % type_token.text)
        ctype = SymbolTable.DECLARATION_TYPES[type_token.text]
        name_token = self.take()
        name = name_token.text
        if name_token.kind != "ident" or not re.fullmatch(r"[a-z]+", name):
            fail(self.location(name_token), "unsupported local name %r" % name)
        if name in self.locals or name in SymbolTable.FIELDS or name in SymbolTable.ACCESSORS:
            fail(self.location(name_token), "local %r shadows another name" % name)
        if name in RESERVED_NAMES:
            fail(self.location(name_token), "local %r collides with a name the script emits" % name)
        location = self.location(name_token)
        if self.peek() == "[":
            self.take("[")
            self.take("]")
            self.take("=")
            self.take("{")
            items = []
            while self.peek() != "}":
                items.append(self.convert(self.expression(), ctype, location))
                if self.peek() == ",":
                    self.take(",")
                elif self.peek() != "}":
                    fail(self.location(), "expected ',' or '}'")
            self.take("}")
            semicolon = self.take(";")
            self.locals[name] = "array:" + ctype
            return ["let %s: [%s; %d] = [%s];%s" % (name, RUST_TYPE[ctype], len(items), ", ".join(items),
                                                  self.trailing_comment(semicolon))]
        self.take("=")
        value = self.convert(self.expression(), ctype, location)
        semicolon = self.take(";")
        self.locals[name] = ctype
        return ["let %s: %s = %s;%s" % (name, RUST_TYPE[ctype], value, self.trailing_comment(semicolon))]

    def expression_statement(self):
        location = self.location()
        target = self.unary()
        operator = self.peek()
        if operator in ("=", "|=", "&=", "^=", "+=", "-="):
            self.take()
            value = self.expression()
            if operator != "=":
                if value.mutating:
                    fail(location, "compound assignment %r with a mutating right side" % operator)
                value = self.binary(target, operator[0], value, location)
            return self.assign(target, value, location)
        if target.kind != "call":
            fail(location, "expression statement without effect")
        return [target.code + ";"]

    def assign(self, target, value, location):
        if target.kind in ("field", "register"):
            return ["%s = %s;" % (target.code, self.convert(value, target.ctype, location))]
        if target.kind == "accessor":
            setter, argument = target.setter
            converted = self.convert(value, target.ctype, location)
            lines = []
            if value.mutating:
                lines.append("let %s: %s = %s;" % (HOISTED_ARGUMENT, RUST_TYPE[target.ctype], converted))
                converted = HOISTED_ARGUMENT
            arguments = ([argument] if argument is not None else []) + [converted]
            return lines + ["self.%s(%s);" % (setter, ", ".join(arguments))]
        fail(location, "assignment to a non-assignable expression")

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
        if expression.rtype == "i32" and rtype == "u32":
            return "%s as u32" % self.wrap(expression.code, expression.precedence, CAST), CAST, None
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
            if operator not in ("==", "!=") or other.literal != {0} or this is not left:
                fail(location, "size_t is only compared against a literal 0")
            return Expression("%s %s 0" % (this.code, operator), "bool", "bool", level,
                              mutating=mutating, operator=operator)
        if left.rtype == "i32" or right.rtype == "i32":
            if operator not in ("==", "!=") or left.rtype != "i32" or right.literal is None \
                    or len(right.literal) != 1:
                fail(location, "a signed field is only compared for equality against a literal")
            code = "%s %s %s" % (self.wrap(left.code, left.precedence, level + 1), operator, right.code)
            return Expression(code, "bool", "bool", level, mutating=mutating, operator=operator)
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
        if is_enum(expression.ctype):
            fail(location, "enum used as condition")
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
                return Expression("!" + self.wrap(operand.code, operand.precedence, UNARY), ctype, "u32", UNARY,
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
        if token.text == "--":
            self.take()
            name = self.take()
            if name.text != "counter_":
                fail(location, "pre-decrement of %r" % name.text)
            return Expression("self.decrement_counter()", "int", "i32", PRIMARY, negative=True,
                              mutating=True)
        if token.text == "(":
            self.take("(")
            inner = self.expression()
            self.take(")")
            return inner
        return self.postfix(self.primary())

    def postfix(self, expression):
        while self.peek() == "[":
            location = self.location()
            if not expression.ctype.startswith("array:"):
                fail(location, "index into a non-array")
            self.take("[")
            index = self.expression()
            self.take("]")
            ctype = expression.ctype[len("array:"):]
            expression = Expression("%s[%s]" % (expression.code, self.index_code(index, location)), ctype,
                                    RUST_TYPE[ctype], PRIMARY, mutating=expression.mutating or index.mutating)
        return expression

    def index_code(self, index, location):
        """Converts an index expression to usize, a conversion to a wider type."""
        if index.ctype not in ("int", "unsigned", "uint8_t", "uint16_t"):
            fail(location, "index of C type %s" % index.ctype)
        self.require_non_negative(index, "conversion to usize", location)
        if index.rtype == "literal":
            if len(index.literal) != 1:
                fail(location, "conditional literal index")
            return str(next(iter(index.literal)))
        if index.rtype in ("u8", "u16"):
            return "usize::from(%s)" % index.code
        if index.rtype == "u32":
            return "%s as usize" % self.wrap(index.code, index.precedence, CAST)
        fail(location, "index of Rust type %s" % index.rtype)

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
        if is_enum(ctype) or is_enum(expression.ctype):
            if expression.ctype != ctype:
                fail(location, "cannot convert %s to %s" % (expression.ctype, ctype))
            return expression.code
        if ctype == "bool":
            return self.condition(expression, location).code
        if ctype == "size_t" or expression.ctype == "size_t" or expression.ctype.startswith("array:"):
            fail(location, "cannot convert %s to %s" % (expression.ctype, ctype))
        if ctype == "int":
            if expression.rtype == "i32":
                return expression.code
            if expression.rtype == "literal" and all(-(1 << 31) <= v < (1 << 31) for v in expression.literal):
                return expression.code
            fail(location, "conversion to int from %s" % expression.rtype)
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
        if expression.rtype in ("u8", "u16", "u32", "i32"):
            return "%s as %s" % (self.wrap(expression.code, expression.precedence, CAST), target)
        fail(location, "cannot convert %s to %s" % (expression.rtype, ctype))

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
        if text == "static_cast":
            self.take("<")
            target = self.take().text
            self.take(">")
            values = self.arguments()
            if len(values) != 1:
                fail(location, "static_cast takes one argument")
            argument = values[0]
            if target == "AluOp":
                if self.promote(argument) not in ("int", "unsigned"):
                    fail(location, "static_cast<AluOp> of %s" % argument.ctype)
                code = "AluOp::from_bits(%s)" % self.represent(argument, "u32", location)[0]
                return Expression(code, "enum:AluOp", "enum:AluOp", PRIMARY, mutating=argument.mutating)
            if target == "uint8_t":
                code = self.convert(argument, "uint8_t", location)
                if argument.rtype == "literal":
                    return literal_expression(int(code, 0))
                if argument.rtype == "u8":
                    return argument
                return Expression(code, "uint8_t", "u8", CAST, bits=8, mutating=argument.mutating)
            fail(location, "static_cast to %r" % target)
        if text == "unsigned":
            values = self.arguments()
            if len(values) != 1 or values[0].ctype != "bool":
                fail(location, "unsigned() takes one bool argument")
            return Expression("u32::from(%s)" % values[0].code, "unsigned", "u32", PRIMARY, bits=1,
                              mutating=values[0].mutating)
        if self.peek() == "::":
            if text not in SymbolTable.ENUMS:
                fail(location, "unknown scope %r" % text)
            self.take("::")
            member = self.take().text
            if member not in SymbolTable.ENUMS[text]:
                fail(location, "unknown member %s::%s" % (text, member))
            return Expression("%s::%s" % (text, member), "enum:" + text, "enum:" + text, PRIMARY)
        if text in self.locals:
            ctype = self.locals[text]
            if ctype.startswith("array:"):
                return Expression(text, ctype, ctype, PRIMARY)
            return Expression(text, ctype, RUST_TYPE[ctype], PRIMARY, bits=1 if ctype == "bool" else 32)
        if text in SymbolTable.FIELDS:
            ctype, place = SymbolTable.FIELDS[text]
            rtype = "i32" if ctype == "int" else RUST_TYPE.get(ctype, ctype)
            return Expression(place, ctype, rtype, PRIMARY, negative=ctype == "int",
                              bits=C_TYPE_BITS.get(ctype, 32), kind="field")
        if text == "registers_":
            self.take("[")
            index = self.expression()
            self.take("]")
            if index.literal is None or len(index.literal) != 1 or \
                    not 0 <= min(index.literal) < SymbolTable.REGISTER_COUNT:
                fail(location, "registers_ index must be a literal register slot")
            return Expression("self.registers[%d]" % min(index.literal), "uint16_t", "u16", PRIMARY, bits=16,
                              kind="register")
        if text in SymbolTable.CONSTANTS:
            ctype, code = SymbolTable.CONSTANTS[text]
            return Expression(code, ctype, RUST_TYPE.get(ctype, ctype), PRIMARY)
        if text == "doALUFixed":
            self.take("<")
            scope = self.take().text
            self.take("::")
            operation = self.take().text
            self.take(",")
            input_scope = self.take().text
            self.take("::")
            selected_input = self.take().text
            self.take(">")
            if scope != "AluOp" or operation not in SymbolTable.ENUMS["AluOp"] or \
                    input_scope != "AluInput" or selected_input not in SymbolTable.ENUMS["AluInput"]:
                fail(location, "invalid doALUFixed template arguments")
            if self.arguments():
                fail(location, "doALUFixed takes no arguments")
            code = "self.do_alu_fixed(AluOp::%s, AluInput::%s)" % (operation, selected_input)
            return Expression(code, "uint16_t", "u16", PRIMARY, bits=16, mutating=True, kind="call")
        if text in SymbolTable.ACCESSORS:
            ctype, count, getter, setter = SymbolTable.ACCESSORS[text]
            values = self.arguments()
            if len(values) != count:
                fail(location, "%s takes %d arguments" % (text, count))
            if any(value.mutating for value in values):
                fail(location, "accessor argument with a mutating call")
            argument = self.index_code(values[0], location) if count else None
            expression = Expression("self.%s(%s)" % (getter, argument or ""), ctype, RUST_TYPE[ctype], PRIMARY,
                                    bits=C_TYPE_BITS[ctype], kind="accessor")
            expression.setter = (setter, argument)
            return expression
        if text in SymbolTable.METHODS:
            return_type, parameters, name, mutating = SymbolTable.METHODS[text]
            values = self.arguments()
            if len(values) != len(parameters):
                fail(location, "%s takes %d arguments" % (text, len(parameters)))
            if sum(value.mutating for value in values) > 1:
                fail(location, "two arguments call a mutating method in an unspecified order")
            if mutating and any(value.mutating for value in values):
                fail(location, "mutating call inside the arguments of a mutating call")
            converted = [self.convert(value, parameter, location) for value, parameter in zip(values, parameters)]
            return Expression("self.%s(%s)" % (name, ", ".join(converted)), return_type,
                              RUST_TYPE.get(return_type, "unit"), PRIMARY, bits=C_TYPE_BITS.get(return_type, 32),
                              mutating=mutating or any(value.mutating for value in values), kind="call")
        fail(location, "unknown identifier %r" % text)


class Arm:
    def __init__(self, label, comments, lines):
        self.label = label
        self.comments = comments
        self.lines = lines


def parse_dispatch(path, statistics):
    with open(path, encoding="ascii") as file:
        lines = file.read().split("\n")
    if lines and lines[-1] == "":
        lines.pop()
    number = 0

    def location():
        return "%s:%d" % (path, number + 1)

    if lines[:1] != ["// Generated from Intel microcode. Do not edit."]:
        fail("%s:1" % path, "unexpected header %r" % lines[:1])
    if lines[1:2] != ["switch (pending_) {"]:
        fail("%s:2" % path, "unexpected switch line %r" % lines[1:2])
    number = 2
    arms = []
    seen = set()
    comments = []
    label = None
    while number < len(lines):
        line = lines[number]
        if line == "":
            number += 1
            continue
        if line.startswith("//"):
            if label is not None:
                fail(location(), "comment between case label and body")
            comments.append(line.rstrip())
            number += 1
            continue
        match = re.fullmatch(r"case ([0-9]+):", line)
        if match:
            if label is not None:
                fail(location(), "fallthrough between case labels")
            label = int(match.group(1))
            if label in seen:
                fail(location(), "duplicate case %d" % label)
            seen.add(label)
            number += 1
            continue
        if line == "{":
            if label is None:
                fail(location(), "body without case label")
            start = number + 1
            end = start
            while end < len(lines) and lines[end] != "}":
                if not lines[end].startswith("    ") and lines[end] != "":
                    fail("%s:%d" % (path, end + 1), "unexpected body indentation")
                end += 1
            if end == len(lines):
                fail(location(), "unterminated case body")
            tokens, trailing_comments = tokenize(path, start + 1, lines[start:end])
            body = Parser(path, tokens, trailing_comments, statistics).body()
            if not body or body[-1] != "return;":
                fail("%s:%d" % (path, end), "case body does not end with break")
            body.pop()
            arms.append(Arm(label, comments, body))
            comments = []
            label = None
            number = end + 1
            continue
        if line == 'default: assert(false && "invalid generated microcode word"); break;':
            if label is not None or comments:
                fail(location(), "default label after case or comment")
            if lines[number + 1:] != ["}", "microcodeDone:;"]:
                fail(location(), "unexpected lines after the default label")
            return arms
        fail(location(), "unknown line %r" % line)
    fail(location(), "missing default label")


def table_body(path, lines, header, count, element):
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
    if len(values) != count:
        fail("%s:%d" % (path, start + 1), "table has %d elements, expected %d" % (len(values), count))
    return values, start, number


def parse_tables(path):
    with open(path, encoding="ascii") as file:
        lines = file.read().split("\n")
    consumed = set()

    def mark(start, end):
        consumed.update(range(start, end + 1))

    expected_preamble = [
        "// Generated from Intel microcode. Do not edit.",
        '#include "GeneratedCpu.h"',
        "using GeneratedCpu = marty::intel::GeneratedCpu;",
    ]
    if lines[:3] != expected_preamble:
        fail("%s:1" % path, "unexpected preamble")
    mark(0, 2)

    rows, start, end = table_body(
        path, lines, "const uint8_t GeneratedCpu::mc_columns[2048] = {", 128,
        r"    ((?:0x[0-9a-f]{2},){16}) // ([0-9a-f]{3})-([0-9a-f]{3})")
    columns = []
    for index, row in enumerate(rows):
        if int(row.group(2), 16) != index * 16:
            fail("%s:%d" % (path, start + 2 + index), "column row out of order")
        columns += [int(value, 16) for value in row.group(1).split(",") if value]
    mark(start, end)

    for name in ("mc_8086_disassembly", "mc_8088_disassembly"):
        entries, start, end = table_body(
            path, lines, "const char* const GeneratedCpu::%s[512] = {" % name, TABLE_SLOTS,
            r'    "([0-9a-fA-F]{3}):[ -~]*",')
        for index, entry in enumerate(entries):
            if int(entry.group(1), 16) != index:
                fail("%s:%d" % (path, start + 2 + index), "disassembly entry out of order")
        mark(start, end)

    interrupt_group = None
    for index, line in enumerate(lines):
        match = re.fullmatch(r"const uint32_t GeneratedCpu::interruptGroup = (0x[0-9a-f]+);", line)
        if match:
            if interrupt_group is not None:
                fail("%s:%d" % (path, index + 1), "duplicate interruptGroup")
            interrupt_group = int(match.group(1), 16)
            mark(index, index)
    if interrupt_group is None:
        fail(path, "missing interruptGroup")

    instructions, start, end = table_body(
        path, lines, "const GeneratedCpu::InstructionEntry GeneratedCpu::mc_instruction_table[256] = {", 256,
        r"    \{(0x[0-9a-f]+), (true|false), (true|false), \{((?:0x[0-9a-f]{4},){8})\}\}, // ([0-9a-f]{2})")
    instruction_table = []
    for index, entry in enumerate(instructions):
        if int(entry.group(5), 16) != index:
            fail("%s:%d" % (path, start + 2 + index), "instruction entry out of order")
        instruction_table.append((int(entry.group(1), 16), entry.group(2) == "true", entry.group(3) == "true",
                                  [int(value, 16) for value in entry.group(4).split(",") if value]))
    mark(start, end)

    effective_addresses, start, end = table_body(
        path, lines, "const GeneratedCpu::EffectiveAddressEntry GeneratedCpu::mc_ea_table[256] = {", 256,
        r"    \{(0x[0-9a-f]{4}), Segment::(ES|CS|SS|DS)\}, // ([0-9a-f]{2})")
    effective_address_table = []
    for index, entry in enumerate(effective_addresses):
        if int(entry.group(3), 16) != index:
            fail("%s:%d" % (path, start + 2 + index), "EA entry out of order")
        effective_address_table.append((int(entry.group(1), 16), entry.group(2)))
    mark(start, end)

    default_line = "const GeneratedCpu::Model GeneratedCpu::defaultModel = GeneratedCpu::Model::Intel8086;"
    if default_line not in lines:
        fail(path, "missing defaultModel")
    mark(lines.index(default_line), lines.index(default_line))

    dispatch = {}
    for model in ("8086", "8088"):
        entries, start, end = table_body(
            path, lines, "const GeneratedCpu::MicrocodeId GeneratedCpu::mc_%s_dispatch_ids[512] = {" % model,
            TABLE_SLOTS, r"    ([0-9]+|invalidMethod),")
        dispatch[model] = [None if entry.group(1) == "invalidMethod" else int(entry.group(1))
                           for entry in entries]
        mark(start, end)

    images, start, end = table_body(
        path, lines, "const GeneratedCpu::Image GeneratedCpu::mc_images[2] = {", 2,
        r"    \{mc_(8086|8088)_dispatch_ids, (0x[0-9a-f]{4})\},")
    if [image.group(1) for image in images] != ["8086", "8088"]:
        fail("%s:%d" % (path, start + 1), "image order differs from Model")
    interrupt_entries = [int(image.group(2), 16) for image in images]
    mark(start, end)

    for index, line in enumerate(lines):
        if index not in consumed and line.strip() != "":
            fail("%s:%d" % (path, index + 1), "unknown line %r" % line)

    return {
        "columns": columns,
        "interrupt_group": interrupt_group,
        "instructions": instruction_table,
        "effective_addresses": effective_address_table,
        "dispatch": dispatch,
        "interrupt_entries": interrupt_entries,
    }


def hex4(value):
    return "0x%04X" % value


def emit(arms, tables):
    out = []
    out.append("//! Microcode words and decode tables of the Intel 8088 and 8086.")
    out.append("//!")
    out.append("//! Generated by `codegen/transpile_808x.py` from the vendored files of the microcoded 808X")
    out.append("//! core by Daniel Balsom, `codegen/microcode_dispatch.inc` and `codegen/microcode_tables.cpp`.")
    out.append("//! Do not edit.")
    out.append("")
    out.append("#![allow(clippy::erasing_op, clippy::identity_op)]")
    out.append("")
    out.append("use super::*;")
    out.append("")

    out.append("/// ROM column of every 11-bit PLA input (microcode address >> 2), 0xFF is unmapped.")
    out.append("pub(super) static MC_COLUMNS: [u8; 2048] = [")
    out.append(", ".join("0x%02X" % value for value in tables["columns"]) + ",")
    out.append("];")
    out.append("")

    out.append("/// Group decode flags of the interrupt sequence.")
    out.append("pub(super) const INTERRUPT_GROUP: u32 = 0x%X;" % tables["interrupt_group"])
    out.append("")

    out.append("/// Decode entry of every opcode.")
    out.append("pub(super) static MC_INSTRUCTION_TABLE: [InstructionEntry; 256] = [")
    for index, (group, word, delay, entries) in enumerate(tables["instructions"]):
        out.append("InstructionEntry { group: 0x%X, word: %s, extension_delay: %s, entry: [%s] }, // %02X" % (
            group, "true" if word else "false", "true" if delay else "false",
            ", ".join(hex4(value) for value in entries), index))
    out.append("];")
    out.append("")

    out.append("/// Effective address routine and default segment of every ModR/M byte.")
    out.append("pub(super) static MC_EA_TABLE: [EffectiveAddressEntry; 256] = [")
    for index, (address, segment) in enumerate(tables["effective_addresses"]):
        out.append("EffectiveAddressEntry { start_address: %s, segment: Segment::%s }, // %02X" % (
            hex4(address), segment, index))
    out.append("];")
    out.append("")

    for model in ("8086", "8088"):
        out.append("/// Dispatch id of every ROM slot of the %s." % model)
        out.append("pub(super) static MC_%s_DISPATCH_IDS: [u16; 512] = [" % model)
        out.append(", ".join("INVALID_METHOD" if value is None else str(value)
                             for value in tables["dispatch"][model]) + ",")
        out.append("];")
        out.append("")

    out.append("/// Microcode image of every model, indexed by `Intel808xModel`.")
    out.append("pub(super) static MC_IMAGES: [Image; 2] = [")
    for model, entry in zip(("8086", "8088"), tables["interrupt_entries"]):
        out.append("Image { methods: &MC_%s_DISPATCH_IDS, interrupt_entry: %s }," % (model, hex4(entry)))
    out.append("];")
    out.append("")

    out.append("impl Intel808x {")
    out.append("    /// Executes the microcode word with dispatch id `%s`." % DISPATCH_ID)
    out.append("    pub(super) fn execute_microcode(&mut self, %s: u16) {" % DISPATCH_ID)
    out.append("        match %s {" % DISPATCH_ID)
    for arm in arms:
        for comment in arm.comments:
            out.append("            " + comment)
        out.append("            %d => {" % arm.label)
        depth = 4
        for line in arm.lines:
            if line.startswith("}"):
                depth -= 1
            out.append("    " * depth + line)
            if line.endswith("{") and not line.startswith("//"):
                depth += 1
        out.append("            }")
    out.append("            _ => debug_assert!(false, \"invalid generated microcode word\"),")
    out.append("        }")
    out.append("    }")
    out.append("}")
    return "\n".join(out) + "\n"


def check_coverage(arms, tables):
    labels = {arm.label for arm in arms}
    if len(arms) != EXPECTED_ARMS:
        fail("dispatch", "found %d arms, expected %d" % (len(arms), EXPECTED_ARMS))
    used = set()
    for model in ("8086", "8088"):
        for slot, value in enumerate(tables["dispatch"][model]):
            if value is None:
                continue
            if value not in labels:
                fail("tables", "mc_%s_dispatch_ids[%d] = %d has no arm" % (model, slot, value))
            used.add(value)
    unused = sorted(labels - used)
    if unused:
        fail("dispatch", "arms without a table entry: %s" % unused)


def main(arguments):
    if len(arguments) != 4:
        sys.stderr.write(__doc__)
        return 2
    dispatch_path, tables_path, output_path = arguments[1:]
    statistics = Statistics()
    try:
        arms = parse_dispatch(dispatch_path, statistics)
        tables = parse_tables(tables_path)
        check_coverage(arms, tables)
        rust = emit(arms, tables)
        rust.encode("ascii")
    except TranspileError as error:
        sys.stderr.write("transpile_808x: error: %s\n" % error)
        return 1
    except UnicodeError as error:
        sys.stderr.write("transpile_808x: error: non-ASCII input or output: %s\n" % error)
        return 1
    with open(output_path, "w", encoding="ascii") as file:
        file.write(rust)
    print("transpile_808x: %d arms, both dispatch tables covered" % len(arms))
    for kind, count in sorted(statistics.sign_sensitive.items()):
        print("transpile_808x: %d sign-sensitive %s sites, all with a proven non-negative operand"
              % (count, kind))
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
