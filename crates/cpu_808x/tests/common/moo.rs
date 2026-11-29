//! Reader of the gzipped MOO test files of the SingleStepTests suites.
//!
//! The 8088 and 8086 suites store their tests in MOO version 1.0. The reader handles MOO
//! versions 1.0 and 1.1, keeps the whole decompressed file and parses one test at a time.
//! Every read is bounds-checked against the enclosing chunk. A `TEST` chunk holds the chunks
//! `NAME`, `BYTS`, `INIT`, `FINA` and `CYCL` and optionally `HASH`. An `INIT` or `FINA` chunk
//! holds `REGS`, `RAM ` and `QUEU`. A missing, repeated or unknown chunk, a payload with
//! unread bytes and data after the last test fail with the file, the offset and the cause.

use std::{
    fs, iter,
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

/// `REGS` bitmask with every register present.
const ALL_REGISTERS: u16 = (1 << REGISTER_COUNT) - 1;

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

/// Register values of a `REGS` chunk.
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
    /// Address and value pairs of the `RAM ` chunk.
    pub ram: Vec<(u32, u8)>,
    /// Instruction queue bytes of the `QUEU` chunk.
    pub queue: Vec<u8>,
}

/// One clock of the `CYCL` chunk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MooCycle {
    /// Pin bitfield: bit 0 is ALE, bit 1 the INTR input and bit 2 the NMI input.
    pub pins: u8,
    /// Multiplexed address and data bus.
    pub address: u32,
    /// Segment status S4:S3, 4 when not valid.
    pub segment: u8,
    /// Memory status: read in bit 2, advanced write in bit 1, write in bit 0.
    pub memory: u8,
    /// I/O status: read in bit 2, advanced write in bit 1, write in bit 0.
    pub io: u8,
    /// Second pin bitfield: bit 0 is the BHE pin level of a CPU with a 16-bit bus.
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

    /// Returns the INTR input.
    pub fn intr(&self) -> bool {
        self.pins & 2 != 0
    }

    /// Returns the NMI input.
    pub fn nmi(&self) -> bool {
        self.pins & 4 != 0
    }

    /// Returns the BHE pin level.
    pub fn bhe(&self) -> bool {
        self.pins_high & 1 != 0
    }
}

/// One test of a MOO file.
#[derive(Debug, Clone, Default)]
pub struct MooTest {
    /// Index of the test within its file.
    pub index: u32,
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
    /// Path of the file.
    path: PathBuf,
    /// Decompressed contents.
    data: Vec<u8>,
    /// CPU name of the header, padded with spaces.
    pub cpu_name: String,
    /// Number of tests in the file.
    pub test_count: u32,
    /// Offset of the first chunk after the header chunk.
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
        header.expect_end("the chunk \"MOO \"");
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
    /// The iterator panics with the file, the offset and the cause on malformed input. After
    /// the last test the header announces, the data must end.
    pub fn tests(&self) -> impl Iterator<Item = MooTest> + '_ {
        let mut reader = ByteReader::new(&self.path, &self.data, self.tests_offset);
        let mut tests_read = 0;
        iter::from_fn(move || {
            if tests_read == self.test_count {
                if !reader.is_empty() {
                    reader.fail(&format!(
                        "{} bytes follow the last of the {} tests the header announces",
                        reader.remaining(),
                        self.test_count
                    ));
                }
                return None;
            }
            tests_read += 1;
            Some(read_test(&mut reader))
        })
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
    /// Path of the file for error messages.
    path: &'a Path,
    /// Decompressed contents of the whole file.
    data: &'a [u8],
    /// Offset of the next byte to read.
    offset: usize,
    /// Offset after the last byte of the payload.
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

    /// Reads a 32-bit length field and the bytes it counts.
    fn length_prefixed_bytes(&mut self) -> &'a [u8] {
        let length = self.length();
        self.bytes(length)
    }

    /// Panics when the payload holds unread bytes. `what` names the payload.
    fn expect_end(&self, what: &str) {
        if !self.is_empty() {
            self.fail(&format!("{what} holds {} unread bytes", self.remaining()));
        }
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

/// Returns a chunk tag for messages.
fn tag_name(tag: &[u8; 4]) -> String {
    format!("{:?}", String::from_utf8_lossy(tag))
}

/// Reads the subchunks of `reader` up to its end and passes the tag and the payload of each
/// one to `read`. Panics on a tag outside `mandatory` and `optional`, on a repeated tag, on a
/// payload that `read` leaves partly unread and on a missing tag of `mandatory`. `container`
/// names the enclosing chunk.
fn read_chunks<'a>(
    reader: &mut ByteReader<'a>,
    container: &str,
    mandatory: &[[u8; 4]],
    optional: &[[u8; 4]],
    mut read: impl FnMut(&[u8; 4], &mut ByteReader<'a>),
) {
    let start = reader.offset;
    let mut seen: Vec<[u8; 4]> = Vec::new();
    while !reader.is_empty() {
        let chunk_start = reader.offset;
        let (tag, mut payload) = reader.chunk();
        if !mandatory.contains(&tag) && !optional.contains(&tag) {
            reader.fail_at(
                chunk_start,
                &format!(
                    "unexpected chunk {} in the chunk {container:?}",
                    tag_name(&tag)
                ),
            );
        }
        if seen.contains(&tag) {
            reader.fail_at(
                chunk_start,
                &format!(
                    "repeated chunk {} in the chunk {container:?}",
                    tag_name(&tag)
                ),
            );
        }
        seen.push(tag);
        read(&tag, &mut payload);
        payload.expect_end(&format!("the chunk {}", tag_name(&tag)));
    }
    if let Some(tag) = mandatory.iter().find(|tag| !seen.contains(tag)) {
        reader.fail_at(
            start,
            &format!("the chunk {container:?} lacks the chunk {}", tag_name(tag)),
        );
    }
}

/// Reads the next chunk, which must be a `TEST` chunk.
fn read_test(reader: &mut ByteReader) -> MooTest {
    let start = reader.offset;
    let (tag, mut payload) = reader.chunk();
    if &tag != b"TEST" {
        reader.fail_at(
            start,
            &format!("expected a TEST chunk, found {}", tag_name(&tag)),
        );
    }
    let mut test = MooTest {
        index: payload.u32(),
        ..MooTest::default()
    };
    read_chunks(
        &mut payload,
        "TEST",
        &[*b"NAME", *b"BYTS", *b"INIT", *b"FINA", *b"CYCL"],
        &[*b"HASH"],
        |tag, chunk| match tag {
            b"NAME" => {
                test.name = String::from_utf8_lossy(chunk.length_prefixed_bytes()).into_owned();
            }
            b"BYTS" => test.bytes = chunk.length_prefixed_bytes().to_vec(),
            b"INIT" => test.initial = read_state(chunk, "INIT"),
            b"FINA" => test.final_state = read_state(chunk, "FINA"),
            b"CYCL" => test.cycles = read_cycles(chunk),
            b"HASH" => test.hash = Some(chunk.bytes(20).try_into().unwrap()),
            _ => unreachable!("read_chunks admits only the listed tags"),
        },
    );
    test
}

/// Reads the subchunks of an `INIT` or `FINA` payload. `container` names the chunk. The
/// `INIT` chunk must hold every register.
fn read_state(reader: &mut ByteReader, container: &str) -> MooState {
    let start = reader.offset;
    let mut state = MooState::default();
    read_chunks(
        reader,
        container,
        &[*b"REGS", *b"RAM ", *b"QUEU"],
        &[],
        |tag, chunk| match tag {
            b"REGS" => state.registers = read_registers(chunk),
            b"RAM " => {
                let count = chunk.length();
                if count > chunk.remaining() / RAM_ENTRY_SIZE {
                    chunk.fail(&format!("RAM entry count {count} exceeds the chunk"));
                }
                state.ram = (0..count).map(|_| (chunk.u32(), chunk.u8())).collect();
            }
            b"QUEU" => state.queue = chunk.length_prefixed_bytes().to_vec(),
            _ => unreachable!("read_chunks admits only the listed tags"),
        },
    );
    if container == "INIT" && state.registers.bitmask != ALL_REGISTERS {
        reader.fail_at(
            start,
            &format!(
                "the registers of the chunk \"INIT\" have the bitmask {:#06X}, expected \
                 {ALL_REGISTERS:#06X}",
                state.registers.bitmask
            ),
        );
    }
    state
}

/// Reads a `REGS` payload. Panics on a bitmask bit past the last register.
fn read_registers(reader: &mut ByteReader) -> RegisterSet {
    let bitmask = reader.u16();
    if bitmask & !ALL_REGISTERS != 0 {
        reader.fail(&format!(
            "REGS bitmask {bitmask:#06X} sets a bit past the {REGISTER_COUNT} registers"
        ));
    }
    let mut set = RegisterSet {
        bitmask,
        values: [0; REGISTER_COUNT],
    };
    for (index, value) in set.values.iter_mut().enumerate() {
        if bitmask & (1 << index) != 0 {
            *value = reader.u16();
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
