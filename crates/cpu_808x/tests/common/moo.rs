//! Reader of the gzipped MOO test files of the SingleStepTests suites.
//!
//! The 8088 suite stores its tests in MOO version 1.0 and the 8086 v2 suites in MOO version 1.2.
//! The reader handles both versions, keeps the whole decompressed file and parses one test at a
//! time. Every read is bounds-checked against the enclosing chunk. The header chunk `MOO `
//! comes first. In MOO 1.2 the `META` chunk follows it. The `TEST` chunks follow. A `TEST`
//! chunk holds the chunks `NAME`, `BYTS`, `INIT`, `FINA` and `CYCL` and optionally `GMET`,
//! `EXCP` and `HASH`. An `INIT` or `FINA` chunk holds `REGS` and `RAM `. In MOO 1.0 it also
//! holds `QUEU`. In MOO 1.2 an `INIT` chunk optionally holds `QUEU` and `EA32` and a `FINA`
//! chunk optionally holds `RMSK` and `QUEU`. The version selects the decoding of the pin
//! bitfields and the bus status of a cycle record. A missing, repeated or unknown chunk, a
//! payload with unread bytes, a reserved pin bit that is set and data after the last test fail
//! with the file, the offset and the cause.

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

/// Size of a `HASH` payload in bytes.
const HASH_SIZE: usize = 20;

/// Size of the mnemonic field of a `META` payload in bytes.
const MNEMONIC_SIZE: usize = 8;

/// Number of reserved bytes at the end of a `META` payload.
const META_RESERVED_SIZE: usize = 2;

/// Value of the `META` extension field of a file without an opcode group extension.
const NO_EXTENSION: u8 = 0xFF;

/// Names of the segment registers of the `EA32` register field.
const SEGMENT_REGISTER_NAMES: [&str; 6] = ["cs", "ss", "ds", "es", "fs", "gs"];

/// Magic bytes at the start of a gzip stream.
const GZIP_MAGIC: [u8; 2] = [0x1F, 0x8B];

/// Largest ratio of decompressed to compressed size that deflate reaches.
const DEFLATE_MAXIMUM_RATIO: usize = 1032;

/// Size of the smallest gzip stream: header and trailer.
const GZIP_MINIMUM_SIZE: usize = 18;

/// S2:S0 value of each bus status code of MOO 1.0. MOO 1.0 numbers the bus states INTA, IOR,
/// IOW, MEMR, MEMW, HALT, CODE and PASV.
const VERSION_1_0_BUS_STATUS: [u8; 8] = [0, 1, 2, 5, 6, 3, 4, 7];

/// ALE bit of the first pin bitfield.
const PIN_ALE: u8 = 1 << 0;

/// INTR bit of the first pin bitfield in MOO 1.0, as the README of the 8088 suite defines it.
const VERSION_1_0_PIN_INTR: u8 = 1 << 1;

/// NMI bit of the first pin bitfield in MOO 1.0, as the README of the 8088 suite defines it.
const VERSION_1_0_PIN_NMI: u8 = 1 << 2;

/// BHE bit of the first pin bitfield in MOO 1.2.
const VERSION_1_2_PIN_BHE: u8 = 1 << 1;

/// READY bit of the first pin bitfield in MOO 1.2.
const VERSION_1_2_PIN_READY: u8 = 1 << 2;

/// LOCK bit of the first pin bitfield in MOO 1.2.
const VERSION_1_2_PIN_LOCK: u8 = 1 << 3;

/// INTR bit of the first pin bitfield in MOO 1.2.
const VERSION_1_2_PIN_INTR: u8 = 1 << 4;

/// NMI bit of the first pin bitfield in MOO 1.2.
const VERSION_1_2_PIN_NMI: u8 = 1 << 5;

/// BUSY bit of the first pin bitfield in MOO 1.2.
const VERSION_1_2_PIN_BUSY: u8 = 1 << 6;

/// Reserved bit of the first pin bitfield in MOO 1.2.
const VERSION_1_2_PIN_RESERVED: u8 = 1 << 7;

/// BHE bit of the second pin bitfield.
const PIN_HIGH_BHE: u8 = 1 << 0;

/// MOO format version of a file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MooVersion {
    /// Version 1.0: bus status in the MOO 1.0 numbering, ALE, INTR and NMI in the first pin
    /// bitfield after the README of the 8088 suite. The `INIT` and `FINA` chunks hold `QUEU`.
    Version1_0,
    /// Version 1.2: bus status as S2:S0, ALE, BHE, READY, LOCK, INTR, NMI and BUSY in the
    /// first pin bitfield. The file holds a `META` chunk.
    Version1_2,
}

/// File metadata of a `META` chunk.
#[derive(Debug, Clone)]
pub struct MooMetadata {
    /// Major version of the test collection.
    pub collection_major: u8,
    /// Minor version of the test collection.
    pub collection_minor: u8,
    /// CPU model that generated the tests (0 is the 8088, 1 the 8086).
    pub cpu_type: u8,
    /// Opcode of the tested instruction, `u32::MAX` for a file with several opcodes.
    pub opcode: u32,
    /// Mnemonic of the tested instruction without the padding.
    pub mnemonic: String,
    /// Number of tests of the file.
    pub test_count: u32,
    /// Base seed of the generator for the file.
    pub file_seed: u64,
    /// CPU mode of the tests, 0 for real mode.
    pub cpu_mode: u8,
    /// ModR/M reg field of the opcode group, `None` for an opcode without a group extension.
    pub extension: Option<u8>,
}

impl MooMetadata {
    /// Returns the mnemonic, the opcode, the extension, the collection version and the file
    /// seed as one line.
    pub fn describe(&self) -> String {
        let extension = self
            .extension
            .map(|extension| format!(".{extension}"))
            .unwrap_or_default();
        format!(
            "{} {:02X}{extension}, collection {}.{}, file seed {:#018X}",
            self.mnemonic,
            self.opcode,
            self.collection_major,
            self.collection_minor,
            self.file_seed
        )
    }
}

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

/// Effective address of the memory operand of an `EA32` chunk.
#[derive(Debug, Clone, Copy)]
pub struct EffectiveAddress {
    /// Segment register of the address (0 CS, 1 SS, 2 DS, 3 ES, 4 FS, 5 GS).
    pub segment_register: u8,
    /// Value of the segment register.
    pub selector: u16,
    /// Base address of the segment.
    pub base: u32,
    /// Limit of the segment.
    pub limit: u32,
    /// Offset within the segment.
    pub offset: u32,
    /// Linear address.
    pub linear: u32,
    /// Physical address.
    pub physical: u32,
}

impl EffectiveAddress {
    /// Returns the address with its segment as one line.
    pub fn describe(&self) -> String {
        let segment = SEGMENT_REGISTER_NAMES
            .get(usize::from(self.segment_register))
            .unwrap_or(&"??");
        format!(
            "{segment}={:04X} base {:05X} limit {:04X} offset {:04X} linear {:05X} physical \
             {:05X}",
            self.selector, self.base, self.limit, self.offset, self.linear, self.physical
        )
    }
}

/// CPU state of an `INIT` or `FINA` chunk.
#[derive(Debug, Clone, Default)]
pub struct MooState {
    /// Registers of the `REGS` chunk.
    pub registers: RegisterSet,
    /// Masks of the registers with undefined bits of the `RMSK` chunk. A set mask bit marks a
    /// defined register bit.
    pub register_masks: Option<RegisterSet>,
    /// Address and value pairs of the `RAM ` chunk.
    pub ram: Vec<(u32, u8)>,
    /// Instruction queue bytes of the `QUEU` chunk.
    pub queue: Option<Vec<u8>>,
    /// Effective address of the memory operand of the `EA32` chunk.
    pub effective_address: Option<EffectiveAddress>,
}

/// Generator data of a `GMET` chunk.
#[derive(Debug, Clone, Copy)]
pub struct GeneratorMetadata {
    /// Seed of the generator for the test.
    pub seed: u64,
    /// Number of attempts the generator took to create the test.
    pub attempts: u16,
}

/// Interrupt of an `EXCP` chunk.
#[derive(Debug, Clone, Copy)]
pub struct MooException {
    /// Interrupt type.
    pub number: u8,
    /// Physical address of the FLAGS word the interrupt pushes.
    pub flags_address: u32,
}

/// One clock of the `CYCL` chunk. The pin fields hold the pin levels, true is the high level.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MooCycle {
    /// ALE pin.
    pub ale: bool,
    /// BHE pin. The pin is active low.
    pub bhe: bool,
    /// READY input, `None` in MOO 1.0.
    pub ready: Option<bool>,
    /// LOCK pin, `None` in MOO 1.0. The pin is active low.
    pub lock: Option<bool>,
    /// INTR input.
    pub intr: bool,
    /// NMI input.
    pub nmi: bool,
    /// BUSY column: the level of the TEST input, `None` in MOO 1.0.
    pub busy: Option<bool>,
    /// Multiplexed address and data bus.
    pub address: u32,
    /// Segment status S4:S3, 4 when not valid.
    pub segment: u8,
    /// Memory status: read in bit 2, advanced write in bit 1, write in bit 0.
    pub memory: u8,
    /// I/O status: read in bit 2, advanced write in bit 1, write in bit 0.
    pub io: u8,
    /// Data bus.
    pub data: u16,
    /// Bus status S2:S0.
    pub bus_status: u8,
    /// T-state (0 Ti, 1 T1, 2 T2, 3 T3, 4 T4, 5 Tw).
    pub t_state: u8,
    /// Queue operation (0 none, 1 first byte, 2 flush, 3 subsequent byte).
    pub queue_operation: u8,
    /// Byte read from the queue.
    pub queue_byte: u8,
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
    /// Interrupt whose handler the test enters.
    pub exception: Option<MooException>,
    /// Generator data of the test.
    pub generator: Option<GeneratorMetadata>,
    /// SHA-1 hash of the test.
    pub hash: Option<[u8; HASH_SIZE]>,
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

    /// Returns the mask of the defined bits of the final register `index`, all ones when the
    /// test has no mask for it.
    pub fn defined_register_bits(&self, index: usize) -> u16 {
        match self.final_state.register_masks {
            Some(masks) if masks.has(index) => masks.values[index],
            _ => u16::MAX,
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
    /// Format version of the header.
    pub version: MooVersion,
    /// CPU name of the header, padded with spaces.
    pub cpu_name: String,
    /// Number of tests in the file.
    pub test_count: u32,
    /// Metadata of the `META` chunk.
    pub metadata: Option<MooMetadata>,
    /// Offset of the first `TEST` chunk.
    tests_offset: usize,
}

impl MooFile {
    /// Reads and decompresses the gzipped MOO file at `path` and parses its header and its
    /// metadata.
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
        let version = match (version_major, version_minor) {
            (1, 0) => MooVersion::Version1_0,
            (1, 2) => MooVersion::Version1_2,
            _ => header.fail(&format!(
                "unsupported MOO version {version_major}.{version_minor}"
            )),
        };
        header.bytes(2);
        let test_count = header.u32();
        let cpu_name = String::from_utf8_lossy(header.bytes(4)).into_owned();
        header.expect_end("the chunk \"MOO \"");
        if version == MooVersion::Version1_2 && reader.peek_tag() != Some(*b"META") {
            reader.fail("the MOO 1.2 file lacks the chunk \"META\" after the header");
        }
        let metadata = (reader.peek_tag() == Some(*b"META")).then(|| {
            let (_, mut payload) = reader.chunk();
            let metadata = read_metadata(&mut payload);
            payload.expect_end("the chunk \"META\"");
            if metadata.test_count != test_count {
                payload.fail(&format!(
                    "the chunk \"META\" counts {} tests, the header {test_count}",
                    metadata.test_count
                ));
            }
            metadata
        });
        let tests_offset = reader.offset;
        Self {
            path: path.to_owned(),
            data,
            version,
            cpu_name,
            test_count,
            metadata,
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
            Some(read_test(&mut reader, self.version))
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

    /// Reads a 64-bit value.
    fn u64(&mut self) -> u64 {
        u64::from_le_bytes(self.bytes(8).try_into().unwrap())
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

    /// Returns the type of the next chunk without reading it, or `None` at the end of the
    /// payload or before a truncated chunk type.
    fn peek_tag(&self) -> Option<[u8; 4]> {
        (self.remaining() >= 4).then(|| self.data[self.offset..self.offset + 4].try_into().unwrap())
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

/// Reads a `META` payload.
fn read_metadata(reader: &mut ByteReader) -> MooMetadata {
    let collection_major = reader.u8();
    let collection_minor = reader.u8();
    let cpu_type = reader.u8();
    let opcode = reader.u32();
    let mnemonic = String::from_utf8_lossy(reader.bytes(MNEMONIC_SIZE))
        .trim_end()
        .to_owned();
    let test_count = reader.u32();
    let file_seed = reader.u64();
    let cpu_mode = reader.u8();
    let extension = reader.u8();
    reader.bytes(META_RESERVED_SIZE);
    MooMetadata {
        collection_major,
        collection_minor,
        cpu_type,
        opcode,
        mnemonic,
        test_count,
        file_seed,
        cpu_mode,
        extension: (extension != NO_EXTENSION).then_some(extension),
    }
}

/// Reads the next chunk, which must be a `TEST` chunk, of a file of `version`.
fn read_test(reader: &mut ByteReader, version: MooVersion) -> MooTest {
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
        &[*b"GMET", *b"EXCP", *b"HASH"],
        |tag, chunk| match tag {
            b"NAME" => {
                test.name = String::from_utf8_lossy(chunk.length_prefixed_bytes()).into_owned();
            }
            b"BYTS" => test.bytes = chunk.length_prefixed_bytes().to_vec(),
            b"INIT" => test.initial = read_state(chunk, "INIT", version),
            b"FINA" => test.final_state = read_state(chunk, "FINA", version),
            b"CYCL" => test.cycles = read_cycles(chunk, version),
            b"GMET" => {
                test.generator = Some(GeneratorMetadata {
                    seed: chunk.u64(),
                    attempts: chunk.u16(),
                });
            }
            b"EXCP" => {
                test.exception = Some(MooException {
                    number: chunk.u8(),
                    flags_address: chunk.u32(),
                });
            }
            b"HASH" => test.hash = Some(chunk.bytes(HASH_SIZE).try_into().unwrap()),
            _ => unreachable!("read_chunks admits only the listed tags"),
        },
    );
    test
}

/// Reads the subchunks of an `INIT` or `FINA` payload of a file of `version`. `container`
/// names the chunk. The `INIT` chunk must hold every register.
fn read_state(reader: &mut ByteReader, container: &str, version: MooVersion) -> MooState {
    let start = reader.offset;
    let mut state = MooState::default();
    let (mandatory, optional): (&[[u8; 4]], &[[u8; 4]]) = match (version, container) {
        (MooVersion::Version1_0, _) => (&[*b"REGS", *b"RAM ", *b"QUEU"], &[]),
        (MooVersion::Version1_2, "INIT") => (&[*b"REGS", *b"RAM "], &[*b"QUEU", *b"EA32"]),
        (MooVersion::Version1_2, _) => (&[*b"REGS", *b"RAM "], &[*b"RMSK", *b"QUEU"]),
    };
    read_chunks(
        reader,
        container,
        mandatory,
        optional,
        |tag, chunk| match tag {
            b"REGS" => state.registers = read_registers(chunk),
            b"RMSK" => state.register_masks = Some(read_registers(chunk)),
            b"RAM " => {
                let count = chunk.length();
                if count > chunk.remaining() / RAM_ENTRY_SIZE {
                    chunk.fail(&format!("RAM entry count {count} exceeds the chunk"));
                }
                state.ram = (0..count).map(|_| (chunk.u32(), chunk.u8())).collect();
            }
            b"QUEU" => state.queue = Some(chunk.length_prefixed_bytes().to_vec()),
            b"EA32" => {
                state.effective_address = Some(EffectiveAddress {
                    segment_register: chunk.u8(),
                    selector: chunk.u16(),
                    base: chunk.u32(),
                    limit: chunk.u32(),
                    offset: chunk.u32(),
                    linear: chunk.u32(),
                    physical: chunk.u32(),
                });
            }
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

/// Reads a `REGS` or `RMSK` payload. Panics on a bitmask bit past the last register.
fn read_registers(reader: &mut ByteReader) -> RegisterSet {
    let bitmask = reader.u16();
    if bitmask & !ALL_REGISTERS != 0 {
        reader.fail(&format!(
            "register bitmask {bitmask:#06X} sets a bit past the {REGISTER_COUNT} registers"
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

/// Reads a `CYCL` payload of a file of `version`.
fn read_cycles(reader: &mut ByteReader, version: MooVersion) -> Vec<MooCycle> {
    let count = reader.length();
    if count > reader.remaining() / CYCLE_RECORD_SIZE {
        reader.fail(&format!("cycle count {count} exceeds the chunk"));
    }
    let mut cycles = Vec::with_capacity(count);
    for _ in 0..count {
        let pins = reader.u8();
        let address = reader.u32();
        let segment = reader.u8();
        let memory = reader.u8();
        let io = reader.u8();
        let pins_high = reader.u8();
        let data = reader.u16();
        let bus_status = reader.u8();
        let t_state = reader.u8();
        let queue_operation = reader.u8();
        let queue_byte = reader.u8();
        if pins_high & !PIN_HIGH_BHE != 0 {
            reader.fail(&format!(
                "the second pin bitfield {pins_high:#04X} sets a reserved bit"
            ));
        }
        if bus_status > 7 {
            reader.fail(&format!("bus status {bus_status} exceeds 7"));
        }
        let bhe = pins_high & PIN_HIGH_BHE != 0;
        let mut cycle = MooCycle {
            ale: pins & PIN_ALE != 0,
            bhe,
            ready: None,
            lock: None,
            intr: false,
            nmi: false,
            busy: None,
            address,
            segment,
            memory,
            io,
            data,
            bus_status,
            t_state,
            queue_operation,
            queue_byte,
        };
        match version {
            MooVersion::Version1_0 => {
                if pins & !(PIN_ALE | VERSION_1_0_PIN_INTR | VERSION_1_0_PIN_NMI) != 0 {
                    reader.fail(&format!(
                        "the first pin bitfield {pins:#04X} sets a reserved bit"
                    ));
                }
                cycle.intr = pins & VERSION_1_0_PIN_INTR != 0;
                cycle.nmi = pins & VERSION_1_0_PIN_NMI != 0;
                cycle.bus_status = VERSION_1_0_BUS_STATUS[usize::from(bus_status)];
            }
            MooVersion::Version1_2 => {
                if pins & VERSION_1_2_PIN_RESERVED != 0 {
                    reader.fail(&format!(
                        "the first pin bitfield {pins:#04X} sets the reserved bit 7"
                    ));
                }
                if (pins & VERSION_1_2_PIN_BHE != 0) != bhe {
                    reader.fail(&format!(
                        "the BHE bits of the pin bitfields {pins:#04X} and {pins_high:#04X} \
                         differ"
                    ));
                }
                cycle.ready = Some(pins & VERSION_1_2_PIN_READY != 0);
                cycle.lock = Some(pins & VERSION_1_2_PIN_LOCK != 0);
                cycle.intr = pins & VERSION_1_2_PIN_INTR != 0;
                cycle.nmi = pins & VERSION_1_2_PIN_NMI != 0;
                cycle.busy = Some(pins & VERSION_1_2_PIN_BUSY != 0);
            }
        }
        cycles.push(cycle);
    }
    cycles
}
