//! Reader of the gzipped MOO test files of the SingleStepTests suites.
//!
//! The chunk layout is documented in the `README.md` of the binary directory of each suite
//! (`v2_binary` of the 8088 suite, `v1_binary` of the 8086 suite). The reader handles MOO
//! versions 1.0 and 1.1, keeps the whole decompressed file and parses one test at a time.
//! Every read is bounds-checked against the enclosing chunk.

use std::{
    fs,
    path::{Path, PathBuf},
};

use zlib_rs::{InflateConfig, ReturnCode, decompress_slice};

/// Number of 16-bit registers of the MOO register set.
pub const REGISTER_COUNT: usize = 14;

/// Names of the MOO registers in the bit order of the `REGS` bitmask.
pub const REGISTER_NAMES: [&str; REGISTER_COUNT] = [
    "ax", "bx", "cx", "dx", "cs", "ss", "ds", "es", "sp", "bp", "si", "di", "ip", "flags",
];

/// Index of IP in the MOO register set.
pub const REGISTER_IP: usize = 12;

/// Index of DI in the MOO register set.
pub const REGISTER_DI: usize = 11;

/// Index of FLAGS in the MOO register set.
pub const REGISTER_FLAGS: usize = 13;

/// Size of one cycle record of the `CYCL` chunk in bytes.
const CYCLE_RECORD_SIZE: usize = 15;

/// Size of one entry of the `RAM ` chunk in bytes.
const RAM_ENTRY_SIZE: usize = 5;

/// Magic bytes at the start of a gzip stream.
const GZIP_MAGIC: [u8; 2] = [0x1F, 0x8B];

/// Largest ratio of decompressed to compressed size that deflate reaches.
const DEFLATE_MAXIMUM_RATIO: usize = 1032;

/// Size of the smallest gzip stream: header and trailer.
const GZIP_MINIMUM_SIZE: usize = 18;

/// Register values of a `REGS` or `RMSK` chunk.
#[derive(Debug, Clone, Copy, Default)]
pub struct RegisterSet {
    /// Bit `n` set when register `n` is present.
    pub bitmask: u16,
    /// Register values in MOO order. Absent registers hold zero.
    pub values: [u16; REGISTER_COUNT],
}

impl RegisterSet {
    /// Returns true when register `index` is present.
    pub fn has(&self, index: usize) -> bool {
        self.bitmask & (1 << index) != 0
    }
}

/// CPU state of an `INIT` or `FINA` chunk.
#[derive(Debug, Clone, Default)]
pub struct MooState {
    /// Registers of the `REGS` chunk.
    pub registers: RegisterSet,
    /// Register masks of the `RMSK` chunk.
    pub masks: RegisterSet,
    /// Address and value pairs of the `RAM ` chunk.
    pub ram: Vec<(u32, u8)>,
    /// Instruction queue bytes of the `QUEU` chunk.
    pub queue: Vec<u8>,
}

/// One clock of the `CYCL` chunk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MooCycle {
    /// Pin bitfield: bit 0 is ALE.
    pub pins: u8,
    /// Multiplexed address and data bus.
    pub address: u32,
    /// Segment status S4:S3, 4 when not valid.
    pub segment: u8,
    /// Memory status: read in bit 2, advanced write in bit 1, write in bit 0.
    pub memory: u8,
    /// I/O status: read in bit 2, advanced write in bit 1, write in bit 0.
    pub io: u8,
    /// Second pin bitfield: bit 0 is the BHE pin level of the 8086.
    pub pins_high: u8,
    /// Data bus.
    pub data: u16,
    /// Bus status in MOO numbering (0 INTA, 1 IOR, 2 IOW, 3 MEMR, 4 MEMW, 5 HALT, 6 CODE, 7 PASV).
    pub bus_status: u8,
    /// T-state (0 Ti, 1 T1, 2 T2, 3 T3, 4 T4, 5 Tw).
    pub t_state: u8,
    /// Queue operation (0 none, 1 first byte, 2 flush, 3 subsequent byte).
    pub queue_operation: u8,
    /// Byte read from the queue.
    pub queue_byte: u8,
}

impl MooCycle {
    /// Returns the ALE pin.
    pub fn ale(&self) -> bool {
        self.pins & 1 != 0
    }

    /// Returns the BHE pin level.
    pub fn bhe(&self) -> bool {
        self.pins_high & 1 != 0
    }
}

/// One test of a MOO file.
#[derive(Debug, Clone, Default)]
pub struct MooTest {
    /// Disassembly of the instruction.
    pub name: String,
    /// Instruction bytes, prefixes included.
    pub bytes: Vec<u8>,
    /// State before the instruction.
    pub initial: MooState,
    /// Changed state after the instruction.
    pub final_state: MooState,
    /// Clock trace of the instruction.
    pub cycles: Vec<MooCycle>,
    /// SHA-1 hash of the source JSON test.
    pub hash: Option<[u8; 20]>,
}

impl MooTest {
    /// Returns the initial value of register `index`.
    pub fn initial_register(&self, index: usize) -> u16 {
        self.initial.registers.values[index]
    }

    /// Returns the final value of register `index`, the initial value when it is unchanged.
    pub fn final_register(&self, index: usize) -> u16 {
        if self.final_state.registers.has(index) {
            self.final_state.registers.values[index]
        } else {
            self.initial_register(index)
        }
    }

    /// Returns the hash as a lowercase hex string, or `None` when the test has no hash.
    pub fn hash_hex(&self) -> Option<String> {
        self.hash
            .map(|hash| hash.iter().map(|byte| format!("{byte:02x}")).collect())
    }
}

/// Decompressed MOO file with its header.
pub struct MooFile {
    path: PathBuf,
    data: Vec<u8>,
    /// CPU name of the header, padded with spaces.
    pub cpu_name: String,
    /// Number of tests in the file.
    pub test_count: u32,
    tests_offset: usize,
}

impl MooFile {
    /// Reads and decompresses the gzipped MOO file at `path` and parses its header.
    ///
    /// Panics with the file, the offset and the cause on malformed input.
    pub fn open(path: &Path) -> Self {
        let compressed =
            fs::read(path).unwrap_or_else(|error| panic!("{}: {error}", path.display()));
        let data = gunzip(path, &compressed);
        let mut reader = ByteReader::new(path, &data, 0);
        let (tag, mut header) = reader.chunk();
        if &tag != b"MOO " {
            reader.fail_at(0, "missing MOO header chunk");
        }
        let version_major = header.u8();
        let version_minor = header.u8();
        if version_major != 1 || version_minor > 1 {
            header.fail(&format!(
                "unsupported MOO version {version_major}.{version_minor}"
            ));
        }
        header.bytes(2);
        let test_count = header.u32();
        let cpu_name = String::from_utf8_lossy(header.bytes(4)).into_owned();
        let tests_offset = reader.offset;
        Self {
            path: path.to_owned(),
            data,
            cpu_name,
            test_count,
            tests_offset,
        }
    }

    /// Returns an iterator over the tests of the file.
    ///
    /// The iterator panics with the file, the offset and the cause on malformed input.
    pub fn tests(&self) -> impl Iterator<Item = MooTest> + '_ {
        let mut reader = ByteReader::new(&self.path, &self.data, self.tests_offset);
        (0..self.test_count).map(move |_| read_test(&mut reader))
    }
}

/// Decompresses a gzip stream with a single member.
fn gunzip(path: &Path, compressed: &[u8]) -> Vec<u8> {
    if compressed.len() < GZIP_MINIMUM_SIZE || compressed[..2] != GZIP_MAGIC {
        panic!(
            "{}: not a gzip file ({} bytes)",
            path.display(),
            compressed.len()
        );
    }
    let size_field: [u8; 4] = compressed[compressed.len() - 4..].try_into().unwrap();
    let output_length = u32::from_le_bytes(size_field) as usize;
    if output_length > compressed.len().saturating_mul(DEFLATE_MAXIMUM_RATIO) {
        panic!(
            "{}: gzip size field {output_length} exceeds the deflate limit for {} compressed \
             bytes, the file is truncated or corrupt",
            path.display(),
            compressed.len()
        );
    }
    let mut output = vec![0u8; output_length];
    let (decompressed, code) =
        decompress_slice(&mut output, compressed, InflateConfig { window_bits: 31 });
    if code != ReturnCode::Ok || decompressed.len() != output_length {
        panic!(
            "{}: inflate failed ({code:?}, {} of {output_length} bytes)",
            path.display(),
            decompressed.len()
        );
    }
    output
}

/// Bounds-checked little endian cursor over the payload of one chunk of the decompressed
/// file. Every read that crosses the end of the payload panics with the file, the offset and
/// the cause.
struct ByteReader<'a> {
    path: &'a Path,
    data: &'a [u8],
    offset: usize,
    end: usize,
}

impl<'a> ByteReader<'a> {
    /// Creates a cursor from `offset` to the end of `data`.
    fn new(path: &'a Path, data: &'a [u8], offset: usize) -> Self {
        Self {
            path,
            data,
            offset: offset.min(data.len()),
            end: data.len(),
        }
    }

    /// Panics with the file, `offset` and `cause`.
    fn fail_at(&self, offset: usize, cause: &str) -> ! {
        panic!("{}: offset {offset:#X}: {cause}", self.path.display());
    }

    /// Panics with the file, the current offset and `cause`.
    fn fail(&self, cause: &str) -> ! {
        self.fail_at(self.offset, cause);
    }

    /// Returns the number of bytes left in the payload.
    fn remaining(&self) -> usize {
        self.end - self.offset
    }

    /// Returns true when the payload is fully read.
    fn is_empty(&self) -> bool {
        self.offset == self.end
    }

    /// Returns the next `count` bytes.
    fn bytes(&mut self, count: usize) -> &'a [u8] {
        if count > self.remaining() {
            self.fail(&format!(
                "read past end of data ({count} bytes requested, {} left)",
                self.remaining()
            ));
        }
        let slice = &self.data[self.offset..self.offset + count];
        self.offset += count;
        slice
    }

    /// Reads a byte.
    fn u8(&mut self) -> u8 {
        self.bytes(1)[0]
    }

    /// Reads a 16-bit value.
    fn u16(&mut self) -> u16 {
        u16::from_le_bytes(self.bytes(2).try_into().unwrap())
    }

    /// Reads a 32-bit value.
    fn u32(&mut self) -> u32 {
        u32::from_le_bytes(self.bytes(4).try_into().unwrap())
    }

    /// Reads a 32-bit length or count field as `usize`.
    fn length(&mut self) -> usize {
        self.u32() as usize
    }

    /// Reads a chunk header and returns the chunk type and a cursor over its payload. The
    /// cursor of `self` continues after the payload.
    fn chunk(&mut self) -> ([u8; 4], ByteReader<'a>) {
        let start = self.offset;
        let tag: [u8; 4] = self.bytes(4).try_into().unwrap();
        let length = self.length();
        if length > self.remaining() {
            self.fail_at(
                start,
                &format!(
                    "chunk {:?} length {length} exceeds the remaining {} bytes",
                    String::from_utf8_lossy(&tag),
                    self.remaining()
                ),
            );
        }
        let payload = ByteReader {
            path: self.path,
            data: self.data,
            offset: self.offset,
            end: self.offset + length,
        };
        self.offset += length;
        (tag, payload)
    }
}

/// Reads the next `TEST` chunk, skipping chunks of other types before it. The index field of
/// the chunk is skipped. It is zero in every test of the 8086 suite.
fn read_test(reader: &mut ByteReader) -> MooTest {
    let mut payload = loop {
        let (tag, payload) = reader.chunk();
        if &tag == b"TEST" {
            break payload;
        }
    };
    payload.u32();
    let mut test = MooTest::default();
    while !payload.is_empty() {
        let (tag, mut chunk) = payload.chunk();
        match &tag {
            b"NAME" => {
                let length = chunk.length();
                test.name = String::from_utf8_lossy(chunk.bytes(length)).into_owned();
            }
            b"BYTS" => {
                let length = chunk.length();
                test.bytes = chunk.bytes(length).to_vec();
            }
            b"INIT" => test.initial = read_state(&mut chunk),
            b"FINA" => test.final_state = read_state(&mut chunk),
            b"CYCL" => test.cycles = read_cycles(&mut chunk),
            b"HASH" => test.hash = Some(chunk.bytes(20).try_into().unwrap()),
            _ => {}
        }
    }
    test
}

/// Reads the subchunks of an `INIT` or `FINA` payload.
fn read_state(reader: &mut ByteReader) -> MooState {
    let mut state = MooState::default();
    while !reader.is_empty() {
        let (tag, mut chunk) = reader.chunk();
        match &tag {
            b"REGS" => state.registers = read_registers(&mut chunk),
            b"RMSK" => state.masks = read_registers(&mut chunk),
            b"RAM " => {
                let count = chunk.length();
                if count > chunk.remaining() / RAM_ENTRY_SIZE {
                    chunk.fail(&format!("RAM entry count {count} exceeds the chunk"));
                }
                state.ram = (0..count).map(|_| (chunk.u32(), chunk.u8())).collect();
            }
            b"QUEU" => {
                let length = chunk.length();
                state.queue = chunk.bytes(length).to_vec();
            }
            _ => {}
        }
    }
    state
}

/// Reads a `REGS` or `RMSK` payload.
fn read_registers(reader: &mut ByteReader) -> RegisterSet {
    let mut set = RegisterSet {
        bitmask: reader.u16(),
        values: [0; REGISTER_COUNT],
    };
    for index in 0..16 {
        if set.bitmask & (1 << index) != 0 {
            let value = reader.u16();
            if index < REGISTER_COUNT {
                set.values[index] = value;
            }
        }
    }
    set
}

/// Reads a `CYCL` payload.
fn read_cycles(reader: &mut ByteReader) -> Vec<MooCycle> {
    let count = reader.length();
    if count > reader.remaining() / CYCLE_RECORD_SIZE {
        reader.fail(&format!("cycle count {count} exceeds the chunk"));
    }
    let mut cycles = Vec::with_capacity(count);
    for _ in 0..count {
        cycles.push(MooCycle {
            pins: reader.u8(),
            address: reader.u32(),
            segment: reader.u8(),
            memory: reader.u8(),
            io: reader.u8(),
            pins_high: reader.u8(),
            data: reader.u16(),
            bus_status: reader.u8(),
            t_state: reader.u8(),
            queue_operation: reader.u8(),
            queue_byte: reader.u8(),
        });
    }
    cycles
}
