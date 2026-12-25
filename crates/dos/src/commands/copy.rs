//! COPY command. Supports DOS-to-DOS copies (single files with wildcards,
//! concatenation, and recursive directory trees) and copies from the host
//! filesystem via a `host:` prefix on the source. The destination is always
//! a DOS path.

use std::{
    fs,
    io::{Read, Seek, SeekFrom},
    path::PathBuf,
};

use crate::{
    DiskIo, DosState, DriveIo, IoAccess, MemoryAccess,
    commands::{Command, RunningCommand, StepResult, holds_retained_disks, is_help_request},
    copy_common::{dos_leaf_basename, validate_dos_basename, validate_dos_components},
    disk_identity::DiskReference,
    drive_map::VIRTUAL_DRIVE_INDEX,
    filesystem::{
        self, PendingFatFile, ReadDirEntry, ReadDirEntrySource, ReadDirectory, fat_dir,
        fat_file::{ERROR_DISK_FULL, FatFileCursor},
        iso9660,
    },
};

pub(crate) struct Copy;

impl Command for Copy {
    fn name(&self) -> &'static str {
        "COPY"
    }

    fn start(&self, args: &[u8]) -> Box<dyn RunningCommand> {
        Box::new(RunningCopy {
            args: args.to_vec(),
            confirm_overwrite: true,
            phase: CopyPhase::Init,
        })
    }

    fn start_in_batch(&self, args: &[u8]) -> Box<dyn RunningCommand> {
        Box::new(RunningCopy {
            args: args.to_vec(),
            confirm_overwrite: false,
            phase: CopyPhase::Init,
        })
    }
}

const HOST_CHUNK_BYTES: usize = 4096;

#[derive(Clone)]
enum ArgKind {
    Dos(Vec<u8>),
    Host(PathBuf),
}

fn parse_arg(token: &[u8]) -> ArgKind {
    if starts_with_host_prefix(token) {
        let rest = String::from_utf8_lossy(&token[5..]).into_owned();
        ArgKind::Host(PathBuf::from(rest))
    } else {
        ArgKind::Dos(token.to_vec())
    }
}

#[derive(Clone)]
/// Parsed DOS wildcard source and destination specification.
struct DosPatternSpec {
    drive: u8,
    directory: ReadDirectory,
    pattern: [u8; 11],
}

state_struct_codec!(DosPatternSpec {
    drive,
    directory,
    pattern,
});

#[derive(Clone)]
enum WorkItem {
    EnumerateDos(EnumerateDos),
    EnumerateHost(EnumerateHost),
    File(FileJob),
}

impl save_state::StateEncode for WorkItem {
    fn encode_state(&self, output: &mut Vec<u8>) {
        match self {
            Self::EnumerateDos(state) => encode_tagged(0, state, output),
            Self::EnumerateHost(state) => encode_tagged(1, state, output),
            Self::File(state) => encode_tagged(2, state, output),
        }
    }
}

impl save_state::StateDecode for WorkItem {
    fn decode_state(
        decoder: &mut save_state::StateDecoder<'_>,
    ) -> Result<Self, save_state::StateDecodeError> {
        match <u8 as save_state::StateDecode>::decode_state(decoder)? {
            0 => Ok(Self::EnumerateDos(save_state::StateDecode::decode_state(
                decoder,
            )?)),
            1 => Ok(Self::EnumerateHost(save_state::StateDecode::decode_state(
                decoder,
            )?)),
            2 => Ok(Self::File(save_state::StateDecode::decode_state(decoder)?)),
            _ => Err(save_state::StateDecodeError::InvalidTag),
        }
    }
}

#[derive(Clone)]
/// Progress while enumerating DOS files for COPY.
struct EnumerateDos {
    src_drive: u8,
    src_directory: ReadDirectory,
    dst: DirHandle,
    search_index: u16,
}

state_struct_codec!(EnumerateDos {
    src_drive,
    src_directory,
    dst,
    search_index,
});

#[derive(Clone)]
/// Progress while enumerating host files for COPY.
struct EnumerateHost {
    src_path: PathBuf,
    dst: DirHandle,
}

state_struct_codec!(EnumerateHost { src_path, dst });

#[derive(Clone)]
/// DOS directory that receives the files of a recursive COPY.
struct DirHandle {
    drive: u8,
    dir_cluster: u16,
}

state_struct_codec!(DirHandle { drive, dir_cluster });

#[derive(Clone)]
/// One source and destination pair queued by COPY.
struct FileJob {
    display_name: Vec<u8>,
    src: FileSource,
    dst: FileDest,
}

state_struct_codec!(FileJob {
    display_name,
    src,
    dst,
});

#[derive(Clone)]
enum FileSource {
    Dos { drive: u8, entry: ReadDirEntry },
    Host { path: PathBuf },
}

impl save_state::StateEncode for FileSource {
    fn encode_state(&self, output: &mut Vec<u8>) {
        match self {
            Self::Dos { drive, entry } => {
                save_state::StateEncode::encode_state(&0u8, output);
                save_state::StateEncode::encode_state(drive, output);
                save_state::StateEncode::encode_state(entry, output);
            }
            Self::Host { path } => encode_tagged(1, path, output),
        }
    }
}

impl save_state::StateDecode for FileSource {
    fn decode_state(
        decoder: &mut save_state::StateDecoder<'_>,
    ) -> Result<Self, save_state::StateDecodeError> {
        match <u8 as save_state::StateDecode>::decode_state(decoder)? {
            0 => Ok(Self::Dos {
                drive: save_state::StateDecode::decode_state(decoder)?,
                entry: save_state::StateDecode::decode_state(decoder)?,
            }),
            1 => Ok(Self::Host {
                path: save_state::StateDecode::decode_state(decoder)?,
            }),
            _ => Err(save_state::StateDecodeError::InvalidTag),
        }
    }
}

#[derive(Clone)]
/// DOS file that a COPY job creates, with its directory entry metadata.
struct FileDest {
    drive: u8,
    dir_cluster: u16,
    fcb_name: [u8; 11],
    attribute: u8,
    time: u16,
    date: u16,
}

state_struct_codec!(FileDest {
    drive,
    dir_cluster,
    fcb_name,
    attribute,
    time,
    date,
});

#[derive(Clone)]
/// Authoritative COPY command phase and work queue.
struct CopyState {
    /// Disks of the sources and the destination.
    disks: Vec<DiskReference>,
    work_stack: Vec<WorkItem>,
    // Used for the wildcard/concat path (no recursion involved).
    wildcard: Option<WildcardSpec>,
    concat_remaining: Option<Vec<DosPatternSpec>>,
    files_copied: u32,
    verify: bool,
    overwrite_all: bool,
}

state_struct_codec!(CopyState {
    disks,
    work_stack,
    wildcard,
    concat_remaining,
    files_copied,
    verify,
    overwrite_all,
});

#[derive(Clone)]
/// Wildcard expansion context retained by COPY.
struct WildcardSpec {
    spec: DosPatternSpec,
    search_index: u16,
    dst: ResolvedDosDestination,
}

state_struct_codec!(WildcardSpec {
    spec,
    search_index,
    dst,
});

#[derive(Clone)]
enum ResolvedDosDestination {
    /// Destination resolved to an existing directory; each match uses its own name inside it.
    Dir { drive: u8, dir_cluster: u16 },
    /// Destination is a single named file (only legal when the wildcard matches at most one file).
    File {
        drive: u8,
        dir_cluster: u16,
        fcb_name: [u8; 11],
    },
}

impl save_state::StateEncode for ResolvedDosDestination {
    fn encode_state(&self, output: &mut Vec<u8>) {
        match self {
            Self::Dir { drive, dir_cluster } => {
                encode_drive_directory(0, *drive, *dir_cluster, output)
            }
            Self::File {
                drive,
                dir_cluster,
                fcb_name,
            } => {
                encode_drive_directory(1, *drive, *dir_cluster, output);
                save_state::StateEncode::encode_state(fcb_name, output);
            }
        }
    }
}

impl save_state::StateDecode for ResolvedDosDestination {
    fn decode_state(
        decoder: &mut save_state::StateDecoder<'_>,
    ) -> Result<Self, save_state::StateDecodeError> {
        match <u8 as save_state::StateDecode>::decode_state(decoder)? {
            0 => Ok(Self::Dir {
                drive: save_state::StateDecode::decode_state(decoder)?,
                dir_cluster: save_state::StateDecode::decode_state(decoder)?,
            }),
            1 => Ok(Self::File {
                drive: save_state::StateDecode::decode_state(decoder)?,
                dir_cluster: save_state::StateDecode::decode_state(decoder)?,
                fcb_name: save_state::StateDecode::decode_state(decoder)?,
            }),
            _ => Err(save_state::StateDecodeError::InvalidTag),
        }
    }
}

struct HostReadFile {
    path: PathBuf,
    position: u64,
    identity: [u8; 32],
    file: Option<fs::File>,
}

impl HostReadFile {
    fn open(path: PathBuf) -> std::io::Result<Self> {
        let mut file = fs::File::open(&path)?;
        let identity = hash_file(&mut file)?;
        file.seek(SeekFrom::Start(0))?;
        Ok(Self {
            path,
            position: 0,
            identity,
            file: Some(file),
        })
    }

    fn prepare_restore(&mut self) -> Result<(), save_state::StateValidationError> {
        let mut file = fs::File::open(&self.path).map_err(|_| {
            save_state::StateValidationError::new("HLE DOS host source is unavailable")
        })?;
        if hash_file(&mut file).map_err(|_| {
            save_state::StateValidationError::new("HLE DOS host source cannot be read")
        })? != self.identity
        {
            return Err(save_state::StateValidationError::new(
                "HLE DOS host source identity differs",
            ));
        }
        file.seek(SeekFrom::Start(self.position)).map_err(|_| {
            save_state::StateValidationError::new("HLE DOS host source position is invalid")
        })?;
        self.file = Some(file);
        Ok(())
    }

    fn file(&self) -> &fs::File {
        self.file.as_ref().expect("prepared HLE DOS host source")
    }
}

impl Clone for HostReadFile {
    fn clone(&self) -> Self {
        Self {
            path: self.path.clone(),
            position: self.position,
            identity: self.identity,
            file: None,
        }
    }
}

impl Read for HostReadFile {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        let read = self
            .file
            .as_mut()
            .expect("prepared HLE DOS host source")
            .read(buffer)?;
        self.position += read as u64;
        Ok(read)
    }
}

impl save_state::StateEncode for HostReadFile {
    fn encode_state(&self, output: &mut Vec<u8>) {
        save_state::StateEncode::encode_state(&self.path, output);
        save_state::StateEncode::encode_state(&self.position, output);
        save_state::StateEncode::encode_state(&self.identity, output);
    }
}

impl save_state::StateDecode for HostReadFile {
    fn decode_state(
        decoder: &mut save_state::StateDecoder<'_>,
    ) -> Result<Self, save_state::StateDecodeError> {
        Ok(Self {
            path: save_state::StateDecode::decode_state(decoder)?,
            position: save_state::StateDecode::decode_state(decoder)?,
            identity: save_state::StateDecode::decode_state(decoder)?,
            file: None,
        })
    }
}

fn hash_file(file: &mut fs::File) -> std::io::Result<[u8; 32]> {
    let original_position = file.stream_position()?;
    file.seek(SeekFrom::Start(0))?;
    let mut hasher = blake3::Hasher::new();
    let mut buffer = [0u8; 8192];
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    file.seek(SeekFrom::Start(original_position))?;
    let mut identity = [0u8; 32];
    hasher.finalize(&mut identity);
    Ok(identity)
}

#[derive(Clone)]
/// Authoritative progress of the current COPY file transfer.
struct ActiveTransfer {
    display_name: Vec<u8>,
    src: TransferSrc,
    dst: TransferDst,
}

/// Destination of the current file transfer.
#[derive(Clone, Copy)]
enum TransferDst {
    /// A new file on a FAT volume.
    File(PendingFatFile),
    /// The console device.
    Console,
    /// A character device that discards the data.
    Discard,
}

impl TransferDst {
    /// Returns the destination for `file`. The name of a character device
    /// selects the device.
    fn new(state: &DosState, memory: &dyn MemoryAccess, file: PendingFatFile) -> Self {
        match state.device_of_name(memory, &file.name) {
            Some(device) if device.is_console() => Self::Console,
            Some(_) => Self::Discard,
            None => Self::File(file),
        }
    }

    /// Returns the file of the destination.
    fn file(&self) -> Option<PendingFatFile> {
        match self {
            Self::File(file) => Some(*file),
            Self::Console | Self::Discard => None,
        }
    }
}

impl save_state::StateEncode for TransferDst {
    fn encode_state(&self, output: &mut Vec<u8>) {
        match self {
            Self::File(file) => encode_tagged(0, file, output),
            Self::Console => save_state::StateEncode::encode_state(&1u8, output),
            Self::Discard => save_state::StateEncode::encode_state(&2u8, output),
        }
    }
}

impl save_state::StateDecode for TransferDst {
    fn decode_state(
        decoder: &mut save_state::StateDecoder<'_>,
    ) -> Result<Self, save_state::StateDecodeError> {
        match <u8 as save_state::StateDecode>::decode_state(decoder)? {
            0 => Ok(Self::File(save_state::StateDecode::decode_state(decoder)?)),
            1 => Ok(Self::Console),
            2 => Ok(Self::Discard),
            _ => Err(save_state::StateDecodeError::InvalidTag),
        }
    }
}

#[derive(Clone)]
enum TransferSrc {
    Dos { drive: u8, cursor: SourceFileCursor },
    Host { file: HostReadFile },
}

#[derive(Clone)]
enum SourceFileCursor {
    Fat(FatFileCursor),
    Iso {
        entry: iso9660::IsoDirEntry,
        position: u32,
    },
}

impl save_state::StateEncode for SourceFileCursor {
    fn encode_state(&self, output: &mut Vec<u8>) {
        match self {
            Self::Fat(cursor) => encode_tagged(0, cursor, output),
            Self::Iso { entry, position } => {
                encode_tagged(1, entry, output);
                save_state::StateEncode::encode_state(position, output);
            }
        }
    }
}

impl save_state::StateDecode for SourceFileCursor {
    fn decode_state(
        decoder: &mut save_state::StateDecoder<'_>,
    ) -> Result<Self, save_state::StateDecodeError> {
        match <u8 as save_state::StateDecode>::decode_state(decoder)? {
            0 => Ok(Self::Fat(save_state::StateDecode::decode_state(decoder)?)),
            1 => Ok(Self::Iso {
                entry: save_state::StateDecode::decode_state(decoder)?,
                position: save_state::StateDecode::decode_state(decoder)?,
            }),
            _ => Err(save_state::StateDecodeError::InvalidTag),
        }
    }
}

impl save_state::StateEncode for TransferSrc {
    fn encode_state(&self, output: &mut Vec<u8>) {
        match self {
            Self::Dos { drive, cursor } => {
                save_state::StateEncode::encode_state(&0u8, output);
                save_state::StateEncode::encode_state(drive, output);
                save_state::StateEncode::encode_state(cursor, output);
            }
            Self::Host { file } => encode_tagged(1, file, output),
        }
    }
}

impl save_state::StateDecode for TransferSrc {
    fn decode_state(
        decoder: &mut save_state::StateDecoder<'_>,
    ) -> Result<Self, save_state::StateDecodeError> {
        match <u8 as save_state::StateDecode>::decode_state(decoder)? {
            0 => Ok(Self::Dos {
                drive: save_state::StateDecode::decode_state(decoder)?,
                cursor: save_state::StateDecode::decode_state(decoder)?,
            }),
            1 => Ok(Self::Host {
                file: save_state::StateDecode::decode_state(decoder)?,
            }),
            _ => Err(save_state::StateDecodeError::InvalidTag),
        }
    }
}

state_struct_codec!(ActiveTransfer {
    display_name,
    src,
    dst,
});

#[derive(Clone)]
enum CopyPhase {
    Init,
    NextItem(CopyState),
    EnumerateDosStep(CopyState, EnumerateDos),
    ConfirmOverwrite(CopyState, FileJob),
    ReadChunk(CopyState, ActiveTransfer),
    WriteChunk(CopyState, ActiveTransfer, Vec<u8>),
    VerifyChunk(CopyState, ActiveTransfer, u16, Vec<u8>),
    FinishFile(CopyState, ActiveTransfer),
    ConcatNextSource(CopyState, ActiveTransfer),
    ConcatRead(CopyState, ActiveTransfer),
    ConcatWrite(CopyState, ActiveTransfer, Vec<u8>),
    Summary(u32),
}

impl save_state::StateEncode for CopyPhase {
    fn encode_state(&self, output: &mut Vec<u8>) {
        match self {
            Self::Init => save_state::StateEncode::encode_state(&0u8, output),
            Self::NextItem(state) => encode_tagged(1, state, output),
            Self::EnumerateDosStep(state, enumeration) => {
                encode_tagged(2, state, output);
                save_state::StateEncode::encode_state(enumeration, output);
            }
            Self::ConfirmOverwrite(state, file) => {
                encode_tagged(3, state, output);
                save_state::StateEncode::encode_state(file, output);
            }
            Self::ReadChunk(state, transfer) => encode_copy_transfer(4, state, transfer, output),
            Self::WriteChunk(state, transfer, data) => {
                encode_copy_transfer(5, state, transfer, output);
                save_state::StateEncode::encode_state(data, output);
            }
            Self::VerifyChunk(state, transfer, cluster, data) => {
                encode_copy_transfer(6, state, transfer, output);
                save_state::StateEncode::encode_state(cluster, output);
                save_state::StateEncode::encode_state(data, output);
            }
            Self::FinishFile(state, transfer) => encode_copy_transfer(7, state, transfer, output),
            Self::ConcatNextSource(state, transfer) => {
                encode_copy_transfer(8, state, transfer, output);
            }
            Self::ConcatRead(state, transfer) => encode_copy_transfer(9, state, transfer, output),
            Self::ConcatWrite(state, transfer, data) => {
                encode_copy_transfer(10, state, transfer, output);
                save_state::StateEncode::encode_state(data, output);
            }
            Self::Summary(count) => encode_tagged(11, count, output),
        }
    }
}

impl save_state::StateDecode for CopyPhase {
    fn decode_state(
        decoder: &mut save_state::StateDecoder<'_>,
    ) -> Result<Self, save_state::StateDecodeError> {
        match <u8 as save_state::StateDecode>::decode_state(decoder)? {
            0 => Ok(Self::Init),
            1 => Ok(Self::NextItem(save_state::StateDecode::decode_state(
                decoder,
            )?)),
            2 => Ok(Self::EnumerateDosStep(
                save_state::StateDecode::decode_state(decoder)?,
                save_state::StateDecode::decode_state(decoder)?,
            )),
            3 => Ok(Self::ConfirmOverwrite(
                save_state::StateDecode::decode_state(decoder)?,
                save_state::StateDecode::decode_state(decoder)?,
            )),
            4 => Ok(Self::ReadChunk(
                save_state::StateDecode::decode_state(decoder)?,
                save_state::StateDecode::decode_state(decoder)?,
            )),
            5 => Ok(Self::WriteChunk(
                save_state::StateDecode::decode_state(decoder)?,
                save_state::StateDecode::decode_state(decoder)?,
                save_state::StateDecode::decode_state(decoder)?,
            )),
            6 => Ok(Self::VerifyChunk(
                save_state::StateDecode::decode_state(decoder)?,
                save_state::StateDecode::decode_state(decoder)?,
                save_state::StateDecode::decode_state(decoder)?,
                save_state::StateDecode::decode_state(decoder)?,
            )),
            7 => Ok(Self::FinishFile(
                save_state::StateDecode::decode_state(decoder)?,
                save_state::StateDecode::decode_state(decoder)?,
            )),
            8 => Ok(Self::ConcatNextSource(
                save_state::StateDecode::decode_state(decoder)?,
                save_state::StateDecode::decode_state(decoder)?,
            )),
            9 => Ok(Self::ConcatRead(
                save_state::StateDecode::decode_state(decoder)?,
                save_state::StateDecode::decode_state(decoder)?,
            )),
            10 => Ok(Self::ConcatWrite(
                save_state::StateDecode::decode_state(decoder)?,
                save_state::StateDecode::decode_state(decoder)?,
                save_state::StateDecode::decode_state(decoder)?,
            )),
            11 => Ok(Self::Summary(save_state::StateDecode::decode_state(
                decoder,
            )?)),
            _ => Err(save_state::StateDecodeError::InvalidTag),
        }
    }
}

fn encode_tagged<State: save_state::StateEncode>(tag: u8, state: &State, output: &mut Vec<u8>) {
    save_state::StateEncode::encode_state(&tag, output);
    save_state::StateEncode::encode_state(state, output);
}

fn encode_drive_directory(tag: u8, drive: u8, directory: u16, output: &mut Vec<u8>) {
    save_state::StateEncode::encode_state(&tag, output);
    save_state::StateEncode::encode_state(&drive, output);
    save_state::StateEncode::encode_state(&directory, output);
}

fn encode_copy_transfer(
    tag: u8,
    state: &CopyState,
    transfer: &ActiveTransfer,
    output: &mut Vec<u8>,
) {
    encode_tagged(tag, state, output);
    save_state::StateEncode::encode_state(transfer, output);
}

#[derive(Clone)]
/// Serializable state of an executing COPY command.
pub(crate) struct RunningCopy {
    args: Vec<u8>,
    /// COPY asks before it replaces a file unless `/Y` is given. A COPY of a
    /// batch file replaces files without asking unless `/-Y` is given.
    confirm_overwrite: bool,
    phase: CopyPhase,
}

state_struct_codec!(RunningCopy {
    args,
    confirm_overwrite,
    phase
});

impl RunningCommand for RunningCopy {
    fn step(
        &mut self,
        state: &mut DosState,
        io: &mut IoAccess,
        drive: &mut dyn DriveIo,
    ) -> StepResult {
        let phase = std::mem::replace(&mut self.phase, CopyPhase::Init);
        if phase
            .disks()
            .is_none_or(|disks| holds_retained_disks(state, io, drive, disks))
        {
            return self.step_phase(phase, state, io, drive);
        }
        if let Some((disks, file)) = phase.pending_file() {
            filesystem::abort_pending_file(state, drive, disks, &file);
        }
        StepResult::Done(1)
    }
}

impl CopyPhase {
    /// Returns the disks that the next step uses.
    fn disks(&self) -> Option<&[DiskReference]> {
        match self {
            Self::NextItem(cs)
            | Self::EnumerateDosStep(cs, _)
            | Self::ReadChunk(cs, _)
            | Self::WriteChunk(cs, _, _)
            | Self::VerifyChunk(cs, _, _, _)
            | Self::FinishFile(cs, _)
            | Self::ConcatNextSource(cs, _)
            | Self::ConcatRead(cs, _)
            | Self::ConcatWrite(cs, _, _) => Some(&cs.disks),
            Self::Init | Self::ConfirmOverwrite(_, _) | Self::Summary(_) => None,
        }
    }

    /// Returns the destination file without a directory entry and the disks of
    /// the command.
    fn pending_file(&self) -> Option<(&[DiskReference], PendingFatFile)> {
        match self {
            Self::ReadChunk(cs, transfer)
            | Self::WriteChunk(cs, transfer, _)
            | Self::VerifyChunk(cs, transfer, _, _)
            | Self::FinishFile(cs, transfer)
            | Self::ConcatNextSource(cs, transfer)
            | Self::ConcatRead(cs, transfer)
            | Self::ConcatWrite(cs, transfer, _) => Some((&cs.disks, transfer.dst.file()?)),
            Self::Init
            | Self::NextItem(_)
            | Self::EnumerateDosStep(_, _)
            | Self::ConfirmOverwrite(_, _)
            | Self::Summary(_) => None,
        }
    }
}

impl RunningCopy {
    /// Runs one step of a phase.
    fn step_phase(
        &mut self,
        phase: CopyPhase,
        state: &mut DosState,
        io: &mut IoAccess,
        drive: &mut dyn DriveIo,
    ) -> StepResult {
        match phase {
            CopyPhase::Init => self.step_init(state, io, drive),
            CopyPhase::NextItem(cs) => self.step_next_item(cs, state, io, drive),
            CopyPhase::EnumerateDosStep(cs, es) => {
                self.step_enumerate_dos(cs, es, state, io, drive)
            }
            CopyPhase::ConfirmOverwrite(cs, fj) => self.step_confirm_overwrite(cs, fj, state, io),
            CopyPhase::ReadChunk(cs, at) => self.step_read_chunk(cs, at, state, io, drive),
            CopyPhase::WriteChunk(cs, at, data) => {
                self.step_write_chunk(cs, at, data, state, io, drive)
            }
            CopyPhase::VerifyChunk(cs, at, cluster, data) => {
                self.step_verify_chunk(cs, at, cluster, data, state, io, drive)
            }
            CopyPhase::FinishFile(cs, at) => self.step_finish_file(cs, at, state, io, drive),
            CopyPhase::ConcatNextSource(cs, at) => {
                self.step_concat_next_source(cs, at, state, io, drive)
            }
            CopyPhase::ConcatRead(cs, at) => self.step_concat_read(cs, at, state, io, drive),
            CopyPhase::ConcatWrite(cs, at, data) => {
                self.step_concat_write(cs, at, data, state, io, drive)
            }
            CopyPhase::Summary(count) => {
                let msg = format!("     {count:>4} file(s) copied\r\n");
                io.print(msg.as_bytes());
                StepResult::Done(0)
            }
        }
    }
}

impl RunningCopy {
    pub(crate) fn prepare_restore(&mut self) -> Result<(), save_state::StateValidationError> {
        let transfer = match &mut self.phase {
            CopyPhase::ReadChunk(_, transfer)
            | CopyPhase::WriteChunk(_, transfer, _)
            | CopyPhase::VerifyChunk(_, transfer, _, _)
            | CopyPhase::FinishFile(_, transfer)
            | CopyPhase::ConcatNextSource(_, transfer)
            | CopyPhase::ConcatRead(_, transfer)
            | CopyPhase::ConcatWrite(_, transfer, _) => Some(transfer),
            CopyPhase::Init
            | CopyPhase::NextItem(_)
            | CopyPhase::EnumerateDosStep(_, _)
            | CopyPhase::ConfirmOverwrite(_, _)
            | CopyPhase::Summary(_) => None,
        };
        if let Some(transfer) = transfer
            && let TransferSrc::Host { file } = &mut transfer.src
        {
            file.prepare_restore()?;
        }
        Ok(())
    }

    fn step_init(
        &mut self,
        state: &mut DosState,
        io: &mut IoAccess,
        drive: &mut dyn DriveIo,
    ) -> StepResult {
        if is_help_request(&self.args) || self.args.trim_ascii().is_empty() {
            print_help(io);
            return StepResult::Done(0);
        }
        match init_copy(state, io, drive, &self.args, self.confirm_overwrite) {
            Ok(InitOutcome::Plan(mut cs)) => {
                cs.disks = retained_disks(state, &cs, None);
                self.phase = CopyPhase::NextItem(cs);
                StepResult::Continue
            }
            Ok(InitOutcome::Concat { mut cs, transfer }) => {
                cs.disks = retained_disks(state, &cs, Some(&transfer));
                self.phase = CopyPhase::ConcatRead(cs, transfer);
                StepResult::Continue
            }
            Err(msg) => {
                io.print(msg);
                StepResult::Done(1)
            }
        }
    }

    fn step_next_item(
        &mut self,
        mut cs: CopyState,
        state: &mut DosState,
        io: &mut IoAccess,
        drive: &mut dyn DriveIo,
    ) -> StepResult {
        if let Some(wildcard) = cs.wildcard.as_mut() {
            let spec = &wildcard.spec;
            let result = filesystem::find_matching_read_entry(
                state,
                spec.drive,
                &spec.directory,
                &spec.pattern,
                0,
                wildcard.search_index,
                drive,
            );
            match result {
                Ok(Some((entry, next_index))) => {
                    if entry.attribute & fat_dir::ATTR_DIRECTORY != 0 {
                        wildcard.search_index = next_index;
                        self.phase = CopyPhase::NextItem(cs);
                        return StepResult::Continue;
                    }
                    wildcard.search_index = next_index;
                    let job = build_wildcard_file_job(&entry, spec.drive, &wildcard.dst);
                    return self.begin_file_job(cs, job, state, io, drive);
                }
                Ok(None) => {
                    cs.wildcard = None;
                }
                Err(_) => {
                    io.println(b"File not found");
                    return StepResult::Done(1);
                }
            }
        }

        let Some(item) = cs.work_stack.pop() else {
            if cs.files_copied == 0 {
                io.println(b"File not found");
                return StepResult::Done(1);
            }
            self.phase = CopyPhase::Summary(cs.files_copied);
            return StepResult::Continue;
        };

        match item {
            WorkItem::File(job) => self.begin_file_job(cs, job, state, io, drive),
            WorkItem::EnumerateDos(es) => {
                self.phase = CopyPhase::EnumerateDosStep(cs, es);
                StepResult::Continue
            }
            WorkItem::EnumerateHost(eh) => self.enumerate_host(cs, eh, state, io, drive),
        }
    }

    fn step_enumerate_dos(
        &mut self,
        mut cs: CopyState,
        mut es: EnumerateDos,
        state: &mut DosState,
        io: &mut IoAccess,
        drive: &mut dyn DriveIo,
    ) -> StepResult {
        let all_pattern = [b'?'; 11];
        let attr_mask = fat_dir::ATTR_HIDDEN | fat_dir::ATTR_SYSTEM | fat_dir::ATTR_DIRECTORY;
        match filesystem::find_matching_read_entry(
            state,
            es.src_drive,
            &es.src_directory,
            &all_pattern,
            attr_mask,
            es.search_index,
            drive,
        ) {
            Ok(Some((entry, next_index))) => {
                es.search_index = next_index;
                if is_dot_directory(&entry) {
                    self.phase = CopyPhase::EnumerateDosStep(cs, es);
                    return StepResult::Continue;
                }
                if entry.attribute & fat_dir::ATTR_DIRECTORY != 0 {
                    let subdir_dir = match source_directory_from_entry(&entry) {
                        Some(d) => d,
                        None => {
                            self.phase = CopyPhase::EnumerateDosStep(cs, es);
                            return StepResult::Continue;
                        }
                    };
                    let child_dst =
                        match make_dest_subdir(state, io.memory, drive, &es.dst, &entry.name) {
                            Ok(handle) => handle,
                            Err(msg) => {
                                io.print(msg);
                                return StepResult::Done(1);
                            }
                        };
                    cs.work_stack.push(WorkItem::EnumerateDos(EnumerateDos {
                        src_drive: es.src_drive,
                        src_directory: subdir_dir,
                        dst: child_dst,
                        search_index: 0,
                    }));
                    self.phase = CopyPhase::EnumerateDosStep(cs, es);
                    return StepResult::Continue;
                }

                let job = build_file_job_dos_to_dest(&entry, es.src_drive, &es.dst);
                cs.work_stack.push(WorkItem::EnumerateDos(es));
                self.begin_file_job(cs, job, state, io, drive)
            }
            Ok(None) => {
                self.phase = CopyPhase::NextItem(cs);
                StepResult::Continue
            }
            Err(_) => {
                io.println(b"Read error");
                StepResult::Done(1)
            }
        }
    }

    fn enumerate_host(
        &mut self,
        mut cs: CopyState,
        eh: EnumerateHost,
        state: &mut DosState,
        io: &mut IoAccess,
        drive: &mut dyn DriveIo,
    ) -> StepResult {
        let entries = match fs::read_dir(&eh.src_path) {
            Ok(entries) => entries,
            Err(_) => {
                io.println(b"Read error");
                return StepResult::Done(1);
            }
        };

        for entry in entries.flatten() {
            let path = entry.path();
            let basename = match path.file_name().and_then(|n| n.to_str()) {
                Some(name) => name.to_owned(),
                None => continue,
            };
            let metadata = match entry.metadata() {
                Ok(m) => m,
                Err(_) => continue,
            };
            let dos_name = match validate_dos_basename(basename.as_bytes()) {
                Ok(name) => name,
                Err(_) => {
                    io.print(b"Long host filename cannot be represented as 8.3\r\n");
                    return StepResult::Done(1);
                }
            };
            let fcb = fat_dir::name_to_fcb(&dos_name);
            if metadata.is_dir() {
                let child_dst = match make_dest_subdir(state, io.memory, drive, &eh.dst, &fcb) {
                    Ok(handle) => handle,
                    Err(msg) => {
                        io.print(msg);
                        return StepResult::Done(1);
                    }
                };
                cs.work_stack.push(WorkItem::EnumerateHost(EnumerateHost {
                    src_path: path,
                    dst: child_dst,
                }));
            } else if metadata.is_file() {
                let (time, date) = state.dos_timestamp_now();
                let dst = FileDest {
                    drive: eh.dst.drive,
                    dir_cluster: eh.dst.dir_cluster,
                    fcb_name: fcb,
                    attribute: fat_dir::ATTR_ARCHIVE,
                    time,
                    date,
                };
                let display =
                    fat_dir::fcb_to_display_name(&fat_dir::name_to_fcb(basename.as_bytes()));
                cs.work_stack.push(WorkItem::File(FileJob {
                    display_name: display,
                    src: FileSource::Host { path },
                    dst,
                }));
            }
        }

        self.phase = CopyPhase::NextItem(cs);
        StepResult::Continue
    }

    fn begin_file_job(
        &mut self,
        cs: CopyState,
        job: FileJob,
        state: &mut DosState,
        io: &mut IoAccess,
        drive: &mut dyn DriveIo,
    ) -> StepResult {
        if state.device_of_name(io.memory, &job.dst.fcb_name).is_some() {
            return self.start_transfer(cs, job, state, io);
        }
        let exists = match destination_exists(state, drive, &job.dst) {
            Ok(exists) => exists,
            Err(msg) => {
                io.print(msg);
                return StepResult::Done(1);
            }
        };
        if exists && !cs.overwrite_all {
            io.print(b"Overwrite (Yes/No/All)?");
            self.phase = CopyPhase::ConfirmOverwrite(cs, job);
            return StepResult::Continue;
        }
        self.start_transfer(cs, job, state, io)
    }

    fn start_transfer(
        &mut self,
        cs: CopyState,
        job: FileJob,
        state: &DosState,
        io: &mut IoAccess,
    ) -> StepResult {
        for &byte in &job.display_name {
            io.output_byte(byte);
        }
        io.println(b"");

        let transfer = match build_transfer(state, io.memory, job) {
            Ok(t) => t,
            Err(msg) => {
                io.print(msg);
                return StepResult::Done(1);
            }
        };

        if transfer_is_empty(&transfer) {
            self.phase = CopyPhase::FinishFile(cs, transfer);
        } else {
            self.phase = CopyPhase::ReadChunk(cs, transfer);
        }
        StepResult::Continue
    }

    fn step_confirm_overwrite(
        &mut self,
        mut cs: CopyState,
        job: FileJob,
        state: &DosState,
        io: &mut IoAccess,
    ) -> StepResult {
        if !io.key_available() {
            self.phase = CopyPhase::ConfirmOverwrite(cs, job);
            return StepResult::Continue;
        }
        let key = io.take_key_character();
        io.output_byte(b'\r');
        io.output_byte(b'\n');

        match key.to_ascii_uppercase() {
            b'Y' => self.start_transfer(cs, job, state, io),
            b'A' => {
                cs.overwrite_all = true;
                self.start_transfer(cs, job, state, io)
            }
            _ => {
                self.phase = CopyPhase::NextItem(cs);
                StepResult::Continue
            }
        }
    }

    fn step_read_chunk(
        &mut self,
        cs: CopyState,
        mut transfer: ActiveTransfer,
        state: &mut DosState,
        io: &mut IoAccess,
        drive: &mut dyn DriveIo,
    ) -> StepResult {
        let chunk_size = dst_chunk_size(state, &transfer.dst);

        match read_source(state, drive, &mut transfer.src, chunk_size) {
            Ok(Some(data)) => {
                if data.is_empty() {
                    self.phase = CopyPhase::FinishFile(cs, transfer);
                } else {
                    self.phase = CopyPhase::WriteChunk(cs, transfer, data);
                }
                StepResult::Continue
            }
            Ok(None) => {
                self.phase = CopyPhase::FinishFile(cs, transfer);
                StepResult::Continue
            }
            Err(()) => {
                io.println(b"Read error");
                abort_transfer(&cs, &transfer, state, drive)
            }
        }
    }

    fn step_write_chunk(
        &mut self,
        cs: CopyState,
        mut transfer: ActiveTransfer,
        data: Vec<u8>,
        state: &mut DosState,
        io: &mut IoAccess,
        disk: &mut dyn DiskIo,
    ) -> StepResult {
        match write_destination(&mut transfer.dst, &data, state, io, disk) {
            Ok(Some(new_cluster)) if cs.verify => {
                self.phase = CopyPhase::VerifyChunk(cs, transfer, new_cluster, data);
                StepResult::Continue
            }
            Ok(_) => {
                self.phase = CopyPhase::ReadChunk(cs, transfer);
                StepResult::Continue
            }
            Err(result) => result,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn step_verify_chunk(
        &mut self,
        cs: CopyState,
        transfer: ActiveTransfer,
        written_cluster: u16,
        original_data: Vec<u8>,
        state: &mut DosState,
        io: &mut IoAccess,
        disk: &mut dyn DiskIo,
    ) -> StepResult {
        let readback = transfer
            .dst
            .file()
            .and_then(|file| state.fat_volumes[usize::from(file.drive_index)].as_ref())
            .and_then(|volume| volume.read_cluster(written_cluster, disk).ok());
        if readback.is_none_or(|readback| !readback.starts_with(&original_data)) {
            io.println(b"Verify error");
            return abort_transfer(&cs, &transfer, state, disk);
        }
        self.phase = CopyPhase::ReadChunk(cs, transfer);
        StepResult::Continue
    }

    fn step_finish_file(
        &mut self,
        mut cs: CopyState,
        transfer: ActiveTransfer,
        state: &mut DosState,
        io: &mut IoAccess,
        disk: &mut dyn DiskIo,
    ) -> StepResult {
        if let Some(file) = transfer.dst.file()
            && filesystem::finish_pending_file(state, disk, file).is_err()
        {
            io.println(b"Unable to create destination");
            return StepResult::Done(1);
        }
        cs.files_copied += 1;
        self.phase = CopyPhase::NextItem(cs);
        StepResult::Continue
    }

    fn step_concat_next_source(
        &mut self,
        mut cs: CopyState,
        transfer: ActiveTransfer,
        state: &mut DosState,
        io: &mut IoAccess,
        drive: &mut dyn DriveIo,
    ) -> StepResult {
        let remaining = match cs.concat_remaining.as_mut() {
            Some(v) => v,
            None => {
                self.phase = CopyPhase::FinishFile(cs, transfer);
                return StepResult::Continue;
            }
        };
        if remaining.is_empty() {
            self.phase = CopyPhase::FinishFile(cs, transfer);
            return StepResult::Continue;
        }
        let spec = remaining.remove(0);
        let entry = match filesystem::find_matching_read_entry(
            state,
            spec.drive,
            &spec.directory,
            &spec.pattern,
            0,
            0,
            drive,
        ) {
            Ok(Some((e, _))) => e,
            _ => {
                self.phase = CopyPhase::ConcatNextSource(cs, transfer);
                return StepResult::Continue;
            }
        };

        let display_name = fat_dir::fcb_to_display_name(&entry.name);
        for &byte in &display_name {
            io.output_byte(byte);
        }
        io.println(b"");

        let new_cursor = match &entry.source {
            ReadDirEntrySource::Fat(fat_entry) => {
                SourceFileCursor::Fat(FatFileCursor::new(fat_entry))
            }
            ReadDirEntrySource::Iso(iso_entry) => SourceFileCursor::Iso {
                entry: iso_entry.clone(),
                position: 0,
            },
        };
        let new_src = TransferSrc::Dos {
            drive: spec.drive,
            cursor: new_cursor,
        };
        let new_transfer = ActiveTransfer {
            display_name: transfer.display_name,
            src: new_src,
            dst: transfer.dst,
        };
        let file_size = entry.file_size;
        if file_size == 0 {
            self.phase = CopyPhase::ConcatNextSource(cs, new_transfer);
        } else {
            self.phase = CopyPhase::ConcatRead(cs, new_transfer);
        }
        StepResult::Continue
    }

    fn step_concat_read(
        &mut self,
        cs: CopyState,
        mut transfer: ActiveTransfer,
        state: &mut DosState,
        io: &mut IoAccess,
        drive: &mut dyn DriveIo,
    ) -> StepResult {
        let cluster_size = dst_chunk_size(state, &transfer.dst);
        match read_source(state, drive, &mut transfer.src, cluster_size) {
            Ok(Some(data)) => {
                if data.is_empty() {
                    self.phase = CopyPhase::ConcatNextSource(cs, transfer);
                } else {
                    self.phase = CopyPhase::ConcatWrite(cs, transfer, data);
                }
                StepResult::Continue
            }
            Ok(None) => {
                self.phase = CopyPhase::ConcatNextSource(cs, transfer);
                StepResult::Continue
            }
            Err(()) => {
                io.println(b"Read error");
                abort_transfer(&cs, &transfer, state, drive)
            }
        }
    }

    fn step_concat_write(
        &mut self,
        cs: CopyState,
        mut transfer: ActiveTransfer,
        data: Vec<u8>,
        state: &mut DosState,
        io: &mut IoAccess,
        disk: &mut dyn DiskIo,
    ) -> StepResult {
        match write_destination(&mut transfer.dst, &data, state, io, disk) {
            Ok(_) => {
                self.phase = CopyPhase::ConcatRead(cs, transfer);
                StepResult::Continue
            }
            Err(result) => result,
        }
    }
}

/// Writes data to the destination of a transfer. Returns the last cluster of a
/// file. An error prints its message, frees the clusters of the file and
/// returns the result of the command.
fn write_destination(
    dst: &mut TransferDst,
    data: &[u8],
    state: &mut DosState,
    io: &mut IoAccess,
    disk: &mut dyn DiskIo,
) -> Result<Option<u16>, StepResult> {
    let file = match dst {
        TransferDst::File(file) => file,
        TransferDst::Console => {
            for &byte in data {
                io.write_console(byte);
            }
            return Ok(None);
        }
        TransferDst::Discard => return Ok(None),
    };
    match filesystem::write_pending_file_chunk(state, disk, *file, data) {
        Ok((updated, cluster)) => {
            *file = updated;
            Ok(Some(cluster))
        }
        Err(ERROR_DISK_FULL) => {
            io.println(b"Insufficient disk space");
            Err(StepResult::Done(1))
        }
        Err(_) => {
            io.println(b"Write error");
            Err(StepResult::Done(1))
        }
    }
}

/// Ends the command inside a transfer and frees the clusters of its file.
fn abort_transfer(
    cs: &CopyState,
    transfer: &ActiveTransfer,
    state: &mut DosState,
    disk: &mut dyn DiskIo,
) -> StepResult {
    if let Some(file) = transfer.dst.file() {
        filesystem::abort_pending_file(state, disk, &cs.disks, &file);
    }
    StepResult::Done(1)
}

/// Returns the disks that a planned COPY reads and writes.
fn retained_disks(
    state: &DosState,
    cs: &CopyState,
    transfer: Option<&ActiveTransfer>,
) -> Vec<DiskReference> {
    let mut drives = Vec::new();
    if let Some(wildcard) = &cs.wildcard {
        drives.push(wildcard.spec.drive);
        match wildcard.dst {
            ResolvedDosDestination::Dir { drive, .. }
            | ResolvedDosDestination::File { drive, .. } => drives.push(drive),
        }
    }
    for spec in cs.concat_remaining.iter().flatten() {
        drives.push(spec.drive);
    }
    for item in &cs.work_stack {
        match item {
            WorkItem::EnumerateDos(tree) => drives.extend([tree.src_drive, tree.dst.drive]),
            WorkItem::EnumerateHost(tree) => drives.push(tree.dst.drive),
            WorkItem::File(job) => {
                match &job.src {
                    FileSource::Dos { drive, .. } => drives.push(*drive),
                    FileSource::Host { .. } => {}
                }
                drives.push(job.dst.drive);
            }
        }
    }
    if let Some(transfer) = transfer {
        match &transfer.src {
            TransferSrc::Dos { drive, .. } => drives.push(*drive),
            TransferSrc::Host { .. } => {}
        }
        drives.extend(transfer.dst.file().map(|file| file.drive_index));
    }
    drives.sort_unstable();
    drives.dedup();
    drives
        .into_iter()
        .map(|drive_index| state.disks.reference(drive_index))
        .collect()
}

// Helpers

fn destination_file_attributes(entry: &ReadDirEntry) -> u8 {
    match &entry.source {
        ReadDirEntrySource::Fat(_) => entry.attribute & 0x27,
        ReadDirEntrySource::Iso(_) => fat_dir::ATTR_ARCHIVE,
    }
}

/// Returns the number of bytes that one step copies: a cluster of the
/// destination file.
fn dst_chunk_size(state: &DosState, dst: &TransferDst) -> usize {
    dst.file()
        .and_then(|file| state.fat_volumes[usize::from(file.drive_index)].as_ref())
        .map_or(HOST_CHUNK_BYTES, |volume| {
            volume.bpb.cluster_size() as usize
        })
}

fn read_source(
    state: &DosState,
    drive: &mut dyn DriveIo,
    src: &mut TransferSrc,
    chunk_hint: usize,
) -> Result<Option<Vec<u8>>, ()> {
    match src {
        TransferSrc::Dos {
            drive: src_drive,
            cursor,
        } => match cursor {
            SourceFileCursor::Fat(fat_cursor) => {
                if fat_cursor.remaining() == 0 {
                    return Ok(None);
                }
                let volume = state.fat_volumes[*src_drive as usize].as_ref().ok_or(())?;
                let data = fat_cursor
                    .read_chunk(volume, drive, chunk_hint)
                    .map_err(|_| ())?;
                Ok(Some(data))
            }
            SourceFileCursor::Iso { entry, position } => {
                if *position >= entry.file_size {
                    return Ok(None);
                }
                let cdrom = state.drive_cdrom(*src_drive, drive);
                let chunk =
                    iso9660::read_file_chunk(entry, *position, chunk_hint.min(2048), &cdrom)
                        .map_err(|_| ())?;
                *position += chunk.len() as u32;
                Ok(Some(chunk))
            }
        },
        TransferSrc::Host { file } => {
            let mut buf = vec![0u8; chunk_hint.clamp(1024, HOST_CHUNK_BYTES)];
            let n = file.read(&mut buf).map_err(|_| ())?;
            if n == 0 {
                Ok(None)
            } else {
                buf.truncate(n);
                Ok(Some(buf))
            }
        }
    }
}

fn transfer_is_empty(transfer: &ActiveTransfer) -> bool {
    match &transfer.src {
        TransferSrc::Dos { cursor, .. } => match cursor {
            SourceFileCursor::Fat(c) => c.remaining() == 0,
            SourceFileCursor::Iso { entry, position } => *position >= entry.file_size,
        },
        TransferSrc::Host { file } => match file.file().metadata() {
            Ok(m) => m.len() == 0,
            Err(_) => false,
        },
    }
}

fn build_transfer(
    state: &DosState,
    memory: &dyn MemoryAccess,
    job: FileJob,
) -> Result<ActiveTransfer, &'static [u8]> {
    let src = match job.src {
        FileSource::Dos { drive, entry } => {
            let cursor = match &entry.source {
                ReadDirEntrySource::Fat(fat_entry) => {
                    SourceFileCursor::Fat(FatFileCursor::new(fat_entry))
                }
                ReadDirEntrySource::Iso(iso_entry) => SourceFileCursor::Iso {
                    entry: iso_entry.clone(),
                    position: 0,
                },
            };
            TransferSrc::Dos { drive, cursor }
        }
        FileSource::Host { path } => {
            let file = HostReadFile::open(path).map_err(|_| &b"Read error\r\n"[..])?;
            TransferSrc::Host { file }
        }
    };
    let dst = PendingFatFile {
        drive_index: job.dst.drive,
        dir_cluster: job.dst.dir_cluster,
        name: job.dst.fcb_name,
        attribute: job.dst.attribute,
        time: job.dst.time,
        date: job.dst.date,
        start_cluster: 0,
        file_size: 0,
        position: 0,
    };
    Ok(ActiveTransfer {
        display_name: job.display_name,
        src,
        dst: TransferDst::new(state, memory, dst),
    })
}

fn destination_exists(
    state: &DosState,
    drive: &mut dyn DriveIo,
    dst: &FileDest,
) -> Result<bool, &'static [u8]> {
    let vol = state.fat_volumes[dst.drive as usize]
        .as_ref()
        .ok_or(&b"Drive not ready\r\n"[..])?;
    Ok(
        fat_dir::find_entry(vol, dst.dir_cluster, &dst.fcb_name, drive)
            .ok()
            .flatten()
            .is_some(),
    )
}

fn file_dest_from_entry(
    drive: u8,
    dir_cluster: u16,
    fcb_name: [u8; 11],
    entry: &ReadDirEntry,
) -> FileDest {
    FileDest {
        drive,
        dir_cluster,
        fcb_name,
        attribute: destination_file_attributes(entry),
        time: entry.time,
        date: entry.date,
    }
}

fn reject_protected_drive(drive_index: u8) -> Result<(), &'static [u8]> {
    if drive_index == 25 {
        Err(b"Access denied\r\n")
    } else {
        Ok(())
    }
}

fn resolve_dos_destination(
    state: &mut DosState,
    io: &mut IoAccess,
    drive: &mut dyn DriveIo,
    dos_path: &[u8],
) -> Result<ResolvedDosDestination, &'static [u8]> {
    let device = state
        .device_of_path(io.memory, drive, dos_path)
        .map_err(|_| &b"Invalid destination\r\n"[..])?;
    if let Some(device) = device {
        return Ok(ResolvedDosDestination::File {
            drive: VIRTUAL_DRIVE_INDEX,
            dir_cluster: 0,
            fcb_name: device.sft_name,
        });
    }

    if let Ok((drive_index, dir_cluster)) =
        filesystem::resolve_dir_path(state, dos_path, io.memory, drive)
    {
        reject_protected_drive(drive_index)?;
        return Ok(ResolvedDosDestination::Dir {
            drive: drive_index,
            dir_cluster,
        });
    }

    let (drive_index, dir_cluster, fcb_name) =
        filesystem::resolve_file_path(state, dos_path, io.memory, drive)
            .map_err(|_| &b"Invalid destination\r\n"[..])?;
    reject_protected_drive(drive_index)?;
    Ok(ResolvedDosDestination::File {
        drive: drive_index,
        dir_cluster,
        fcb_name,
    })
}

fn ensure_dos_directory(
    state: &mut DosState,
    memory: &dyn MemoryAccess,
    disk: &mut dyn DiskIo,
    drive_index: u8,
    parent_cluster: u16,
    fcb_name: [u8; 11],
) -> Result<u16, &'static [u8]> {
    let timestamp = state.dos_timestamp_now();
    filesystem::ensure_directory(
        state,
        memory,
        disk,
        drive_index,
        parent_cluster,
        fcb_name,
        Some(timestamp),
    )
    .map_err(|_| &b"Unable to create directory\r\n"[..])
}

fn build_wildcard_file_job(
    entry: &ReadDirEntry,
    src_drive: u8,
    dst: &ResolvedDosDestination,
) -> FileJob {
    let dest = match dst {
        ResolvedDosDestination::Dir { drive, dir_cluster } => {
            file_dest_from_entry(*drive, *dir_cluster, entry.name, entry)
        }
        ResolvedDosDestination::File {
            drive,
            dir_cluster,
            fcb_name,
        } => file_dest_from_entry(*drive, *dir_cluster, *fcb_name, entry),
    };
    FileJob {
        display_name: fat_dir::fcb_to_display_name(&entry.name),
        src: FileSource::Dos {
            drive: src_drive,
            entry: entry.clone(),
        },
        dst: dest,
    }
}

fn build_file_job_dos_to_dest(entry: &ReadDirEntry, src_drive: u8, dst: &DirHandle) -> FileJob {
    FileJob {
        display_name: fat_dir::fcb_to_display_name(&entry.name),
        src: FileSource::Dos {
            drive: src_drive,
            entry: entry.clone(),
        },
        dst: file_dest_from_entry(dst.drive, dst.dir_cluster, entry.name, entry),
    }
}

fn make_dest_subdir(
    state: &mut DosState,
    memory: &dyn MemoryAccess,
    disk: &mut dyn DiskIo,
    parent: &DirHandle,
    name_fcb: &[u8; 11],
) -> Result<DirHandle, &'static [u8]> {
    let cluster = ensure_dos_directory(
        state,
        memory,
        disk,
        parent.drive,
        parent.dir_cluster,
        *name_fcb,
    )?;
    Ok(DirHandle {
        drive: parent.drive,
        dir_cluster: cluster,
    })
}

fn is_dot_directory(entry: &ReadDirEntry) -> bool {
    let display = fat_dir::fcb_to_display_name(&entry.name);
    display == b"." || display == b".."
}

fn source_directory_from_entry(entry: &ReadDirEntry) -> Option<ReadDirectory> {
    match &entry.source {
        ReadDirEntrySource::Fat(fat_entry) => {
            (fat_entry.start_cluster >= 2).then_some(ReadDirectory::Fat(fat_entry.start_cluster))
        }
        ReadDirEntrySource::Iso(iso_entry) => iso_entry.directory.clone().map(ReadDirectory::Iso),
    }
}

// Initialization

enum InitOutcome {
    Plan(CopyState),
    Concat {
        cs: CopyState,
        transfer: ActiveTransfer,
    },
}

fn init_copy(
    state: &mut DosState,
    io: &mut IoAccess,
    drive: &mut dyn DriveIo,
    args: &[u8],
    confirm_overwrite: bool,
) -> Result<InitOutcome, &'static [u8]> {
    let args = args.trim_ascii();
    if args.is_empty() {
        return Err(b"Required parameter missing\r\n");
    }

    let mut verify = false;
    let mut overwrite_all = !confirm_overwrite;
    let mut tokens: Vec<&[u8]> = Vec::new();

    for part in args.split(|&b| b == b' ' || b == b'\t') {
        if part.is_empty() {
            continue;
        }
        if part.eq_ignore_ascii_case(b"/-Y") {
            overwrite_all = false;
        } else if part.len() >= 2 && part[0] == b'/' {
            match part[1].to_ascii_uppercase() {
                b'V' => verify = true,
                b'Y' => overwrite_all = true,
                _ => {}
            }
        } else {
            tokens.push(part);
        }
    }

    if tokens.is_empty() {
        return Err(b"Required parameter missing\r\n");
    }

    if let Some((source_part, dest_token)) = concat_tokens(&tokens) {
        return init_concat(
            state,
            io,
            drive,
            &source_part,
            dest_token,
            verify,
            overwrite_all,
        );
    }

    if tokens.len() < 2 {
        return Err(b"Required parameter missing\r\n");
    }
    let source_arg = parse_arg(tokens[0]);
    let dest_bytes = tokens[1];
    if starts_with_host_prefix(dest_bytes) {
        return Err(b"Copying to the host is not supported\r\n");
    }

    let mut cs = CopyState {
        disks: Vec::new(),
        work_stack: Vec::new(),
        wildcard: None,
        concat_remaining: None,
        files_copied: 0,
        verify,
        overwrite_all,
    };

    match source_arg {
        ArgKind::Dos(src_bytes) => {
            init_dos_source(state, io, drive, &src_bytes, dest_bytes, &mut cs)?
        }
        ArgKind::Host(src_path) => {
            init_host_source(state, io, drive, src_path, dest_bytes, &mut cs)?
        }
    }

    Ok(InitOutcome::Plan(cs))
}

fn starts_with_host_prefix(token: &[u8]) -> bool {
    token.len() >= 5 && token[..5].eq_ignore_ascii_case(b"host:")
}

fn concat_tokens<'a>(tokens: &[&'a [u8]]) -> Option<(Vec<u8>, &'a [u8])> {
    if tokens.len() < 2 {
        return None;
    }

    let dest_token = *tokens.last()?;
    let source_tokens = &tokens[..tokens.len() - 1];
    if source_tokens
        .iter()
        .any(|token| starts_with_host_prefix(token))
    {
        return None;
    }

    let mut source_part = Vec::new();
    for token in source_tokens {
        source_part.extend_from_slice(token);
    }

    source_part
        .contains(&b'+')
        .then_some((source_part, dest_token))
}

fn init_dos_source(
    state: &mut DosState,
    io: &mut IoAccess,
    drive: &mut dyn DriveIo,
    src_bytes: &[u8],
    dest_bytes: &[u8],
    cs: &mut CopyState,
) -> Result<(), &'static [u8]> {
    let has_wildcard = src_bytes.contains(&b'*') || src_bytes.contains(&b'?');
    if has_wildcard {
        let read_path = filesystem::resolve_read_file_path(state, src_bytes, io.memory, drive)
            .map_err(|_| &b"File not found\r\n"[..])?;
        if read_path.drive_index == 25 {
            return Err(b"Access denied\r\n");
        }
        let spec = DosPatternSpec {
            drive: read_path.drive_index,
            directory: read_path.directory,
            pattern: read_path.name,
        };
        let dst = resolve_dos_destination(state, io, drive, dest_bytes)?;
        cs.wildcard = Some(WildcardSpec {
            spec,
            search_index: 0,
            dst,
        });
        return Ok(());
    }

    if let Ok(read_dir) = filesystem::resolve_read_dir_path(state, src_bytes, io.memory, drive) {
        if read_dir.drive_index == 25 {
            return Err(b"Access denied\r\n");
        }
        let src_leaf = dos_leaf_basename(src_bytes);
        let dst_handle = resolve_destination_directory_for_tree(
            state,
            io,
            drive,
            dest_bytes,
            src_leaf.as_deref(),
        )?;
        cs.work_stack.push(WorkItem::EnumerateDos(EnumerateDos {
            src_drive: read_dir.drive_index,
            src_directory: read_dir.directory,
            dst: dst_handle,
            search_index: 0,
        }));
        return Ok(());
    }

    let read_path = filesystem::resolve_read_file_path(state, src_bytes, io.memory, drive)
        .map_err(|_| &b"File not found\r\n"[..])?;
    if read_path.drive_index == 25 {
        return Err(b"Access denied\r\n");
    }
    let entry = filesystem::find_matching_read_entry(
        state,
        read_path.drive_index,
        &read_path.directory,
        &read_path.name,
        0,
        0,
        drive,
    )
    .map_err(|_| &b"File not found\r\n"[..])?
    .ok_or(&b"File not found\r\n"[..])?
    .0;
    let job = build_single_file_job(state, io, drive, entry, read_path.drive_index, dest_bytes)?;
    cs.work_stack.push(WorkItem::File(job));
    Ok(())
}

fn init_host_source(
    state: &mut DosState,
    io: &mut IoAccess,
    drive: &mut dyn DriveIo,
    src_path: PathBuf,
    dest_bytes: &[u8],
    cs: &mut CopyState,
) -> Result<(), &'static [u8]> {
    let meta = fs::metadata(&src_path).map_err(|_| &b"File not found\r\n"[..])?;

    if meta.is_dir() {
        preflight_host_tree_for_dos(&src_path)?;
        let leaf = src_path
            .file_name()
            .and_then(|n| n.to_str())
            .map(|s| s.to_owned());
        let dst_handle = resolve_destination_directory_for_host_tree(
            state,
            io,
            drive,
            dest_bytes,
            leaf.as_deref(),
        )?;
        cs.work_stack.push(WorkItem::EnumerateHost(EnumerateHost {
            src_path,
            dst: dst_handle,
        }));
        return Ok(());
    }

    if !meta.is_file() {
        return Err(b"File not found\r\n");
    }

    let basename = src_path
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or(&b"Invalid host filename\r\n"[..])?
        .to_owned();
    let display_fcb = match validate_dos_basename(basename.as_bytes()) {
        Ok(name) => fat_dir::name_to_fcb(&name),
        Err(_) => fat_dir::name_to_fcb(b"HOSTFILE"),
    };
    let display_name = fat_dir::fcb_to_display_name(&display_fcb);

    let dest = resolve_host_source_destination(state, io, drive, dest_bytes, &basename)?;
    cs.work_stack.push(WorkItem::File(FileJob {
        display_name,
        src: FileSource::Host { path: src_path },
        dst: dest,
    }));
    Ok(())
}

fn preflight_host_tree_for_dos(root: &std::path::Path) -> Result<(), &'static [u8]> {
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let entries = fs::read_dir(&dir).map_err(|_| &b"Read error\r\n"[..])?;
        for entry in entries.flatten() {
            let path = entry.path();
            let basename = match path.file_name().and_then(|n| n.to_str()) {
                Some(name) => name,
                None => return Err(b"Non-UTF-8 host filename\r\n"),
            };
            if validate_dos_basename(basename.as_bytes()).is_err() {
                return Err(b"Long host filename cannot be represented as 8.3\r\n");
            }
            let metadata = entry.metadata().map_err(|_| &b"Read error\r\n"[..])?;
            if metadata.is_dir() {
                stack.push(path);
            }
        }
    }
    Ok(())
}

fn resolve_destination_directory_for_tree(
    state: &mut DosState,
    io: &mut IoAccess,
    drive: &mut dyn DriveIo,
    dest_bytes: &[u8],
    src_leaf: Option<&[u8]>,
) -> Result<DirHandle, &'static [u8]> {
    validate_dos_components(dest_bytes).map_err(|_| &b"Invalid destination\r\n"[..])?;
    match resolve_dos_destination(state, io, drive, dest_bytes)? {
        ResolvedDosDestination::Dir {
            drive: drive_index,
            dir_cluster,
        } => {
            let dir_cluster = if let Some(leaf) = src_leaf {
                let fcb_name = fat_dir::name_to_fcb(leaf);
                ensure_dos_directory(state, io.memory, drive, drive_index, dir_cluster, fcb_name)?
            } else {
                dir_cluster
            };
            Ok(DirHandle {
                drive: drive_index,
                dir_cluster,
            })
        }
        ResolvedDosDestination::File {
            drive: drive_index,
            dir_cluster,
            fcb_name,
        } => {
            let dir_cluster =
                ensure_dos_directory(state, io.memory, drive, drive_index, dir_cluster, fcb_name)?;
            Ok(DirHandle {
                drive: drive_index,
                dir_cluster,
            })
        }
    }
}

fn resolve_destination_directory_for_host_tree(
    state: &mut DosState,
    io: &mut IoAccess,
    drive: &mut dyn DriveIo,
    dest_bytes: &[u8],
    src_leaf: Option<&str>,
) -> Result<DirHandle, &'static [u8]> {
    validate_dos_components(dest_bytes).map_err(|_| &b"Invalid destination\r\n"[..])?;
    let (drive_index, parent_cluster, fcb_name) =
        match resolve_dos_destination(state, io, drive, dest_bytes)? {
            ResolvedDosDestination::Dir {
                drive: drive_index,
                dir_cluster,
            } => {
                let leaf_bytes = src_leaf.unwrap_or("HOSTDIR");
                let dos_name = validate_dos_basename(leaf_bytes.as_bytes())
                    .map_err(|_| &b"Long host filename cannot be represented as 8.3\r\n"[..])?;
                (drive_index, dir_cluster, fat_dir::name_to_fcb(&dos_name))
            }
            ResolvedDosDestination::File {
                drive: drive_index,
                dir_cluster,
                fcb_name,
            } => (drive_index, dir_cluster, fcb_name),
        };
    let dir_cluster = ensure_dos_directory(
        state,
        io.memory,
        drive,
        drive_index,
        parent_cluster,
        fcb_name,
    )?;
    Ok(DirHandle {
        drive: drive_index,
        dir_cluster,
    })
}

fn resolve_host_source_destination(
    state: &mut DosState,
    io: &mut IoAccess,
    drive: &mut dyn DriveIo,
    dest_bytes: &[u8],
    src_basename: &str,
) -> Result<FileDest, &'static [u8]> {
    let (drive_index, dir_cluster, fcb_name) =
        match resolve_dos_destination(state, io, drive, dest_bytes)? {
            ResolvedDosDestination::Dir {
                drive: drive_index,
                dir_cluster,
            } => {
                let dos_name = validate_dos_basename(src_basename.as_bytes())
                    .map_err(|_| &b"Long host filename cannot be represented as 8.3\r\n"[..])?;
                (drive_index, dir_cluster, fat_dir::name_to_fcb(&dos_name))
            }
            ResolvedDosDestination::File {
                drive: drive_index,
                dir_cluster,
                fcb_name,
            } => (drive_index, dir_cluster, fcb_name),
        };
    let (time, date) = state.dos_timestamp_now();
    Ok(FileDest {
        drive: drive_index,
        dir_cluster,
        fcb_name,
        attribute: fat_dir::ATTR_ARCHIVE,
        time,
        date,
    })
}

fn build_single_file_job(
    state: &mut DosState,
    io: &mut IoAccess,
    drive: &mut dyn DriveIo,
    entry: ReadDirEntry,
    src_drive: u8,
    dest_bytes: &[u8],
) -> Result<FileJob, &'static [u8]> {
    let dst = match resolve_dos_destination(state, io, drive, dest_bytes)? {
        ResolvedDosDestination::Dir {
            drive: drive_index,
            dir_cluster,
        } => file_dest_from_entry(drive_index, dir_cluster, entry.name, &entry),
        ResolvedDosDestination::File {
            drive: drive_index,
            dir_cluster,
            fcb_name,
        } => file_dest_from_entry(drive_index, dir_cluster, fcb_name, &entry),
    };

    Ok(FileJob {
        display_name: fat_dir::fcb_to_display_name(&entry.name),
        src: FileSource::Dos {
            drive: src_drive,
            entry,
        },
        dst,
    })
}

fn init_concat(
    state: &mut DosState,
    io: &mut IoAccess,
    drive: &mut dyn DriveIo,
    source_part: &[u8],
    dest_token: &[u8],
    verify: bool,
    overwrite_all: bool,
) -> Result<InitOutcome, &'static [u8]> {
    if starts_with_host_prefix(dest_token) {
        return Err(b"Concatenation requires a DOS destination\r\n");
    }
    let mut sources = Vec::new();
    for src_name in source_part.split(|&b| b == b'+') {
        if src_name.is_empty() {
            continue;
        }
        if starts_with_host_prefix(src_name) {
            return Err(b"Concatenation sources must be DOS paths\r\n");
        }
        let read_path = filesystem::resolve_read_file_path(state, src_name, io.memory, drive)
            .map_err(|_| &b"File not found\r\n"[..])?;
        if read_path.drive_index == 25 {
            return Err(b"Access denied\r\n");
        }
        sources.push(DosPatternSpec {
            drive: read_path.drive_index,
            directory: read_path.directory,
            pattern: read_path.name,
        });
    }
    if sources.is_empty() {
        return Err(b"Required parameter missing\r\n");
    }

    let (drive_index, dir_cluster, fcb_name) =
        match resolve_dos_destination(state, io, drive, dest_token)? {
            ResolvedDosDestination::Dir {
                drive: drive_index,
                dir_cluster,
            } => (drive_index, dir_cluster, fat_dir::name_to_fcb(b"CONCAT")),
            ResolvedDosDestination::File {
                drive: drive_index,
                dir_cluster,
                fcb_name,
            } => (drive_index, dir_cluster, fcb_name),
        };

    let first = sources.remove(0);
    let first_entry = filesystem::find_matching_read_entry(
        state,
        first.drive,
        &first.directory,
        &first.pattern,
        0,
        0,
        drive,
    )
    .map_err(|_| &b"File not found\r\n"[..])?
    .ok_or(&b"File not found\r\n"[..])?
    .0;

    let display_name = fat_dir::fcb_to_display_name(&first_entry.name);
    for &byte in &display_name {
        io.output_byte(byte);
    }
    io.println(b"");

    let attribute = destination_file_attributes(&first_entry);
    let time = first_entry.time;
    let date = first_entry.date;
    let pending = PendingFatFile {
        drive_index,
        dir_cluster,
        name: fcb_name,
        attribute,
        time,
        date,
        start_cluster: 0,
        file_size: 0,
        position: 0,
    };
    let cursor = match &first_entry.source {
        ReadDirEntrySource::Fat(fat_entry) => SourceFileCursor::Fat(FatFileCursor::new(fat_entry)),
        ReadDirEntrySource::Iso(iso_entry) => SourceFileCursor::Iso {
            entry: iso_entry.clone(),
            position: 0,
        },
    };
    let src = TransferSrc::Dos {
        drive: first.drive,
        cursor,
    };
    let transfer = ActiveTransfer {
        display_name,
        src,
        dst: TransferDst::new(state, io.memory, pending),
    };

    let cs = CopyState {
        disks: Vec::new(),
        work_stack: Vec::new(),
        wildcard: None,
        concat_remaining: Some(sources),
        files_copied: 0,
        verify,
        overwrite_all,
    };
    Ok(InitOutcome::Concat { cs, transfer })
}

fn print_help(io: &mut IoAccess) {
    io.println(b"Copies one or more files to another location.");
    io.println(b"");
    io.println(b"COPY [/V] [/Y] source destination");
    io.println(b"COPY [/V] [/Y] source1+source2[+...] destination");
    io.println(b"");
    io.println(b"  /V  Verifies that new files are written correctly.");
    io.println(b"  /Y  Overwrites existing files without prompting.");
    io.println(b"");
    io.println(b"The source may be prefixed with 'host:' to read from the host filesystem.");
    io.println(b"The destination is always a DOS path. Directories are copied recursively.");
}
