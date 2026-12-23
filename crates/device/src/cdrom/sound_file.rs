//! The decoding of the WAVE and FLAC files of a CUE sheet.
//!
//! The samples of a file replace its content: little endian samples of 16 bits for the left and the
//! right channel. Silence fills the last sector.

use std::{
    cmp::Reverse,
    mem,
    sync::{
        Mutex, PoisonError,
        atomic::{AtomicU64, AtomicUsize, Ordering},
    },
    thread,
};

use chd::MAXIMUM_DISC_FRAMES;
use flac::{DecodeEvent, FlacDecoder, Metadata};

use super::{
    CdError, SECTOR_SIZE_RAW,
    sheet::{DataFile, FileFormat},
    wave_file::{find_samples, is_wave_file},
};

/// The largest number of bytes of the samples of all sound files: the length of the longest disc.
pub(super) const MAXIMUM_SAMPLE_BYTES: u64 = MAXIMUM_DISC_FRAMES as u64 * SECTOR_SIZE_RAW as u64;

/// Number of bytes of the samples of both channels at one time.
pub(super) const SAMPLE_PAIR_SIZE: usize = 4;

/// Number of bytes of the header of an ID3 tag, and of its footer.
const ID3_HEADER_LENGTH: usize = 10;

/// The flag of an ID3 tag with a footer.
const ID3_FOOTER_FLAG: u8 = 0x10;

/// The properties of the samples in a sound file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct SampleFormat {
    pub(super) sample_rate: u32,
    pub(super) bits_per_sample: u16,
    pub(super) channels: u16,
}

impl SampleFormat {
    /// The properties of the samples on a CD.
    pub(super) const CD: Self = Self {
        sample_rate: 44_100,
        bits_per_sample: 16,
        channels: 2,
    };

    /// Checks that a CD can hold the samples. The error names the properties.
    pub(super) fn check(self) -> Result<(), String> {
        if self == Self::CD {
            return Ok(());
        }
        let describe = |format: Self| {
            format!(
                "{} Hz, {} bits and {} channel(s)",
                format.sample_rate, format.bits_per_sample, format.channels
            )
        };
        Err(format!(
            "has {}. A CD needs {}",
            describe(self),
            describe(Self::CD)
        ))
    }
}

/// The samples of all sound files together.
struct SampleBudget {
    /// The largest number of bytes that the files may have.
    maximum_length: u64,
    /// Number of bytes that all threads have decoded.
    decoded_length: AtomicU64,
}

impl SampleBudget {
    /// Counts decoded samples. Fails when all samples up to now do not fit on a disc.
    fn add(&self, length: usize) -> Result<(), String> {
        self.decoded_length
            .fetch_add(length as u64, Ordering::Relaxed);
        if self.is_exceeded() {
            return Err("has samples beyond the end of the longest disc".to_string());
        }
        Ok(())
    }

    /// Returns whether the counted samples do not fit on a disc.
    fn is_exceeded(&self) -> bool {
        self.decoded_length.load(Ordering::Relaxed) > self.maximum_length
    }
}

/// A sound file of a sheet with the result of its decoding.
struct SoundFile<'a> {
    name: &'a str,
    /// Position in the order of the sheet.
    index: usize,
    /// The content of the file, and its samples after the decoding.
    data: &'a mut Vec<u8>,
    /// The sign of missing samples, or the problem that ended the decoding.
    result: Result<Option<String>, String>,
}

impl SoundFile<'_> {
    /// Replaces the content of the file with its samples. Ends as soon as the samples of all files
    /// do not fit on a disc.
    fn decode(&mut self, budget: &SampleBudget) -> Result<Option<String>, String> {
        let mut content = mem::take(self.data);
        let defect = if is_wave_file(&content) {
            let samples = find_samples(&content)?;
            budget.add(samples.range.len())?;
            content.truncate(samples.range.end);
            content.drain(..samples.range.start);
            *self.data = content;
            samples.defect
        } else {
            let stream = skip_id3_tag(&content);
            if !stream.starts_with(b"fLaC") {
                return Err("holds neither WAVE nor FLAC data".to_string());
            }
            self.decode_flac(stream, budget)?
        };
        let sector_size = usize::from(SECTOR_SIZE_RAW);
        self.data
            .resize(self.data.len().next_multiple_of(sector_size), 0);
        self.data.shrink_to_fit();
        Ok(defect)
    }

    /// Decodes a FLAC stream up to the declared number of samples. Returns the sign of samples
    /// behind this number.
    fn decode_flac(
        &mut self,
        stream: &[u8],
        budget: &SampleBudget,
    ) -> Result<Option<String>, String> {
        let mut decoder = FlacDecoder::without_metadata();
        let mut remaining = stream;
        let mut declared_length = 0;
        let mut defect = None;
        loop {
            let step = decoder
                .decode(remaining, true)
                .map_err(|error| format!("cannot be decoded: {error}"))?;
            remaining = &remaining[step.consumed..];
            match step.event {
                DecodeEvent::Metadata(Metadata::StreamInfo(information)) => {
                    SampleFormat {
                        sample_rate: information.sample_rate,
                        bits_per_sample: information.bits_per_sample.into(),
                        channels: information.channels.into(),
                    }
                    .check()?;
                    declared_length = information.total_samples * SAMPLE_PAIR_SIZE as u64;
                }
                DecodeEvent::Metadata(_) | DecodeEvent::NeedInput => {}
                DecodeEvent::Frame(frame) => {
                    let information = frame.information;
                    SampleFormat {
                        sample_rate: information.sample_rate,
                        bits_per_sample: information.bits_per_sample.into(),
                        channels: information.channels.into(),
                    }
                    .check()?;
                    let mut channels = frame.channels();
                    if let (Some(left), Some(right)) = (channels.next(), channels.next()) {
                        budget.add(left.len() * SAMPLE_PAIR_SIZE)?;
                        self.append(left, right);
                    }
                    if self.data.len() as u64 == declared_length {
                        if starts_with_frame(remaining) {
                            defect = Some("has frames behind its declared end".to_string());
                        }
                        remaining = &[];
                    }
                }
                DecodeEvent::End(_) => return Ok(defect),
            }
        }
    }

    /// Appends the samples of both channels.
    fn append(&mut self, left: &[i32], right: &[i32]) {
        let start = self.data.len();
        self.data.resize(start + left.len() * SAMPLE_PAIR_SIZE, 0);
        let pairs = self.data[start..].as_chunks_mut::<SAMPLE_PAIR_SIZE>().0;
        for ((pair, &left), &right) in pairs.iter_mut().zip(left).zip(right) {
            let [low_left, high_left] = (left as i16).to_le_bytes();
            let [low_right, high_right] = (right as i16).to_le_bytes();
            *pair = [low_left, high_left, low_right, high_right];
        }
    }
}

/// Returns whether data begins with the sync code of a FLAC frame.
fn starts_with_frame(data: &[u8]) -> bool {
    matches!(data, [0xFF, 0xF8 | 0xF9, ..])
}

/// Returns the content of a file behind an ID3 tag at its start.
fn skip_id3_tag(content: &[u8]) -> &[u8] {
    let Some(&[b'I', b'D', b'3', _, _, flags, ref length @ ..]) =
        content.first_chunk::<ID3_HEADER_LENGTH>()
    else {
        return content;
    };
    let length = length
        .iter()
        .fold(0, |length, &byte| length << 7 | usize::from(byte & 0x7F));
    let footer_length = if flags & ID3_FOOTER_FLAG == 0 {
        0
    } else {
        ID3_HEADER_LENGTH
    };
    content
        .get(ID3_HEADER_LENGTH + length + footer_length..)
        .unwrap_or_default()
}

/// Replaces the contents of the sound files of a sheet with their samples. `maximum_length` limits
/// the samples of all files in bytes, and the decoding ends when they exceed it. Returns the first
/// sign of missing samples. The error of the first failed file in the order of the sheet counts. An
/// error about too many samples can take its place.
pub(super) fn decode_sound_files(
    files: &[DataFile],
    contents: &mut [Vec<u8>],
    maximum_length: u64,
    maximum_threads: usize,
) -> Result<Option<String>, CdError> {
    let mut sound_files: Vec<SoundFile> = files
        .iter()
        .zip(contents)
        .enumerate()
        .filter(|(_, (file, _))| file.format == FileFormat::Sound)
        .map(|(index, (file, data))| SoundFile {
            name: &file.name,
            index,
            data,
            result: Ok(None),
        })
        .collect();

    let useful_threads = sound_files.len().min(maximum_threads);
    let budget = SampleBudget {
        maximum_length,
        decoded_length: AtomicU64::new(0),
    };
    let first_failure = AtomicUsize::new(usize::MAX);
    let mut queue: Vec<&mut SoundFile> = sound_files.iter_mut().collect();
    queue.sort_by_key(|file| Reverse(file.data.len()));
    let queue = Mutex::new(queue.into_iter());
    let decode_files = || {
        loop {
            let next_file = queue.lock().unwrap_or_else(PoisonError::into_inner).next();
            let Some(file) = next_file else {
                return;
            };
            // The result of a file behind a failed one has no effect.
            if budget.is_exceeded() || file.index > first_failure.load(Ordering::Relaxed) {
                continue;
            }
            file.result = file.decode(&budget);
            if file.result.is_err() {
                first_failure.fetch_min(file.index, Ordering::Relaxed);
            }
        }
    };
    thread::scope(|scope| {
        for _ in 1..useful_threads {
            // The present thread decodes all files that no other thread takes.
            if thread::Builder::new()
                .spawn_scoped(scope, decode_files)
                .is_err()
            {
                break;
            }
        }
        decode_files();
    });

    if budget.is_exceeded() {
        let sectors = maximum_length / u64::from(SECTOR_SIZE_RAW);
        return Err(CdError::ParseError(format!(
            "the samples of the sound files do not fit on the longest disc of {sectors} sectors"
        )));
    }
    let mut first_defect = None;
    for file in sound_files {
        let failure = |problem| CdError::SoundFile {
            name: file.name.to_string(),
            problem,
        };
        if let Some(defect) = file.result.map_err(failure)? {
            first_defect.get_or_insert_with(|| format!("the sound file {} {defect}", file.name));
        }
    }
    Ok(first_defect)
}

#[cfg(test)]
pub(super) mod tests {
    use flac::{EncodeEvent, EncoderConfig, FlacEncoder};
    use test_support::allocation::count_allocated_bytes;

    use super::{
        super::{
            CdImage,
            tests::{assert_layout, assert_raw_sectors, numbered_sectors},
            wave_file::tests::{chunk, format_chunk, riff_file, wave_file, wave_file_with_length},
        },
        *,
    };

    /// The place of the MD5 in a FLAC file.
    const MD5_RANGE: std::ops::Range<usize> = 26..42;

    /// Number of bytes of a FLAC file without tags in front of the first frame.
    const STREAM_HEADER_LENGTH: usize = 42;

    /// The place of the fields in a FLAC file that hold the sample rate, the channels, the sample
    /// size and the number of samples.
    const PROPERTIES_RANGE: std::ops::Range<usize> = 18..26;

    /// The problem of a FLAC file that ends too early.
    const INCOMPLETE: &str = "cannot be decoded: incomplete FLAC stream";

    /// Returns a FLAC file with an additional metadata block behind STREAMINFO.
    fn with_block(file: &[u8], block_type: u8, content: &[u8]) -> Vec<u8> {
        let mut result = file[..STREAM_HEADER_LENGTH].to_vec();
        result[4] = 0;
        result.push(block_type | file[4]);
        result.extend(&(content.len() as u32).to_be_bytes()[1..]);
        result.extend(content);
        result.extend(&file[STREAM_HEADER_LENGTH..]);
        result
    }

    /// Returns a FLAC file whose STREAMINFO declares other properties.
    fn with_properties(file: &[u8], format: SampleFormat, sample_count: u64) -> Vec<u8> {
        let mut result = file.to_vec();
        let properties = u64::from(format.sample_rate) << 44
            | u64::from(format.channels - 1) << 41
            | u64::from(format.bits_per_sample - 1) << 36
            | sample_count;
        result[PROPERTIES_RANGE].copy_from_slice(&properties.to_be_bytes());
        result
    }

    /// Encodes samples of one or more channels as a FLAC file.
    fn encode(configuration: EncoderConfig, channels: &[&[i32]]) -> Vec<u8> {
        let mut encoder = FlacEncoder::new(configuration).unwrap();
        let mut file = Vec::new();
        let mut position = 0;
        while position < channels[0].len() {
            let remaining: Vec<&[i32]> = channels
                .iter()
                .map(|samples| &samples[position..])
                .collect();
            let step = encoder.encode(&remaining).unwrap();
            position += step.consumed;
            if let EncodeEvent::Output(bytes) = step.event {
                file.extend_from_slice(bytes);
            }
        }
        loop {
            match encoder.finish().unwrap() {
                EncodeEvent::Output(bytes) => file.extend_from_slice(bytes),
                EncodeEvent::End(finished) => {
                    file[8..42].copy_from_slice(&finished.streaminfo_payload);
                    return file;
                }
                EncodeEvent::NeedInput => unreachable!(),
            }
        }
    }

    /// Returns a FLAC file with the given samples of a CD.
    pub(in super::super) fn flac_file(samples: &[u8]) -> Vec<u8> {
        let pairs = samples.as_chunks::<SAMPLE_PAIR_SIZE>().0;
        let channel = |offset| -> Vec<i32> {
            pairs
                .iter()
                .map(|pair| i16::from_le_bytes([pair[offset], pair[offset + 1]]).into())
                .collect()
        };
        encode(
            EncoderConfig::new(44_100, 2, 16),
            &[&channel(0), &channel(2)],
        )
    }

    /// Returns samples that change with the position.
    fn samples(length: usize, seed: usize) -> Vec<u8> {
        (0..length)
            .map(|index| (index * index / 97 + seed) as u8)
            .collect()
    }

    /// Returns the sheet of one audio track for each file, all with the type `file_type`.
    fn sheet(file_type: &str, file_count: usize) -> String {
        (1..=file_count)
            .map(|number| {
                format!(
                    "FILE \"{number}.snd\" {file_type}\n TRACK {number} AUDIO\n  INDEX 01 00:00:00\n"
                )
            })
            .collect()
    }

    /// Returns the message of the error of a disc with one sound file.
    fn error_of(file: Vec<u8>) -> String {
        CdImage::from_cue(&sheet("WAVE", 1), file)
            .unwrap_err()
            .to_string()
    }

    /// Returns the sound files `1.snd`, `2.snd` and so on.
    fn data_files(count: usize) -> Vec<DataFile> {
        (1..=count)
            .map(|number| DataFile {
                name: format!("{number}.snd"),
                format: FileFormat::Sound,
            })
            .collect()
    }

    #[test]
    fn sound_files_take_the_place_of_data_files() {
        let sheet = "FILE \"1.bin\" BINARY
  TRACK 01 MODE1/2352
    INDEX 01 00:00:00
FILE \"2.wav\" WAVE
  TRACK 02 AUDIO
    PREGAP 00:00:02
    INDEX 01 00:00:00
  TRACK 03 AUDIO
    INDEX 00 00:00:02
    INDEX 01 00:00:03
FILE \"3.flac\" flac
  TRACK 04 AUDIO
    INDEX 00 00:00:00
    INDEX 01 00:00:01
  TRACK 05 AUDIO
    INDEX 00 00:00:03
FILE \"4.wav\" Wave
    INDEX 01 00:00:01
";
        let files = vec![
            numbered_sectors(1..3),
            wave_file(&numbered_sectors(3..7)),
            flac_file(&numbered_sectors(7..11)),
            flac_file(&numbered_sectors(11..14)),
        ];
        for maximum_threads in [1, 3] {
            let image =
                CdImage::from_cue_with_threads(sheet, files.clone(), maximum_threads).unwrap();
            assert_layout(
                &image,
                &[
                    (1, 0, 0, 2, false),
                    (2, 2, 4, 2, false),
                    (3, 6, 7, 1, true),
                    (4, 8, 9, 2, true),
                    (5, 11, 13, 2, true),
                ],
            );
            assert_raw_sectors(&image, &[1, 2, 0, 0, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13]);
            assert_eq!(image.source_defect, None);
            assert!(image.unused_data().is_empty());
        }
    }

    #[test]
    fn samples_are_little_endian_with_the_left_channel_first() {
        let samples = samples(2 * 2352, 5);
        for file in [wave_file(&samples), flac_file(&samples)] {
            let image = CdImage::from_cue(&sheet("FLAC", 1), file).unwrap();
            assert!(image.data == samples);
        }
    }

    #[test]
    fn silence_fills_the_last_sector() {
        let samples = samples(2352 + 400, 1);
        for file in [wave_file(&samples), flac_file(&samples)] {
            let image = CdImage::from_cue(&sheet("WAVE", 1), file).unwrap();
            assert_eq!(image.total_sectors(), 2);
            let (start, end) = image.data.split_at(samples.len());
            assert!(start == samples);
            assert!(end.len() == 2352 - 400 && end.iter().all(|&byte| byte == 0));
            assert_eq!(image.source_defect, None);
        }
    }

    #[test]
    fn the_content_of_a_binary_file_is_raw_data() {
        let mut file = flac_file(&samples(2352, 1));
        file.resize(2352, 0);
        let image = CdImage::from_cue(&sheet("BINARY", 1), file.clone()).unwrap();
        assert!(image.data == file);
    }

    #[test]
    fn a_sound_file_holds_no_data_track() {
        let error = |sheet: &str| {
            CdImage::from_cue_files(sheet, vec![Vec::new(); 2])
                .unwrap_err()
                .to_string()
        };
        let first = "FILE \"1.wav\" WAVE\nTRACK 01 MODE1/2352\nINDEX 01 00:00:00\n";
        assert!(error(first).contains("the data track 1 lies in the sound file 1.wav"));
        let pregap = "FILE \"1.bin\" BINARY\nTRACK 01 AUDIO\nINDEX 01 00:00:00\n\
                      FILE \"2.flac\" FLAC\nTRACK 02 MODE1/2048\nINDEX 00 00:00:00\n\
                      FILE \"3.bin\" BINARY\nINDEX 01 00:00:00\n";
        assert!(error(pregap).contains("the data track 2 lies in the sound file 2.flac"));
    }

    #[test]
    fn other_properties_are_errors() {
        let silence = [0; 600];
        for (sample_rate, bits_per_sample, channels) in
            [(48_000, 16, 2), (44_100, 24, 2), (44_100, 16, 1)]
        {
            let format = SampleFormat {
                sample_rate,
                bits_per_sample,
                channels,
            };
            let wave = riff_file(&[
                chunk(b"fmt ", &format_chunk(1, format)),
                chunk(b"data", &[0; 2352]),
            ]);
            let configuration =
                EncoderConfig::new(sample_rate, channels as u8, bits_per_sample as u8);
            let flac = encode(configuration, &vec![silence.as_slice(); channels.into()]);
            for file in [wave, flac] {
                assert_eq!(
                    error_of(file),
                    format!(
                        "the sound file 1.snd has {sample_rate} Hz, {bits_per_sample} bits and \
                         {channels} channel(s). A CD needs 44100 Hz, 16 bits and 2 channel(s)"
                    )
                );
            }
        }
    }

    #[test]
    fn damaged_files_are_errors() {
        let file = flac_file(&samples(5 * 2352, 1));
        let mut damaged = file.clone();
        damaged[file.len() / 2] ^= 0x10;
        let mut wrong_md5 = file.clone();
        wrong_md5[MD5_RANGE.start] ^= 1;
        for (file, expected) in [
            (damaged, "cannot be decoded: "),
            (wrong_md5, "cannot be decoded: FLAC PCM MD5 mismatch"),
            (file[..file.len() - 1].to_vec(), INCOMPLETE),
            (file[..20].to_vec(), INCOMPLETE),
            (with_block(&file, 4, &[0; 500])[..100].to_vec(), INCOMPLETE),
            (file[..STREAM_HEADER_LENGTH].to_vec(), INCOMPLETE),
            (Vec::new(), "holds neither WAVE nor FLAC data"),
            (b"ID3\x04\x00\x00\x00\x00\x01\x00".to_vec(), "holds neither"),
            (vec![0x5A; 2352], "holds neither WAVE nor FLAC data"),
            (riff_file(&[]), "has no data chunk"),
        ] {
            let error = error_of(file);
            assert!(error.starts_with("the sound file 1.snd "), "{error}");
            assert!(error.contains(expected), "{error}");
        }
    }

    #[test]
    fn a_missing_md5_and_tags_have_no_effect() {
        let samples = samples(3 * 2352, 1);
        let mut file = flac_file(&samples);
        file.extend(b"TAG");
        file.extend([0x20; 125]);
        let tag = b"ID3\x04\x00\x00\x00\x00\x01\x02".to_vec();
        let tagged = [tag, vec![0x11; 130], file.clone()].concat();
        let footer_tag = b"ID3\x04\x00\x10\x00\x00\x00\x00".to_vec();
        let with_footer = [footer_tag, vec![0x11; 10], file.clone()].concat();
        let mut without_md5 = file.clone();
        without_md5[MD5_RANGE].fill(0);
        for file in [file, tagged, with_footer, without_md5] {
            let image = CdImage::from_cue(&sheet("FLAC", 1), file).unwrap();
            assert!(image.data == samples);
            assert_eq!(image.source_defect, None);
        }
    }

    #[test]
    fn other_metadata_has_no_effect() {
        let samples = samples(2352 + 40, 1);
        let file = flac_file(&samples);
        let shift_jis_title = b"\0\0\0\0\x01\0\0\0\x0a\0\0\0TITLE=\x83\x5e\x83\x43";
        for (block_type, content) in [
            (1, b"text".as_slice()),
            (4, shift_jis_title),
            (5, &[0; 10]),
            (127, b"text"),
        ] {
            let file = with_block(&file, block_type, content);
            let image = CdImage::from_cue(&sheet("FLAC", 1), file).unwrap();
            assert!(image.data[..samples.len()] == samples);
            assert_eq!(image.source_defect, None);
        }
    }

    #[test]
    fn a_missing_number_of_samples_has_no_effect() {
        let samples = samples(20 * 2352, 1);
        let mut file = with_properties(&flac_file(&samples), SampleFormat::CD, 0);
        let mut wrong_md5 = file.clone();
        wrong_md5[MD5_RANGE.start] ^= 1;
        assert!(error_of(wrong_md5).ends_with("FLAC PCM MD5 mismatch"));
        for _ in 0..2 {
            let image = CdImage::from_cue(&sheet("FLAC", 1), file.clone()).unwrap();
            assert!(image.data == samples);
            assert_eq!(image.source_defect, None);
            assert!(error_of(file[..file.len() - 1].to_vec()).ends_with(INCOMPLETE));
            file[MD5_RANGE].fill(0);
        }
        assert!(error_of(file[..STREAM_HEADER_LENGTH].to_vec()).ends_with(INCOMPLETE));
    }

    #[test]
    fn frames_with_other_properties_are_errors() {
        let silence = [0; 600];
        for (sample_rate, bits_per_sample, channels) in
            [(48_000, 16, 2), (44_100, 24, 2), (44_100, 16, 1)]
        {
            let format = SampleFormat {
                sample_rate,
                bits_per_sample,
                channels,
            };
            let configuration =
                EncoderConfig::new(sample_rate, channels as u8, bits_per_sample as u8);
            let file = encode(configuration, &vec![silence.as_slice(); channels.into()]);
            let intact = flac_file(&[0; 2400]);
            for file in [
                with_properties(&file, SampleFormat::CD, 600),
                with_properties(&intact, format, 600),
            ] {
                let error = error_of(file);
                let expected =
                    format!("has {sample_rate} Hz, {bits_per_sample} bits and {channels} channel");
                assert!(error.contains(&expected), "{error}");
            }
        }
    }

    #[test]
    fn frames_behind_the_declared_samples_are_a_defect() {
        let samples = samples(8192 * 4, 1);
        let mut file = with_properties(&flac_file(&samples), SampleFormat::CD, 4096);
        file[MD5_RANGE].fill(0);
        let image = CdImage::from_cue(&sheet("FLAC", 1), file).unwrap();
        assert!(image.data[..4096 * 4] == samples[..4096 * 4]);
        assert_eq!(
            image.source_defect.as_deref(),
            Some("the sound file 1.snd has frames behind its declared end")
        );
    }

    #[test]
    fn a_truncated_wave_file_has_a_defect() {
        let samples = samples(2 * 2352, 1);
        let truncated = wave_file_with_length(&samples, 9000);
        let streamed = wave_file_with_length(&samples, u32::MAX);
        let intact = flac_file(&samples);
        let defect = |files| {
            let image = CdImage::from_cue_files(&sheet("WAVE", 3), files).unwrap();
            assert!(image.data[2 * 2352..4 * 2352] == samples);
            image.source_defect
        };
        assert_eq!(defect(vec![intact.clone(), streamed, intact.clone()]), None);
        assert_eq!(
            defect(vec![intact, truncated.clone(), truncated]).as_deref(),
            Some("the sound file 2.snd declares 9000 bytes of samples, but holds only 4704 bytes")
        );
    }

    #[test]
    fn the_samples_of_all_files_fit_on_a_disc() {
        let silence = flac_file(&vec![0; 10 * 2352]);
        let wave = wave_file(&[0; 10 * 2352]);
        let decode = |contents: &[&Vec<u8>], maximum_sectors: u64, maximum_threads| {
            let mut contents: Vec<Vec<u8>> = contents.iter().copied().cloned().collect();
            let files = data_files(contents.len());
            let length = maximum_sectors * 2352;
            decode_sound_files(&files, &mut contents, length, maximum_threads)
                .map(|_| contents)
                .map_err(|error| error.to_string())
        };
        for maximum_threads in [1, 2, 8] {
            let contents = decode(&[&silence, &wave, &silence], 30, maximum_threads).unwrap();
            assert!(contents.iter().all(|samples| *samples == [0; 10 * 2352]));
            for maximum_sectors in [29, 19, 9] {
                let result = decode(
                    &[&silence, &wave, &silence],
                    maximum_sectors,
                    maximum_threads,
                );
                let expected = format!(
                    "parse error: the samples of the sound files do not fit on the longest \
                     disc of {maximum_sectors} sectors"
                );
                assert_eq!(result, Err(expected));
            }
        }
    }

    #[test]
    fn the_first_error_in_the_order_of_the_sheet_counts() {
        let intact = flac_file(&samples(4 * 2352, 1));
        let mut damaged = flac_file(&samples(40 * 2352, 1));
        *damaged.last_mut().unwrap() ^= 1;
        let mut contents = vec![intact.clone(); 12];
        contents[5] = damaged;
        for index in [6, 7, 9, 11] {
            contents[index] = b"text".to_vec();
        }
        for maximum_threads in [1, 2, 4, 16] {
            for _ in 0..10 {
                let error = CdImage::from_cue_with_threads(
                    &sheet("FLAC", 12),
                    contents.clone(),
                    maximum_threads,
                )
                .unwrap_err()
                .to_string();
                assert!(error.contains("6.snd cannot be decoded"), "{error}");
            }
        }
    }

    /// Verifies that the decoding ends with the sample that does not fit on the disc.
    #[test]
    fn a_full_disc_ends_the_decoding_of_all_files() {
        let silence = flac_file(&vec![0; 1000 * 2352]);
        assert!(silence.len() < 1 << 14);
        let files = data_files(50);
        let mut contents = vec![silence; 50];
        let (allocated, result) =
            count_allocated_bytes(|| decode_sound_files(&files, &mut contents, 1500 * 2352, 1));
        assert!(result.is_err());
        assert!(allocated < 16 << 20, "{allocated} bytes");
    }
}
