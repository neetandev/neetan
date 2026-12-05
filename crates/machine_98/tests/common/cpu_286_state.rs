//! Real mode start state of the 80286 for the PC-9801VX tests.

/// Returns a real mode 80286 state with IP `ip`, SP `sp`, segment registers 0 and IF clear.
pub fn real_mode_state(ip: u16, sp: u16) -> cpu_286::CpuState {
    cpu_286::CpuState {
        ip,
        sp,
        flags: 0x0002,
        msw: 0xFFF0,
        ..cpu_286::CpuState::default()
    }
    .with_real_mode_caches()
}
