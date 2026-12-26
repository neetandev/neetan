//! Search of READ ID for the next ID field.

use super::{
    Upd765aFdc,
    missing_sector::{SectorIdentifier, sector_identifier},
};
use crate::{
    floppy::{FloppyImage, d88::D88MediaType},
    floppy_drive::{TrackLayout, disk_access::recorded_sector},
};

/// Bits of one revolution of 2HD media: 500 kbit/s at 360 rpm.
const HIGH_DENSITY_BITS_PER_REVOLUTION: u32 = 500_000 / 6;
/// Bits of one revolution of 1D, 1DD, 2D and 2DD media: 250 kbit/s at 300 rpm.
const DOUBLE_DENSITY_BITS_PER_REVOLUTION: u32 = 250_000 / 5;

impl Upd765aFdc {
    /// Returns the ID field that READ ID reads next when the IDs of a track
    /// follow one another in recording order, and the sequence number of the ID
    /// field after it.
    pub fn identifier_in_sequence(
        &self,
        image: Option<&FloppyImage>,
    ) -> Option<(SectorIdentifier, u8)> {
        let image = image?;
        let track_index = self.current_track_index();
        let slots = image.slots_in_mode(track_index, self.state.mf);
        let number = usize::from(self.state.crcn);
        let slot = *slots.get(number.checked_rem(slots.len())?)?;
        let sector = image.sector_at_index(track_index, slot)?;
        Some((
            sector_identifier(sector),
            ((number + 1) % slots.len()) as u8,
        ))
    }

    /// Returns the next ID field that starts under the selected head at or
    /// after `cycle`, and the cycle at which it has passed the head. The index
    /// pulses come at the multiples of `revolution_cycles`. The fields in the other
    /// recording mode pass the head unread. Returns `None` for a track without an
    /// ID field in the recording mode of the command.
    pub fn next_identifier(
        &self,
        image: &FloppyImage,
        cycle: u64,
        revolution_cycles: u64,
    ) -> Option<(SectorIdentifier, u64)> {
        let track_index = self.current_track_index();
        let sectors: Vec<_> = image
            .slots_from_index(track_index)
            .filter_map(|slot| image.sector_at_index(track_index, slot))
            .collect();
        let recorded: Vec<_> = sectors
            .iter()
            .map(|sector| recorded_sector(sector))
            .collect();
        let bits_per_revolution = match image.media_type {
            D88MediaType::Disk2HD => HIGH_DENSITY_BITS_PER_REVOLUTION,
            D88MediaType::Disk1D
            | D88MediaType::Disk1DD
            | D88MediaType::Disk2D
            | D88MediaType::Disk2DD => DOUBLE_DENSITY_BITS_PER_REVOLUTION,
        };
        let cells_per_revolution =
            bits_per_revolution / TrackLayout::cell_encoding(&recorded).bits_per_byte();
        let layout = TrackLayout::standard(&recorded, cells_per_revolution);
        let index_cycle = cycle - cycle % revolution_cycles;
        [index_cycle, index_cycle + revolution_cycles]
            .into_iter()
            .flat_map(|index_cycle| {
                let cell_cycle = move |cell: u32| {
                    index_cycle
                        + u64::from(cell) * revolution_cycles / u64::from(cells_per_revolution)
                };
                sectors
                    .iter()
                    .zip(layout.sectors())
                    .filter(|(sector, _)| sector.recorded_in_mfm() == self.state.mf)
                    .map(move |(sector, placement)| {
                        (
                            sector_identifier(sector),
                            cell_cycle(placement.id_address_mark),
                            cell_cycle(placement.id_end),
                        )
                    })
            })
            .find(|&(_, start_cycle, _)| start_cycle >= cycle)
            .map(|(identifier, _, end_cycle)| (identifier, end_cycle))
    }
}
