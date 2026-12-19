//! Search of READ ID for the next ID field on the turning track.

use super::{
    Upd765aFdc,
    missing_sector::{SectorIdentifier, recorded_in_mfm, sector_identifier},
};
use crate::{
    floppy::{FloppyImage, d88::D88MediaType},
    floppy_drive::{RecordedSector, TrackEncoding, TrackLayout},
};

/// Bits of one revolution of 2HD media: 500 kbit/s at 360 rpm.
const HIGH_DENSITY_BITS_PER_REVOLUTION: u32 = 500_000 / 6;
/// Bits of one revolution of 2D and 2DD media: 250 kbit/s at 300 rpm.
const DOUBLE_DENSITY_BITS_PER_REVOLUTION: u32 = 250_000 / 5;

impl Upd765aFdc {
    /// Returns the next ID field that starts under the selected head at or
    /// after `cycle`, and the cycle at which it has passed the head. The index
    /// pulses come at the multiples of `revolution_cycles`. Returns `None` for a
    /// track without an ID field in the recording mode of the command. The first
    /// sector names the mode of the track.
    pub fn next_identifier(
        &self,
        image: &FloppyImage,
        cycle: u64,
        revolution_cycles: u64,
    ) -> Option<(SectorIdentifier, u64)> {
        let track_index = self.current_track_index();
        let sectors: Vec<_> = (0..image.sector_count(track_index))
            .filter_map(|slot| image.sector_at_index(track_index, slot))
            .collect();
        if recorded_in_mfm(sectors.first()?) != self.state.mf {
            return None;
        }
        let encoding = if self.state.mf {
            TrackEncoding::Mfm
        } else {
            TrackEncoding::Fm
        };
        let bits_per_revolution = match image.media_type {
            D88MediaType::Disk2HD => HIGH_DENSITY_BITS_PER_REVOLUTION,
            D88MediaType::Disk2D | D88MediaType::Disk2DD => DOUBLE_DENSITY_BITS_PER_REVOLUTION,
        };
        let cells_per_revolution = bits_per_revolution / encoding.bits_per_byte();
        let recorded: Vec<_> = sectors
            .iter()
            .map(|sector| RecordedSector {
                size_code: sector.size_code,
                data_length: sector.data.len(),
            })
            .collect();
        let layout = TrackLayout::standard(encoding, &recorded, cells_per_revolution);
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
