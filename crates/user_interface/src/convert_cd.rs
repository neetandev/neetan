//! The conversion of a CD-ROM image to a CHD file.

use std::{
    fs::File,
    io::{IsTerminal, Write},
    num::NonZeroUsize,
    path::Path,
    thread::available_parallelism,
};

use common::{Context, StringError, bail, info, warn};
use device::cdrom::{CdError, CdImage, ChdCodecs, ChdExport, UnreadableSectors, load_cd_image};

use crate::config::atomic_file::Replacement;

/// The extensions of the images that the conversion reads, in lowercase without the dot.
const INPUT_EXTENSIONS: [&str; 5] = ["cue", CCD_EXTENSION, "mds", "nrg", ISO_EXTENSION];

/// The extension of a CloneCD control file in lowercase without the dot.
const CCD_EXTENSION: &str = "ccd";

/// The extension of an ISO image in lowercase without the dot.
const ISO_EXTENSION: &str = "iso";

/// The extension of the written file in lowercase without the dot.
const OUTPUT_EXTENSION: &str = "chd";

/// Number of bytes in a megabyte.
const BYTES_PER_MEGABYTE: f64 = 1_000_000.0;

/// A line on a terminal that shows the state of the work. The drop of the value clears the line.
struct ProgressLine<W: Write> {
    /// The terminal, or `None` when the output has no terminal.
    terminal: Option<W>,
    text: String,
}

impl<W: Write> ProgressLine<W> {
    /// Creates an empty line.
    fn new(terminal: Option<W>) -> Self {
        Self {
            terminal,
            text: String::new(),
        }
    }

    /// Shows an ASCII text in the place of the text before it. A failed write has no effect.
    fn show(&mut self, text: String) {
        if let Some(terminal) = &mut self.terminal
            && text != self.text
        {
            let width = self.text.len();
            let _ = write!(terminal, "\r{text:<width$}").and_then(|()| terminal.flush());
            self.text = text;
        }
    }
}

impl<W: Write> Drop for ProgressLine<W> {
    /// Clears the line.
    fn drop(&mut self) {
        if let Some(terminal) = &mut self.terminal {
            let width = self.text.len();
            let _ = write!(terminal, "\r{:width$}\r", "").and_then(|()| terminal.flush());
        }
    }
}

/// Converts the CD-ROM image at `input` to a CHD file at `output`. The output appears only after the
/// comparison of the written file with the image.
pub fn convert_cd_image(input: &Path, output: &Path, codecs: ChdCodecs) -> crate::Result<()> {
    check_paths(input, output)?;
    let terminal = Some(std::io::stderr()).filter(IsTerminal::is_terminal);
    let mut progress = ProgressLine::new(terminal);

    progress.show("Loading".to_string());
    let (image, _) = load_cd_image(input).map_err(StringError)?;
    check_output_is_no_source(&image, output)?;
    let export =
        ChdExport::new(&image).with_context(|| format!("failed to convert {}", input.display()))?;
    let thread_count = available_parallelism().unwrap_or(NonZeroUsize::MIN);
    let file_size = write_verified(&image, output, &mut progress, |file, progress| {
        export.write(file, codecs, thread_count, |finished, total| {
            let percent = u64::from(finished) * 100 / u64::from(total.max(1));
            progress.show(format!("Compressing: {percent} %"));
        })
    })?;
    drop(progress);

    for unused_data in image.unused_data() {
        warn!("{unused_data}. The CHD file does not hold them");
    }
    if let Some(sectors) = image.unreadable_sectors() {
        warn!("{}", describe_unreadable_sectors(sectors));
    }
    if extension_of(input) == ISO_EXTENSION
        && let Some(missing_sectors) = describe_missing_sectors(&image)
    {
        warn!("{missing_sectors}");
    }
    if extension_of(input) == CCD_EXTENSION && !image.has_subchannel() {
        info!("The image has no SUB file");
    }
    let disc_size = export.disc_size();
    info!(
        "Converted {} ({} tracks, {} sectors, {} subchannel data) to {}",
        input.display(),
        image.track_count(),
        image.total_sectors(),
        if image.has_subchannel() {
            "with"
        } else {
            "without"
        },
        output.display(),
    );
    info!(
        "The verification succeeded. The image has {:.1} MB and the CHD file has {:.1} MB ({:.1} %)",
        disc_size as f64 / BYTES_PER_MEGABYTE,
        file_size as f64 / BYTES_PER_MEGABYTE,
        file_size as f64 * 100.0 / disc_size as f64,
    );
    Ok(())
}

/// Describes the sectors that were not readable on the disc.
fn describe_unreadable_sectors(sectors: UnreadableSectors) -> String {
    let UnreadableSectors {
        count,
        first_lba,
        last_lba,
    } = sectors;
    format!(
        "The MDS file names {count} sectors that were not readable on the disc. The first one is at \
         LBA {first_lba} and the last one at LBA {last_lba}. The CHD file holds the same fill bytes \
         for them as the image"
    )
}

/// Describes the sectors that an image lacks at the end of its volume.
fn describe_missing_sectors(image: &CdImage) -> Option<String> {
    let volume_sectors = image.volume_sectors()?;
    let image_sectors = image.total_sectors();
    (volume_sectors > image_sectors).then(|| {
        format!(
            "The volume of the image has {volume_sectors} sectors, but the image has only \
             {image_sectors} sectors. The file can be incomplete"
        )
    })
}

/// Returns the extension of a path in lowercase, or an empty text without one.
fn extension_of(path: &Path) -> String {
    let extension = path.extension().and_then(|extension| extension.to_str());
    extension.unwrap_or_default().to_ascii_lowercase()
}

/// Returns whether two existing paths name one file. Unix systems compare the file itself, which
/// covers hard links and file systems that ignore the case.
fn is_same_file(first: &Path, second: &Path) -> crate::Result<bool> {
    let resolve_failed = |path: &Path| format!("failed to resolve {}", path.display());
    let real_path = |path: &Path| path.canonicalize().with_context(|| resolve_failed(path));
    if real_path(first)? == real_path(second)? {
        return Ok(true);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;

        let file_key = |path: &Path| {
            path.metadata()
                .map(|metadata| (metadata.dev(), metadata.ino()))
                .with_context(|| resolve_failed(path))
        };
        Ok(file_key(first)? == file_key(second)?)
    }
    #[cfg(not(unix))]
    Ok(false)
}

/// Checks that the output names no source file of the image, also through links.
fn check_output_is_no_source(image: &CdImage, output: &Path) -> crate::Result<()> {
    if !output
        .try_exists()
        .with_context(|| format!("failed to check {}", output.display()))?
    {
        return Ok(());
    }
    for source in image.source_files() {
        if is_same_file(source, output)? {
            bail!(
                "the output {} is the source file {} of the image",
                output.display(),
                source.display()
            );
        }
    }
    Ok(())
}

/// Checks the extensions of the paths and that the output is no folder.
fn check_paths(input: &Path, output: &Path) -> crate::Result<()> {
    let input_extension = extension_of(input);
    if input_extension == OUTPUT_EXTENSION {
        bail!("{} is already a CHD file", input.display());
    }
    if !INPUT_EXTENSIONS.contains(&input_extension.as_str()) {
        bail!("input path must have a .cue, .ccd, .mds, .nrg or .iso extension");
    }
    if extension_of(output) != OUTPUT_EXTENSION {
        bail!("output path must have a .chd extension");
    }
    if output.is_dir() {
        bail!("{} is a folder", output.display());
    }
    Ok(())
}

/// Writes a CHD file with `write` to a temporary file and compares the disc of this file with
/// `image`. Equal discs give the file the name `output`. Any error removes the file and keeps an
/// existing output. Returns the result of `write`.
fn write_verified<W: Write>(
    image: &CdImage,
    output: &Path,
    progress: &mut ProgressLine<W>,
    write: impl FnOnce(&mut File, &mut ProgressLine<W>) -> Result<u64, CdError>,
) -> crate::Result<u64> {
    let (replacement, mut file) = Replacement::create(output).with_context(|| {
        format!(
            "failed to create a file in the folder of {}",
            output.display()
        )
    })?;
    let write_failed = || format!("failed to write {}", output.display());
    let file_size = write(&mut file, progress).with_context(write_failed)?;
    file.sync_all().with_context(write_failed)?;
    drop(file);

    progress.show("Verifying".to_string());
    verify(image, replacement.temporary_path()).with_context(|| {
        format!(
            "the verification of the CHD file failed, and {} was not written",
            output.display()
        )
    })?;
    replacement
        .place()
        .with_context(|| format!("failed to rename the finished file to {}", output.display()))?;
    Ok(file_size)
}

/// Loads the CHD file at `path` and compares its disc with `image`.
fn verify(image: &CdImage, path: &Path) -> Result<(), StringError> {
    let file = File::open(path).map_err(|error| StringError(error.to_string()))?;
    let written = CdImage::from_chd(file).map_err(|error| StringError(error.to_string()))?;
    match image.first_difference(&written) {
        Some(difference) => Err(StringError(format!(
            "the CHD file differs from the image in {difference}"
        ))),
        None => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use std::{io::Seek, path::PathBuf};

    use common::temporary::TemporaryFolder;

    use super::*;

    /// The content of an output that exists before a conversion.
    const OLD_CONTENT: &[u8] = b"old";

    /// A sheet of the file `disc.bin` with a data track of 5 sectors and an audio track.
    const SHEET: &str = "FILE \"disc.bin\" BINARY
  TRACK 01 MODE1/2048
    INDEX 01 00:00:00
  TRACK 02 AUDIO
    INDEX 00 00:00:05
    INDEX 01 00:00:07
";

    /// Returns bytes with a pattern that starts with `seed`.
    fn data(length: usize, seed: usize) -> Vec<u8> {
        (0..length).map(|index| (seed + index / 9) as u8).collect()
    }

    /// Returns the data file of [`SHEET`] with 6 audio sectors.
    fn sheet_data(seed: usize) -> Vec<u8> {
        data(5 * 2048 + 6 * 2352, seed)
    }

    /// Returns a WAVE file with the samples of a CD.
    fn wave_file(samples: &[u8]) -> Vec<u8> {
        let mut file = b"RIFF\0\0\0\0WAVEfmt \x10\0\0\0\x01\0\x02\0".to_vec();
        file.extend(44_100u32.to_le_bytes());
        file.extend((4 * 44_100u32).to_le_bytes());
        file.extend(b"\x04\0\x10\0data");
        file.extend((samples.len() as u32).to_le_bytes());
        file.extend(samples);
        file
    }

    /// Returns an MDS file with one data track of 2048-byte sectors in the file `mds.mdf`.
    fn mds_file(sector_count: u32) -> Vec<u8> {
        let mut file = vec![0; 0xD8];
        let fields: [(usize, &[u8]); 14] = [
            (0x00, b"MEDIA DESCRIPTOR\x01\x05\x10"),
            (0x14, &[1]),
            (0x50, &[0x58]),
            (0x5C, &sector_count.to_le_bytes()),
            (0x60, &[1, 0, 1]),
            (0x6C, &[0x70]),
            (0x70, &[0x02]),
            (0x74, &[1]),
            (0x7C, &sector_count.to_le_bytes()),
            (0x80, &2048u16.to_le_bytes()),
            (0xA0, &[1]),
            (0xA4, &[0xC0]),
            (0xC0, &[0xD0]),
            (0xD0, b"*.mdf"),
        ];
        for (offset, bytes) in fields {
            file[offset..offset + bytes.len()].copy_from_slice(bytes);
        }
        file
    }

    /// Returns an NRG file with one audio track.
    fn nrg_file(samples: &[u8]) -> Vec<u8> {
        let length = samples.len() as u32;
        let mut file = samples.to_vec();
        file.extend(b"CUEX\0\0\0\x10\x01\x01\x01\0\0\0\0\0\x01\xAA\x01\0");
        file.extend((length / 2352).to_be_bytes());
        file.extend(b"DAOX\0\0\0\x40");
        file.extend([0; 22 + 12]);
        file.extend(b"\x09\x30\x07\0\0\x01");
        for offset in [0, 0, u64::from(length)] {
            file.extend(offset.to_be_bytes());
        }
        file.extend(b"END!\0\0\0\0NER5\0\0\0\0");
        file.extend(length.to_be_bytes());
        file
    }

    /// Returns the sorted names of the files in a folder.
    fn file_names(folder: &TemporaryFolder) -> Vec<String> {
        let entries = std::fs::read_dir(folder.path()).unwrap();
        let mut names: Vec<String> = entries
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    /// Returns a progress line without a terminal.
    fn no_progress() -> ProgressLine<Vec<u8>> {
        ProgressLine::new(None)
    }

    #[test]
    fn images_of_all_formats_are_converted() {
        let folder = TemporaryFolder::new("convert_cd_formats");
        folder.write_file("disc.bin", &sheet_data(1));
        folder.write_file("disc.img", &data(9 * 2352, 2));
        folder.write_file("track.wav", &wave_file(&data(2 * 2352 + 40, 5)));
        folder.write_file("mds.mdf", &data(6 * 2048, 6));
        let sound_sheet = SHEET.to_string()
            + "FILE \"track.wav\" WAVE\n  TRACK 03 AUDIO\n    INDEX 01 00:00:00\n";
        // The Q channel of each sector holds a position of track 1 with a valid CRC.
        let mut subchannel = data(96, 3);
        subchannel[12..24].copy_from_slice(&[
            0x01, 0x04, 0x01, 0x05, 0x16, 0x11, 0x00, 0x10, 0x56, 0x34, 0x9A, 0xE2,
        ]);
        folder.write_file("disc.sub", &subchannel.repeat(9));
        let inputs = [
            folder.write_file("disc.CUE", SHEET.as_bytes()),
            folder.write_file("sound.cue", sound_sheet.as_bytes()),
            folder.write_file("disc.ccd", b"[TRACK 1]\nMODE=0\nINDEX 1=0\n"),
            folder.write_file("mds.mds", &mds_file(6)),
            folder.write_file("disc.nrg", &nrg_file(&data(4 * 2352, 7))),
            folder.write_file("disc.iso", &data(7 * 2048, 4)),
        ];
        let sources = file_names(&folder);
        for input in &inputs {
            for codecs in [ChdCodecs::Small, ChdCodecs::Fast] {
                let output = folder.write_file("disc.Chd", OLD_CONTENT);
                convert_cd_image(input, &output, codecs).unwrap();
                let (image, _) = load_cd_image(input).unwrap();
                let (converted, _) = load_cd_image(&output).unwrap();
                assert_eq!(image.first_difference(&converted), None);
                std::fs::remove_file(&output).unwrap();
                assert_eq!(file_names(&folder), sources);
            }
        }
    }

    #[test]
    fn invalid_conversions_keep_the_output() {
        let folder = TemporaryFolder::new("convert_cd_errors");
        let output = folder.write_file("out.chd", OLD_CONTENT);
        folder.write_file("disc.bin", &sheet_data(1)[..5 * 2048]);
        let incomplete = folder.write_file("disc.cue", SHEET.as_bytes());
        let invalid = folder.write_file("invalid.cue", b"no sheet");
        let iso = folder.write_file("disc.iso", &data(2048, 1));
        std::fs::create_dir(folder.path().join("folder.chd")).unwrap();
        let names = file_names(&folder);

        let path = |name: &str| folder.path().join(name);
        let cases: [(&PathBuf, PathBuf, &str); 9] = [
            (&incomplete, output.clone(), "lacks the data of track 2"),
            (&invalid, output.clone(), "no tracks found"),
            (&path("missing.cue"), output.clone(), "Failed to read"),
            (&output, path("new.chd"), "is already a CHD file"),
            (
                &path("disc.bin"),
                output.clone(),
                ".cue, .ccd, .mds, .nrg or .iso",
            ),
            (&iso, path("out.iso"), "must have a .chd extension"),
            (&iso, path("out"), "must have a .chd extension"),
            (&iso, path("folder.chd"), "is a folder"),
            (&iso, path("missing/out.chd"), "failed to create a file"),
        ];
        for (input, output, message) in cases {
            let error = convert_cd_image(input, &output, ChdCodecs::Small).unwrap_err();
            let error = format!("{error:#}");
            assert!(error.contains(message), "{error}");
        }
        assert_eq!(std::fs::read(&output).unwrap(), OLD_CONTENT);
        assert_eq!(file_names(&folder), names);
    }

    /// Verifies that the output is never a source file, also through a link or another spelling of
    /// the path.
    #[test]
    fn the_output_is_no_source_file() {
        let folder = TemporaryFolder::new("convert_cd_overwrite");
        let data_file = folder.write_file("s.chd", &sheet_data(1));
        let sound_file = folder.write_file("track.chd", &wave_file(&data(2352, 5)));
        let sheet = SHEET.replace("disc.bin", "s.chd")
            + "FILE \"track.chd\" WAVE\n  TRACK 03 AUDIO\n    INDEX 01 00:00:00\n";
        let input = folder.write_file("s.cue", sheet.as_bytes());
        std::fs::create_dir(folder.path().join("other")).unwrap();
        let mut outputs = vec![
            data_file.clone(),
            sound_file,
            folder.path().join("other/../s.chd"),
        ];
        #[cfg(unix)]
        for (name, target) in [("data.chd", &data_file), ("sheet.chd", &input)] {
            let link = folder.path().join(name);
            std::os::unix::fs::symlink(target, &link).unwrap();
            outputs.push(link);
        }
        #[cfg(unix)]
        {
            let hard_link = folder.path().join("hard.chd");
            std::fs::hard_link(&data_file, &hard_link).unwrap();
            outputs.push(hard_link);
        }
        let names = file_names(&folder);
        for output in outputs {
            let error = convert_cd_image(&input, &output, ChdCodecs::Small).unwrap_err();
            assert!(error.to_string().contains("is the source file"), "{error}");
        }
        assert_eq!(file_names(&folder), names);
        assert_eq!(std::fs::read(&data_file).unwrap(), sheet_data(1));
        assert_eq!(std::fs::read(&input).unwrap(), sheet.as_bytes());

        convert_cd_image(&input, &folder.path().join("new.chd"), ChdCodecs::Small).unwrap();
    }

    /// Verifies the warning about an ISO file that ends before its volume, and that the conversion
    /// succeeds.
    #[test]
    fn a_short_iso_file_gives_a_warning() {
        let folder = TemporaryFolder::new("convert_cd_iso");
        for (volume_sectors, has_warning) in [(20u32, false), (21, true)] {
            let mut iso = vec![0; 20 * 2048];
            let descriptor = &mut iso[16 * 2048..];
            descriptor[..7].copy_from_slice(b"\x01CD001\x01");
            descriptor[80..84].copy_from_slice(&volume_sectors.to_le_bytes());
            descriptor[128..130].copy_from_slice(&2048u16.to_le_bytes());
            let input = folder.write_file("disc.iso", &iso);
            let (image, _) = load_cd_image(&input).unwrap();
            let expected = has_warning.then_some(
                "The volume of the image has 21 sectors, but the image has only 20 sectors. The \
                 file can be incomplete",
            );
            assert_eq!(describe_missing_sectors(&image).as_deref(), expected);
            let output = folder.path().join("disc.chd");
            convert_cd_image(&input, &output, ChdCodecs::Small).unwrap();
        }
    }

    /// Verifies the warning about unreadable sectors, and that the conversion succeeds.
    #[test]
    fn unreadable_sectors_give_a_warning() {
        let folder = TemporaryFolder::new("convert_cd_unreadable");
        let mut control_file = mds_file(6);
        control_file.resize(0xE0, 0);
        control_file[0x54] = 0xE0;
        for field in [1, 0xE8, 2, 3, 1, 2, 4, 5u32] {
            control_file.extend(field.to_le_bytes());
        }
        let input = folder.write_file("mds.mds", &control_file);
        folder.write_file("mds.mdf", &data(6 * 2048, 6));
        let (image, _) = load_cd_image(&input).unwrap();
        assert_eq!(
            image
                .unreadable_sectors()
                .map(describe_unreadable_sectors)
                .as_deref(),
            Some(
                "The MDS file names 2 sectors that were not readable on the disc. The first one is \
                 at LBA 4 and the last one at LBA 5. The CHD file holds the same fill bytes for \
                 them as the image"
            )
        );
        let output = folder.path().join("disc.chd");
        convert_cd_image(&input, &output, ChdCodecs::Small).unwrap();
    }

    /// Verifies the refusal of an IMG file that is shorter than the disc.
    #[test]
    fn a_short_img_file_is_refused() {
        let folder = TemporaryFolder::new("convert_cd_short");
        let sheet = "[Entry 0]\nSession=1\nPoint=0xa2\nADR=0x01\nPLBA=100\n\
                     [TRACK 1]\nMODE=0\nINDEX 1=0\n";
        let input = folder.write_file("disc.ccd", sheet.as_bytes());
        folder.write_file("disc.img", &data(50 * 2352, 1));
        let output = folder.path().join("out.chd");
        let error = convert_cd_image(&input, &output, ChdCodecs::Small).unwrap_err();
        let error = format!("{error:#}");
        assert!(
            error.contains("lacks the sector at LBA 50 of track 1"),
            "{error}"
        );
        assert_eq!(file_names(&folder), ["disc.ccd", "disc.img"]);
    }

    /// Verifies that a file with another disc, a damaged file and a failed write leave nothing
    /// behind and keep an existing output.
    #[test]
    fn a_failed_verification_removes_the_file() {
        let folder = TemporaryFolder::new("convert_cd_verification");
        let image = CdImage::from_cue(SHEET, sheet_data(1)).unwrap();
        let mut other_data = sheet_data(1);
        *other_data.last_mut().unwrap() ^= 1;
        let other_image = CdImage::from_cue(SHEET, other_data).unwrap();
        let write = |image: &CdImage, file: &mut File| {
            ChdExport::new(image)?.write(file, ChdCodecs::Small, NonZeroUsize::MIN, |_, _| {})
        };

        for old_content in [None, Some(OLD_CONTENT)] {
            let output = folder.path().join("out.chd");
            if let Some(content) = old_content {
                std::fs::write(&output, content).unwrap();
            }
            let convert = |change: &dyn Fn(&mut File) -> Result<u64, CdError>| {
                let result =
                    write_verified(&image, &output, &mut no_progress(), |file, _| change(file));
                assert_eq!(std::fs::read(&output).ok().as_deref(), old_content);
                assert_eq!(
                    file_names(&folder).len(),
                    usize::from(old_content.is_some())
                );
                format!("{:#}", result.unwrap_err())
            };

            let message = convert(&|file| write(&other_image, file));
            assert!(message.contains("differs from the image in the sector at LBA 10 of track 2"));
            let message = convert(&|file| {
                let size = write(&image, file)?;
                file.seek(std::io::SeekFrom::Start(size / 2)).unwrap();
                file.write_all(&[0x5A; 16]).unwrap();
                Ok(size)
            });
            assert!(message.contains("the verification of the CHD file failed"));
            let message = convert(&|file| {
                let size = write(&image, file)?;
                file.set_len(size - 1).unwrap();
                Ok(size)
            });
            assert!(message.contains("the verification of the CHD file failed"));
            let message = convert(&|file| {
                write(&image, file)?;
                Err(CdError::Chd("full disk".to_string()))
            });
            assert!(message.contains("failed to write") && message.contains("full disk"));
        }
    }

    #[test]
    fn the_progress_line_replaces_its_text() {
        let mut output = Vec::new();
        let mut progress = ProgressLine::new(Some(&mut output));
        for text in ["Work: 9 %", "Work: 9 %", "End"] {
            progress.show(text.to_string());
        }
        drop(progress);
        assert_eq!(output, b"\rWork: 9 %\rEnd      \r   \r");
        no_progress().show("text".to_string());
    }
}
