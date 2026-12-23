//! Shell state machine, command parsing, I/O redirection.

pub mod batch;
pub mod history;

use std::collections::VecDeque;

use history::History;

use crate::{
    DiskIo, DosState, DriveIo, FarPointer, IoAccess, MemoryAccess, STANDARD_INPUT_HANDLE,
    STANDARD_OUTPUT_HANDLE,
    commands::{self, Command, RunningCommand, StepResult},
    drive_map, environment,
    file_io::path_character_device,
    filesystem,
    filesystem::{fat, fat_dir, fat_file},
    platform::{DosMachine, DosPlatform},
    process, tables,
    version_gate::DosRelease,
};

/// First NEC MS-DOS release whose COMMAND.COM reads the `@` prefix of a batch
/// line and shows the prompt right below the output of a batch file that ends
/// with echo off. The COMMAND.COM of NEC MS-DOS 3.10 and 3.30D runs `@ECHO`
/// as a command name and writes an empty line after every batch file.
const PC98_COMMAND_COM_500_RELEASE: DosRelease = DosRelease::DOS_500;

/// Returns true when the shell of `platform` writes CR LF and the prompt
/// before each echoed batch line and at the end of a batch file with echo on,
/// and turns echo on after a batch file.
fn writes_batch_echo_prompts(platform: &DosPlatform) -> bool {
    match platform.machine {
        DosMachine::Pc98 => true,
        DosMachine::FmTowns => false,
    }
}

/// Returns true when the shell of `platform` reads the `@` prefix of a batch
/// line.
fn reads_batch_at_prefix(platform: &DosPlatform) -> bool {
    match platform.machine {
        DosMachine::Pc98 => DosRelease::of(platform.version) >= PC98_COMMAND_COM_500_RELEASE,
        DosMachine::FmTowns => true,
    }
}

/// Returns true when the shell of `platform` writes an empty line before the
/// prompt after a batch file that ends with echo off.
fn blank_line_after_quiet_batch(platform: &DosPlatform) -> bool {
    match platform.machine {
        DosMachine::Pc98 => DosRelease::of(platform.version) < PC98_COMMAND_COM_500_RELEASE,
        DosMachine::FmTowns => true,
    }
}

#[derive(Clone)]
pub(crate) enum RedirectSpec {
    Overwrite(Vec<u8>),
    Append(Vec<u8>),
}

impl save_state::StateEncode for RedirectSpec {
    fn encode_state(&self, output: &mut Vec<u8>) {
        match self {
            Self::Overwrite(path) => {
                save_state::StateEncode::encode_state(&0u8, output);
                save_state::StateEncode::encode_state(path, output);
            }
            Self::Append(path) => {
                save_state::StateEncode::encode_state(&1u8, output);
                save_state::StateEncode::encode_state(path, output);
            }
        }
    }
}

impl save_state::StateDecode for RedirectSpec {
    fn decode_state(
        decoder: &mut save_state::StateDecoder<'_>,
    ) -> Result<Self, save_state::StateDecodeError> {
        match <u8 as save_state::StateDecode>::decode_state(decoder)? {
            0 => Ok(Self::Overwrite(save_state::StateDecode::decode_state(
                decoder,
            )?)),
            1 => Ok(Self::Append(save_state::StateDecode::decode_state(
                decoder,
            )?)),
            _ => Err(save_state::StateDecodeError::InvalidTag),
        }
    }
}

impl RedirectSpec {
    pub(crate) fn filename(&self) -> &[u8] {
        match self {
            Self::Overwrite(filename) | Self::Append(filename) => filename,
        }
    }
}

#[derive(Clone)]
/// Parsed shell command with redirection and pipeline metadata.
struct ParsedCommand {
    command: Vec<u8>,
    output_redirect: Option<RedirectSpec>,
    input_file: Option<Vec<u8>>,
}

state_struct_codec!(ParsedCommand {
    command,
    output_redirect,
    input_file,
});

#[derive(Clone)]
/// Shell command waiting for its pipeline input or dispatch turn.
struct PendingCommand {
    parsed: ParsedCommand,
}

state_struct_codec!(PendingCommand { parsed });

/// An external program (.COM or .EXE) to be EXECed from the shell.
#[derive(Clone)]
pub(crate) struct PendingExec {
    /// Path of the program.
    pub path: Vec<u8>,
    /// Command tail: the command line behind the program name, with its
    /// leading separator.
    pub tail: Vec<u8>,
    /// Redirection of the standard output of the program.
    pub output_redirect: Option<RedirectSpec>,
    /// File that the program gets as its standard input.
    pub input_file: Option<Vec<u8>>,
}

state_struct_codec!(PendingExec {
    path,
    tail,
    output_redirect,
    input_file,
});

const SCAN_INSERT: u8 = 0x38;
const SCAN_DELETE: u8 = 0x39;
const SCAN_UP: u8 = 0x3A;
const SCAN_LEFT: u8 = 0x3B;
const SCAN_RIGHT: u8 = 0x3C;
const SCAN_DOWN: u8 = 0x3D;
const SCAN_HOME: u8 = 0x3E;
const SCAN_END: u8 = 0x3F;

#[derive(Clone)]
/// Authoritative shell command-line editing state.
pub(crate) struct LineEditor {
    buffer: Vec<u8>,
    cursor: usize,
    prompt_col: u8,
    insert_mode: bool,
    saved_line: Option<Vec<u8>>,
    /// Line offset of the console cursor on a console without a text
    /// screen. The editor reaches other offsets with backspaces and by
    /// writing the line again.
    terminal_offset: usize,
}

state_struct_codec!(LineEditor {
    buffer,
    cursor,
    prompt_col,
    insert_mode,
    saved_line,
    terminal_offset,
});

impl LineEditor {
    fn new(prompt_col: u8) -> Self {
        Self {
            buffer: Vec::with_capacity(128),
            cursor: 0,
            prompt_col,
            insert_mode: true,
            saved_line: None,
            terminal_offset: 0,
        }
    }

    /// Sets the console cursor to line offset `offset`.
    fn place_cursor(&mut self, io: &mut IoAccess, offset: usize) {
        if io.has_text_screen() {
            let row = io.console.cursor_row(io.memory);
            io.console
                .set_cursor(io.memory, row, self.prompt_col + offset as u8);
        } else {
            while self.terminal_offset > offset {
                io.write_console(BACKSPACE);
                self.terminal_offset -= 1;
            }
            while self.terminal_offset < offset {
                let byte = self
                    .buffer
                    .get(self.terminal_offset)
                    .copied()
                    .unwrap_or(b' ');
                io.write_console(byte);
                self.terminal_offset += 1;
            }
        }
        self.terminal_offset = offset;
    }

    /// Writes `byte` at the console cursor.
    fn echo(&mut self, io: &mut IoAccess, byte: u8) {
        io.write_console(byte);
        self.terminal_offset += 1;
    }
}

/// Backspace: steps the cursor of a stream console one column left.
const BACKSPACE: u8 = 0x08;

#[derive(Clone)]
pub(crate) enum ShellPhase {
    ShowPrompt,
    ReadingInput(LineEditor),
    ExecutingCommand(Box<dyn RunningCommand>),
    WaitingForChild,
    ExecutingBatch(Box<batch::BatchState>),
}

impl save_state::StateEncode for ShellPhase {
    fn encode_state(&self, output: &mut Vec<u8>) {
        match self {
            Self::ShowPrompt => save_state::StateEncode::encode_state(&0u8, output),
            Self::ReadingInput(editor) => {
                save_state::StateEncode::encode_state(&1u8, output);
                save_state::StateEncode::encode_state(editor, output);
            }
            Self::ExecutingCommand(command) => {
                save_state::StateEncode::encode_state(&2u8, output);
                save_state::StateEncode::encode_state(command, output);
            }
            Self::WaitingForChild => save_state::StateEncode::encode_state(&3u8, output),
            Self::ExecutingBatch(batch) => {
                save_state::StateEncode::encode_state(&4u8, output);
                save_state::StateEncode::encode_state(batch, output);
            }
        }
    }
}

impl save_state::StateDecode for ShellPhase {
    fn decode_state(
        decoder: &mut save_state::StateDecoder<'_>,
    ) -> Result<Self, save_state::StateDecodeError> {
        match <u8 as save_state::StateDecode>::decode_state(decoder)? {
            0 => Ok(Self::ShowPrompt),
            1 => Ok(Self::ReadingInput(save_state::StateDecode::decode_state(
                decoder,
            )?)),
            2 => Ok(Self::ExecutingCommand(
                save_state::StateDecode::decode_state(decoder)?,
            )),
            3 => Ok(Self::WaitingForChild),
            4 => Ok(Self::ExecutingBatch(save_state::StateDecode::decode_state(
                decoder,
            )?)),
            _ => Err(save_state::StateDecodeError::InvalidTag),
        }
    }
}

/// Complete authoritative state of one COMMAND.COM shell session.
pub(crate) struct Shell {
    pub(crate) phase: ShellPhase,
    history: History,
    commands: Vec<Box<dyn Command>>,
    pub(crate) echo_on: bool,
    pub(crate) last_exit_code: u8,
    boot_banner_shown: bool,
    pending_commands: VecDeque<PendingCommand>,
    current_redirect: Option<RedirectSpec>,
    redirect_buffer: Option<Vec<u8>>,
    pipe_input: Option<Vec<u8>>,
    startup_command: Option<Vec<u8>>,
    terminate_after_command: bool,
    allow_exit: bool,
    /// COMMAND.COM PSP segment, used to detect child process termination.
    pub(crate) owner_psp: u16,
    /// External program pending EXEC (set by dispatch, consumed by int21h_ffh_shell_step).
    pub(crate) pending_exec: Option<PendingExec>,
    /// Parent shell stdin redirect installed for a running child process.
    pub(crate) child_input_redirect: Option<ChildHandleRedirect>,
    /// Parent shell stdout redirect installed for a running child process.
    pub(crate) child_output_redirect: Option<ChildHandleRedirect>,
    /// Child shell termination requested by EXIT or /C completion.
    pub(crate) pending_terminate: Option<u8>,
    /// The startup tail named the NUL device as the console. The standard
    /// handles of the shell point to NUL, the shell shows nothing and reads
    /// no key.
    pub(crate) console_nul: bool,
    /// A command ran since the last prompt. The next prompt starts with an
    /// empty line, like the command cycle of COMMAND.COM.
    blank_line_pending: bool,
    /// Command line that waits for the guest work of its drives.
    queued_line: Option<Vec<u8>>,
    /// Drives that the running command line touches, one bit per drive.
    pub(crate) step_drives: u32,
}

impl Clone for Shell {
    fn clone(&self) -> Self {
        Self {
            phase: self.phase.clone(),
            history: self.history.clone(),
            commands: Self::build_commands(),
            echo_on: self.echo_on,
            last_exit_code: self.last_exit_code,
            boot_banner_shown: self.boot_banner_shown,
            pending_commands: self.pending_commands.clone(),
            current_redirect: self.current_redirect.clone(),
            redirect_buffer: self.redirect_buffer.clone(),
            pipe_input: self.pipe_input.clone(),
            startup_command: self.startup_command.clone(),
            terminate_after_command: self.terminate_after_command,
            allow_exit: self.allow_exit,
            owner_psp: self.owner_psp,
            pending_exec: self.pending_exec.clone(),
            child_input_redirect: self.child_input_redirect.clone(),
            child_output_redirect: self.child_output_redirect.clone(),
            pending_terminate: self.pending_terminate,
            console_nul: self.console_nul,
            blank_line_pending: self.blank_line_pending,
            queued_line: self.queued_line.clone(),
            step_drives: self.step_drives,
        }
    }
}

state_struct_codec_with_resources!(Shell {
    state {
        phase,
        history,
        echo_on,
        last_exit_code,
        boot_banner_shown,
        pending_commands,
        current_redirect,
        redirect_buffer,
        pipe_input,
        startup_command,
        terminate_after_command,
        allow_exit,
        owner_psp,
        pending_exec,
        child_input_redirect,
        child_output_redirect,
        pending_terminate,
        console_nul,
        blank_line_pending,
        queued_line,
        step_drives,
    }
    resources {
        commands: Self::build_commands(),
    }
});

#[derive(Clone)]
/// Standard handle of the shell while a child process runs with this handle
/// redirected. Like COMMAND.COM, the shell writes the SFT index of the
/// redirect target into the JFN entry of the standard handle and frees the
/// JFN entry of the open call. The child inherits only its standard handles.
pub(crate) struct ChildHandleRedirect {
    /// SFT index of the JFN entry before the redirect.
    pub saved_sft: u8,
}

state_struct_codec!(ChildHandleRedirect { saved_sft });

impl Shell {
    fn build_commands() -> Vec<Box<dyn Command>> {
        vec![
            Box::new(commands::b3sum::B3sum),
            Box::new(commands::cls::Cls),
            Box::new(commands::ver::Ver),
            Box::new(commands::echo::Echo),
            Box::new(commands::editor::Editor),
            Box::new(commands::rem::Rem),
            Box::new(commands::cd::Cd),
            Box::new(commands::set::Set),
            Box::new(commands::path::PathCommand),
            Box::new(commands::prompt::Prompt),
            Box::new(commands::copy::Copy),
            Box::new(commands::date::Date),
            Box::new(commands::del::Del),
            Box::new(commands::dir::Dir),
            Box::new(commands::diskcopy::Diskcopy),
            Box::new(commands::dosmock::Dosmock),
            Box::new(commands::format::Format),
            Box::new(commands::md::Md),
            Box::new(commands::mem::Mem),
            Box::new(commands::more::More),
            Box::new(commands::rd::Rd),
            Box::new(commands::ren::Ren),
            Box::new(commands::time::Time),
            Box::new(commands::type_cmd::TypeCmd),
            Box::new(commands::xcopy::Xcopy),
        ]
    }

    /// Prepares retained host resources for restored shell progress.
    pub(crate) fn prepare_restore(&mut self) -> Result<(), save_state::StateValidationError> {
        match &mut self.phase {
            ShellPhase::ExecutingCommand(command) => commands::prepare_restore(command),
            ShellPhase::ExecutingBatch(batch) => batch.prepare_restore(),
            ShellPhase::ShowPrompt | ShellPhase::ReadingInput(_) | ShellPhase::WaitingForChild => {
                Ok(())
            }
        }
    }

    /// Returns the command currently owned by this shell.
    pub(crate) fn active_command_name(&self) -> Option<&'static str> {
        match &self.phase {
            ShellPhase::ExecutingCommand(command) => {
                Some(commands::running_command_name(command.as_ref()))
            }
            ShellPhase::ExecutingBatch(batch) => batch.active_command_name(),
            ShellPhase::ShowPrompt | ShellPhase::ReadingInput(_) | ShellPhase::WaitingForChild => {
                None
            }
        }
    }

    pub(crate) fn new(command_com_psp: u16) -> Self {
        Self {
            phase: ShellPhase::ShowPrompt,
            history: History::new(),
            commands: Self::build_commands(),
            echo_on: true,
            last_exit_code: 0,
            boot_banner_shown: false,
            pending_commands: VecDeque::new(),
            current_redirect: None,
            redirect_buffer: None,
            pipe_input: None,
            startup_command: None,
            terminate_after_command: false,
            allow_exit: false,
            owner_psp: command_com_psp,
            pending_exec: None,
            child_input_redirect: None,
            child_output_redirect: None,
            pending_terminate: None,
            console_nul: false,
            blank_line_pending: false,
            queued_line: None,
            step_drives: 0,
        }
    }

    pub(crate) fn new_with_autoexec(
        command_com_psp: u16,
        lines: Vec<Vec<u8>>,
        bat_path: Vec<u8>,
    ) -> Self {
        let params: [Vec<u8>; 10] = Default::default();
        let bat_state = batch::BatchState::new(lines, params, bat_path, true);
        Self {
            phase: ShellPhase::ExecutingBatch(Box::new(bat_state)),
            history: History::new(),
            commands: Self::build_commands(),
            echo_on: true,
            last_exit_code: 0,
            boot_banner_shown: true,
            pending_commands: VecDeque::new(),
            current_redirect: None,
            redirect_buffer: None,
            pipe_input: None,
            startup_command: None,
            terminate_after_command: false,
            allow_exit: false,
            owner_psp: command_com_psp,
            pending_exec: None,
            child_input_redirect: None,
            child_output_redirect: None,
            pending_terminate: None,
            console_nul: false,
            blank_line_pending: false,
            queued_line: None,
            step_drives: 0,
        }
    }

    /// Creates a root shell that executes the program at `path` with the
    /// command tail `tail` before its first prompt.
    pub(crate) fn new_with_program(command_com_psp: u16, path: Vec<u8>, tail: Vec<u8>) -> Self {
        Self {
            phase: ShellPhase::WaitingForChild,
            boot_banner_shown: true,
            pending_exec: Some(PendingExec {
                path,
                tail,
                output_redirect: None,
                input_file: None,
            }),
            ..Self::new(command_com_psp)
        }
    }

    pub(crate) fn new_child(command_com_psp: u16, command_tail: &[u8]) -> Self {
        let (startup_command, terminate_after_command) = parse_startup_command(command_tail);
        let pending_terminate = if terminate_after_command && startup_command.is_none() {
            Some(0)
        } else {
            None
        };

        Self {
            phase: ShellPhase::ShowPrompt,
            history: History::new(),
            commands: Self::build_commands(),
            echo_on: true,
            last_exit_code: 0,
            boot_banner_shown: true,
            pending_commands: VecDeque::new(),
            current_redirect: None,
            redirect_buffer: None,
            pipe_input: None,
            startup_command,
            terminate_after_command,
            allow_exit: true,
            owner_psp: command_com_psp,
            pending_exec: None,
            child_input_redirect: None,
            child_output_redirect: None,
            pending_terminate,
            console_nul: false,
            blank_line_pending: false,
            queued_line: None,
            step_drives: 0,
        }
    }

    /// Dispatches the queued command line once the guest work of its drives
    /// is done. Returns `None` while the line waits: the run asked for the
    /// guest work and a rerun before its first side effect.
    fn dispatch_queued_line(
        &mut self,
        state: &mut DosState,
        io: &mut IoAccess,
        disk: &mut dyn DriveIo,
    ) -> Option<ShellPhase> {
        let line = self.queued_line.as_ref()?;
        let drives = line_drives(state, io.memory, line);
        if !guest_resources_ready(state, drives) {
            return None;
        }
        let line = self.queued_line.take()?;
        self.step_drives = drives;
        let next_phase = self.dispatch_command(state, io, disk, &line);
        if self.terminate_after_command
            && matches!(next_phase, ShellPhase::ShowPrompt)
            && self.pending_terminate.is_none()
        {
            self.pending_terminate = Some(self.last_exit_code);
        }
        Some(next_phase)
    }

    pub(crate) fn handle_exec_failure(&mut self, return_code: u8) {
        self.last_exit_code = return_code;
        self.phase = ShellPhase::ShowPrompt;
        if self.terminate_after_command {
            self.pending_terminate = Some(return_code);
        }
    }

    pub(crate) fn step(&mut self, state: &mut DosState, io: &mut IoAccess, disk: &mut dyn DriveIo) {
        if self.pending_exec.is_some() {
            return;
        }
        if self.queued_line.is_some() {
            if let Some(phase) = self.dispatch_queued_line(state, io, disk) {
                self.phase = phase;
            }
            return;
        }
        let phase = std::mem::replace(&mut self.phase, ShellPhase::ShowPrompt);
        self.phase = match phase {
            ShellPhase::ShowPrompt => {
                if let Some(startup_command) = self.startup_command.take() {
                    self.queued_line = Some(startup_command);
                    self.dispatch_queued_line(state, io, disk)
                        .unwrap_or(ShellPhase::ShowPrompt)
                } else {
                    if !self.boot_banner_shown {
                        let version = state.platform.version;
                        let msg = format!("Neetan DOS {}.{}\r\n\r\n", version.major, version.minor);
                        io.print(msg.as_bytes());
                        self.boot_banner_shown = true;
                    }
                    if std::mem::take(&mut self.blank_line_pending) {
                        io.print(b"\r\n");
                    }
                    render_prompt(state, io);
                    let prompt_col = if io.has_text_screen() {
                        io.console.cursor_col(io.memory)
                    } else {
                        0
                    };
                    ShellPhase::ReadingInput(LineEditor::new(prompt_col))
                }
            }
            ShellPhase::ReadingInput(mut editor) => {
                if let Some(key) = io.read_key() {
                    let (scan, ch) = (key.scan_code_or_zero(), key.character);
                    match ch {
                        0x0D => {
                            io.write_console(b'\r');
                            io.write_console(b'\n');
                            let line = editor.buffer.clone();
                            if !line.trim_ascii().is_empty() {
                                self.history.push(line.clone());
                            }
                            self.history.reset_position();
                            self.queued_line = Some(line);
                            self.dispatch_queued_line(state, io, disk)
                                .unwrap_or(ShellPhase::ShowPrompt)
                        }
                        0x08 => {
                            if editor.cursor > 0 {
                                editor.cursor -= 1;
                                editor.buffer.remove(editor.cursor);
                                redraw_from_cursor(&mut editor, io);
                            }
                            ShellPhase::ReadingInput(editor)
                        }
                        0x00 => {
                            match scan {
                                SCAN_LEFT if editor.cursor > 0 => {
                                    editor.cursor -= 1;
                                    editor.place_cursor(io, editor.cursor);
                                }
                                SCAN_RIGHT if editor.cursor < editor.buffer.len() => {
                                    editor.cursor += 1;
                                    editor.place_cursor(io, editor.cursor);
                                }
                                SCAN_HOME => {
                                    editor.cursor = 0;
                                    editor.place_cursor(io, 0);
                                }
                                SCAN_END => {
                                    editor.cursor = editor.buffer.len();
                                    editor.place_cursor(io, editor.cursor);
                                }
                                SCAN_INSERT => {
                                    editor.insert_mode = !editor.insert_mode;
                                }
                                SCAN_DELETE if editor.cursor < editor.buffer.len() => {
                                    editor.buffer.remove(editor.cursor);
                                    redraw_from_cursor(&mut editor, io);
                                }
                                SCAN_UP => {
                                    if self.history.at_end() && !self.history.is_empty() {
                                        editor.saved_line = Some(editor.buffer.clone());
                                    }
                                    if let Some(entry) = self.history.navigate_up() {
                                        let entry = entry.to_vec();
                                        replace_line(&mut editor, entry, io);
                                    }
                                }
                                SCAN_DOWN if !self.history.at_end() => {
                                    match self.history.navigate_down() {
                                        Some(entry) => {
                                            let entry = entry.to_vec();
                                            replace_line(&mut editor, entry, io);
                                        }
                                        None => {
                                            let restored =
                                                editor.saved_line.take().unwrap_or_default();
                                            replace_line(&mut editor, restored, io);
                                        }
                                    }
                                }
                                _ => {}
                            }
                            ShellPhase::ReadingInput(editor)
                        }
                        ch if ch >= 0x20 => {
                            if editor.buffer.len() < 127 {
                                if editor.insert_mode || editor.cursor >= editor.buffer.len() {
                                    editor.buffer.insert(editor.cursor, ch);
                                    editor.cursor += 1;
                                    if editor.cursor == editor.buffer.len() {
                                        editor.echo(io, ch);
                                    } else {
                                        let from = editor.cursor - 1;
                                        redraw_from(&mut editor, from, io);
                                    }
                                } else {
                                    editor.buffer[editor.cursor] = ch;
                                    editor.cursor += 1;
                                    editor.echo(io, ch);
                                }
                            }
                            ShellPhase::ReadingInput(editor)
                        }
                        _ => ShellPhase::ReadingInput(editor),
                    }
                } else {
                    ShellPhase::ReadingInput(editor)
                }
            }
            ShellPhase::ExecutingCommand(mut cmd) => {
                if !guest_resources_ready(state, self.step_drives) {
                    self.phase = ShellPhase::ExecutingCommand(cmd);
                    return;
                }
                if self.redirect_buffer.is_some() {
                    io.redirect_output = self.redirect_buffer.take();
                }
                if self.pipe_input.is_some() {
                    io.redirect_input = self
                        .pipe_input
                        .take()
                        .map(|data| crate::RedirectInput { data, position: 0 });
                }
                match cmd.step(state, io, disk) {
                    StepResult::Continue => {
                        self.redirect_buffer = io.redirect_output.take();
                        self.pipe_input = io.redirect_input.take().map(|ri| {
                            let mut d = ri.data;
                            d.drain(..ri.position);
                            d
                        });
                        ShellPhase::ExecutingCommand(cmd)
                    }
                    StepResult::Done(code) => {
                        self.finish_running_command(Some(code), state, io, disk)
                    }
                    StepResult::DonePreserve => self.finish_running_command(None, state, io, disk),
                }
            }
            ShellPhase::WaitingForChild => {
                // The child process runs via CPU execution. When it terminates
                // (INT 21h AH=4Ch), terminate_process() restores COMMAND.COM's
                // PSP and IRET frame. We detect completion by checking if
                // current_psp has returned to COMMAND.COM's PSP.
                if state.current_psp == self.owner_psp {
                    self.restore_child_redirects(state, io);
                    self.last_exit_code = state.last_return_code;
                    if self.terminate_after_command {
                        self.pending_terminate = Some(state.last_return_code);
                    }
                    ShellPhase::ShowPrompt
                } else {
                    ShellPhase::WaitingForChild
                }
            }
            ShellPhase::ExecutingBatch(mut batch) => {
                match batch.step_batch(self, state, io, disk) {
                    batch::BatchStepResult::Continue => ShellPhase::ExecutingBatch(batch),
                    batch::BatchStepResult::Finished => {
                        self.blank_line_pending =
                            batch.echo_on() || blank_line_after_quiet_batch(&state.platform);
                        if writes_batch_echo_prompts(&state.platform) {
                            self.echo_on = true;
                        }
                        if self.terminate_after_command {
                            self.pending_terminate = Some(self.last_exit_code);
                        }
                        ShellPhase::ShowPrompt
                    }
                }
            }
        };
    }

    fn finish_running_command(
        &mut self,
        code: Option<u8>,
        state: &mut DosState,
        io: &mut IoAccess,
        disk: &mut dyn DriveIo,
    ) -> ShellPhase {
        if let Some(code) = code {
            self.last_exit_code = code;
        }
        let code = self.last_exit_code;
        let output_data = io.redirect_output.take();
        if let Some(spec) = self.current_redirect.take()
            && let Some(data) = &output_data
        {
            write_redirect_to_file(state, io, disk, data, &spec);
        }
        if let Some(next) = self.pending_commands.pop_front() {
            self.setup_and_dispatch(next, output_data, state, io, disk)
        } else if self.terminate_after_command {
            self.pending_terminate = Some(code);
            ShellPhase::ShowPrompt
        } else {
            ShellPhase::ShowPrompt
        }
    }

    /// Closes the redirect targets of the finished child process and gives
    /// the shell its own standard handles back.
    pub(crate) fn restore_child_redirects(&mut self, state: &mut DosState, io: &mut IoAccess) {
        for (handle, redirect) in [
            (STANDARD_INPUT_HANDLE, self.child_input_redirect.take()),
            (STANDARD_OUTPUT_HANDLE, self.child_output_redirect.take()),
        ] {
            let Some(redirect) = redirect else {
                continue;
            };
            state.release_handle(handle, io.memory);
            let _ = state.write_jft_entry(handle, redirect.saved_sft, io.memory);
        }
    }

    fn dispatch_command(
        &mut self,
        state: &mut DosState,
        io: &mut IoAccess,
        disk: &mut dyn DriveIo,
        line: &[u8],
    ) -> ShellPhase {
        let trimmed = line.trim_ascii();
        if trimmed.is_empty() {
            return ShellPhase::ShowPrompt;
        }
        self.blank_line_pending = true;

        // Split on sequence separator (ASCII 0x14) first
        let sequences = split_on_sequence(trimmed);
        if sequences.len() > 1 {
            let mut seq_iter = sequences.into_iter();
            let first = seq_iter.next().unwrap();
            for seg in seq_iter {
                self.pending_commands.push_back(PendingCommand {
                    parsed: ParsedCommand {
                        command: seg,
                        output_redirect: None,
                        input_file: None,
                    },
                });
            }
            return self.dispatch_single(state, io, disk, &first, LineSource::Prompt);
        }

        // Split on pipes
        let pipes = split_on_pipes(trimmed);
        if pipes.len() > 1 {
            let mut pipe_iter = pipes.into_iter();
            let first = pipe_iter.next().unwrap();
            for seg in pipe_iter {
                let parsed = parse_redirections(&seg);
                self.pending_commands.push_back(PendingCommand { parsed });
            }
            // First pipe stage: redirect output to buffer
            let parsed = parse_redirections(&first);
            self.current_redirect = None;
            self.redirect_buffer = Some(Vec::new());
            if !self.set_up_input_file(state, io, disk, parsed.input_file.as_deref()) {
                self.pending_commands.clear();
                return ShellPhase::ShowPrompt;
            }
            return self.dispatch_parsed(
                state,
                io,
                disk,
                &parsed.command,
                parsed.input_file,
                LineSource::Prompt,
            );
        }

        self.dispatch_single(state, io, disk, trimmed, LineSource::Prompt)
    }

    fn dispatch_single(
        &mut self,
        state: &mut DosState,
        io: &mut IoAccess,
        disk: &mut dyn DriveIo,
        segment: &[u8],
        source: LineSource,
    ) -> ShellPhase {
        let parsed = parse_redirections(segment);

        // Set up output redirection
        if parsed.output_redirect.is_some() {
            self.current_redirect = parsed.output_redirect;
            self.redirect_buffer = Some(Vec::new());
        }

        // Set up input redirection
        if !self.set_up_input_file(state, io, disk, parsed.input_file.as_deref()) {
            return ShellPhase::ShowPrompt;
        }

        self.dispatch_parsed(state, io, disk, &parsed.command, parsed.input_file, source)
    }

    /// Reads the input file of a command line for the commands of the shell.
    /// A device has no content to read. Prints the error and drops the output
    /// redirect when the file is not readable.
    fn set_up_input_file(
        &mut self,
        state: &mut DosState,
        io: &mut IoAccess,
        disk: &mut dyn DriveIo,
        input_file: Option<&[u8]>,
    ) -> bool {
        self.pipe_input = None;
        let Some(input_file) = input_file else {
            return true;
        };
        if names_character_device(state, io.memory, input_file) {
            return true;
        }
        match read_file_data(state, io, disk, input_file) {
            Ok(data) => {
                self.pipe_input = Some(data);
                true
            }
            Err(message) => {
                io.print(message);
                self.current_redirect = None;
                self.redirect_buffer = None;
                false
            }
        }
    }

    fn dispatch_parsed(
        &mut self,
        state: &mut DosState,
        io: &mut IoAccess,
        disk: &mut dyn DriveIo,
        command: &[u8],
        input_file: Option<Vec<u8>>,
        source: LineSource,
    ) -> ShellPhase {
        let trimmed = command.trim_ascii();
        if trimmed.is_empty() {
            return ShellPhase::ShowPrompt;
        }

        let (cmd_name, args) = split_command(trimmed);
        let cmd_upper: Vec<u8> = cmd_name.iter().map(|b| b.to_ascii_uppercase()).collect();

        if trimmed.len() >= 5
            && eq_ignore_ascii_case(&trimmed[..5], b"PATH=")
            && let Some(cmd) = self.find_command(b"PATH")
        {
            let running = start_command(cmd, &trimmed[4..], source);
            return ShellPhase::ExecutingCommand(running);
        }

        if eq_ignore_ascii_case(trimmed, b"PATH;")
            && let Some(cmd) = self.find_command(b"PATH")
        {
            let running = start_command(cmd, b";", source);
            return ShellPhase::ExecutingCommand(running);
        }

        // Handle ECHO ON/OFF specially (affects shell state)
        if cmd_upper == b"ECHO" {
            let args_trimmed = args.trim_ascii();
            let args_upper: Vec<u8> = args_trimmed
                .iter()
                .map(|b| b.to_ascii_uppercase())
                .collect();
            if args_upper == b"ON" {
                self.echo_on = true;
                return ShellPhase::ShowPrompt;
            }
            if args_upper == b"OFF" {
                self.echo_on = false;
                return ShellPhase::ShowPrompt;
            }
        }

        // Special cases: ECHO. and ECHO\ without a separating space.
        if cmd_upper.len() >= 5
            && cmd_upper.starts_with(b"ECHO")
            && matches!(cmd_upper[4], b'.' | b'\\')
            && let Some(cmd) = self.find_command(b"ECHO")
        {
            let args = if trimmed.len() == 5 {
                b"".as_slice()
            } else {
                &trimmed[5..]
            };
            let running = start_command(cmd, args, source);
            return ShellPhase::ExecutingCommand(running);
        }

        // Handle drive change: single letter followed by colon (e.g. "A:")
        if cmd_upper.len() == 2 && cmd_upper[1] == b':' && cmd_upper[0].is_ascii_uppercase() {
            let drive_index = cmd_upper[0] - b'A';
            let cds_addr = state.cds_entry_addr(drive_index, io.memory);
            let cds_flags = io.memory.read_word(cds_addr + tables::CDS_OFF_FLAGS);
            if cds_flags == 0 {
                io.println(b"Invalid drive");
                self.last_exit_code = 1;
                return ShellPhase::ShowPrompt;
            }
            let ready = state.ensure_readable_drive_ready(drive_index, disk);
            if ready.is_err() && !state.guest_requests.redispatch {
                let msg = [
                    b"No media in drive ".as_slice(),
                    &[b'A' + drive_index],
                    b"\r\n",
                ]
                .concat();
                io.print(&msg);
                self.last_exit_code = 1;
                return ShellPhase::ShowPrompt;
            }
            state.current_drive = drive_index;
            return ShellPhase::ShowPrompt;
        }

        if cmd_upper == b"EXIT" && args.trim_ascii().is_empty() {
            if self.allow_exit {
                self.pending_terminate = Some(0);
            }
            return ShellPhase::ShowPrompt;
        }

        // Look up in command registry
        if let Some(cmd) = self.find_command(&cmd_upper) {
            let running = start_command(cmd, args, source);
            return ShellPhase::ExecutingCommand(running);
        }

        if let Some(name_length) = internal_name_length(cmd_name)
            && let Some(cmd) = self.find_command(&cmd_upper[..name_length])
        {
            let running = start_command(cmd, &trimmed[name_length..], source);
            return ShellPhase::ExecutingCommand(running);
        }

        match find_command_file(cmd_name, &cmd_upper, state, io.memory, disk) {
            Some(FoundCommandFile::External(path)) => {
                let output_redirect = self.current_redirect.take();
                self.redirect_buffer = None;
                self.pipe_input = None;
                self.pending_exec = Some(PendingExec {
                    path,
                    tail: trimmed[cmd_name.len()..].to_vec(),
                    output_redirect,
                    input_file,
                });
                return ShellPhase::WaitingForChild;
            }
            Some(FoundCommandFile::Batch { path, lines }) => {
                let params = parse_bat_params(args);
                let bat_state = batch::BatchState::new(lines, params, path, self.echo_on);
                return ShellPhase::ExecutingBatch(Box::new(bat_state));
            }
            Some(FoundCommandFile::BatchReadError) => {
                io.println(b"Error reading batch file");
                return ShellPhase::ShowPrompt;
            }
            None => {}
        }

        io.println(b"Bad command or file name");
        self.last_exit_code = 1;

        ShellPhase::ShowPrompt
    }

    fn setup_and_dispatch(
        &mut self,
        pending: PendingCommand,
        pipe_data: Option<Vec<u8>>,
        state: &mut DosState,
        io: &mut IoAccess,
        disk: &mut dyn DriveIo,
    ) -> ShellPhase {
        // Set up output redirection for this command
        if pending.parsed.output_redirect.is_some() {
            self.current_redirect = pending.parsed.output_redirect;
            self.redirect_buffer = Some(Vec::new());
        } else if !self.pending_commands.is_empty() {
            // More pipe stages follow: capture output
            self.current_redirect = None;
            self.redirect_buffer = Some(Vec::new());
        } else {
            self.current_redirect = None;
            self.redirect_buffer = None;
        }

        // Set up input: pipe data from previous command, or input file redirect
        let input_file = match pipe_data {
            Some(data) => {
                self.pipe_input = Some(data);
                None
            }
            None => {
                let input_file = pending.parsed.input_file;
                if !self.set_up_input_file(state, io, disk, input_file.as_deref()) {
                    return ShellPhase::ShowPrompt;
                }
                input_file
            }
        };

        self.dispatch_parsed(
            state,
            io,
            disk,
            &pending.parsed.command,
            input_file,
            LineSource::Prompt,
        )
    }

    fn find_command(&self, name: &[u8]) -> Option<&dyn Command> {
        for cmd in &self.commands {
            if cmd.name().as_bytes() == name {
                return Some(cmd.as_ref());
            }
            for alias in cmd.aliases() {
                if alias.as_bytes() == name {
                    return Some(cmd.as_ref());
                }
            }
        }
        None
    }
}

/// Writes the line from the cursor to its end again.
fn redraw_from_cursor(editor: &mut LineEditor, io: &mut IoAccess) {
    let from = editor.cursor;
    redraw_from(editor, from, io);
}

/// Writes the line from offset `from` to its end again, blanks the column
/// behind it and puts the cursor back to the editor cursor.
fn redraw_from(editor: &mut LineEditor, from: usize, io: &mut IoAccess) {
    editor.place_cursor(io, from);
    for index in from..editor.buffer.len() {
        let byte = editor.buffer[index];
        editor.echo(io, byte);
    }
    editor.echo(io, b' ');
    let cursor = editor.cursor;
    editor.place_cursor(io, cursor);
}

/// Replaces the line with `new_buffer` and puts the cursor at its end.
fn replace_line(editor: &mut LineEditor, new_buffer: Vec<u8>, io: &mut IoAccess) {
    editor.place_cursor(io, 0);
    if io.has_text_screen() {
        io.console.clear_line_from_cursor(io.memory);
        for &byte in &new_buffer {
            io.write_console(byte);
        }
    } else {
        let old_length = editor.buffer.len();
        for &byte in &new_buffer {
            io.write_console(byte);
        }
        for _ in new_buffer.len()..old_length {
            io.write_console(b' ');
        }
        for _ in new_buffer.len()..old_length {
            io.write_console(BACKSPACE);
        }
    }
    editor.buffer = new_buffer;
    editor.cursor = editor.buffer.len();
    editor.terminal_offset = editor.cursor;
}

fn split_command(line: &[u8]) -> (&[u8], &[u8]) {
    if let Some(pos) = line.iter().position(|&b| b == b' ' || b == b'\t') {
        (&line[..pos], &line[pos + 1..])
    } else {
        (line, &[])
    }
}

/// Origin of a command line.
#[derive(Clone, Copy)]
pub(crate) enum LineSource {
    /// A line typed at the prompt or given to the shell with `/C`.
    Prompt,
    /// A line of a batch file.
    Batch,
}

/// Starts a command for a line from `source`.
fn start_command(
    command: &dyn Command,
    args: &[u8],
    source: LineSource,
) -> Box<dyn RunningCommand> {
    match source {
        LineSource::Prompt => command.start(args),
        LineSource::Batch => command.start_in_batch(args),
    }
}

/// Returns the length of the name in a command word that continues with a path
/// or switch character, as in `CD\`, `CD..` or `DIR/W`. COMMAND.COM ends the
/// name of an internal command at these characters and passes them on as the
/// start of the arguments.
fn internal_name_length(word: &[u8]) -> Option<usize> {
    word.iter()
        .position(|byte| matches!(byte, b'\\' | b'/' | b'.'))
        .filter(|&length| length > 0)
}

fn eq_ignore_ascii_case(left: &[u8], right: &[u8]) -> bool {
    left.len() == right.len()
        && left
            .iter()
            .zip(right)
            .all(|(&left_byte, &right_byte)| left_byte.eq_ignore_ascii_case(&right_byte))
}

fn trim_outer_quotes(line: &[u8]) -> Vec<u8> {
    if line.len() >= 2 && line[0] == b'"' && line[line.len() - 1] == b'"' {
        line[1..line.len() - 1].to_vec()
    } else {
        line.to_vec()
    }
}

/// Returns true when a command tail asks for a permanent shell (`/P`). The
/// switch may follow the COMSPEC directory and a console device name, as in
/// `C:\ NUL /P` of the FM Towns SYSINIT. The words behind `/C` or `/K` form
/// the command and hold no switch of the shell.
pub(crate) fn is_permanent_tail(command_tail: &[u8]) -> bool {
    command_tail
        .split(|byte| byte.is_ascii_whitespace())
        .take_while(|word| !word.eq_ignore_ascii_case(b"/C") && !word.eq_ignore_ascii_case(b"/K"))
        .any(|word| word.eq_ignore_ascii_case(b"/P"))
}

/// Returns the drives that a command line touches, one bit per drive: the
/// current drive, every drive letter of the line and the drives of `PATH`.
pub(crate) fn line_drives(state: &DosState, memory: &dyn MemoryAccess, line: &[u8]) -> u32 {
    let mut drives = 1u32 << state.current_drive;
    let path = read_env_var(state, memory, b"PATH").unwrap_or_default();
    for text in [line, path.as_slice()] {
        for pair in text.windows(2) {
            if pair[1] == b':' && pair[0].is_ascii_alphabetic() {
                drives |= 1 << (pair[0].to_ascii_uppercase() - b'A');
            }
        }
    }
    drives
}

/// Asks for the guest work that a shell step needs before its first side
/// effect: the CLOCK$ read of the entry and the images and media checks of
/// the guest drives in `drives`. Returns true when nothing is missing. A
/// false return leaves the guest work and a rerun of the entry queued, and
/// the step does nothing.
pub(crate) fn guest_resources_ready(state: &mut DosState, drives: u32) -> bool {
    let _ = state.dos_clock();
    for drive_index in 0..drive_map::DRIVE_LETTER_COUNT as u8 {
        if drives & (1 << drive_index) == 0 {
            continue;
        }
        match state.drive_map.entry(drive_index).map(|entry| entry.device) {
            Some(drive_map::DriveDevice::GuestDriver(_)) => {
                let _ = state.require_guest_volume(drive_index);
            }
            Some(drive_map::DriveDevice::GuestCdrom(_)) => {
                let _ = state.require_guest_cdrom(drive_index);
            }
            Some(
                drive_map::DriveDevice::Floppy { .. }
                | drive_map::DriveDevice::HardDisk { .. }
                | drive_map::DriveDevice::MemoryImage { .. }
                | drive_map::DriveDevice::Cdrom
                | drive_map::DriveDevice::Virtual,
            )
            | None => {}
        }
    }
    !state.guest_requests.redispatch
}

/// Returns true when a command tail names the NUL device as the console of
/// the shell, as in `C:\ NUL /P` of the 1989 FM Towns SYSINIT. COMMAND.COM
/// opens every word in front of `/C` or `/K` that is no switch. A character
/// device becomes the console, any other word is the COMSPEC directory.
pub(crate) fn names_nul_console(command_tail: &[u8]) -> bool {
    command_tail
        .split(|byte| byte.is_ascii_whitespace())
        .take_while(|word| !word.eq_ignore_ascii_case(b"/C") && !word.eq_ignore_ascii_case(b"/K"))
        .filter(|word| !word.starts_with(b"/"))
        .any(|word| {
            let word = word.strip_suffix(b":").unwrap_or(word);
            let name = word
                .rsplit(|&byte| byte == b'\\' || byte == b':')
                .next()
                .unwrap_or(word);
            let base = name.split(|&byte| byte == b'.').next().unwrap_or(name);
            base.eq_ignore_ascii_case(b"NUL")
        })
}

fn parse_startup_command(command_tail: &[u8]) -> (Option<Vec<u8>>, bool) {
    let trimmed = command_tail.trim_ascii();
    if trimmed.is_empty() {
        return (None, false);
    }

    let (switch, rest) = split_command(trimmed);
    let rest = trim_outer_quotes(rest.trim_ascii());
    if eq_ignore_ascii_case(switch, b"/C") {
        let command = (!rest.is_empty()).then_some(rest);
        return (command, true);
    }
    if eq_ignore_ascii_case(switch, b"/K") {
        let command = (!rest.is_empty()).then_some(rest);
        return (command, false);
    }

    (None, false)
}

fn render_prompt(state: &DosState, io: &mut IoAccess) {
    let prompt_value = read_env_var(state, io.memory, b"PROMPT");
    let prompt = prompt_value.unwrap_or_else(|| b"$P$G".to_vec());

    let mut i = 0;
    while i < prompt.len() {
        if prompt[i] == b'$' && i + 1 < prompt.len() {
            i += 1;
            match prompt[i].to_ascii_uppercase() {
                b'P' => {
                    let cds_addr = state.cds_entry_addr(state.current_drive, io.memory);
                    for j in 0..67u32 {
                        let byte = io.memory.read_byte(cds_addr + tables::CDS_OFF_PATH + j);
                        if byte == 0 {
                            break;
                        }
                        io.write_console(byte);
                    }
                }
                b'G' => {
                    io.write_console(b'>');
                }
                b'L' => {
                    io.write_console(b'<');
                }
                b'E' => {
                    io.write_console(0x1B);
                }
                b'H' => {
                    io.write_console(0x08);
                }
                b'_' => {
                    io.write_console(b'\r');
                    io.write_console(b'\n');
                }
                b'$' => {
                    io.write_console(b'$');
                }
                b'D' => {
                    let (year, month, day, _dow) = state.current_date_parts();
                    let msg = format!("{:04}-{:02}-{:02}", year, month, day);
                    for &byte in msg.as_bytes() {
                        io.write_console(byte);
                    }
                }
                b'T' => {
                    let (hour, minute, second) = state.current_time_parts();
                    let msg = format!("{:02}:{:02}:{:02}", hour, minute, second);
                    for &byte in msg.as_bytes() {
                        io.write_console(byte);
                    }
                }
                b'N' => {
                    io.console
                        .process_byte(io.memory, b'A' + state.current_drive);
                }
                b'V' => {
                    let version = state.platform.version;
                    let msg = format!("Neetan DOS {}.{}", version.major, version.minor);
                    for &byte in msg.as_bytes() {
                        io.write_console(byte);
                    }
                }
                _ => {
                    io.write_console(b'$');
                    io.write_console(prompt[i]);
                }
            }
        } else {
            io.write_console(prompt[i]);
        }
        i += 1;
    }
}

pub(crate) fn read_env_var(
    state: &DosState,
    memory: &dyn MemoryAccess,
    var_name: &[u8],
) -> Option<Vec<u8>> {
    environment::read_var(state, memory, var_name)
}

fn split_on_sequence(line: &[u8]) -> Vec<Vec<u8>> {
    let mut segments = Vec::new();
    let mut current = Vec::new();
    for &byte in line {
        if byte == 0x14 {
            if !current.is_empty() {
                segments.push(current);
                current = Vec::new();
            }
        } else {
            current.push(byte);
        }
    }
    if !current.is_empty() {
        segments.push(current);
    }
    segments
}

fn split_on_pipes(line: &[u8]) -> Vec<Vec<u8>> {
    let mut segments = Vec::new();
    let mut current = Vec::new();
    for &byte in line {
        if byte == b'|' {
            segments.push(current);
            current = Vec::new();
        } else {
            current.push(byte);
        }
    }
    segments.push(current);
    segments
}

fn parse_redirections(segment: &[u8]) -> ParsedCommand {
    let mut command = Vec::new();
    let mut output_redirect = None;
    let mut input_file = None;

    let mut i = 0;
    while i < segment.len() {
        if segment[i] == b'>' {
            i += 1;
            let append = i < segment.len() && segment[i] == b'>';
            if append {
                i += 1;
            }
            // Skip whitespace after >
            while i < segment.len() && (segment[i] == b' ' || segment[i] == b'\t') {
                i += 1;
            }
            // Read filename
            let mut filename = Vec::new();
            while i < segment.len()
                && segment[i] != b' '
                && segment[i] != b'\t'
                && segment[i] != b'>'
                && segment[i] != b'<'
                && segment[i] != b'|'
            {
                filename.push(segment[i]);
                i += 1;
            }
            if !filename.is_empty() {
                output_redirect = if append {
                    Some(RedirectSpec::Append(filename))
                } else {
                    Some(RedirectSpec::Overwrite(filename))
                };
            }
        } else if segment[i] == b'<' {
            i += 1;
            while i < segment.len() && (segment[i] == b' ' || segment[i] == b'\t') {
                i += 1;
            }
            let mut filename = Vec::new();
            while i < segment.len()
                && segment[i] != b' '
                && segment[i] != b'\t'
                && segment[i] != b'>'
                && segment[i] != b'<'
                && segment[i] != b'|'
            {
                filename.push(segment[i]);
                i += 1;
            }
            if !filename.is_empty() {
                input_file = Some(filename);
            }
        } else {
            command.push(segment[i]);
            i += 1;
        }
    }

    ParsedCommand {
        command,
        output_redirect,
        input_file,
    }
}

enum FoundCommandFile {
    External(Vec<u8>),
    Batch { path: Vec<u8>, lines: Vec<Vec<u8>> },
    BatchReadError,
}

pub(crate) enum BatchSearchResult {
    Found { path: Vec<u8>, lines: Vec<Vec<u8>> },
    ReadError,
    NotFound,
}

#[derive(Clone, Copy)]
enum CommandFileExtension {
    Com,
    Exe,
    Bat,
}

fn find_command_file(
    original_cmd: &[u8],
    cmd_upper: &[u8],
    state: &mut DosState,
    memory: &dyn MemoryAccess,
    disk: &mut dyn DriveIo,
) -> Option<FoundCommandFile> {
    let extension = command_file_extension(cmd_upper);

    if command_has_path(original_cmd) {
        return try_find_command_file(original_cmd, extension, state, memory, disk);
    }

    if let Some(found) = try_find_command_file(original_cmd, extension, state, memory, disk) {
        return Some(found);
    }

    let path_value = read_env_var(state, memory, b"PATH")?;
    for dir in path_value.split(|&b| b == b';') {
        if let Some(candidate) = path_candidate(dir, original_cmd)
            && let Some(found) = try_find_command_file(&candidate, extension, state, memory, disk)
        {
            return Some(found);
        }
    }

    None
}

pub(crate) fn find_batch_file(
    original_name: &[u8],
    state: &mut DosState,
    memory: &dyn MemoryAccess,
    disk: &mut dyn DriveIo,
) -> BatchSearchResult {
    let upper_name: Vec<u8> = original_name
        .iter()
        .map(|byte| byte.to_ascii_uppercase())
        .collect();
    let extension = command_file_extension(&upper_name);

    if matches!(
        extension,
        Some(CommandFileExtension::Com | CommandFileExtension::Exe)
    ) {
        return BatchSearchResult::NotFound;
    }

    if command_has_path(original_name) {
        return try_find_batch_candidate(original_name, extension, state, memory, disk);
    }

    match try_find_batch_candidate(original_name, extension, state, memory, disk) {
        BatchSearchResult::NotFound => {}
        result => return result,
    }

    let Some(path_value) = read_env_var(state, memory, b"PATH") else {
        return BatchSearchResult::NotFound;
    };
    for dir in path_value.split(|&byte| byte == b';') {
        let Some(candidate) = path_candidate(dir, original_name) else {
            continue;
        };
        match try_find_batch_candidate(&candidate, extension, state, memory, disk) {
            BatchSearchResult::NotFound => {}
            result => return result,
        }
    }

    BatchSearchResult::NotFound
}

fn try_find_command_file(
    path: &[u8],
    extension: Option<CommandFileExtension>,
    state: &mut DosState,
    memory: &dyn MemoryAccess,
    disk: &mut dyn DriveIo,
) -> Option<FoundCommandFile> {
    match extension {
        Some(CommandFileExtension::Com | CommandFileExtension::Exe) => {
            try_find_external_program(path, state, memory, disk).map(FoundCommandFile::External)
        }
        Some(CommandFileExtension::Bat) => {
            match try_find_batch_candidate(path, extension, state, memory, disk) {
                BatchSearchResult::Found { path, lines } => {
                    Some(FoundCommandFile::Batch { path, lines })
                }
                BatchSearchResult::ReadError => Some(FoundCommandFile::BatchReadError),
                BatchSearchResult::NotFound => None,
            }
        }
        None => {
            let mut com_path = path.to_vec();
            com_path.extend_from_slice(b".COM");
            if let Some(found) = try_find_external_program(&com_path, state, memory, disk) {
                return Some(FoundCommandFile::External(found));
            }

            let mut exe_path = path.to_vec();
            exe_path.extend_from_slice(b".EXE");
            if let Some(found) = try_find_external_program(&exe_path, state, memory, disk) {
                return Some(FoundCommandFile::External(found));
            }

            let mut bat_path = path.to_vec();
            bat_path.extend_from_slice(b".BAT");
            match try_find_batch_candidate(
                &bat_path,
                Some(CommandFileExtension::Bat),
                state,
                memory,
                disk,
            ) {
                BatchSearchResult::Found { path, lines } => {
                    Some(FoundCommandFile::Batch { path, lines })
                }
                BatchSearchResult::ReadError => Some(FoundCommandFile::BatchReadError),
                BatchSearchResult::NotFound => None,
            }
        }
    }
}

fn try_find_external_program(
    path: &[u8],
    state: &mut DosState,
    memory: &dyn MemoryAccess,
    disk: &mut dyn DriveIo,
) -> Option<Vec<u8>> {
    if process::is_command_processor_path(path) || file_exists_on_disk(path, state, memory, disk) {
        Some(path.to_vec())
    } else {
        None
    }
}

fn try_find_batch_candidate(
    path: &[u8],
    extension: Option<CommandFileExtension>,
    state: &mut DosState,
    memory: &dyn MemoryAccess,
    disk: &mut dyn DriveIo,
) -> BatchSearchResult {
    let mut bat_path = path.to_vec();
    if !matches!(extension, Some(CommandFileExtension::Bat)) {
        bat_path.extend_from_slice(b".BAT");
    }

    let read_path = match filesystem::resolve_read_file_path(state, &bat_path, memory, disk) {
        Ok(path) => path,
        Err(_) => return BatchSearchResult::NotFound,
    };

    if read_path.drive_index == 25 {
        return BatchSearchResult::NotFound;
    }

    let entry = match filesystem::find_read_entry(state, &read_path, disk) {
        Ok(Some(entry)) if entry.attribute & fat_dir::ATTR_DIRECTORY == 0 => entry,
        _ => return BatchSearchResult::NotFound,
    };

    match filesystem::read_entry_all(state, read_path.drive_index, &entry, disk) {
        Ok(data) => BatchSearchResult::Found {
            path: bat_path,
            lines: batch::split_bat_lines(&data),
        },
        Err(_) => BatchSearchResult::ReadError,
    }
}

fn command_file_extension(cmd_upper: &[u8]) -> Option<CommandFileExtension> {
    if cmd_upper.len() <= 4 {
        return None;
    }
    if cmd_upper.ends_with(b".COM") {
        Some(CommandFileExtension::Com)
    } else if cmd_upper.ends_with(b".EXE") {
        Some(CommandFileExtension::Exe)
    } else if cmd_upper.ends_with(b".BAT") {
        Some(CommandFileExtension::Bat)
    } else {
        None
    }
}

fn command_has_path(command: &[u8]) -> bool {
    command.contains(&b'\\') || command.contains(&b'/') || command.len() >= 2 && command[1] == b':'
}

fn path_candidate(dir: &[u8], command: &[u8]) -> Option<Vec<u8>> {
    let dir = dir.trim_ascii();
    if dir.is_empty() {
        return None;
    }

    let mut path = dir.to_vec();
    if !path.ends_with(b"\\") && !path.ends_with(b"/") {
        path.push(b'\\');
    }
    path.extend_from_slice(command);
    Some(path)
}

/// Checks if a file exists on a DOS drive, including the virtual Z: drive.
fn file_exists_on_disk(
    path: &[u8],
    state: &mut DosState,
    memory: &dyn MemoryAccess,
    disk: &mut dyn DriveIo,
) -> bool {
    let read_path = match crate::filesystem::resolve_read_file_path(state, path, memory, disk) {
        Ok(path) => path,
        Err(_) => return false,
    };
    if read_path.drive_index == 25 {
        let (_, _, fcb_name) = match crate::filesystem::resolve_file_path(state, path, memory, disk)
        {
            Ok(parts) => parts,
            Err(_) => return false,
        };
        return state.virtual_drive.find_entry(&fcb_name).is_some();
    }
    let entry = match filesystem::find_read_entry(state, &read_path, disk) {
        Ok(Some(entry)) => entry,
        _ => return false,
    };
    entry.attribute & fat_dir::ATTR_DIRECTORY == 0
}

fn parse_bat_params(args: &[u8]) -> [Vec<u8>; 10] {
    let mut params: [Vec<u8>; 10] = Default::default();
    let mut idx = 1usize; // %1 is first argument, %0 is filled by caller
    let trimmed = args.trim_ascii();
    if trimmed.is_empty() {
        return params;
    }
    let mut i = 0;
    while i < trimmed.len() && idx < 10 {
        // Skip whitespace
        while i < trimmed.len() && (trimmed[i] == b' ' || trimmed[i] == b'\t') {
            i += 1;
        }
        if i >= trimmed.len() {
            break;
        }
        let start = i;
        while i < trimmed.len() && trimmed[i] != b' ' && trimmed[i] != b'\t' {
            i += 1;
        }
        params[idx] = trimmed[start..i].to_vec();
        idx += 1;
    }
    params
}

fn write_redirect_to_file(
    state: &mut DosState,
    io: &mut IoAccess,
    disk: &mut dyn DiskIo,
    data: &[u8],
    spec: &RedirectSpec,
) {
    let filename = spec.filename();
    if redirect_target_is_nul(filename) {
        return;
    }
    let is_append = matches!(spec, RedirectSpec::Append(_));

    let (drive_index, dir_cluster, fcb_name) =
        match crate::filesystem::resolve_file_path(state, filename, io.memory, disk) {
            Ok(r) => r,
            Err(_) => {
                io.write_console(b'\r');
                io.write_console(b'\n');
                for &byte in b"File creation error" {
                    io.write_console(byte);
                }
                io.write_console(b'\r');
                io.write_console(b'\n');
                return;
            }
        };

    if drive_index == 25 {
        return; // Z: is read-only
    }

    let (time, date) = state.dos_timestamp_now();

    let vol = match state.fat_volumes[drive_index as usize].as_mut() {
        Some(v) => v,
        None => return,
    };

    if is_append {
        // Append mode: find existing file, walk to end of chain, append data
        if let Ok(Some(existing)) = fat_dir::find_entry(vol, dir_cluster, &fcb_name, disk) {
            append_to_existing_file(vol, &existing, data, disk);
        } else {
            let _ = fat_file::create_or_replace_file(
                vol,
                dir_cluster,
                &fcb_name,
                data,
                fat_file::FileCreateOptions {
                    attributes: fat_dir::ATTR_ARCHIVE,
                    time,
                    date,
                },
                disk,
            );
        }
    } else {
        let _ = fat_file::create_or_replace_file(
            vol,
            dir_cluster,
            &fcb_name,
            data,
            fat_file::FileCreateOptions {
                attributes: fat_dir::ATTR_ARCHIVE,
                time,
                date,
            },
            disk,
        );
    }

    let _ = vol.flush_fat(disk);
}

pub(crate) fn redirect_target_is_nul(path: &[u8]) -> bool {
    let mut component = path.trim_ascii();
    if component.len() >= 2 && component[1] == b':' {
        component = &component[2..];
    }
    if let Some(position) = component.iter().rposition(|&byte| byte == b'\\') {
        component = &component[position + 1..];
    }
    if component.last() == Some(&b':') {
        component = &component[..component.len() - 1];
    }
    component.eq_ignore_ascii_case(b"NUL")
}

fn append_to_existing_file(
    vol: &mut fat::FatVolume,
    entry: &fat_dir::DirEntry,
    data: &[u8],
    disk: &mut dyn DiskIo,
) {
    let mut writer = fat_file::FatFileWriter::new(entry.start_cluster, entry.file_size);
    if writer.write_chunk(vol, disk, data).is_err() {
        return;
    }

    let mut updated = entry.clone();
    updated.start_cluster = writer.start_cluster();
    updated.file_size = writer.position();
    let _ = fat_dir::update_entry(vol, &updated, disk);
}

/// Returns true if `path` names a character device of the device chain.
fn names_character_device(state: &DosState, memory: &dyn MemoryAccess, path: &[u8]) -> bool {
    let nul = FarPointer::new(state.dos_data_segment(), state.nul_device_offset());
    path_character_device(memory, path, nul).is_some()
}

fn read_file_data(
    state: &mut DosState,
    io: &mut IoAccess,
    disk: &mut dyn DriveIo,
    filename: &[u8],
) -> Result<Vec<u8>, &'static [u8]> {
    let read_path = crate::filesystem::resolve_read_file_path(state, filename, io.memory, disk)
        .map_err(|_| &b"File not found\r\n"[..])?;
    if read_path.drive_index == 25 {
        return Err(b"Access denied\r\n");
    }

    let entry = filesystem::find_read_entry(state, &read_path, disk)
        .map_err(|_| &b"File not found\r\n"[..])?
        .ok_or(&b"File not found\r\n"[..])?;

    filesystem::read_entry_all(state, read_path.drive_index, &entry, disk)
        .map_err(|_| &b"Read error\r\n"[..])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn permanent_tail_finds_p_after_the_comspec_directory_and_a_device() {
        assert!(is_permanent_tail(b" C:\\ NUL /P"));
        assert!(is_permanent_tail(b" /p"));
        assert!(is_permanent_tail(b"\t/P\r"));
    }

    #[test]
    fn nul_console_follows_the_comspec_directory() {
        assert!(names_nul_console(b" C:\\ NUL /P"));
        assert!(names_nul_console(b" nul: /p"));
        assert!(!names_nul_console(b" C:\\ /P"));
        assert!(!names_nul_console(b" /C ECHO NUL"));
        assert!(names_nul_console(b" C:\\ C:\\NUL.DEV /P"));
    }

    #[test]
    fn permanent_tail_needs_a_separate_p_switch() {
        assert!(!is_permanent_tail(b""));
        assert!(!is_permanent_tail(b" /C ECHO /PATH"));
        assert!(!is_permanent_tail(b" /C DIR /P"));
        assert!(!is_permanent_tail(b" /k dir /p"));
        assert!(!is_permanent_tail(b" C:\\/P"));
    }
}
