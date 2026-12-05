//! Loader of the gzip compressed MOO files of the SingleStepTests 80286 suite.

use std::{collections::HashSet, fs, path::Path};

use zlib_rs::{InflateConfig, ReturnCode, decompress_slice};

/// Register order of the REGS chunk of the 80286 suite.
pub const REGISTER_ORDER: [&str; 14] = [
    "ax", "bx", "cx", "dx", "cs", "ss", "ds", "es", "sp", "bp", "si", "di", "ip", "flags",
];

/// Register values of a test state. A final state holds only the changed registers.
#[derive(Debug, Clone, Default)]
pub struct MooRegisters {
    /// Values in `REGISTER_ORDER`, `None` for a register the chunk omits.
    pub values: [Option<u16>; 14],
}

impl MooRegisters {
    /// Returns the value of a register by name.
    pub fn get(&self, name: &str) -> Option<u16> {
        let index = REGISTER_ORDER.iter().position(|&entry| entry == name)?;
        self.values[index]
    }
}

/// Initial or final state of a test.
#[derive(Debug, Clone, Default)]
pub struct MooState {
    /// Register values.
    pub registers: MooRegisters,
    /// Memory bytes as (address, value).
    pub ram: Vec<(u32, u8)>,
}

/// One clock of the captured trace.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MooCycle {
    /// Bit 0 ALE, bit 1 BHE#, bit 2 READY, bit 3 LOCK#.
    pub pins: u8,
    /// Level of the address lines.
    pub address: u32,
    /// Memory commands of the 82288: bit 2 read, bit 0 write.
    pub memory_status: u8,
    /// I/O commands of the 82288: bit 2 read, bit 0 write.
    pub io_status: u8,
    /// Level of the data bus.
    pub data: u16,
    /// COD/INTA, M/IO, S1 and S0 in bits 3 to 0.
    pub bus_status: u8,
    /// 0 Ti, 1 Ts, 2 Tc.
    pub t_state: u8,
}

/// Exception record of a test.
#[derive(Debug, Clone, Copy)]
pub struct MooException {
    /// Exception or interrupt number.
    pub number: u8,
    /// Address of the pushed flags word.
    pub flag_address: u32,
}

/// One test of a suite file.
#[derive(Debug, Clone)]
pub struct MooTest {
    /// Index of the test in its file.
    pub index: u32,
    /// Disassembly of the instruction.
    pub name: String,
    /// Instruction bytes.
    pub bytes: Vec<u8>,
    /// Initial state.
    pub initial: MooState,
    /// Final state.
    pub final_state: MooState,
    /// Captured clocks.
    pub cycles: Vec<MooCycle>,
    /// Exception record.
    pub exception: Option<MooException>,
    /// Lowercase hexadecimal SHA-1 of the test.
    pub hash: String,
}

/// Reader over a little endian byte slice.
struct Reader<'a> {
    /// Bytes to read.
    bytes: &'a [u8],
    /// Offset of the next byte.
    offset: usize,
}

impl<'a> Reader<'a> {
    /// Creates a reader at the start of a slice.
    fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, offset: 0 }
    }

    /// Returns true while bytes are left.
    fn remaining(&self) -> bool {
        self.offset < self.bytes.len()
    }

    /// Reads one byte.
    fn u8(&mut self) -> u8 {
        let value = self.bytes[self.offset];
        self.offset += 1;
        value
    }

    /// Reads a little endian 16-bit value.
    fn u16(&mut self) -> u16 {
        u16::from_le_bytes([self.u8(), self.u8()])
    }

    /// Reads a little endian 32-bit value.
    fn u32(&mut self) -> u32 {
        u32::from_le_bytes([self.u8(), self.u8(), self.u8(), self.u8()])
    }

    /// Reads a slice of a length.
    fn take(&mut self, length: usize) -> &'a [u8] {
        let slice = &self.bytes[self.offset..self.offset + length];
        self.offset += length;
        slice
    }

    /// Returns the tag and the payload of the next chunk.
    fn chunk(&mut self) -> ([u8; 4], &'a [u8]) {
        let tag: [u8; 4] = self.take(4).try_into().unwrap();
        let length = self.u32() as usize;
        (tag, self.take(length))
    }
}

/// Parses the payload of an INIT or FINA chunk.
fn parse_state(payload: &[u8]) -> MooState {
    let mut reader = Reader::new(payload);
    let mut state = MooState::default();
    while reader.remaining() {
        let (tag, chunk) = reader.chunk();
        let mut chunk_reader = Reader::new(chunk);
        match &tag {
            b"REGS" => {
                let mask = chunk_reader.u16();
                for (index, value) in state.registers.values.iter_mut().enumerate() {
                    if mask & (1 << index) != 0 {
                        *value = Some(chunk_reader.u16());
                    }
                }
            }
            b"RAM " => {
                let count = chunk_reader.u32();
                for _ in 0..count {
                    let address = chunk_reader.u32();
                    let value = chunk_reader.u8();
                    state.ram.push((address, value));
                }
            }
            b"QUEU" => {
                let count = chunk_reader.u32();
                assert_eq!(
                    count, 0,
                    "the 80286 suite starts every test with an empty queue"
                );
            }
            _ => {}
        }
    }
    state
}

/// Parses the payload of a CYCL chunk.
fn parse_cycles(payload: &[u8]) -> Vec<MooCycle> {
    let mut reader = Reader::new(payload);
    let count = reader.u32() as usize;
    let mut cycles = Vec::with_capacity(count);
    for _ in 0..count {
        let pins = reader.u8();
        let address = reader.u32();
        let _segment_status = reader.u8();
        let memory_status = reader.u8();
        let io_status = reader.u8();
        let _pins_high = reader.u8();
        let data = reader.u16();
        let bus_status = reader.u8();
        let t_state = reader.u8();
        let _queue_operation = reader.u8();
        let _queue_byte = reader.u8();
        cycles.push(MooCycle {
            pins,
            address,
            memory_status,
            io_status,
            data,
            bus_status: bus_status & 0x0F,
            t_state,
        });
    }
    cycles
}

/// Parses the payload of a TEST chunk.
fn parse_test(payload: &[u8]) -> MooTest {
    let mut reader = Reader::new(payload);
    let mut test = MooTest {
        index: reader.u32(),
        name: String::new(),
        bytes: Vec::new(),
        initial: MooState::default(),
        final_state: MooState::default(),
        cycles: Vec::new(),
        exception: None,
        hash: String::new(),
    };
    while reader.remaining() {
        let (tag, chunk) = reader.chunk();
        let mut chunk_reader = Reader::new(chunk);
        match &tag {
            b"NAME" => {
                let length = chunk_reader.u32() as usize;
                test.name = String::from_utf8_lossy(chunk_reader.take(length)).into_owned();
            }
            b"BYTS" => {
                let length = chunk_reader.u32() as usize;
                test.bytes = chunk_reader.take(length).to_vec();
            }
            b"INIT" => test.initial = parse_state(chunk),
            b"FINA" => test.final_state = parse_state(chunk),
            b"CYCL" => test.cycles = parse_cycles(chunk),
            b"EXCP" if !chunk.is_empty() => {
                test.exception = Some(MooException {
                    number: chunk_reader.u8(),
                    flag_address: chunk_reader.u32(),
                });
            }
            b"HASH" => {
                test.hash = chunk.iter().map(|byte| format!("{byte:02x}")).collect();
            }
            _ => {}
        }
    }
    test
}

/// Reads and decompresses a gzip file.
fn read_gzip(path: &Path) -> Vec<u8> {
    let compressed = fs::read(path).unwrap_or_else(|error| panic!("{path:?}: {error}"));
    let size: [u8; 4] = compressed[compressed.len() - 4..].try_into().unwrap();
    let mut output = vec![0u8; u32::from_le_bytes(size) as usize];
    let (decompressed, code) =
        decompress_slice(&mut output, &compressed, InflateConfig { window_bits: 31 });
    assert_eq!(code, ReturnCode::Ok, "{path:?}: inflate failed");
    let length = decompressed.len();
    output.truncate(length);
    output
}

/// Loads all tests of a MOO file.
pub fn load_tests(path: &Path) -> Vec<MooTest> {
    let data = read_gzip(path);
    let mut reader = Reader::new(&data);
    let (tag, _header) = reader.chunk();
    assert_eq!(&tag, b"MOO ", "{path:?}: not a MOO file");
    let mut tests = Vec::new();
    while reader.remaining() {
        let (tag, chunk) = reader.chunk();
        if &tag == b"TEST" {
            tests.push(parse_test(chunk));
        }
    }
    tests
}

/// Loads the hashes of the revocation list.
pub fn load_revocation_list(path: &Path) -> HashSet<String> {
    fs::read_to_string(path)
        .unwrap_or_else(|error| panic!("{path:?}: {error}"))
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .map(str::to_ascii_lowercase)
        .collect()
}
