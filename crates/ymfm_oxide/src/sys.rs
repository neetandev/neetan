save_state::runtime_state! {
/// Single-channel output sample from OPL/OPL2/Y8950 chips.
///
/// Contains one mono FM output sample.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct YmfmOutput1 {
    /// Per-channel sample data: `[FM]`.
    pub data: [i32; 1],
}}

save_state::runtime_state! {
/// Four-channel output sample from the YM2203.
///
/// Contains one sample per output channel: `data[0]` is the FM output,
/// `data[1..4]` are the three SSG (PSG) channels. Values are signed
/// 32-bit integers that should be clamped to 16-bit range for playback.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct YmfmOutput4 {
    /// Per-channel sample data: `[FM, SSG-A, SSG-B, SSG-C]`.
    pub data: [i32; 4],
}}

save_state::runtime_state! {
/// Write to a register of the SSG part of an FM chip.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SsgWrite {
    /// Number of the register, below [`SSG_GENERATOR_REGISTERS`](crate::SSG_GENERATOR_REGISTERS).
    pub register: u8,
    /// Written value.
    pub value: u8,
}}

impl save_state::ValidateState for SsgWrite {
    fn validate_state(&self, _context: &()) -> Result<(), save_state::StateValidationError> {
        if usize::from(self.register) >= crate::SSG_GENERATOR_REGISTERS {
            return Err(save_state::StateValidationError::new(
                "SSG write has an invalid register",
            ));
        }
        Ok(())
    }
}

save_state::runtime_state! {
/// Two-channel output sample from the OPN2 family (YM2612/YM3438/YMF276).
///
/// Contains one stereo FM sample: `data[0]` is the left output and `data[1]`
/// is the right output. Values are signed 32-bit integers.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct YmfmOutput2 {
    /// Per-channel sample data: `[FM_L, FM_R]`.
    pub data: [i32; 2],
}}

save_state::runtime_state! {
/// Three-channel output sample from the YM2608.
///
/// Contains one sample per output group: `data[0]` is the left FM output,
/// `data[1]` is the right FM output, `data[2]` is the SSG output.
/// Values are signed 32-bit integers.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct YmfmOutput3 {
    /// Per-channel sample data: `[FM_L, FM_R, SSG]`.
    pub data: [i32; 3],
}}

save_state::runtime_state! {
/// Six-channel output sample from the YMF278B (OPL4).
///
/// Contains `[FM_2, FM_3, PCM_2, PCM_3, MIX_L, MIX_R]`: the FM outputs 2 and 3,
/// the PCM outputs 2 and 3, and the left and right mix of the FM outputs 0 and 1
/// with the PCM outputs 0 and 1. Values are signed 32-bit integers.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct YmfmOutput6 {
    /// Per-channel sample data: `[FM_2, FM_3, PCM_2, PCM_3, MIX_L, MIX_R]`.
    pub data: [i32; 6],
}}

/// Timer change requested by a YMFM chip.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum YmfmTimerUpdate {
    /// Cancel the timer.
    Cancel,
    /// Schedule the timer after the given number of chip input clocks.
    Schedule(u32),
}

impl save_state::StateEncode for YmfmTimerUpdate {
    fn encode_state(&self, output: &mut alloc::vec::Vec<u8>) {
        match self {
            Self::Cancel => save_state::StateEncode::encode_state(&0u8, output),
            Self::Schedule(clocks) => {
                save_state::StateEncode::encode_state(&1u8, output);
                save_state::StateEncode::encode_state(clocks, output);
            }
        }
    }
}

impl save_state::StateDecode for YmfmTimerUpdate {
    fn decode_state(
        decoder: &mut save_state::StateDecoder<'_>,
    ) -> Result<Self, save_state::StateDecodeError> {
        match <u8 as save_state::StateDecode>::decode_state(decoder)? {
            0 => Ok(Self::Cancel),
            1 => Ok(Self::Schedule(
                <u32 as save_state::StateDecode>::decode_state(decoder)?,
            )),
            _ => Err(save_state::StateDecodeError::InvalidTag),
        }
    }
}
