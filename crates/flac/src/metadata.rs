//! Validated borrowed metadata views (RFC 9639 section 8).

use crate::Error;

/// STREAMINFO properties. A zero frame size or total count means unknown.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct StreamInfo {
    /// Minimum samples per channel per block, excluding the final block.
    pub min_block_size: u16,

    /// Maximum samples per channel per block.
    pub max_block_size: u16,

    /// Minimum encoded frame size in bytes, or zero.
    pub min_frame_size: u32,

    /// Maximum encoded frame size in bytes, or zero.
    pub max_frame_size: u32,

    /// Samples per second. Zero indicates non-audio data.
    pub sample_rate: u32,

    /// Number of channels, 1 through 8.
    pub channels: u8,

    /// Original sample precision, 4 through 32.
    pub bits_per_sample: u8,

    /// Number of samples per channel, or zero if unknown.
    pub total_samples: u64,

    /// PCM MD5 checksum. All zeroes indicate an unavailable checksum.
    pub md5: [u8; 16],
}

/// One validated metadata block. Views borrow reusable decoder storage.
#[derive(Clone, Copy, Debug)]
#[non_exhaustive]
pub enum Metadata<'a> {
    /// Stream-wide properties.
    StreamInfo(StreamInfo),

    /// A zero-filled padding block, represented by its byte count.
    Padding(u32),

    /// Application-specific payload.
    Application(Application<'a>),

    /// Optional seek points. The decoder does not reposition its input.
    SeekTable(SeekTable<'a>),

    /// UTF-8 vendor and comment fields.
    VorbisComment(Comments<'a>),

    /// Track and index structure.
    CueSheet(CueSheet<'a>),

    /// Embedded artwork or a passive URI.
    Picture(Picture<'a>),

    /// A reserved metadata type that can safely be skipped.
    Unknown {
        /// Original block type, 7 through 126.
        block_type: u8,
        /// Uninterpreted block payload.
        data: &'a [u8],
    },
}

/// Application metadata with its registered four-byte identifier.
#[derive(Clone, Copy, Debug)]
pub struct Application<'a> {
    /// Application identifier as four arbitrary bytes.
    pub identifier: [u8; 4],

    /// Application-defined payload.
    pub data: &'a [u8],
}

/// A seek point. Placeholder points have `sample_number == u64::MAX`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SeekPoint {
    /// First sample in the target frame, or `u64::MAX` for a placeholder.
    pub sample_number: u64,

    /// Offset from the first audio frame. This value is undefined for placeholders.
    pub stream_offset: u64,

    /// Samples per channel in the target frame. This value is undefined for placeholders.
    pub frame_samples: u16,
}

/// A validated seek table, including any trailing placeholders.
#[derive(Clone, Copy, Debug)]
pub struct SeekTable<'a> {
    data: &'a [u8],
}

impl SeekTable<'_> {
    /// Iterate over the sorted seek points without allocating.
    pub fn points(&self) -> impl ExactSizeIterator<Item = SeekPoint> + '_ {
        self.data.as_chunks::<18>().0.iter().map(|bytes| SeekPoint {
            sample_number: read_big_endian(&bytes[..8]),
            stream_offset: read_big_endian(&bytes[8..16]),
            frame_samples: read_big_endian(&bytes[16..18]) as u16,
        })
    }
}

/// One Vorbis comment. Names compare case-insensitively.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Comment<'a> {
    /// Printable ASCII field name.
    pub name: &'a str,

    /// UTF-8 field value, which can contain additional equals signs.
    pub value: &'a str,
}

/// Validated Vorbis comments. Duplicate field names preserve their order.
#[derive(Clone, Copy, Debug)]
pub struct Comments<'a> {
    /// UTF-8 encoder vendor string.
    pub vendor: &'a str,
    fields: &'a [u8],
    count: u32,
}

impl<'a> Comments<'a> {
    /// Iterate over every field without allocating.
    pub fn fields(&self) -> impl Iterator<Item = Comment<'a>> + use<'a> {
        let mut cursor = Cursor(self.fields);
        let mut remaining = self.count;
        core::iter::from_fn(move || {
            if remaining == 0 {
                return None;
            }
            remaining -= 1;
            let text = core::str::from_utf8(cursor.string_bytes().ok()?).ok()?;
            let (name, value) = text.split_once('=')?;
            Some(Comment { name, value })
        })
    }

    /// Return the first value with this case-insensitive field name.
    pub fn get(&self, name: &str) -> Option<&'a str> {
        self.fields()
            .find(|field| field.name.eq_ignore_ascii_case(name))
            .map(|field| field.value)
    }

    /// Return the optional WAVEFORMATEXTENSIBLE speaker mask.
    ///
    /// Channels retain their encoded order. A mask may describe fewer speakers
    /// than there are channels. A zero mask assigns no speaker positions.
    pub fn channel_mask(&self) -> Option<u32> {
        parse_mask(self.get("WAVEFORMATEXTENSIBLE_CHANNEL_MASK")?)
    }
}

/// Parse a hexadecimal speaker mask.
fn parse_mask(text: &str) -> Option<u32> {
    let digits = text
        .strip_prefix("0x")
        .or_else(|| text.strip_prefix("0X"))?;
    u32::from_str_radix(digits, 16).ok()
}

/// A cue index point within a track.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CueIndex {
    /// Sample offset relative to the track offset.
    pub offset: u64,

    /// Index number (beginning at zero or one).
    pub number: u8,
}

/// A track in a cuesheet, including the final lead-out track.
#[derive(Clone, Copy, Debug)]
pub struct CueTrack<'a> {
    /// Sample offset relative to the start of the audio stream.
    pub offset: u64,

    /// Track number. The final lead-out uses 170 or 255.
    pub number: u8,

    /// Twelve-byte ISRC, or twelve zero bytes if absent.
    pub isrc: &'a [u8],

    /// Whether this is a non-audio track.
    pub is_non_audio: bool,

    /// Whether pre-emphasis is signaled (not applied by this decoder).
    pub pre_emphasis: bool,
    indexes: &'a [u8],
}

impl CueTrack<'_> {
    /// Iterate over index points without allocating.
    pub fn indexes(&self) -> impl ExactSizeIterator<Item = CueIndex> + '_ {
        self.indexes
            .as_chunks::<12>()
            .0
            .iter()
            .map(|bytes| CueIndex {
                offset: read_big_endian(&bytes[..8]),
                number: bytes[8],
            })
    }
}

/// A checked cuesheet. Offsets are in samples per channel.
#[derive(Clone, Copy, Debug)]
pub struct CueSheet<'a> {
    /// Media catalog number without trailing zero padding.
    pub catalog: &'a str,

    /// Lead-in length in samples.
    pub lead_in: u64,

    /// Whether CD-DA-specific constraints apply.
    pub is_cd: bool,
    tracks: &'a [u8],
    count: u8,
}

impl<'a> CueSheet<'a> {
    /// Iterate over tracks without allocating.
    pub fn tracks(&self) -> impl Iterator<Item = CueTrack<'a>> + use<'a> {
        let mut cursor = Cursor(self.tracks);
        let mut remaining = self.count;
        core::iter::from_fn(move || {
            if remaining == 0 {
                return None;
            }
            remaining -= 1;
            let head = cursor.take(36).ok()?;
            let indexes = cursor.take(usize::from(head[35]) * 12).ok()?;
            Some(CueTrack {
                offset: read_big_endian(&head[..8]),
                number: head[8],
                isrc: &head[9..21],
                is_non_audio: head[21] & 0x80 != 0,
                pre_emphasis: head[21] & 0x40 != 0,
                indexes,
            })
        })
    }
}

/// Artwork metadata. Dimensions are informational. The caller must decode the image.
#[derive(Clone, Copy, Debug)]
pub struct Picture<'a> {
    /// RFC picture type number. Reserved values remain unchanged.
    pub picture_type: u32,

    /// Printable ASCII media type, or `-->` for a URI.
    pub media_type: &'a str,

    /// UTF-8 description.
    pub description: &'a str,

    /// Informational pixel width, or zero if unknown.
    pub width: u32,

    /// Informational pixel height, or zero if unknown.
    pub height: u32,

    /// Informational color depth, or zero if unknown.
    pub depth: u32,

    /// Palette size, or zero for non-indexed/unknown images.
    pub colors: u32,

    /// Uninterpreted image bytes or URI bytes. Never fetched or executed.
    pub data: &'a [u8],
}

/// Read an unsigned integer from at most eight bytes.
pub(crate) fn read_big_endian(bytes: &[u8]) -> u64 {
    bytes
        .iter()
        .fold(0, |number, bytes| (number << 8) | u64::from(*bytes))
}

/// The unread rest of a metadata block.
struct Cursor<'a>(&'a [u8]);
impl<'a> Cursor<'a> {
    /// Read bytes within the metadata block boundary.
    fn take(&mut self, number: usize) -> Result<&'a [u8], Error> {
        let result = self.0.get(..number).ok_or(Error::Metadata)?;
        self.0 = &self.0[number..];
        Ok(result)
    }

    /// Read a big-endian 32-bit integer.
    fn u32(&mut self) -> Result<u32, Error> {
        Ok(read_big_endian(self.take(4)?) as u32)
    }

    /// Read a length that fits the target address size.
    fn len(&mut self) -> Result<usize, Error> {
        usize::try_from(self.u32()?).map_err(|_| Error::Metadata)
    }

    /// Read bytes after a little-endian length.
    fn string_bytes(&mut self) -> Result<&'a [u8], Error> {
        let bytes = self.take(4)?;
        let length = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
        self.take(usize::try_from(length).map_err(|_| Error::Metadata)?)
    }

    /// Read UTF-8 text after a big-endian length.
    fn string_be(&mut self) -> Result<&'a str, Error> {
        let number = self.len()?;
        core::str::from_utf8(self.take(number)?).map_err(|_| Error::Metadata)
    }

    /// Require the end of the metadata block.
    fn end(&self) -> Result<(), Error> {
        if self.0.is_empty() {
            Ok(())
        } else {
            Err(Error::Metadata)
        }
    }
}

/// Check a metadata payload and return its typed view.
pub(crate) fn parse(kind: u8, bytes: &[u8]) -> Result<Metadata<'_>, Error> {
    let mut cursor = Cursor(bytes);
    Ok(match kind {
        0 => {
            let bytes = cursor.take(34)?;
            cursor.end()?;
            let properties = read_big_endian(&bytes[10..18]);
            let mut md5 = [0; 16];
            md5.copy_from_slice(&bytes[18..]);
            let information = StreamInfo {
                min_block_size: read_big_endian(&bytes[..2]) as u16,
                max_block_size: read_big_endian(&bytes[2..4]) as u16,
                min_frame_size: read_big_endian(&bytes[4..7]) as u32,
                max_frame_size: read_big_endian(&bytes[7..10]) as u32,
                sample_rate: (properties >> 44) as u32,
                channels: ((properties >> 41) & 7) as u8 + 1,
                bits_per_sample: ((properties >> 36) & 31) as u8 + 1,
                total_samples: properties & 0xF_FFFFFFFF,
                md5,
            };
            if information.min_block_size < 16
                || information.max_block_size < information.min_block_size
                || information.bits_per_sample < 4
                || (information.min_frame_size != 0
                    && information.max_frame_size != 0
                    && information.min_frame_size > information.max_frame_size)
            {
                return Err(Error::Metadata);
            }

            Metadata::StreamInfo(information)
        }
        1 => {
            if bytes.iter().any(|byte| *byte != 0) {
                return Err(Error::Metadata);
            }

            Metadata::Padding(bytes.len() as u32)
        }
        2 => {
            let identifier = cursor.take(4)?;
            Metadata::Application(Application {
                identifier: [identifier[0], identifier[1], identifier[2], identifier[3]],
                data: cursor.0,
            })
        }
        3 => {
            if !bytes.len().is_multiple_of(18) {
                return Err(Error::Metadata);
            }

            let table = SeekTable { data: bytes };
            let mut previous = None;
            for point in table.points() {
                if point.sample_number != u64::MAX
                    && previous.is_some_and(|number| number >= point.sample_number)
                {
                    return Err(Error::Metadata);
                }
                previous = Some(point.sample_number);
            }

            Metadata::SeekTable(table)
        }
        4 => {
            let vendor =
                core::str::from_utf8(cursor.string_bytes()?).map_err(|_| Error::Metadata)?;
            let bytes = cursor.take(4)?;
            let count = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
            // Every field requires at least its four-byte length and '='.
            if u64::from(count) > (cursor.0.len() / 5) as u64 {
                return Err(Error::Metadata);
            }

            let fields = cursor.0;
            for _ in 0..count {
                let text =
                    core::str::from_utf8(cursor.string_bytes()?).map_err(|_| Error::Metadata)?;
                let (name, value) = text.split_once('=').ok_or(Error::Metadata)?;
                if !name.bytes().all(|byte| (0x20..=0x7E).contains(&byte)) {
                    return Err(Error::Metadata);
                }
                if name.eq_ignore_ascii_case("WAVEFORMATEXTENSIBLE_CHANNEL_MASK")
                    && parse_mask(value).is_none()
                {
                    return Err(Error::Metadata);
                }
            }
            cursor.end()?;
            Metadata::VorbisComment(Comments {
                vendor,
                fields,
                count,
            })
        }
        5 => {
            let head = cursor.take(396)?;
            let catalog_end = head[..128]
                .iter()
                .position(|byte| *byte == 0)
                .unwrap_or(128);
            if !head[..catalog_end]
                .iter()
                .all(|byte| (0x20..=0x7E).contains(byte))
                || head[catalog_end..128].iter().any(|byte| *byte != 0)
                || head[136] & 0x7F != 0
                || head[137..395].iter().any(|byte| *byte != 0)
            {
                return Err(Error::Metadata);
            }

            let sheet = CueSheet {
                catalog: core::str::from_utf8(&head[..catalog_end]).map_err(|_| Error::Metadata)?,
                lead_in: read_big_endian(&head[128..136]),
                is_cd: head[136] & 0x80 != 0,
                tracks: cursor.0,
                count: head[395],
            };
            if sheet.count == 0 || (sheet.is_cd && (sheet.count > 100 || sheet.lead_in < 88200)) {
                return Err(Error::Metadata);
            }

            let mut numbers = [false; 256];
            for index in 0..sheet.count {
                let track = cursor.take(36)?;
                let offset = read_big_endian(&track[..8]);
                let number = track[8];
                let count = track[35];
                let last = index == sheet.count - 1;
                if number == 0
                    || numbers[usize::from(number)]
                    || track[21] & 0x3F != 0
                    || track[22..35].iter().any(|byte| *byte != 0)
                    || !(track[9..21].iter().all(|byte| *byte == 0)
                        || track[9..21].iter().all(u8::is_ascii_alphanumeric))
                    || (last && (count != 0 || number != if sheet.is_cd { 170 } else { 255 }))
                    || (!last && count == 0)
                    || (sheet.is_cd
                        && (!offset.is_multiple_of(588) || count > 100 || (!last && number > 99)))
                {
                    return Err(Error::Metadata);
                }
                numbers[usize::from(number)] = true;
                let mut previous = None;
                for _ in 0..count {
                    let point = cursor.take(12)?;
                    let number = point[8];
                    if point[9..].iter().any(|byte| *byte != 0)
                        || (sheet.is_cd && !read_big_endian(&point[..8]).is_multiple_of(588))
                        || previous
                            .map_or(number > 1, |point: u8| point.checked_add(1) != Some(number))
                    {
                        return Err(Error::Metadata);
                    }
                    previous = Some(number);
                }
            }
            cursor.end()?;
            Metadata::CueSheet(sheet)
        }
        6 => {
            let picture_type = cursor.u32()?;
            let media_type = cursor.string_be()?;
            if !media_type.bytes().all(|byte| (0x20..=0x7E).contains(&byte)) {
                return Err(Error::Metadata);
            }

            let description = cursor.string_be()?;
            let width = cursor.u32()?;
            let height = cursor.u32()?;
            let depth = cursor.u32()?;
            let colors = cursor.u32()?;
            let number = cursor.len()?;
            let data = cursor.take(number)?;
            cursor.end()?;
            Metadata::Picture(Picture {
                picture_type,
                media_type,
                description,
                width,
                height,
                depth,
                colors,
                data,
            })
        }
        7..=126 => Metadata::Unknown {
            block_type: kind,
            data: bytes,
        },
        _ => return Err(Error::Metadata),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Check each value of the 20-bit sample-rate field without allocation.
    #[test]
    fn parses_every_streaminfo_sample_rate() {
        let mut bytes = [0; 34];
        bytes[..4].copy_from_slice(&[0, 16, 0, 16]);

        for rate in 0..=0xFFFFFu32 {
            let properties = u64::from(rate) << 44 | 15 << 36;
            bytes[10..18].copy_from_slice(&properties.to_be_bytes());
            let Metadata::StreamInfo(information) = parse(0, &bytes).unwrap() else {
                panic!("expected STREAMINFO");
            };

            assert_eq!(information.sample_rate, rate);
            assert_eq!(information.bits_per_sample, 16);
        }
    }

    /// Reject malformed STREAMINFO bounds and invalid sample depths.
    #[test]
    fn rejects_invalid_streaminfo() {
        let mut bytes = [0; 34];
        bytes[..4].copy_from_slice(&[0, 16, 0, 16]);
        assert!(parse(0, &bytes).is_err());
        bytes[13] = 0xF0;
        assert!(parse(0, &bytes).is_ok());
        bytes[1] = 15;
        assert!(parse(0, &bytes).is_err());
        bytes[1] = 17;
        assert!(parse(0, &bytes).is_err());
    }
}
