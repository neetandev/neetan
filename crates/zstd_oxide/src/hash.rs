/// First factor of XXH64.
const XXH_PRIME64_1: u64 = 11_400_714_785_074_694_791;
/// Second factor of XXH64.
const XXH_PRIME64_2: u64 = 14_029_467_366_897_019_727;
/// Third factor of XXH64.
const XXH_PRIME64_3: u64 = 1_609_587_929_392_839_161;
/// Fourth factor of XXH64.
const XXH_PRIME64_4: u64 = 9_650_029_242_287_828_579;
/// Fifth factor of XXH64.
const XXH_PRIME64_5: u64 = 2_870_177_450_012_600_261;

/// Computes the XXH64 hash of `input`.
pub(crate) fn xxh64(input: &[u8], seed: u64) -> u64 {
    let (stripes, tail) = input.as_chunks::<32>();
    let mut h64 = if stripes.is_empty() {
        seed.wrapping_add(XXH_PRIME64_5)
    } else {
        let mut accumulators = [
            seed.wrapping_add(XXH_PRIME64_1).wrapping_add(XXH_PRIME64_2),
            seed.wrapping_add(XXH_PRIME64_2),
            seed,
            seed.wrapping_sub(XXH_PRIME64_1),
        ];
        for stripe in stripes {
            let (lanes, _) = stripe.as_chunks::<8>();
            for (accumulator, lane) in accumulators.iter_mut().zip(lanes) {
                *accumulator = xxh64_round(*accumulator, u64::from_le_bytes(*lane));
            }
        }
        let [v1, v2, v3, v4] = accumulators;
        let merged = v1
            .rotate_left(1)
            .wrapping_add(v2.rotate_left(7))
            .wrapping_add(v3.rotate_left(12))
            .wrapping_add(v4.rotate_left(18));
        accumulators.into_iter().fold(merged, xxh64_merge_round)
    };

    h64 = h64.wrapping_add(input.len() as u64);
    let (lanes, tail) = tail.as_chunks::<8>();
    for lane in lanes {
        h64 ^= xxh64_round(0, u64::from_le_bytes(*lane));
        h64 = h64
            .rotate_left(27)
            .wrapping_mul(XXH_PRIME64_1)
            .wrapping_add(XXH_PRIME64_4);
    }
    let (lanes, tail) = tail.as_chunks::<4>();
    for lane in lanes {
        h64 ^= u64::from(u32::from_le_bytes(*lane)).wrapping_mul(XXH_PRIME64_1);
        h64 = h64
            .rotate_left(23)
            .wrapping_mul(XXH_PRIME64_2)
            .wrapping_add(XXH_PRIME64_3);
    }
    for &byte in tail {
        h64 ^= u64::from(byte).wrapping_mul(XXH_PRIME64_5);
        h64 = h64.rotate_left(11).wrapping_mul(XXH_PRIME64_1);
    }
    xxh64_avalanche(h64)
}

/// Adds one lane to an accumulator.
fn xxh64_round(acc: u64, lane: u64) -> u64 {
    acc.wrapping_add(lane.wrapping_mul(XXH_PRIME64_2))
        .rotate_left(31)
        .wrapping_mul(XXH_PRIME64_1)
}

/// Adds an accumulator to the hash.
fn xxh64_merge_round(acc: u64, val: u64) -> u64 {
    (acc ^ xxh64_round(0, val))
        .wrapping_mul(XXH_PRIME64_1)
        .wrapping_add(XXH_PRIME64_4)
}

/// Mixes the bits of the hash.
fn xxh64_avalanche(mut h64: u64) -> u64 {
    h64 ^= h64 >> 33;
    h64 = h64.wrapping_mul(XXH_PRIME64_2);
    h64 ^= h64 >> 29;
    h64 = h64.wrapping_mul(XXH_PRIME64_3);
    h64 ^= h64 >> 32;
    h64
}

/// Returns a hash of `h_bits` bits of the five low bytes of `value`.
pub(crate) fn zstd_hash5(value: u64, h_bits: u32) -> usize {
    let prime = 889_523_592_379u64;
    (value << 24).wrapping_mul(prime).wrapping_shr(64 - h_bits) as usize
}

/// Returns the position of the highest set bit of `value`, which is not zero.
pub(crate) const fn highbit32(value: u32) -> u32 {
    value.ilog2()
}
