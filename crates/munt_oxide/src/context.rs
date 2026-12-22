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

use std::{
    fmt, fs,
    path::{Path, PathBuf},
};

use common::info;
use save_state::{ResourceBinding, ResourceBindingId, ResourceIdentity};

use crate::{
    rom_info::{self, PairType, RomInfo, RomType},
    state::{MuntState, SAMPLE_RATE},
};

const MAX_PARSED_MIDI_MESSAGES: usize = 32768;
const MAX_PARSED_SYSEX_BYTES: usize = 65536;

#[derive(Clone, Copy)]
enum ParsedMidiMessage {
    Short(u32),
    Sysex { start: usize, length: usize },
}

struct ParsedMidiScratch<'a> {
    messages: &'a mut Vec<ParsedMidiMessage>,
    sysex: &'a mut Vec<u8>,
}

pub(crate) struct MuntContext {
    state: MuntState,
    sample_rate: u32,
    resource_bindings: Vec<ResourceBinding>,
    parsed_messages: Vec<ParsedMidiMessage>,
    parsed_sysex: Vec<u8>,
}

impl MuntContext {
    pub(crate) fn new(rom_directory: &Path) -> Result<Self, MuntContextError> {
        let ((control_data, control_info), (pcm_data, pcm_info)) = find_rom_pair(rom_directory)?;

        let resource_bindings = vec![
            ResourceBinding {
                identifier: ResourceBindingId::new("mt32-control-rom").unwrap(),
                identity: ResourceIdentity::from_bytes(&control_data),
            },
            ResourceBinding {
                identifier: ResourceBindingId::new("mt32-pcm-rom").unwrap(),
                identity: ResourceIdentity::from_bytes(&pcm_data),
            },
        ];

        info!(
            "MT-32 ROMs identified: {} + {}",
            control_info.description, pcm_info.description
        );

        Self::open(
            &control_data,
            &pcm_data,
            control_info.short_name,
            resource_bindings,
        )
    }

    /// Opens a synth with the control ROM image of `control_rom_short_name` and the PCM ROM
    /// image.
    fn open(
        control_rom: &[u8],
        pcm_rom: &[u8],
        control_rom_short_name: &str,
        resource_bindings: Vec<ResourceBinding>,
    ) -> Result<Self, MuntContextError> {
        let mut state = MuntState::default();

        if !crate::synth::open(&mut state, control_rom, pcm_rom, control_rom_short_name) {
            return Err(MuntContextError::SynthOpenFailed(
                "synth::open returned false".to_string(),
            ));
        }

        let sample_rate = SAMPLE_RATE;

        info!("MT-32 synth opened successfully (munt_oxide, {sample_rate} Hz)");

        Ok(Self {
            state,
            sample_rate,
            resource_bindings,
            parsed_messages: Vec::with_capacity(MAX_PARSED_MIDI_MESSAGES),
            parsed_sysex: Vec::with_capacity(MAX_PARSED_SYSEX_BYTES),
        })
    }

    pub(crate) fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    pub(crate) fn resource_bindings(&self) -> &[ResourceBinding] {
        &self.resource_bindings
    }

    pub(crate) fn parse_stream(&mut self, data: &[u8]) {
        if data.is_empty() {
            return;
        }
        self.parsed_messages.clear();
        self.parsed_sysex.clear();
        let scratch = core::cell::RefCell::new(ParsedMidiScratch {
            messages: &mut self.parsed_messages,
            sysex: &mut self.parsed_sysex,
        });
        self.state.midi_stream_parser.parse_stream(
            data,
            &mut |message| {
                let mut scratch = scratch.borrow_mut();
                if scratch.messages.len() < MAX_PARSED_MIDI_MESSAGES {
                    scratch.messages.push(ParsedMidiMessage::Short(message));
                }
            },
            &mut |sysex| {
                let mut scratch = scratch.borrow_mut();
                if scratch.messages.len() >= MAX_PARSED_MIDI_MESSAGES
                    || sysex.len() > MAX_PARSED_SYSEX_BYTES - scratch.sysex.len()
                {
                    return;
                }
                let start = scratch.sysex.len();
                scratch.sysex.extend_from_slice(sysex);
                scratch.messages.push(ParsedMidiMessage::Sysex {
                    start,
                    length: sysex.len(),
                });
            },
            &mut |_realtime| {},
        );
        let state = &mut self.state;
        for &message in &self.parsed_messages {
            match message {
                ParsedMidiMessage::Short(message) => {
                    let _ = crate::synth::play_msg(state, message);
                }
                ParsedMidiMessage::Sysex { start, length } => {
                    let _ =
                        crate::synth::play_sysex(state, &self.parsed_sysex[start..start + length]);
                }
            }
        }
    }

    pub(crate) fn render(&mut self, output: &mut [f32], num_frames: u32) {
        crate::synth::render(&mut self.state, output, num_frames);
    }

    pub(crate) fn capture_state(&self) -> MuntState {
        self.state.clone()
    }

    pub(crate) fn attach_resources(&self, state: &mut MuntState) {
        state.attach_resources(&self.state);
    }

    pub(crate) fn restore_state(&mut self, mut state: MuntState) {
        state.attach_resources(&self.state);
        self.state = state;
    }
}

impl Drop for MuntContext {
    fn drop(&mut self) {
        crate::synth::close(&mut self.state);
    }
}

/// A ROM image with its identification.
type IdentifiedRom = (Vec<u8>, &'static RomInfo);

/// Returns whether `rom_directory` holds an MT-32 control ROM and PCM ROM.
pub fn rom_set_present(rom_directory: &Path) -> bool {
    find_rom_pair(rom_directory).is_ok()
}

/// Finds the control ROM and the PCM ROM in the `.rom` files of `rom_directory`.
///
/// A full image wins. Two matching halves form an image when the full image is absent.
fn find_rom_pair(rom_directory: &Path) -> Result<(IdentifiedRom, IdentifiedRom), MuntContextError> {
    if !rom_directory.is_dir() {
        return Err(MuntContextError::DirectoryNotFound(
            rom_directory.to_path_buf(),
        ));
    }

    let entries = fs::read_dir(rom_directory).map_err(|error| {
        MuntContextError::DirectoryReadFailed(rom_directory.to_path_buf(), error)
    })?;

    let mut control_rom: Option<IdentifiedRom> = None;
    let mut pcm_rom: Option<IdentifiedRom> = None;

    // Collect all identified partial ROMs for potential pairing.
    let mut partial_control_roms: Vec<IdentifiedRom> = Vec::new();
    let mut partial_pcm_roms: Vec<IdentifiedRom> = Vec::new();

    for entry in entries.flatten() {
        let path = entry.path();
        let is_rom = path
            .extension()
            .is_some_and(|extension| extension.eq_ignore_ascii_case("rom"));
        if !is_rom {
            continue;
        }

        let data = match fs::read(&path) {
            Ok(data) => data,
            Err(_) => continue,
        };

        let Some(info) = rom_info::get_rom_info(&data) else {
            continue;
        };

        match info.pair_type {
            PairType::Full => match info.rom_type {
                RomType::Control => {
                    if control_rom.is_none() {
                        control_rom = Some((data, info));
                    }
                }
                RomType::Pcm => {
                    if pcm_rom.is_none() {
                        pcm_rom = Some((data, info));
                    }
                }
            },
            _ => match info.rom_type {
                RomType::Control => {
                    partial_control_roms.push((data, info));
                }
                RomType::Pcm => {
                    partial_pcm_roms.push((data, info));
                }
            },
        }
    }

    // Try to assemble full ROMs from partial halves if we are missing a full one.
    if control_rom.is_none() {
        control_rom = try_merge_partials(&partial_control_roms);
    }
    if pcm_rom.is_none() {
        pcm_rom = try_merge_partials(&partial_pcm_roms);
    }

    let control = control_rom.ok_or(MuntContextError::NoRomsFound(rom_directory.to_path_buf()))?;
    let pcm = pcm_rom.ok_or(MuntContextError::NoRomsFound(rom_directory.to_path_buf()))?;
    Ok((control, pcm))
}

fn try_merge_partials(
    partials: &[(Vec<u8>, &'static RomInfo)],
) -> Option<(Vec<u8>, &'static RomInfo)> {
    for (i, (data_a, info_a)) in partials.iter().enumerate() {
        let Some(pair_index) = info_a.pair_rom_info_index else {
            continue;
        };
        for (data_b, info_b) in partials.iter().skip(i + 1) {
            let all = rom_info::get_all_rom_infos();
            if !std::ptr::eq(*info_b, &all[pair_index]) {
                continue;
            }
            let merged = merge_rom_pair(data_a, info_a, data_b, info_b);
            if let Some(merged_data) = merged {
                // After merging, identify the full ROM.
                if let Some(full_info) = rom_info::get_rom_info(&merged_data)
                    && full_info.pair_type == PairType::Full
                {
                    return Some((merged_data, full_info));
                }
            }
        }
    }
    None
}

fn merge_rom_pair(
    data_a: &[u8],
    info_a: &RomInfo,
    data_b: &[u8],
    info_b: &RomInfo,
) -> Option<Vec<u8>> {
    // Determine which is first/mux0 and which is second/mux1.
    let (first_data, second_data, first_info) = match (info_a.pair_type, info_b.pair_type) {
        (PairType::FirstHalf, PairType::SecondHalf) | (PairType::Mux0, PairType::Mux1) => {
            (data_a, data_b, info_a)
        }
        (PairType::SecondHalf, PairType::FirstHalf) | (PairType::Mux1, PairType::Mux0) => {
            (data_b, data_a, info_b)
        }
        _ => return None,
    };

    match first_info.pair_type {
        PairType::FirstHalf => {
            let mut merged = Vec::with_capacity(first_data.len() + second_data.len());
            merged.extend_from_slice(first_data);
            merged.extend_from_slice(second_data);
            Some(merged)
        }
        PairType::Mux0 => {
            let mut merged = vec![0u8; first_data.len() * 2];
            for (i, &byte) in first_data.iter().enumerate() {
                merged[i * 2] = byte;
            }
            for (i, &byte) in second_data.iter().enumerate() {
                merged[i * 2 + 1] = byte;
            }
            Some(merged)
        }
        _ => None,
    }
}

#[derive(Debug)]
pub enum MuntContextError {
    DirectoryNotFound(PathBuf),
    DirectoryReadFailed(PathBuf, std::io::Error),
    NoRomsFound(PathBuf),
    SynthOpenFailed(String),
}

impl fmt::Display for MuntContextError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::DirectoryNotFound(path) => {
                write!(f, "ROM directory not found: {}", path.display())
            }
            Self::DirectoryReadFailed(path, error) => {
                write!(
                    f,
                    "failed to read ROM directory {}: {error}",
                    path.display()
                )
            }
            Self::NoRomsFound(path) => {
                write!(f, "no MT-32 ROM files found in {}", path.display())
            }
            Self::SynthOpenFailed(reason) => {
                write!(f, "failed to open MT-32 synth: {reason}")
            }
        }
    }
}

impl std::error::Error for MuntContextError {}

#[cfg(test)]
pub(crate) mod tests {
    use test_support::allocation::count_allocations;

    use super::*;
    use crate::{
        state::CONTROL_ROM_SIZE,
        structures::{
            CommonParam, PaddedTimbre, PartialParam, SYSTEM_CHAN_ASSIGN_START_OFF,
            SYSTEM_MASTER_VOL_OFF, SYSTEM_RESERVE_SETTINGS_START_OFF, SYSTEM_REVERB_MODE_OFF,
            TimbreParam,
        },
    };

    /// Short name of the control ROM layout of the test ROMs.
    const TEST_CONTROL_ROM: &str = "ctrl_mt32_1_07";
    /// Size of the PCM ROM of an MT-32 in bytes.
    const TEST_PCM_ROM_SIZE: usize = 512 * 1024;
    /// Control ROM addresses of the four test timbres of bank A and of the rhythm bank.
    const TIMBRE_ADDRESSES_A: [usize; 4] = [0x1000, 0x1100, 0x1200, 0x1300];
    /// Control ROM addresses of the four test timbres of bank B.
    const TIMBRE_ADDRESSES_B: [usize; 4] = [0x4400, 0x4500, 0x4600, 0x4700];
    /// Partial structures 1 & 2 and 3 & 4 of the four test timbres.
    const TIMBRE_STRUCTURES: [(u8, u8); 4] = [(0, 0), (3, 5), (6, 10), (9, 2)];
    /// One partial of the test timbres with a sustained envelope.
    #[rustfmt::skip]
    const TEST_PARTIAL: [u8; PartialParam::SIZE] = [
        36, 50, 11, 1, 0, 0, 50, 7,
        2, 10, 1, 10, 20, 30, 40, 50, 60, 50, 50, 50,
        50, 10, 50,
        80, 10, 11, 64, 7, 50, 50, 1, 1, 10, 20, 30, 40, 50, 100, 80, 60, 70,
        100, 50, 64, 12, 64, 12, 1, 1, 5, 20, 30, 40, 30, 100, 90, 80, 90,
    ];
    /// Output frames of one render.
    const BLOCK_FRAMES: usize = 256;
    /// SysEx address of the patch temporary area of part 1.
    const PATCH_TEMP_ADDRESS: u32 = 0x03_0000;
    /// SysEx address of the rhythm setup of the first key.
    const RHYTHM_SETUP_ADDRESS: u32 = 0x03_0110;
    /// SysEx address of the timbre temporary area of part 1.
    const TIMBRE_TEMP_ADDRESS: u32 = 0x04_0000;
    /// SysEx address of the patch memory.
    const PATCH_MEMORY_ADDRESS: u32 = 0x05_0000;
    /// SysEx address of the timbre memory.
    const TIMBRE_MEMORY_ADDRESS: u32 = 0x08_0000;
    /// SysEx address of the system area.
    const SYSTEM_ADDRESS: u32 = 0x10_0000;
    /// SysEx address of the reverb mode, time and level.
    pub(crate) const REVERB_ADDRESS: u32 = system_address(SYSTEM_REVERB_MODE_OFF);
    /// SysEx address of the display.
    const DISPLAY_ADDRESS: u32 = 0x20_0000;
    /// SysEx address of the reset of all parameters.
    const RESET_ADDRESS: u32 = 0x7F_0000;
    /// SysEx address of the patch temporary area of the part of a channel.
    const CHANNEL_PATCH_ADDRESS: u32 = 0x00_0000;
    /// SysEx address of the timbre temporary area of the part of a channel.
    const CHANNEL_TIMBRE_ADDRESS: u32 = 0x02_0000;
    /// MIDI device ID of the MT-32 for SysEx messages of the whole device.
    pub(crate) const DEVICE_ID: u8 = 0x10;

    /// SysEx address of the system parameter at `offset`.
    const fn system_address(offset: usize) -> u32 {
        SYSTEM_ADDRESS + offset as u32
    }

    /// Timbre with four sounding partials of `structures`.
    fn test_timbre(structures: (u8, u8), variant: u8) -> [u8; TimbreParam::SIZE] {
        let mut timbre = [0; TimbreParam::SIZE];
        timbre[..10].copy_from_slice(b"TEST TONE ");
        timbre[10] = structures.0;
        timbre[11] = structures.1;
        timbre[12] = 0x0F;
        let partials = timbre[CommonParam::SIZE..]
            .as_chunks_mut::<{ PartialParam::SIZE }>()
            .0;
        for (partial_number, partial) in (0u8..).zip(partials) {
            partial.copy_from_slice(&TEST_PARTIAL);
            partial[4] = partial_number & 1;
            partial[5] = variant * 32 + partial_number * 7;
        }
        timbre
    }

    /// Writes `value` little endian at `address` of `rom`.
    fn write_word(rom: &mut [u8], address: usize, value: usize) {
        rom[address..address + 2].copy_from_slice(&(value as u16).to_le_bytes());
    }

    /// Control ROM of the `TEST_CONTROL_ROM` layout with the test timbres in every bank.
    fn test_control_rom() -> Vec<u8> {
        let map = crate::synth::get_control_rom_map(TEST_CONTROL_ROM).unwrap();
        let mut rom = vec![0; CONTROL_ROM_SIZE];
        for (variant, structures) in (0u8..).zip(TIMBRE_STRUCTURES) {
            let timbre = test_timbre(structures, variant);
            for address in [
                TIMBRE_ADDRESSES_A[variant as usize],
                TIMBRE_ADDRESSES_B[variant as usize],
            ] {
                rom[address..address + TimbreParam::SIZE].copy_from_slice(&timbre);
            }
        }
        for timbre_number in 0..64 {
            let variant = timbre_number % TIMBRE_STRUCTURES.len();
            write_word(
                &mut rom,
                map.timbre_a_map as usize + timbre_number * 2,
                TIMBRE_ADDRESSES_A[variant] - map.timbre_a_offset as usize,
            );
            write_word(
                &mut rom,
                map.timbre_b_map as usize + timbre_number * 2,
                TIMBRE_ADDRESSES_B[variant] - map.timbre_b_offset as usize,
            );
        }
        for timbre_number in 0..map.timbre_r_count as usize {
            write_word(
                &mut rom,
                map.timbre_r_map as usize + timbre_number * 2,
                TIMBRE_ADDRESSES_A[timbre_number % TIMBRE_STRUCTURES.len()],
            );
        }
        for wave in 0..map.pcm_count as usize {
            let address = map.pcm_table as usize + wave * 4;
            rom[address..address + 4].copy_from_slice(&[wave as u8, (wave as u8 & 1) << 7, 0, 64]);
        }
        let rhythm_count = map.rhythm_settings_count as usize;
        for key in 0..rhythm_count {
            let address = map.rhythm_settings as usize + key * 4;
            rom[address..address + 4].copy_from_slice(&[(key % 30) as u8, 100, 7, 1]);
        }
        let reserve = map.reserve_settings as usize;
        rom[reserve..reserve + 9].copy_from_slice(&[3, 10, 6, 4, 3, 0, 0, 0, 6]);
        let programs = map.program_settings as usize;
        rom[programs..programs + 8].copy_from_slice(&[0, 68, 48, 95, 78, 41, 3, 110]);
        let pans = map.pan_settings as usize;
        rom[pans..pans + 9].fill(7);
        rom
    }

    /// PCM ROM with noise.
    fn test_pcm_rom() -> Vec<u8> {
        let mut seed = 0x2545_F491_u32;
        (0..TEST_PCM_ROM_SIZE)
            .map(|_| {
                seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                (seed >> 24) as u8
            })
            .collect()
    }

    /// Context of the test ROMs.
    pub(crate) fn test_context() -> MuntContext {
        MuntContext::open(
            &test_control_rom(),
            &test_pcm_rom(),
            TEST_CONTROL_ROM,
            Vec::new(),
        )
        .unwrap()
    }

    /// Restores `context` from an encoded copy of its state.
    fn restore_encoded_state(context: &mut MuntContext) {
        let encoded = save_state::encode_runtime_state(&context.capture_state());
        let mut state: MuntState = save_state::decode_runtime_state(&encoded, 1 << 20).unwrap();
        context.attach_resources(&mut state);
        state.validate_for_restore().unwrap();
        context.restore_state(state);
    }

    /// SysEx message that writes `data` at the MT-32 address `address` of `device`.
    pub(crate) fn data_set(device: u8, address: u32, data: &[u8]) -> Vec<u8> {
        let address = [(address >> 16) as u8, (address >> 8) as u8, address as u8];
        let mut message = vec![0xF0, 0x41, device, 0x16, 0x12];
        message.extend_from_slice(&address);
        message.extend_from_slice(data);
        message.push(crate::synth::calc_sysex_checksum(&message[5..], 0));
        message.push(0xF7);
        message
    }

    /// Short messages that start `notes` keys from `first_key` on every melodic channel and on
    /// the rhythm channel.
    pub(crate) fn note_ons(first_key: u8, notes: u8) -> Vec<u8> {
        let mut midi = Vec::new();
        for channel in 1..=9 {
            for key in first_key..first_key + notes {
                midi.extend_from_slice(&[0x90 | channel, key, 100]);
            }
        }
        midi
    }

    /// Short messages that stop `notes` keys from `first_key` on every channel.
    pub(crate) fn note_offs(first_key: u8, notes: u8) -> Vec<u8> {
        let mut midi = Vec::new();
        for channel in 1..=9 {
            for key in first_key..first_key + notes {
                midi.extend_from_slice(&[0x80 | channel, key, 64]);
            }
        }
        midi
    }

    /// Returns the number of partials that sound.
    fn active_partials(context: &MuntContext) -> u32 {
        context.state.partial_count - context.state.partial_manager.inactive_partial_count
    }

    /// Plays every message of `messages` and renders `blocks_per_message` blocks after it.
    /// Returns the most sounding partials of all blocks and the peak level.
    fn play(
        context: &mut MuntContext,
        messages: &[Vec<u8>],
        blocks_per_message: usize,
        output: &mut [f32; BLOCK_FRAMES * 2],
    ) -> (u32, f32) {
        let mut most_partials = 0;
        let mut peak = 0.0f32;
        for message in messages {
            context.parse_stream(message);
            for _ in 0..blocks_per_message {
                context.render(output, BLOCK_FRAMES as u32);
                most_partials = most_partials.max(active_partials(context));
                peak = output
                    .iter()
                    .fold(peak, |peak, level| peak.max(level.abs()));
            }
        }
        (most_partials, peak)
    }

    #[test]
    fn rendering_while_notes_play_makes_no_allocation() {
        let mut context = test_context();
        let mut output = [0.0; BLOCK_FRAMES * 2];
        let messages = [note_ons(60, 2), Vec::new(), note_offs(60, 2), Vec::new()];
        let (allocations, (most_partials, peak)) =
            count_allocations(|| play(&mut context, &messages, 50, &mut output));
        assert_eq!(allocations, 0);
        assert!(most_partials > 8, "{most_partials} partials sound");
        assert!(peak > 0.01, "peak level {peak}");
    }

    #[test]
    fn short_message_bursts_make_no_allocation() {
        let mut context = test_context();
        let mut output = [0.0; BLOCK_FRAMES * 2];
        let mut controllers = Vec::new();
        for channel in 1..=9u8 {
            for (controller, value) in [
                (0x01, 64),
                (0x07, 90),
                (0x0A, 20),
                (0x0B, 110),
                (0x40, 127),
                (0x65, 0),
                (0x64, 0),
                (0x06, 7),
                (0x40, 0),
                (0x62, 1),
                (0x79, 0),
            ] {
                controllers.extend_from_slice(&[0xB0 | channel, controller, value]);
            }
            controllers.extend_from_slice(&[0xE0 | channel, 0x20, 0x50]);
            controllers.extend_from_slice(&[0xC0 | channel, channel * 13]);
        }
        let mut running_status = vec![0x92];
        for key in 30..90 {
            running_status.extend_from_slice(&[key, 90, key, 0]);
        }
        let mut all_notes_off = Vec::new();
        for channel in 1..=9u8 {
            all_notes_off.extend_from_slice(&[0xB0 | channel, 0x7B, 0]);
            all_notes_off.extend_from_slice(&[0xB0 | channel, 0x78, 0]);
        }
        let messages = [
            note_ons(36, 24),
            controllers.clone(),
            note_ons(40, 30),
            note_offs(36, 24),
            running_status,
            controllers,
            note_ons(48, 40),
            all_notes_off,
            note_offs(40, 50),
        ];
        let (allocations, (most_partials, peak)) =
            count_allocations(|| play(&mut context, &messages[..3], 6, &mut output));
        assert_eq!(allocations, 0);
        assert_eq!(most_partials, context.state.partial_count);
        assert!(peak > 0.01, "peak level {peak}");

        restore_encoded_state(&mut context);
        let (allocations, (most_partials, _)) =
            count_allocations(|| play(&mut context, &messages[3..], 6, &mut output));
        assert_eq!(allocations, 0, "after a restore");
        assert_eq!(most_partials, context.state.partial_count);
    }

    /// Captures the state of a context with sounding notes and some free polys.
    fn state_with_notes() -> MuntState {
        let mut context = test_context();
        let mut output = [0.0; BLOCK_FRAMES * 2];
        play(&mut context, &[note_ons(60, 1)], 2, &mut output);
        let state = context.capture_state();
        let manager = &state.partial_manager;
        assert!(manager.free_poly_count >= 2);
        assert!((manager.free_poly_count as usize) < state.polys.len());
        state.validate_for_restore().unwrap();
        state
    }

    #[test]
    fn restore_rejects_a_free_poly_ring_with_one_poly_repeated() {
        let mut state = state_with_notes();
        state.partial_manager.free_polys.fill(5);
        assert!(state.validate_for_restore().is_err());
    }

    #[test]
    fn restore_rejects_a_duplicate_free_poly() {
        let mut state = state_with_notes();
        let manager = &mut state.partial_manager;
        let length = manager.free_polys.len();
        let first = manager.first_free_poly as usize;
        manager.free_polys[(first + 1) % length] = manager.free_polys[first];
        assert!(state.validate_for_restore().is_err());
    }

    #[test]
    fn restore_rejects_an_active_poly_in_the_free_poly_ring() {
        let mut state = state_with_notes();
        let active = state.parts[1].active_polys_first.unwrap();
        let manager = &mut state.partial_manager;
        let first = manager.first_free_poly as usize;
        manager.free_polys[first] = active;
        assert!(state.validate_for_restore().is_err());
    }

    #[test]
    fn sysex_messages_make_no_allocation() {
        let mut context = test_context();
        let mut output = [0.0; BLOCK_FRAMES * 2];
        let timbre = test_timbre(TIMBRE_STRUCTURES[1], 2);
        let mut padded_timbre = [0; PaddedTimbre::SIZE];
        padded_timbre[..TimbreParam::SIZE].copy_from_slice(&timbre);
        let timbre_memory = padded_timbre.repeat(64);
        let patches: Vec<u8> = (0..128u8)
            .flat_map(|patch| [2, patch % 64, 24, 50, 12, patch % 4, patch & 1, 0])
            .collect();
        let large = data_set(DEVICE_ID, TIMBRE_MEMORY_ADDRESS, &timbre_memory);
        let fragment = large.len() / 3;
        let messages = [
            note_ons(60, 3),
            data_set(
                DEVICE_ID,
                PATCH_TEMP_ADDRESS,
                &[0, 5, 24, 50, 12, 0, 1, 0, 100, 3],
            ),
            data_set(
                DEVICE_ID,
                RHYTHM_SETUP_ADDRESS,
                &[10, 100, 7, 1, 11, 90, 3, 0],
            ),
            data_set(DEVICE_ID, TIMBRE_TEMP_ADDRESS, &timbre),
            data_set(2, CHANNEL_PATCH_ADDRESS, &[1, 7, 24, 50, 12, 1, 1, 0]),
            data_set(3, CHANNEL_TIMBRE_ADDRESS, &timbre),
            data_set(DEVICE_ID, PATCH_MEMORY_ADDRESS, &patches),
            large[..fragment].to_vec(),
            large[fragment..2 * fragment].to_vec(),
            large[2 * fragment..].to_vec(),
            data_set(
                DEVICE_ID,
                system_address(SYSTEM_RESERVE_SETTINGS_START_OFF),
                &[4, 8, 4, 4, 4, 2, 2, 2, 2],
            ),
            data_set(
                DEVICE_ID,
                system_address(SYSTEM_CHAN_ASSIGN_START_OFF),
                &[2, 3, 4, 5, 6, 7, 8, 1, 10],
            ),
            data_set(DEVICE_ID, system_address(SYSTEM_MASTER_VOL_OFF), &[80]),
            data_set(DEVICE_ID, DISPLAY_ADDRESS, b"NO ALLOCATION"),
            note_ons(50, 4),
            data_set(DEVICE_ID, RESET_ADDRESS, &[0]),
            note_ons(70, 2),
        ];
        let (allocations, (most_partials, peak)) =
            count_allocations(|| play(&mut context, &messages, 4, &mut output));
        assert_eq!(allocations, 0);
        assert!(most_partials > 8, "{most_partials} partials sound");
        assert!(peak > 0.01, "peak level {peak}");
    }

    #[test]
    fn reverb_modes_make_no_allocation() {
        let mut context = test_context();
        let mut output = [0.0; BLOCK_FRAMES * 2];
        let mut messages = vec![note_ons(48, 3)];
        for [mode, time, level] in [
            [1, 7, 7],
            [2, 3, 5],
            [3, 6, 7],
            [0, 0, 0],
            [3, 2, 4],
            [0, 7, 7],
            [2, 0, 0],
            [1, 4, 6],
        ] {
            messages.push(data_set(DEVICE_ID, REVERB_ADDRESS, &[mode, time, level]));
            messages.push(note_ons(60 + mode, 1));
        }
        let (allocations, (most_partials, peak)) =
            count_allocations(|| play(&mut context, &messages, 20, &mut output));
        assert_eq!(allocations, 0);
        assert!(most_partials > 8, "{most_partials} partials sound");
        assert!(peak > 0.01, "peak level {peak}");
    }
}
