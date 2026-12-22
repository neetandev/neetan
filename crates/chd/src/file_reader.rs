//! Access to the parts of a file with a check against its size.

use std::io::{Read, Seek, SeekFrom};

use crate::ChdError;

/// A file with a known size.
pub(crate) struct FileReader<'a, R: ?Sized> {
    /// The file.
    reader: &'a mut R,
    /// Number of bytes in the file.
    length: u64,
}

impl<'a, R: Read + Seek + ?Sized> FileReader<'a, R> {
    /// Determines the size of a file.
    pub(crate) fn new(reader: &'a mut R) -> Result<Self, ChdError> {
        let length = reader.seek(SeekFrom::End(0))?;
        Ok(Self { reader, length })
    }

    /// Checks that a range lies in the file.
    pub(crate) fn check_range(&self, offset: u64, length: u64) -> Result<(), ChdError> {
        match offset.checked_add(length) {
            Some(end) if end <= self.length => Ok(()),
            Some(_) | None => Err(ChdError::Truncated),
        }
    }

    /// Reads the bytes at an offset into a slice.
    pub(crate) fn read_into(&mut self, offset: u64, output: &mut [u8]) -> Result<(), ChdError> {
        self.check_range(offset, output.len() as u64)?;
        self.reader.seek(SeekFrom::Start(offset))?;
        self.reader.read_exact(output)?;
        Ok(())
    }

    /// Reads the bytes at an offset into an array.
    pub(crate) fn read_array<const N: usize>(&mut self, offset: u64) -> Result<[u8; N], ChdError> {
        let mut bytes = [0; N];
        self.read_into(offset, &mut bytes)?;
        Ok(bytes)
    }

    /// Reads the bytes at an offset into new memory after the check of the range.
    pub(crate) fn read_vector(&mut self, offset: u64, length: usize) -> Result<Vec<u8>, ChdError> {
        self.check_range(offset, length as u64)?;
        let mut bytes = vec![0; length];
        self.read_into(offset, &mut bytes)?;
        Ok(bytes)
    }
}

/// Returns the big endian number in at most 8 bytes.
pub(crate) fn big_endian(bytes: &[u8]) -> u64 {
    bytes
        .iter()
        .fold(0, |value, &byte| (value << 8) | u64::from(byte))
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use super::*;

    /// Verifies the reads up to the end of the file and the error for all ranges past it.
    #[test]
    fn ranges_past_the_end_are_refused() {
        let mut file = Cursor::new([1u8, 2, 3, 4]);
        let mut reader = FileReader::new(&mut file).unwrap();
        assert_eq!(reader.read_array::<2>(2).unwrap(), [3, 4]);
        assert_eq!(reader.read_vector(1, 3).unwrap(), [2, 3, 4]);
        assert_eq!(reader.read_vector(4, 0).unwrap(), []);
        for (offset, length) in [(4, 1), (0, 5), (5, 0), (u64::MAX, 1), (1, usize::MAX)] {
            assert!(matches!(
                reader.read_vector(offset, length),
                Err(ChdError::Truncated)
            ));
        }
    }

    /// Verifies the conversion of numbers with 2, 3, 6 and 8 bytes.
    #[test]
    fn numbers_are_big_endian() {
        assert_eq!(big_endian(&[0x12, 0x34]), 0x1234);
        assert_eq!(big_endian(&[1, 2, 3]), 0x01_0203);
        assert_eq!(big_endian(&[1, 2, 3, 4, 5, 6]), 0x0102_0304_0506);
        assert_eq!(big_endian(&[0xFF; 8]), u64::MAX);
    }
}
