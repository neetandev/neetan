// Copyright (C) 2003, 2004, 2005, 2006, 2008, 2009 Dean Beeler, Jerome Fisher
// Copyright (C) 2011-2026 Dean Beeler, Jerome Fisher, Sergey V. Mikayev
//
//  This program is free software: you can redistribute it and/or modify
//  it under the terms of the GNU Lesser General Public License as published by
//  the Free Software Foundation, either version 2.1 of the License, or
//  (at your option) any later version.
//
//  This program is distributed in the hope that it will be useful,
//  but WITHOUT ANY WARRANTY; without even the implied warranty of
//  MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE.  See the
//  GNU Lesser General Public License for more details.
//
//  You should have received a copy of the GNU Lesser General Public License
//  along with this program.  If not, see <http://www.gnu.org/licenses/>.

//! MT-32 render actor and transactional state barriers.

use std::{
    path::{Path, PathBuf},
    thread::{self, JoinHandle},
    time::Duration,
};

use common::mailbox::{MailboxReceiver, MailboxSender, ReceiveTimeoutError, mailbox};
use save_state::{ResourceBinding, StateValidationError};
use step_synthesis::{
    Clock, OUTPUT_SAMPLE_RATE, Rate, SampleSource, StereoMixer, StereoMixerState,
};

use crate::{
    context::{MuntContext, MuntContextError},
    state::MuntState,
};

/// Clock of the output frames.
const OUTPUT_CLOCK: Clock = Clock::new(Rate::from_hertz(OUTPUT_SAMPLE_RATE));
/// Output frames in the queue and in the running render together. The module lags the
/// machine by this time.
const QUEUE_FRAMES: usize = 240;
/// Most output frames of one pass. A pass renders its native frames in one call.
const PASS_FRAMES: usize = 240;
const RESPONSE_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_MIDI_BUFFER_SIZE: usize = 32768;
const MAX_AUDIO_BUFFER_SIZE: usize = 8192;
const CHANNELS: usize = 2;
/// Most messages that wait in the command and in the response mailbox.
const MAILBOX_CAPACITY: usize = 2;

/// Complete mutable state owned by the MT-32 render actor.
#[derive(Clone)]
pub struct MuntWorkerState {
    context: MuntState,
    /// Output stream with all frames read.
    stream: StereoMixerState,
    native_rate: u32,
}

/// Complete MT-32 actor state including the machine-side queue and MIDI buffer.
#[derive(Clone)]
pub struct MuntActorState {
    worker: Box<MuntWorkerState>,
    pending_audio: Vec<f32>,
    midi_buffer: Vec<u8>,
}

crate::impl_state_codec!(MuntWorkerState {
    context,
    stream,
    native_rate,
});

save_state::impl_boxed_state_decode!(MuntWorkerState);

crate::impl_state_codec!(MuntActorState {
    worker,
    pending_audio,
    midi_buffer,
});

enum MuntCommand {
    Render {
        midi: Vec<u8>,
        audio: Vec<f32>,
        frames: usize,
    },
    Capture,
    PrepareRestore(Box<MuntWorkerState>),
    CommitRestore,
    AbortRestore,
    Reset,
    Shutdown,
}

enum MuntResponse {
    Rendered { midi: Vec<u8>, audio: Vec<f32> },
    Captured(Box<MuntWorkerState>),
    RestorePrepared(Result<(), String>),
    RestoreCommitted,
    RestoreAborted,
    ResetComplete,
}

/// Machine-side handle for the MT-32 render actor.
pub struct MuntActor {
    command_sender: MailboxSender<MuntCommand>,
    response_receiver: MailboxReceiver<MuntResponse>,
    join_handle: Option<JoinHandle<()>>,
    midi_buffer: Option<Vec<u8>>,
    /// Transfer buffer for the audio of one render.
    audio_buffer: Option<Vec<f32>>,
    /// Rendered audio that no exchange has mixed.
    pending_audio: Vec<f32>,
    render_pending: bool,
    prepared_frontend: Option<(Vec<f32>, Vec<u8>)>,
    resource_bindings: Vec<ResourceBinding>,
    response_timeout: Duration,
}

impl MuntActor {
    /// Starts the MT-32 actor and loads its ROM resources.
    pub fn start(rom_directory: &Path) -> Result<Self, MuntError> {
        let (command_sender, command_receiver) = mailbox(MAILBOX_CAPACITY);
        let (response_sender, response_receiver) = mailbox(MAILBOX_CAPACITY);
        let (initialization_sender, initialization_receiver) = mailbox(1);
        let rom_directory = rom_directory.to_owned();

        let join_handle = thread::Builder::new()
            .name("mt32-render".into())
            .spawn(move || {
                // Initialize here so the large synth state uses the worker stack.
                initialize_and_render(
                    rom_directory,
                    command_receiver,
                    response_sender,
                    initialization_sender,
                );
            })
            .map_err(MuntError::ThreadSpawn)?;

        match initialization_receiver.receive() {
            Ok(Ok(resource_bindings)) => Ok(Self {
                command_sender,
                response_receiver,
                join_handle: Some(join_handle),
                midi_buffer: Some(Vec::with_capacity(MAX_MIDI_BUFFER_SIZE)),
                audio_buffer: Some(Vec::with_capacity(MAX_AUDIO_BUFFER_SIZE)),
                pending_audio: silent_queue(),
                render_pending: false,
                prepared_frontend: None,
                resource_bindings,
                response_timeout: RESPONSE_TIMEOUT,
            }),
            Ok(Err(error)) => {
                let _ = join_handle.join();
                Err(error)
            }
            Err(_) => {
                let _ = join_handle.join();
                Err(MuntError::InitializationThreadExited)
            }
        }
    }

    /// Returns exact identities for the loaded control and PCM ROMs.
    pub fn resource_bindings(&self) -> &[ResourceBinding] {
        &self.resource_bindings
    }

    /// Mixes the frames of `output` and orders the render of as many new frames.
    ///
    /// The render takes the MIDI bytes of `fill`. An empty `output` has no effect.
    pub fn exchange(
        &mut self,
        volume: f32,
        output: &mut [f32],
        fill: impl FnOnce(&mut [u8]) -> usize,
    ) {
        if output.is_empty() || self.complete_render().is_err() {
            return;
        }
        let (Some(mut midi), Some(audio)) = (self.midi_buffer.take(), self.audio_buffer.take())
        else {
            return;
        };
        midi.resize(MAX_MIDI_BUFFER_SIZE, 0);
        let midi_length = fill(&mut midi).min(MAX_MIDI_BUFFER_SIZE);
        midi.truncate(midi_length);
        let command = MuntCommand::Render {
            midi,
            audio,
            frames: output.len() / CHANNELS,
        };
        if self.command_sender.send(command).is_err() {
            return;
        }
        self.render_pending = true;
        if self.pending_audio.len() < output.len() && self.complete_render().is_err() {
            return;
        }
        let count = output.len().min(self.pending_audio.len());
        for (target, sample) in output.iter_mut().zip(self.pending_audio.drain(..count)) {
            *target += sample * volume;
        }
    }

    /// Captures the actor after all earlier render commands complete.
    pub fn capture_state(&mut self) -> Result<MuntActorState, MuntError> {
        if self.prepared_frontend.is_some() {
            return Err(MuntError::InvalidActorState(
                "capture requested during prepared restore".to_owned(),
            ));
        }
        self.complete_render()?;
        self.send(MuntCommand::Capture)?;
        let worker = match self.receive()? {
            MuntResponse::Captured(worker) => worker,
            _ => return Err(MuntError::UnexpectedResponse),
        };
        let midi_buffer = self
            .midi_buffer
            .as_ref()
            .ok_or_else(|| MuntError::InvalidActorState("MIDI buffer is in flight".to_owned()))?;
        Ok(MuntActorState {
            worker,
            pending_audio: self.pending_audio.clone(),
            midi_buffer: midi_buffer.clone(),
        })
    }

    /// Validates and stages a restore without changing active synth state.
    pub fn prepare_restore(&mut self, mut state: MuntActorState) -> Result<(), MuntError> {
        if self.prepared_frontend.is_some() {
            return Err(MuntError::InvalidActorState(
                "a restore is already prepared".to_owned(),
            ));
        }
        if state.pending_audio.len() != QUEUE_FRAMES * CHANNELS
            || state.midi_buffer.len() > MAX_MIDI_BUFFER_SIZE
        {
            return Err(MuntError::InvalidActorState(
                "frontend buffer length is invalid".to_owned(),
            ));
        }
        state
            .pending_audio
            .try_reserve_exact(MAX_AUDIO_BUFFER_SIZE - state.pending_audio.len())
            .map_err(|error| MuntError::InvalidActorState(error.to_string()))?;
        state
            .midi_buffer
            .try_reserve_exact(MAX_MIDI_BUFFER_SIZE - state.midi_buffer.len())
            .map_err(|error| MuntError::InvalidActorState(error.to_string()))?;
        self.complete_render()?;
        self.send(MuntCommand::PrepareRestore(state.worker))?;
        match self.receive()? {
            MuntResponse::RestorePrepared(Ok(())) => {
                self.prepared_frontend = Some((state.pending_audio, state.midi_buffer));
                Ok(())
            }
            MuntResponse::RestorePrepared(Err(message)) => {
                Err(MuntError::InvalidActorState(message))
            }
            _ => Err(MuntError::UnexpectedResponse),
        }
    }

    /// Commits the previously prepared restore.
    pub fn commit_restore(&mut self) -> Result<(), MuntError> {
        let Some((pending_audio, midi_buffer)) = self.prepared_frontend.take() else {
            return Err(MuntError::InvalidActorState(
                "no restore is prepared".to_owned(),
            ));
        };
        self.send(MuntCommand::CommitRestore)?;
        match self.receive()? {
            MuntResponse::RestoreCommitted => {
                self.pending_audio = pending_audio;
                self.midi_buffer = Some(midi_buffer);
                self.render_pending = false;
                Ok(())
            }
            _ => Err(MuntError::UnexpectedResponse),
        }
    }

    /// Aborts the previously prepared restore.
    pub fn abort_restore(&mut self) -> Result<(), MuntError> {
        if self.prepared_frontend.take().is_none() {
            return Ok(());
        }
        self.send(MuntCommand::AbortRestore)?;
        match self.receive()? {
            MuntResponse::RestoreAborted => Ok(()),
            _ => Err(MuntError::UnexpectedResponse),
        }
    }

    /// Resets the synth and streaming state to its initialized state.
    pub fn reset(&mut self) -> Result<(), MuntError> {
        if self.prepared_frontend.is_some() {
            return Err(MuntError::InvalidActorState(
                "reset requested during prepared restore".to_owned(),
            ));
        }
        self.complete_render()?;
        self.send(MuntCommand::Reset)?;
        match self.receive()? {
            MuntResponse::ResetComplete => {
                self.pending_audio.clear();
                self.pending_audio.resize(QUEUE_FRAMES * CHANNELS, 0.0);
                if let Some(midi_buffer) = &mut self.midi_buffer {
                    midi_buffer.clear();
                }
                Ok(())
            }
            _ => Err(MuntError::UnexpectedResponse),
        }
    }

    fn complete_render(&mut self) -> Result<(), MuntError> {
        if !self.render_pending {
            return Ok(());
        }
        match self.receive()? {
            MuntResponse::Rendered { midi, audio } => {
                self.midi_buffer = Some(midi);
                self.pending_audio.extend_from_slice(&audio);
                self.audio_buffer = Some(audio);
                self.render_pending = false;
                Ok(())
            }
            _ => Err(MuntError::UnexpectedResponse),
        }
    }

    fn send(&self, command: MuntCommand) -> Result<(), MuntError> {
        self.command_sender
            .send(command)
            .map_err(|_| MuntError::WorkerDisconnected)
    }

    fn receive(&self) -> Result<MuntResponse, MuntError> {
        self.response_receiver
            .receive_timeout(self.response_timeout)
            .map_err(|error| match error {
                ReceiveTimeoutError::Timeout => MuntError::WorkerTimeout,
                ReceiveTimeoutError::Disconnected => MuntError::WorkerDisconnected,
            })
    }
}

impl Drop for MuntActor {
    fn drop(&mut self) {
        let _ = self.command_sender.send(MuntCommand::Shutdown);
        if let Some(join_handle) = self.join_handle.take() {
            let _ = join_handle.join();
        }
    }
}

fn initialize_and_render(
    rom_directory: PathBuf,
    command_receiver: MailboxReceiver<MuntCommand>,
    response_sender: MailboxSender<MuntResponse>,
    initialization_sender: MailboxSender<Result<Vec<ResourceBinding>, MuntError>>,
) {
    let context = match MuntContext::new(&rom_directory) {
        Ok(context) => context,
        Err(error) => {
            let _ = initialization_sender.send(Err(MuntError::Context(error)));
            return;
        }
    };
    let native_rate = context.sample_rate();
    if native_rate == 0 {
        let _ = initialization_sender.send(Err(MuntError::InvalidSampleRate));
        return;
    }
    let resource_bindings = context.resource_bindings().to_vec();
    if initialization_sender.send(Ok(resource_bindings)).is_err() {
        return;
    }
    render_actor_main(context, native_rate, command_receiver, response_sender);
}

fn render_actor_main(
    mut context: MuntContext,
    native_rate: u32,
    command_receiver: MailboxReceiver<MuntCommand>,
    response_sender: MailboxSender<MuntResponse>,
) {
    let mut output_stream = OutputStream::new(native_rate);
    let mut prepared: Option<(MuntState, StereoMixerState)> = None;
    let initial_context_state = context.capture_state();

    while let Ok(command) = command_receiver.receive() {
        match command {
            MuntCommand::Render {
                midi,
                audio,
                frames,
            } => {
                if !answer_render(
                    &mut context,
                    &mut output_stream,
                    &response_sender,
                    midi,
                    audio,
                    frames,
                ) {
                    break;
                }
            }
            MuntCommand::Capture => {
                let state = MuntWorkerState {
                    context: context.capture_state(),
                    stream: output_stream.capture_state(),
                    native_rate,
                };
                if response_sender
                    .send(MuntResponse::Captured(Box::new(state)))
                    .is_err()
                {
                    break;
                }
            }
            MuntCommand::PrepareRestore(state) => {
                let mut state = *state;
                context.attach_resources(&mut state.context);
                let result = if state.native_rate != native_rate {
                    Err("MT-32 native sample rate differs".to_owned())
                } else if let Err(error) = state.context.validate_for_restore() {
                    Err(error)
                } else if let Err(error) = output_stream.validate_state(&state.stream) {
                    Err(error.to_string())
                } else {
                    prepared = Some((state.context, state.stream));
                    Ok(())
                };
                if response_sender
                    .send(MuntResponse::RestorePrepared(result))
                    .is_err()
                {
                    break;
                }
            }
            MuntCommand::CommitRestore => {
                if let Some((state, stream)) = prepared.take()
                    && output_stream.restore_state(stream).is_ok()
                {
                    context.restore_state(state);
                }
                if response_sender
                    .send(MuntResponse::RestoreCommitted)
                    .is_err()
                {
                    break;
                }
            }
            MuntCommand::AbortRestore => {
                prepared = None;
                if response_sender.send(MuntResponse::RestoreAborted).is_err() {
                    break;
                }
            }
            MuntCommand::Reset => {
                context.restore_state(initial_context_state.clone());
                output_stream = OutputStream::new(native_rate);
                prepared = None;
                if response_sender.send(MuntResponse::ResetComplete).is_err() {
                    break;
                }
            }
            MuntCommand::Shutdown => break,
        }
    }
}

/// Renders the output of a render command and sends it with the emptied MIDI buffer. Returns
/// false when the machine side is gone.
fn answer_render(
    context: &mut MuntContext,
    output_stream: &mut OutputStream,
    response_sender: &MailboxSender<MuntResponse>,
    mut midi: Vec<u8>,
    mut audio: Vec<f32>,
    frames: usize,
) -> bool {
    render_midi(context, output_stream, &mut midi, &mut audio, frames);
    response_sender
        .send(MuntResponse::Rendered { midi, audio })
        .is_ok()
}

/// Plays the MIDI bytes of `midi`, empties `midi` and fills `audio` with `frames` output
/// frames.
fn render_midi(
    context: &mut MuntContext,
    output_stream: &mut OutputStream,
    midi: &mut Vec<u8>,
    audio: &mut Vec<f32>,
    frames: usize,
) {
    context.parse_stream(midi);
    midi.clear();
    audio.clear();
    audio.resize(frames * CHANNELS, 0.0);
    output_stream.render(audio, |buffer, frames| context.render(buffer, frames));
}

/// Creates the queue of a new actor.
fn silent_queue() -> Vec<f32> {
    let mut queue = Vec::with_capacity(MAX_AUDIO_BUFFER_SIZE);
    queue.resize(QUEUE_FRAMES * CHANNELS, 0.0);
    queue
}

/// Converter from the native stream to an exact number of output frames.
///
/// Native frame `n` has the time `n / native rate` since the start of the output. A mixer with the
/// common delay converts the native frames to output frames.
struct OutputStream {
    mixer: StereoMixer,
    native_clock: Clock,
    /// Native frames of one pass.
    native_buffer: Vec<f32>,
}

impl OutputStream {
    /// Creates a stream of `native_rate` at the start of the output.
    fn new(native_rate: u32) -> Self {
        let native_clock = Clock::new(Rate::from_hertz(native_rate));
        Self {
            mixer: StereoMixer::default(),
            native_clock,
            native_buffer: Vec::with_capacity(most_native_frames(native_rate) * CHANNELS),
        }
    }

    /// Fills `audio` with output frames. `render_native` renders as many native frames as
    /// these output frames need.
    fn render(&mut self, audio: &mut [f32], mut render_native: impl FnMut(&mut [f32], u32)) {
        for pass in audio.chunks_mut(PASS_FRAMES * CHANNELS) {
            let start = self.mixer.next_block_start();
            let pass_frames = (pass.len() / CHANNELS) as u64;
            let end = OUTPUT_CLOCK.time(start.frame().saturating_add(pass_frames));
            let first_native_frame = self.native_clock.ticks_before(start);
            let native_frames = self
                .native_clock
                .ticks_before(end)
                .saturating_sub(first_native_frame) as usize;
            self.native_buffer.resize(native_frames * CHANNELS, 0.0);
            if native_frames > 0 {
                render_native(&mut self.native_buffer, native_frames as u32);
            }
            let mut source = SampleSource::new(
                self.native_clock.rate(),
                self.native_clock.time(first_native_frame),
            );
            self.mixer.open_block(end);
            let native = self.native_buffer.as_chunks::<CHANNELS>().0;
            source.write_stereo(&mut self.mixer, [1.0; 2], native);
            self.mixer.read(1.0, pass);
        }
    }

    /// Captures the state between two passes.
    fn capture_state(&self) -> StereoMixerState {
        self.mixer.capture_state()
    }

    /// Checks if `state` belongs to a stream with the same delay and has all frames read.
    fn validate_state(&self, state: &StereoMixerState) -> Result<(), StateValidationError> {
        self.mixer.validate_state(state)?;
        if state.unread_frames() > 0 {
            return Err(StateValidationError::new("output stream has unread frames"));
        }
        Ok(())
    }

    /// Replaces the state after its validation.
    fn restore_state(&mut self, state: StereoMixerState) -> Result<(), StateValidationError> {
        self.validate_state(&state)?;
        self.mixer.restore_state(state)
    }
}

/// Most native frames of one pass at `native_rate`.
fn most_native_frames(native_rate: u32) -> usize {
    let native_clock = Clock::new(Rate::from_hertz(native_rate));
    native_clock.ticks_until(OUTPUT_CLOCK.time(PASS_FRAMES as u64)) as usize
}

/// Errors returned by the MT-32 actor.
#[derive(Debug)]
pub enum MuntError {
    /// Failed to create or initialize the MT-32 context.
    Context(MuntContextError),
    /// The reported sample rate is zero.
    InvalidSampleRate,
    /// Failed to spawn the render actor.
    ThreadSpawn(std::io::Error),
    /// The render actor exited during initialization.
    InitializationThreadExited,
    /// The render actor disconnected unexpectedly.
    WorkerDisconnected,
    /// The render actor did not answer its barrier in time.
    WorkerTimeout,
    /// The render actor returned a response for another command.
    UnexpectedResponse,
    /// A capture or restore request violated actor state.
    InvalidActorState(String),
}

impl std::fmt::Display for MuntError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Context(error) => write!(formatter, "MT-32 initialization failed: {error}"),
            Self::InvalidSampleRate => formatter.write_str("MT-32 reported sample rate of 0"),
            Self::ThreadSpawn(error) => write!(formatter, "failed to spawn MT-32 actor: {error}"),
            Self::InitializationThreadExited => {
                formatter.write_str("MT-32 render actor exited during initialization")
            }
            Self::WorkerDisconnected => formatter.write_str("MT-32 render actor disconnected"),
            Self::WorkerTimeout => formatter.write_str("MT-32 render actor timed out"),
            Self::UnexpectedResponse => {
                formatter.write_str("MT-32 render actor returned an unexpected response")
            }
            Self::InvalidActorState(message) => write!(formatter, "invalid MT-32 state: {message}"),
        }
    }
}

impl std::error::Error for MuntError {}

#[cfg(test)]
mod tests {
    use std::f64::consts::TAU;

    use test_support::{
        allocation::count_allocations,
        encoded_state::overwrite_after,
        sound::{ANALYSIS_FRAMES, measure_aliasing, measure_tone, rise_frame},
    };

    use super::*;
    use crate::context::tests::{
        DEVICE_ID, REVERB_ADDRESS, data_set, note_offs, note_ons, test_context,
    };

    fn create_actor(
        command_sender: MailboxSender<MuntCommand>,
        response_receiver: MailboxReceiver<MuntResponse>,
        response_timeout: Duration,
    ) -> MuntActor {
        MuntActor {
            command_sender,
            response_receiver,
            join_handle: None,
            midi_buffer: Some(Vec::with_capacity(MAX_MIDI_BUFFER_SIZE)),
            audio_buffer: Some(Vec::with_capacity(MAX_AUDIO_BUFFER_SIZE)),
            pending_audio: silent_queue(),
            render_pending: false,
            prepared_frontend: None,
            resource_bindings: Vec::new(),
            response_timeout,
        }
    }

    #[test]
    fn capture_reports_worker_timeout() {
        let (command_sender, _command_receiver) = mailbox(MAILBOX_CAPACITY);
        let (_response_sender, response_receiver) = mailbox(MAILBOX_CAPACITY);
        let mut actor = create_actor(command_sender, response_receiver, Duration::from_millis(1));

        assert!(matches!(
            actor.capture_state(),
            Err(MuntError::WorkerTimeout)
        ));
    }

    #[test]
    fn capture_reports_worker_disconnect() {
        let (command_sender, _command_receiver) = mailbox(MAILBOX_CAPACITY);
        let (response_sender, response_receiver) = mailbox(MAILBOX_CAPACITY);
        drop(response_sender);
        let mut actor = create_actor(command_sender, response_receiver, RESPONSE_TIMEOUT);

        assert!(matches!(
            actor.capture_state(),
            Err(MuntError::WorkerDisconnected)
        ));
    }

    /// Starts an actor whose worker numbers the rendered values from 1 on.
    fn start_counting_actor() -> MuntActor {
        let (command_sender, command_receiver) = mailbox(MAILBOX_CAPACITY);
        let (response_sender, response_receiver) = mailbox(MAILBOX_CAPACITY);
        let join_handle = thread::spawn(move || {
            let mut value = 0;
            while let Ok(MuntCommand::Render {
                mut midi,
                mut audio,
                frames,
            }) = command_receiver.receive()
            {
                midi.clear();
                audio.clear();
                audio.extend((0..frames * CHANNELS).map(|_| {
                    value += 1;
                    value as f32
                }));
                if response_sender
                    .send(MuntResponse::Rendered { midi, audio })
                    .is_err()
                {
                    break;
                }
            }
        });
        let mut actor = create_actor(command_sender, response_receiver, RESPONSE_TIMEOUT);
        actor.join_handle = Some(join_handle);
        actor
    }

    #[test]
    fn exchanges_of_any_size_lose_no_frame() {
        let mut actor = start_counting_actor();
        let mut mixed = Vec::new();
        let mut fills = 0;
        let sizes = [240, 239, 0, 1, 7, 241, 480, 5_000, 0, 240];
        for frames in sizes.into_iter().cycle().take(100) {
            let mut output = vec![0.0; frames * CHANNELS];
            actor.exchange(1.0, &mut output, |_| {
                fills += 1;
                0
            });
            mixed.extend(output);
        }
        assert_eq!(fills, 80, "an empty exchange takes no MIDI bytes");
        let silence = QUEUE_FRAMES * CHANNELS;
        assert!(mixed[..silence].iter().all(|sample| *sample == 0.0));
        for (index, sample) in mixed[silence..].iter().enumerate() {
            assert_eq!(*sample, (index + 1) as f32);
        }
    }

    /// Frequency of the test tone. The analyzed output holds a whole number of its periods.
    const TONE_HERTZ: f64 = 48_000.0 / ANALYSIS_FRAMES as f64 * 341.0;
    /// Native rates of the MT-32 and of the SC-55 models.
    const NATIVE_RATES: [u32; 3] = [32_000, 64_000, 66_207];

    /// Output stream of a native tone on the left and a constant level on the right channel.
    struct ToneStream {
        stream: OutputStream,
        native_rate: u32,
        /// Rendered native frames.
        native_frames: u64,
    }

    impl ToneStream {
        /// Creates a stream at the start of the output.
        fn new(native_rate: u32) -> Self {
            Self {
                stream: OutputStream::new(native_rate),
                native_rate,
                native_frames: 0,
            }
        }

        /// Renders outputs of `sizes` and returns them in one piece.
        fn render(&mut self, sizes: &[usize]) -> Vec<f32> {
            let mut output = Vec::new();
            for frames in sizes {
                let mut audio = vec![0.0; frames * CHANNELS];
                self.stream.render(&mut audio, |buffer, frames| {
                    assert_eq!(buffer.len(), frames as usize * CHANNELS);
                    for frame in buffer.as_chunks_mut::<CHANNELS>().0 {
                        let time = self.native_frames as f64 / f64::from(self.native_rate);
                        *frame = [(time * TONE_HERTZ * TAU).sin() as f32 * 0.5, 0.25];
                        self.native_frames += 1;
                    }
                });
                output.extend(audio);
            }
            output
        }

        /// Continues the stream from an encoded copy of its state.
        fn restored(&self) -> Self {
            let encoded = save_state::encode_runtime_state(&self.stream.capture_state());
            let mut stream = OutputStream::new(self.native_rate);
            stream
                .restore_state(save_state::decode_runtime_state(&encoded, 1 << 20).unwrap())
                .unwrap();
            Self { stream, ..*self }
        }
    }

    #[test]
    fn native_frames_follow_the_output_frames() {
        let sizes: Vec<usize> = [240, 239, 0, 1, 7, 1_000, 241, 5_000]
            .into_iter()
            .cycle()
            .take(3_000)
            .collect();
        let frames: usize = sizes.iter().sum();
        for native_rate in NATIVE_RATES {
            let mut split = ToneStream::new(native_rate);
            let output = split.render(&sizes);
            assert_eq!(output.len(), frames * CHANNELS);
            let expected = (frames as u64 * u64::from(native_rate)).div_ceil(48_000);
            assert_eq!(split.native_frames, expected);
            assert_eq!(output, ToneStream::new(native_rate).render(&[frames]));
        }
    }

    #[test]
    fn tone_has_the_common_delay_and_full_level() {
        const DELAY: usize = 47;
        for native_rate in NATIVE_RATES {
            let output = ToneStream::new(native_rate).render(&[240; 100]);
            let (left, right): (Vec<f32>, Vec<f32>) = output
                .as_chunks::<CHANNELS>()
                .0
                .iter()
                .map(|[left, right]| (*left, *right))
                .unzip();
            let tone = measure_tone(&left, TONE_HERTZ, 0.5, DELAY);
            assert!(tone.gain.abs() < 0.01, "{native_rate} Hz: {tone:?}");
            assert!(
                (tone.delay - DELAY as f64).abs() < 1e-3,
                "{native_rate} Hz: {tone:?}"
            );
            assert!(measure_aliasing(&left, &[TONE_HERTZ]) < -85.0);
            // The level of a native frame starts half of a native period before its time.
            let rise = rise_frame(&right, 0.25, DELAY) + 24_000.0 / f64::from(native_rate);
            assert!(rise.abs() < 0.01, "{native_rate} Hz: {rise}");
        }
    }

    #[test]
    fn encoded_state_continues_bit_identically() {
        let sizes = [240, 7, 1_000, 239];
        for native_rate in NATIVE_RATES {
            let mut stream = ToneStream::new(native_rate);
            stream.render(&sizes);
            let mut restored = stream.restored();
            let expected = stream.render(&sizes);
            assert!(expected.iter().any(|level| level.abs() > 0.4));
            assert_eq!(restored.render(&sizes), expected);
        }
    }

    #[test]
    fn invalid_states_are_rejected() {
        const END_FRAME: u64 = 12_345;
        let mut mixer = StereoMixer::default();
        mixer.open_block(OUTPUT_CLOCK.time(END_FRAME));
        mixer.read(1.0, &mut [0.0; 2 * CHANNELS]);
        let unread = mixer.capture_state();
        // The unread frames follow the next frame and the block number.
        let mut encoded = save_state::encode_runtime_state(&unread);
        let pattern = [END_FRAME.to_le_bytes(), 1_u64.to_le_bytes()].concat();
        overwrite_after(&mut encoded, &pattern, pattern.len(), &0_u64.to_le_bytes());
        let short_history = save_state::decode_runtime_state(&encoded, 1 << 20).unwrap();

        let mut target = ToneStream::new(32_000);
        let mut untouched = ToneStream::new(32_000);
        target.render(&[300]);
        untouched.render(&[300]);
        let valid = target.stream.capture_state();
        for state in [unread, short_history] {
            assert!(target.stream.validate_state(&state).is_err());
            assert!(target.stream.restore_state(state).is_err());
            assert_eq!(target.stream.capture_state(), valid);
        }
        assert_eq!(target.render(&[500]), untouched.render(&[500]));
    }

    /// Requests the kernel of the native rate in the mixer of `stream` and keeps the state of the stream.
    fn request_kernel(stream: &mut OutputStream) {
        let start = stream.capture_state();
        stream.render(&mut [0.0; PASS_FRAMES * CHANNELS], |buffer, _| {
            buffer.fill(0.0)
        });
        stream.restore_state(start).unwrap();
    }

    #[test]
    fn renders_make_no_allocation() {
        let sizes = [1, 7, 239, 240, 241, 1_000, 0, 5_000];
        let mut audio = vec![0.0; 5_000 * CHANNELS];
        let mut render = |stream: &mut OutputStream| {
            for frames in sizes {
                stream.render(&mut audio[..frames * CHANNELS], |buffer, _| {
                    buffer.fill(0.5)
                });
            }
        };
        for native_rate in NATIVE_RATES {
            let mut stream = ToneStream::new(native_rate);
            request_kernel(&mut stream.stream);
            let (allocations, ()) = count_allocations(|| render(&mut stream.stream));
            assert_eq!(allocations, 0, "{native_rate} Hz: first renders");
            let mut restored = stream.restored();
            request_kernel(&mut restored.stream);
            let (allocations, ()) = count_allocations(|| render(&mut restored.stream));
            assert_eq!(allocations, 0, "{native_rate} Hz: renders after a restore");
        }
    }

    /// MIDI messages that start notes, switch the reverb mode and stop the notes.
    fn test_messages() -> [Vec<u8>; 5] {
        [
            note_ons(60, 3),
            data_set(DEVICE_ID, REVERB_ADDRESS, &[3, 5, 7]),
            Vec::new(),
            data_set(DEVICE_ID, REVERB_ADDRESS, &[1, 6, 7]),
            note_offs(60, 3),
        ]
    }

    #[test]
    fn worker_renders_make_no_allocation() {
        let mut context = test_context();
        let mut stream = OutputStream::new(context.sample_rate());
        request_kernel(&mut stream);
        let mut midi = Vec::with_capacity(MAX_MIDI_BUFFER_SIZE);
        let mut audio = Vec::with_capacity(MAX_AUDIO_BUFFER_SIZE);
        let messages = test_messages();
        let mut peak = 0.0f32;
        let (allocations, ()) = count_allocations(|| {
            for message in &messages {
                for frames in [800, 1, 2_000, 799] {
                    midi.extend_from_slice(message);
                    render_midi(&mut context, &mut stream, &mut midi, &mut audio, frames);
                    peak = audio.iter().fold(peak, |peak, level| peak.max(level.abs()));
                }
            }
        });
        assert_eq!(allocations, 0);
        assert!(peak > 0.01, "peak level {peak}");
    }

    #[test]
    fn exchanges_make_no_allocation() {
        let (command_sender, command_receiver) = mailbox(MAILBOX_CAPACITY);
        let (response_sender, response_receiver) = mailbox(MAILBOX_CAPACITY);
        let (ready_sender, ready_receiver) = mailbox(1);
        let worker = thread::spawn(move || {
            let mut context = test_context();
            let mut stream = OutputStream::new(context.sample_rate());
            request_kernel(&mut stream);
            ready_sender.send(()).unwrap();
            count_allocations(|| {
                while let Ok(MuntCommand::Render {
                    midi,
                    audio,
                    frames,
                }) = command_receiver.receive()
                {
                    if !answer_render(
                        &mut context,
                        &mut stream,
                        &response_sender,
                        midi,
                        audio,
                        frames,
                    ) {
                        break;
                    }
                }
            })
            .0
        });
        ready_receiver.receive().unwrap();
        let mut actor = create_actor(command_sender, response_receiver, RESPONSE_TIMEOUT);
        let messages = test_messages();
        let mut output = vec![0.0; 2_000 * CHANNELS];
        let mut peak = 0.0f32;
        let (allocations, ()) = count_allocations(|| {
            for message in &messages {
                for frames in [800, 1, 2_000, 799] {
                    let output = &mut output[..frames * CHANNELS];
                    output.fill(0.0);
                    actor.exchange(1.0, output, |buffer| {
                        buffer[..message.len()].copy_from_slice(message);
                        message.len()
                    });
                    peak = output
                        .iter()
                        .fold(peak, |peak, level| peak.max(level.abs()));
                }
            }
        });
        drop(actor);
        assert_eq!(allocations, 0, "machine thread");
        assert_eq!(worker.join().unwrap(), 0, "render thread");
        assert!(peak > 0.01, "peak level {peak}");
    }
}

#[test]
fn actor_snapshot_keeps_worker_state_off_the_stack() {
    assert!(size_of::<MuntActorState>() <= 128);
}
