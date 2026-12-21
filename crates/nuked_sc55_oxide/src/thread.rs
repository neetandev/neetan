/*
 * Copyright (C) 2021, 2024 nukeykt
 *
 * This file is part of Nuked-SC55.
 *
 * This program is free software; you can redistribute it and/or
 * modify it under the terms of the GNU General Public License
 * as published by the Free Software Foundation; either version 2
 * of the License, or (at your option) any later version.
 *
 * This program is distributed in the hope that it will be useful,
 * but WITHOUT ANY WARRANTY; without even the implied warranty of
 * MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE.  See the
 * GNU General Public License for more details.
 */

//! SC-55 render actor and transactional state barriers.

use std::{
    path::{Path, PathBuf},
    sync::mpsc::{self, Receiver, SyncSender},
    thread::{self, JoinHandle},
    time::Duration,
};

use resampler::{Attenuation, Latency, ResamplerFir, ResamplerFirState};
use save_state::ResourceBinding;

use crate::{context::Sc55Context, state::Sc55State};

const OUTPUT_RATE: u32 = 48_000;
/// Output frames in the queue and in the running render together. The module lags the
/// machine by this time.
const QUEUE_FRAMES: usize = 240;
/// Most output frames that one pass of the resampler makes.
const PASS_FRAMES: usize = 240;
const RESPONSE_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_MIDI_BUFFER_SIZE: usize = 32768;
const MAX_AUDIO_BUFFER_SIZE: usize = 8192;
const CHANNELS: usize = 2;

/// Complete mutable state owned by the SC-55 render actor.
#[derive(Clone)]
pub struct Sc55WorkerState {
    context: Sc55State,
    resampler: ResamplerFirState,
    native_rate: u32,
}

/// Complete SC-55 actor state including the machine-side queue and MIDI buffer.
#[derive(Clone)]
pub struct Sc55ActorState {
    worker: Box<Sc55WorkerState>,
    pending_audio: Vec<f32>,
    midi_buffer: Vec<u8>,
}

crate::impl_state_codec!(Sc55WorkerState {
    context,
    resampler,
    native_rate,
});

save_state::impl_boxed_state_decode!(Sc55WorkerState);

crate::impl_state_codec!(Sc55ActorState {
    worker,
    pending_audio,
    midi_buffer,
});

enum Sc55Command {
    Render {
        midi: Vec<u8>,
        audio: Vec<f32>,
        frames: usize,
    },
    Capture,
    PrepareRestore(Box<Sc55WorkerState>),
    CommitRestore,
    AbortRestore,
    Reset,
    Shutdown,
}

enum Sc55Response {
    Rendered { midi: Vec<u8>, audio: Vec<f32> },
    Captured(Box<Sc55WorkerState>),
    RestorePrepared(Result<(), String>),
    RestoreCommitted,
    RestoreAborted,
    ResetComplete,
}

/// Machine-side handle for the SC-55 render actor.
pub struct Sc55Actor {
    command_sender: SyncSender<Sc55Command>,
    response_receiver: Receiver<Sc55Response>,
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

impl Sc55Actor {
    /// Starts the SC-55 actor and loads its ROM resources.
    pub fn start(rom_directory: &Path) -> Result<Self, Sc55Error> {
        let (command_sender, command_receiver) = mpsc::sync_channel(2);
        let (response_sender, response_receiver) = mpsc::sync_channel(2);
        let (initialization_sender, initialization_receiver) = mpsc::sync_channel(1);
        let rom_directory = rom_directory.to_owned();

        let join_handle = thread::Builder::new()
            .name("sc55-render".into())
            .spawn(move || {
                // Initialize here so the large synth state uses the worker stack.
                initialize_and_render(
                    rom_directory,
                    command_receiver,
                    response_sender,
                    initialization_sender,
                );
            })
            .map_err(Sc55Error::ThreadSpawn)?;

        match initialization_receiver.recv() {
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
                Err(Sc55Error::InitializationThreadExited)
            }
        }
    }

    /// Returns exact identities for the loaded SC-55 ROM set.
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
        let command = Sc55Command::Render {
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
    pub fn capture_state(&mut self) -> Result<Sc55ActorState, Sc55Error> {
        if self.prepared_frontend.is_some() {
            return Err(Sc55Error::InvalidActorState(
                "capture requested during prepared restore".to_owned(),
            ));
        }
        self.complete_render()?;
        self.send(Sc55Command::Capture)?;
        let worker = match self.receive()? {
            Sc55Response::Captured(worker) => worker,
            _ => return Err(Sc55Error::UnexpectedResponse),
        };
        let midi_buffer = self
            .midi_buffer
            .as_ref()
            .ok_or_else(|| Sc55Error::InvalidActorState("MIDI buffer is in flight".to_owned()))?;
        Ok(Sc55ActorState {
            worker,
            pending_audio: self.pending_audio.clone(),
            midi_buffer: midi_buffer.clone(),
        })
    }

    /// Validates and stages a restore without changing active synth state.
    pub fn prepare_restore(&mut self, mut state: Sc55ActorState) -> Result<(), Sc55Error> {
        if self.prepared_frontend.is_some() {
            return Err(Sc55Error::InvalidActorState(
                "a restore is already prepared".to_owned(),
            ));
        }
        if state.pending_audio.len() != QUEUE_FRAMES * CHANNELS
            || state.midi_buffer.len() > MAX_MIDI_BUFFER_SIZE
        {
            return Err(Sc55Error::InvalidActorState(
                "frontend buffer length is invalid".to_owned(),
            ));
        }
        state
            .pending_audio
            .try_reserve_exact(MAX_AUDIO_BUFFER_SIZE - state.pending_audio.len())
            .map_err(|error| Sc55Error::InvalidActorState(error.to_string()))?;
        state
            .midi_buffer
            .try_reserve_exact(MAX_MIDI_BUFFER_SIZE - state.midi_buffer.len())
            .map_err(|error| Sc55Error::InvalidActorState(error.to_string()))?;
        self.complete_render()?;
        self.send(Sc55Command::PrepareRestore(state.worker))?;
        match self.receive()? {
            Sc55Response::RestorePrepared(Ok(())) => {
                self.prepared_frontend = Some((state.pending_audio, state.midi_buffer));
                Ok(())
            }
            Sc55Response::RestorePrepared(Err(message)) => {
                Err(Sc55Error::InvalidActorState(message))
            }
            _ => Err(Sc55Error::UnexpectedResponse),
        }
    }

    /// Commits the previously prepared restore.
    pub fn commit_restore(&mut self) -> Result<(), Sc55Error> {
        let Some((pending_audio, midi_buffer)) = self.prepared_frontend.take() else {
            return Err(Sc55Error::InvalidActorState(
                "no restore is prepared".to_owned(),
            ));
        };
        self.send(Sc55Command::CommitRestore)?;
        match self.receive()? {
            Sc55Response::RestoreCommitted => {
                self.pending_audio = pending_audio;
                self.midi_buffer = Some(midi_buffer);
                self.render_pending = false;
                Ok(())
            }
            _ => Err(Sc55Error::UnexpectedResponse),
        }
    }

    /// Aborts the previously prepared restore.
    pub fn abort_restore(&mut self) -> Result<(), Sc55Error> {
        if self.prepared_frontend.take().is_none() {
            return Ok(());
        }
        self.send(Sc55Command::AbortRestore)?;
        match self.receive()? {
            Sc55Response::RestoreAborted => Ok(()),
            _ => Err(Sc55Error::UnexpectedResponse),
        }
    }

    /// Resets the synth and streaming state to its initialized state.
    pub fn reset(&mut self) -> Result<(), Sc55Error> {
        if self.prepared_frontend.is_some() {
            return Err(Sc55Error::InvalidActorState(
                "reset requested during prepared restore".to_owned(),
            ));
        }
        self.complete_render()?;
        self.send(Sc55Command::Reset)?;
        match self.receive()? {
            Sc55Response::ResetComplete => {
                self.pending_audio.clear();
                self.pending_audio.resize(QUEUE_FRAMES * CHANNELS, 0.0);
                if let Some(midi_buffer) = &mut self.midi_buffer {
                    midi_buffer.clear();
                }
                Ok(())
            }
            _ => Err(Sc55Error::UnexpectedResponse),
        }
    }

    fn complete_render(&mut self) -> Result<(), Sc55Error> {
        if !self.render_pending {
            return Ok(());
        }
        match self.receive()? {
            Sc55Response::Rendered { midi, audio } => {
                self.midi_buffer = Some(midi);
                self.pending_audio.extend_from_slice(&audio);
                self.audio_buffer = Some(audio);
                self.render_pending = false;
                Ok(())
            }
            _ => Err(Sc55Error::UnexpectedResponse),
        }
    }

    fn send(&self, command: Sc55Command) -> Result<(), Sc55Error> {
        self.command_sender
            .send(command)
            .map_err(|_| Sc55Error::WorkerDisconnected)
    }

    fn receive(&self) -> Result<Sc55Response, Sc55Error> {
        self.response_receiver
            .recv_timeout(self.response_timeout)
            .map_err(|error| match error {
                mpsc::RecvTimeoutError::Timeout => Sc55Error::WorkerTimeout,
                mpsc::RecvTimeoutError::Disconnected => Sc55Error::WorkerDisconnected,
            })
    }
}

impl Drop for Sc55Actor {
    fn drop(&mut self) {
        let _ = self.command_sender.send(Sc55Command::Shutdown);
        if let Some(join_handle) = self.join_handle.take() {
            let _ = join_handle.join();
        }
    }
}

fn initialize_and_render(
    rom_directory: PathBuf,
    command_receiver: Receiver<Sc55Command>,
    response_sender: SyncSender<Sc55Response>,
    initialization_sender: SyncSender<Result<Vec<ResourceBinding>, Sc55Error>>,
) {
    let context = match Sc55Context::new(&rom_directory) {
        Ok(context) => context,
        Err(error) => {
            let _ = initialization_sender.send(Err(Sc55Error::Context(error)));
            return;
        }
    };
    let native_rate = context.sample_rate();
    if native_rate == 0 {
        let _ = initialization_sender.send(Err(Sc55Error::InvalidSampleRate));
        return;
    }
    let resource_bindings = context.resource_bindings().to_vec();
    if initialization_sender.send(Ok(resource_bindings)).is_err() {
        return;
    }
    render_actor_main(context, native_rate, command_receiver, response_sender);
}

fn render_actor_main(
    mut context: Sc55Context,
    native_rate: u32,
    command_receiver: Receiver<Sc55Command>,
    response_sender: SyncSender<Sc55Response>,
) {
    let mut output_stream = OutputStream::new(native_rate);
    let mut prepared: Option<(Sc55State, ResamplerFir)> = None;
    let initial_context_state = context.capture_state();

    while let Ok(command) = command_receiver.recv() {
        match command {
            Sc55Command::Render {
                mut midi,
                mut audio,
                frames,
            } => {
                for byte in midi.iter().copied() {
                    context.post_midi(byte);
                }
                midi.clear();
                audio.clear();
                audio.resize(frames * CHANNELS, 0.0);
                output_stream.render(&mut audio, |buffer| context.render(buffer));
                if response_sender
                    .send(Sc55Response::Rendered { midi, audio })
                    .is_err()
                {
                    break;
                }
            }
            Sc55Command::Capture => {
                let state = Sc55WorkerState {
                    context: context.capture_state(),
                    resampler: output_stream.resampler.capture_state(),
                    native_rate,
                };
                if response_sender
                    .send(Sc55Response::Captured(Box::new(state)))
                    .is_err()
                {
                    break;
                }
            }
            Sc55Command::PrepareRestore(state) => {
                let mut state = *state;
                context.attach_resources(&mut state.context);
                let result = if state.native_rate != native_rate {
                    Err("SC-55 native sample rate differs".to_owned())
                } else if let Err(error) = state.context.validate_for_restore() {
                    Err(error)
                } else {
                    let mut candidate_resampler = new_resampler(native_rate);
                    match candidate_resampler.restore_state(state.resampler) {
                        Ok(()) => {
                            prepared = Some((state.context, candidate_resampler));
                            Ok(())
                        }
                        Err(error) => Err(error.to_string()),
                    }
                };
                if response_sender
                    .send(Sc55Response::RestorePrepared(result))
                    .is_err()
                {
                    break;
                }
            }
            Sc55Command::CommitRestore => {
                if let Some((state, candidate_resampler)) = prepared.take() {
                    context.restore_state(state);
                    output_stream.resampler = candidate_resampler;
                }
                if response_sender
                    .send(Sc55Response::RestoreCommitted)
                    .is_err()
                {
                    break;
                }
            }
            Sc55Command::AbortRestore => {
                prepared = None;
                if response_sender.send(Sc55Response::RestoreAborted).is_err() {
                    break;
                }
            }
            Sc55Command::Reset => {
                context.restore_state(initial_context_state.clone());
                output_stream.resampler = new_resampler(native_rate);
                prepared = None;
                if response_sender.send(Sc55Response::ResetComplete).is_err() {
                    break;
                }
            }
            Sc55Command::Shutdown => break,
        }
    }
}

/// Creates the queue of a new actor.
fn silent_queue() -> Vec<f32> {
    let mut queue = Vec::with_capacity(MAX_AUDIO_BUFFER_SIZE);
    queue.resize(QUEUE_FRAMES * CHANNELS, 0.0);
    queue
}

/// Converter from the native stream to an exact number of output frames.
struct OutputStream {
    resampler: ResamplerFir,
    native_buffer: Vec<f32>,
}

impl OutputStream {
    fn new(native_rate: u32) -> Self {
        Self {
            resampler: new_resampler(native_rate),
            native_buffer: Vec::new(),
        }
    }

    /// Fills `audio` with output frames. `render_native` fills its buffer with the native
    /// frames that these output frames need.
    fn render(&mut self, audio: &mut [f32], mut render_native: impl FnMut(&mut [f32])) {
        for pass in audio.chunks_mut(PASS_FRAMES * CHANNELS) {
            let native_frames = self.resampler.required_input_frames(pass.len() / CHANNELS);
            self.native_buffer.resize(native_frames * CHANNELS, 0.0);
            render_native(&mut self.native_buffer);
            let result = self.resampler.resample(&self.native_buffer, pass);
            debug_assert_eq!(result.ok(), Some((self.native_buffer.len(), pass.len())));
        }
    }
}

fn new_resampler(native_rate: u32) -> ResamplerFir {
    let mut resampler = ResamplerFir::new_from_hz(
        CHANNELS,
        native_rate,
        OUTPUT_RATE,
        Latency::default(),
        Attenuation::default(),
    );
    resampler.prime();
    resampler
}

/// Errors returned by the SC-55 actor.
#[derive(Debug)]
pub enum Sc55Error {
    /// Failed to create or initialize the SC-55 context.
    Context(crate::context::Sc55ContextError),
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

impl std::fmt::Display for Sc55Error {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Context(error) => write!(formatter, "SC-55 initialization failed: {error}"),
            Self::InvalidSampleRate => formatter.write_str("SC-55 reported sample rate of 0"),
            Self::ThreadSpawn(error) => write!(formatter, "failed to spawn SC-55 actor: {error}"),
            Self::InitializationThreadExited => {
                formatter.write_str("SC-55 render actor exited during initialization")
            }
            Self::WorkerDisconnected => formatter.write_str("SC-55 render actor disconnected"),
            Self::WorkerTimeout => formatter.write_str("SC-55 render actor timed out"),
            Self::UnexpectedResponse => {
                formatter.write_str("SC-55 render actor returned an unexpected response")
            }
            Self::InvalidActorState(message) => write!(formatter, "invalid SC-55 state: {message}"),
        }
    }
}

impl std::error::Error for Sc55Error {}

#[cfg(test)]
mod tests {
    use super::*;

    fn create_actor(
        command_sender: SyncSender<Sc55Command>,
        response_receiver: Receiver<Sc55Response>,
        response_timeout: Duration,
    ) -> Sc55Actor {
        Sc55Actor {
            command_sender,
            response_receiver,
            join_handle: None,
            midi_buffer: Some(Vec::new()),
            audio_buffer: Some(Vec::new()),
            pending_audio: silent_queue(),
            render_pending: false,
            prepared_frontend: None,
            resource_bindings: Vec::new(),
            response_timeout,
        }
    }

    #[test]
    fn capture_reports_worker_timeout() {
        let (command_sender, _command_receiver) = mpsc::sync_channel(4);
        let (_response_sender, response_receiver) = mpsc::sync_channel(4);
        let mut actor = create_actor(command_sender, response_receiver, Duration::from_millis(1));

        assert!(matches!(
            actor.capture_state(),
            Err(Sc55Error::WorkerTimeout)
        ));
    }

    #[test]
    fn capture_reports_worker_disconnect() {
        let (command_sender, _command_receiver) = mpsc::sync_channel(4);
        let (response_sender, response_receiver) = mpsc::sync_channel(4);
        drop(response_sender);
        let mut actor = create_actor(command_sender, response_receiver, RESPONSE_TIMEOUT);

        assert!(matches!(
            actor.capture_state(),
            Err(Sc55Error::WorkerDisconnected)
        ));
    }

    /// Starts an actor whose worker numbers the rendered values from 1 on.
    fn start_counting_actor() -> Sc55Actor {
        let (command_sender, command_receiver) = mpsc::sync_channel(2);
        let (response_sender, response_receiver) = mpsc::sync_channel(2);
        let join_handle = thread::spawn(move || {
            let mut value = 0;
            while let Ok(Sc55Command::Render {
                mut midi,
                mut audio,
                frames,
            }) = command_receiver.recv()
            {
                midi.clear();
                audio.clear();
                audio.extend((0..frames * CHANNELS).map(|_| {
                    value += 1;
                    value as f32
                }));
                if response_sender
                    .send(Sc55Response::Rendered { midi, audio })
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

    /// Renders a native tone in outputs of `sizes` and returns the native frame count.
    fn render_tone(native_rate: u32, sizes: &[usize]) -> (Vec<f32>, u64) {
        let mut stream = OutputStream::new(native_rate);
        let mut native_count = 0;
        let mut output = Vec::new();
        for frames in sizes {
            let mut audio = vec![0.0; frames * CHANNELS];
            stream.render(&mut audio, |buffer| {
                for frame in buffer.as_chunks_mut::<CHANNELS>().0 {
                    let time = native_count as f64 / f64::from(native_rate);
                    frame.fill((time * 1_000.0 * std::f64::consts::TAU).sin() as f32);
                    native_count += 1;
                }
            });
            output.extend(audio);
        }
        (output, native_count)
    }

    #[test]
    fn native_frames_follow_the_output_frames() {
        let sizes: Vec<usize> = [240, 239, 0, 1, 7, 1_000]
            .into_iter()
            .cycle()
            .take(3_000)
            .collect();
        let frames: usize = sizes.iter().sum();
        for native_rate in [32_000, 64_000, 66_207] {
            let (output, native_count) = render_tone(native_rate, &sizes);
            assert_eq!(output.len(), frames * CHANNELS);
            let expected = frames as u64 * u64::from(native_rate) / u64::from(OUTPUT_RATE);
            assert!(native_count.abs_diff(expected) <= 2, "{native_count}");
            let (whole, _) = render_tone(native_rate, &[frames]);
            for (sample, expected) in output.iter().zip(&whole) {
                assert!((sample - expected).abs() < 1e-5, "{sample} {expected}");
            }
        }
    }
}

#[test]
fn actor_snapshot_keeps_worker_state_off_the_stack() {
    assert!(size_of::<Sc55ActorState>() <= 128);
}
