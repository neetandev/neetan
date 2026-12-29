//! Machine construction and startup configuration shared across frontends.

use std::path::Path;

#[cfg(any(feature = "towns", feature = "at"))]
use common::BootDevice;
#[cfg(any(
    feature = "pc98",
    feature = "pc88",
    feature = "towns",
    feature = "x68k"
))]
use common::CpuMode;
use common::{
    AutomatedMachine, Machine, NoTrace, SharedHostDateTimeSource, StringError, TraceSink, info,
    tracing::ApplicationTraceSink, warn,
};
#[cfg(feature = "pc98")]
use common::{Context, MachineModel, bail, ensure};
#[cfg(feature = "pc60")]
use machine_60::{Pc6000Bus, Pc6000Model};
#[cfg(feature = "pc88")]
use machine_88::{ClockSelect, Pc8801Bus, Pc8801Model};
#[cfg(feature = "pc88va")]
use machine_88va::{Pc88VaBus, Pc88VaModel};
#[cfg(feature = "pc98")]
use machine_98::Pc9801Bus;
#[cfg(feature = "at")]
use machine_at::{AtBootDevice, AtBus};
#[cfg(feature = "fm7")]
use machine_fm7::{Fm7Bus, Fm7Model, JoystickPortDevice};
#[cfg(feature = "msx")]
use machine_msx::{MsxBus, MsxModel};
#[cfg(feature = "towns")]
use machine_towns::{TownsBootDevice, TownsBus, TownsModel, TownsPadType};
#[cfg(feature = "x1")]
use machine_x1::{X1Bus, X1Model};
#[cfg(feature = "x68k")]
use machine_x68k::{X68kBus, X68kModel};

#[cfg(feature = "pc98")]
use crate::config::ForceGdcClock;
use crate::{
    InitError,
    config::{self, EmulatorConfig, Target},
};

/// Builds a fully configured machine for the interactive frontend.
pub fn initialize_machine(
    config: &EmulatorConfig,
    sample_rate: u32,
    rtc: SharedHostDateTimeSource,
) -> Result<Box<dyn Machine>, InitError> {
    let mut machine = match config.target {
        #[cfg(feature = "pc98")]
        Target::Pc98 => initialize_pc98_machine(config, sample_rate),
        #[cfg(feature = "pc88")]
        Target::Pc88 => initialize_pc88_machine(config, sample_rate),
        #[cfg(feature = "pc88va")]
        Target::Pc88Va => initialize_pc88va_machine(config, sample_rate),
        #[cfg(feature = "pc60")]
        Target::Pc60 => initialize_pc60_machine(config, sample_rate),
        #[cfg(feature = "msx")]
        Target::Msx => initialize_msx_machine(config, sample_rate),
        #[cfg(feature = "towns")]
        Target::Towns => initialize_towns_machine(config, sample_rate),
        #[cfg(feature = "x1")]
        Target::X1 => initialize_x1_machine(config, sample_rate),
        #[cfg(feature = "fm7")]
        Target::Fm7 => initialize_fm7_machine(config, sample_rate),
        #[cfg(feature = "x68k")]
        Target::X68k => initialize_x68k_machine(config, sample_rate),
        #[cfg(feature = "at")]
        Target::At => initialize_at_machine(config, sample_rate),
    }?;
    configure_machine(machine.as_mut(), config, rtc)?;
    Ok(machine)
}

/// Applies shared host services, the line doubling and startup peripherals after construction.
fn configure_machine(
    machine: &mut dyn Machine,
    config: &EmulatorConfig,
    rtc: SharedHostDateTimeSource,
) -> Result<(), InitError> {
    machine.set_host_date_time_source(rtc);
    machine.set_line_doubling(config.line_doubling);
    let capabilities = machine.startup_capabilities();

    if let Some(cassette_path) = config.cassette.as_ref() {
        if capabilities.cassette {
            let description = machine
                .insert_cassette(cassette_path)
                .map_err(StringError)?;
            info!("Inserted cassette {description}");
        } else {
            warn!("Cassette option is ignored for this machine");
        }
    }

    for (drive, hard_disk_path) in [&config.hdd1, &config.hdd2].into_iter().enumerate() {
        let Some(hard_disk_path) = hard_disk_path else {
            continue;
        };
        if capabilities.hard_disk {
            let description = machine
                .insert_hdd_from_path(drive, hard_disk_path)
                .map_err(StringError)?;
            info!("Inserted {description}");
        } else {
            warn!("HDD{} option is ignored for this machine", drive + 1);
        }
    }

    if let Some(printer_path) = config.printer.as_ref() {
        if capabilities.printer {
            machine.attach_printer(printer_path).map_err(StringError)?;
            info!("Printer attached: {}", printer_path.display());
        } else {
            warn!("Printer option is ignored for this machine");
        }
    }

    match config.midi {
        config::MidiDevice::None => {}
        config::MidiDevice::Mt32 => {
            configure_mt32(machine, capabilities.mt32, config.mt32_roms.as_deref())
        }
        config::MidiDevice::Sc55 => {
            configure_sc55(machine, capabilities.sc55, config.sc55_roms.as_deref())
        }
    }
    Ok(())
}

/// Builds a fully configured automated machine for the headless frontend.
pub fn initialize_automated_machine(
    config: EmulatorConfig,
    rtc: SharedHostDateTimeSource,
    sample_rate: u32,
    trace_sink: ApplicationTraceSink,
) -> Result<Box<dyn AutomatedMachine>, InitError> {
    let mut machine: Box<dyn AutomatedMachine> = match config.target {
        #[cfg(feature = "pc98")]
        Target::Pc98 => initialize_pc98_machine_with(
            &config,
            sample_rate,
            trace_sink,
            Pc9801Bus::new_with_trace_sink,
            machine_98::build_automated_machine,
        )?,
        #[cfg(feature = "pc88")]
        Target::Pc88 => initialize_pc88_machine_with(
            &config,
            sample_rate,
            trace_sink,
            Pc8801Bus::new_with_trace_sink,
            machine_88::build_automated_machine,
        )?,
        #[cfg(feature = "pc88va")]
        Target::Pc88Va => initialize_pc88va_machine_with(
            &config,
            sample_rate,
            trace_sink,
            Pc88VaBus::new_with_trace_sink,
            machine_88va::build_automated_machine,
        )?,
        #[cfg(feature = "pc60")]
        Target::Pc60 => initialize_pc60_machine_with(
            &config,
            sample_rate,
            trace_sink,
            Pc6000Bus::new_with_trace_sink,
            machine_60::build_automated_machine,
        )?,
        #[cfg(feature = "msx")]
        Target::Msx => initialize_msx_machine_with(
            &config,
            sample_rate,
            trace_sink,
            MsxBus::new_with_trace_sink,
            machine_msx::build_automated_machine,
        )?,
        #[cfg(feature = "towns")]
        Target::Towns => initialize_towns_machine_with(
            &config,
            sample_rate,
            trace_sink,
            |model, cpu_mode, roms, sr, t| {
                TownsBus::new_with_trace_sink(model, cpu_mode, roms, sr, t)
            },
            machine_towns::build_automated_machine,
        )?,
        #[cfg(feature = "x1")]
        Target::X1 => initialize_x1_machine_with(
            &config,
            sample_rate,
            trace_sink,
            X1Bus::new_with_trace_sink,
            machine_x1::build_automated_machine,
        )?,
        #[cfg(feature = "fm7")]
        Target::Fm7 => initialize_fm7_machine_with(
            &config,
            sample_rate,
            trace_sink,
            Fm7Bus::new_with_trace_sink,
            machine_fm7::build_automated_machine,
        )?,
        #[cfg(feature = "x68k")]
        Target::X68k => initialize_x68k_machine_with(
            &config,
            sample_rate,
            trace_sink,
            |model, cpu_mode, roms, sr, t| {
                X68kBus::new_with_trace_sink(model, cpu_mode, roms, sr, t)
            },
            machine_x68k::build_automated_machine,
        )?,
        #[cfg(feature = "at")]
        Target::At => initialize_at_machine_with(
            &config,
            sample_rate,
            trace_sink,
            |cpu_clock_hz, ram_size, roms, sr, t| {
                AtBus::new_with_trace_sink(cpu_clock_hz, ram_size, roms, sr, t)
            },
            machine_at::build_automated_machine,
        )?,
    };
    configure_common(machine.as_mut(), &config, rtc);
    Ok(machine)
}

/// Applies the host date-time source, the line doubling and the MIDI module to a machine.
fn configure_common(
    machine: &mut dyn Machine,
    config: &EmulatorConfig,
    rtc: SharedHostDateTimeSource,
) {
    machine.set_host_date_time_source(rtc);
    machine.set_line_doubling(config.line_doubling);
    let capabilities = machine.startup_capabilities();
    match config.midi {
        config::MidiDevice::None => {}
        config::MidiDevice::Mt32 => {
            configure_mt32(machine, capabilities.mt32, config.mt32_roms.as_deref())
        }
        config::MidiDevice::Sc55 => {
            configure_sc55(machine, capabilities.sc55, config.sc55_roms.as_deref())
        }
    }
}

/// Installs the selected MT-32 module when supported and available.
fn configure_mt32(machine: &mut dyn Machine, supported: bool, rom_directory: Option<&Path>) {
    if !supported {
        warn!("MT-32 MIDI is ignored for this machine");
        return;
    }
    let Some(rom_directory) = rom_directory else {
        warn!("MIDI device set to MT-32, but no MT-32 ROM directory specified (--mt32-roms)");
        return;
    };
    #[cfg(feature = "mt32")]
    match machine.install_mt32(rom_directory) {
        Ok(()) => info!("Loaded MT-32 sound module (munt)"),
        Err(error) => warn!("MT-32 unavailable: {error}"),
    }
    #[cfg(not(feature = "mt32"))]
    {
        let _ = (machine, rom_directory);
        warn!("MT-32 ROM path specified, but MT-32 support was not compiled in");
    }
}

/// Installs the selected SC-55 module when supported and available.
fn configure_sc55(machine: &mut dyn Machine, supported: bool, rom_directory: Option<&Path>) {
    if !supported {
        warn!("SC-55 MIDI is ignored for this machine");
        return;
    }
    let Some(rom_directory) = rom_directory else {
        warn!("MIDI device set to SC-55, but no SC-55 ROM directory specified (--sc55-roms)");
        return;
    };
    #[cfg(feature = "sc55")]
    match machine.install_sc55(rom_directory) {
        Ok(()) => info!("Loaded Nuked-SC55 sound module"),
        Err(error) => warn!("SC-55 unavailable: {error}"),
    }
    #[cfg(not(feature = "sc55"))]
    {
        let _ = (machine, rom_directory);
        warn!("SC-55 ROM path specified, but SC-55 support was not compiled in");
    }
}

/// Builds the concrete untraced PC-98 machine inside `machine_98`.
#[cfg(feature = "pc98")]
fn initialize_pc98_machine(
    config: &EmulatorConfig,
    sample_rate: u32,
) -> Result<Box<dyn Machine>, InitError> {
    initialize_pc98_machine_with(
        config,
        sample_rate,
        NoTrace,
        |model, cpu_mode, sample_rate, _| Pc9801Bus::new(model, cpu_mode, sample_rate),
        machine_98::build_untraced_machine,
    )
}

/// Applies shared PC-98 setup before selecting a concrete machine.
#[cfg(feature = "pc98")]
fn initialize_pc98_machine_with<T, R, BuildBus, BuildMachine>(
    config: &EmulatorConfig,
    sample_rate: u32,
    tracer: T,
    build_bus: BuildBus,
    build_machine: BuildMachine,
) -> Result<R, InitError>
where
    T: TraceSink + 'static,
    BuildBus: FnOnce(MachineModel, CpuMode, u32, T) -> Pc9801Bus<T>,
    BuildMachine: FnOnce(MachineModel, Pc9801Bus<T>) -> R,
{
    let model = config.machine;

    info!("Selected machine model {model}");

    let mut bus = build_bus(model, config.cpu_mode, sample_rate, tracer);
    bus.set_boot_device(config.boot_device);
    bus.set_dos_version(config.dos_version);

    // EMS / XMS configuration gated by machine capability
    if model.ems_compatible() {
        bus.set_ems_enabled(config.ems);
    }
    if model.xms_compatible() {
        bus.set_xms_enabled(config.xms);
        if model.xms_32_compatible() {
            bus.set_xms_32_enabled(config.xms);
        }
    }

    // GDC clock rate configuration logic
    match (
        model.has_pegc(),
        model.has_5mhz_graphics_gdc_switch(),
        config.force_gdc_clock,
    ) {
        // PEGC machines (PC-9821): default to 5 MHz
        (true, _, None) => {
            bus.set_gdc_clock_5mhz();
        }
        (true, _, Some(ForceGdcClock::Force5)) => {
            bus.set_gdc_clock_5mhz();
            info!("GDC clock forced to 5 MHz (400-line graphics mode)");
        }
        (true, _, Some(ForceGdcClock::Force2_5)) => {
            info!("GDC clock forced to 2.5 MHz (200-line compatibility mode)");
        }
        // Machines with the 5 MHz switch and without the PEGC (PC-9801VX/RS/RA): default to
        // 2.5 MHz
        (false, true, Some(ForceGdcClock::Force5)) => {
            bus.set_gdc_clock_5mhz();
            info!("GDC clock forced to 5 MHz (400-line graphics mode)");
        }
        (false, true, Some(ForceGdcClock::Force2_5)) => {
            info!("GDC clock forced to 2.5 MHz (200-line compatibility mode)");
        }
        (false, true, None) => {}
        // Machines without the 5 MHz switch (PC-9801F/VM): 2.5 MHz only
        (false, false, Some(ForceGdcClock::Force5)) => {
            warn!("{model} does not support 5 MHz GDC clock, ignoring --force-gdc-clock 5");
        }
        (false, false, Some(ForceGdcClock::Force2_5)) | (false, false, None) => {}
    }

    if config.bios && config.debug_bios.is_some() {
        bail!("--bios and --debug-bios cannot be used together");
    }

    let real_bios_roms = if config.bios {
        let rom_dir = config
            .pc98_roms
            .as_deref()
            .ok_or_else(|| StringError("--bios requires --pc98-roms <DIR>".into()))?;
        let roms = machine_98::load_rom_set(model, rom_dir).map_err(|error| {
            StringError(format!(
                "Failed to load PC-98 ROM set from {}: {error}",
                rom_dir.display()
            ))
        })?;
        Some((rom_dir, roms))
    } else {
        None
    };

    if let Some(ref debug_path) = config.debug_bios {
        let bios_rom = std::fs::read(debug_path).with_context(|| {
            format!(
                "Failed to read debug BIOS ROM from {}",
                debug_path.display()
            )
        })?;
        ensure!(
            model.is_valid_bios_rom_size(bios_rom.len()),
            "Debug BIOS ROM is {} bytes, which is not a valid size for {}: {}",
            bios_rom.len(),
            model,
            debug_path.display(),
        );
        info!(
            "Loaded debug BIOS ROM ({} bytes) from {}",
            bios_rom.len(),
            debug_path.display()
        );
        bus.load_bios_rom(&bios_rom);
    } else if let Some((rom_dir, roms)) = &real_bios_roms {
        if let Some(bios_rom) = roms.bios.as_ref() {
            info!("Loaded BIOS ROM ({} bytes) for {}", bios_rom.len(), model);
            bus.load_bios_rom(bios_rom);
        } else {
            bail!(
                "could not assemble the BIOS for {} from {}: install the MAME `{}` ROM set \
                 (required chip digests: {})",
                model,
                rom_dir.display(),
                machine_98::required_mame_set(model),
                machine_98::accepted_bios_digests(model).join(" or "),
            );
        }
    } else {
        info!("No BIOS ROM selected - running in HLE BIOS mode");
    }

    let font_rom = select_pc98_font_rom(
        model,
        real_bios_roms
            .as_ref()
            .map(|(rom_dir, roms)| (*rom_dir, roms)),
    )?;
    bus.load_font_rom(font_rom);

    match config.graphicboard {
        config::GraphicboardType::None => {}
        config::GraphicboardType::Ga1280a => {
            bus.install_ga1280a();
            info!("Installed I-O DATA GA-1280A graphics accelerator");
        }
    }

    match config.soundboard {
        config::SoundboardType::None => {}
        config::SoundboardType::Sb14 => {
            bus.install_soundboard_14();
            info!("Installed PC-9801-14 sound board (TMS3631 8ch synth)");
        }
        config::SoundboardType::Sb26k => {
            bus.install_soundboard_26k(false);
            info!("Installed PC-9801-26K sound board (YM2203 OPN)");
        }
        config::SoundboardType::Sb86 => {
            bus.install_soundboard_86(None, config.adpcm_ram);
            info!("Installed PC-9801-86 sound board (YM2608 OPNA + PCM86)");
        }
        config::SoundboardType::Sb86And26k => {
            bus.install_soundboard_26k(true);
            info!("Installed PC-9801-26K sound board (YM2203 OPN) at alternate ports");
            bus.install_soundboard_86(None, config.adpcm_ram);
            info!("Installed PC-9801-86 sound board (YM2608 OPNA + PCM86)");
        }
        config::SoundboardType::Sb16 => {
            bus.install_sound_blaster_16();
            info!("Installed Sound Blaster 16 (CT2720, YMF262 OPL3 + CT1741 DSP)");
        }
        config::SoundboardType::Sb16And26k => {
            bus.install_soundboard_26k(false);
            info!("Installed PC-9801-26K sound board (YM2203 OPN)");
            bus.install_sound_blaster_16();
            info!("Installed Sound Blaster 16 (CT2720, YMF262 OPL3 + CT1741 DSP)");
        }
        config::SoundboardType::Amd98 => {
            bus.install_soundboard_amd98();
            info!("Installed System Sacom AMD-98 sound board (three AY-3-8910)");
        }
    }

    // In real-BIOS mode the PC-9801-26K sound BIOS ROM (CC000-CFFFF) replaces the
    // built-in stub of the board.
    let has_26k_board = matches!(
        config.soundboard,
        config::SoundboardType::Sb26k
            | config::SoundboardType::Sb86And26k
            | config::SoundboardType::Sb16And26k
    );
    if config.bios && has_26k_board {
        match real_bios_roms
            .as_ref()
            .and_then(|(_, roms)| roms.sound.as_ref())
        {
            Some(sound_rom) => {
                info!("Loaded PC-9801-26K sound ROM ({} bytes)", sound_rom.len());
                bus.load_sound_rom(Some(sound_rom));
            }
            None => info!("No 26K sound ROM found - using built-in sound BIOS stub"),
        }
    }

    Ok(build_machine(model, bus))
}

/// Selects the PC-98 font ROM. A real-BIOS run with the ROM folder and the ROM set
/// scanned from it in `real_bios_roms` takes the font ROM of that set and fails
/// without one. A run without `real_bios_roms` takes the built-in font ROM.
#[cfg(feature = "pc98")]
fn select_pc98_font_rom<'roms>(
    model: MachineModel,
    real_bios_roms: Option<(&Path, &'roms machine_98::LoadedRoms)>,
) -> Result<&'roms [u8], InitError> {
    let Some((rom_dir, roms)) = real_bios_roms else {
        info!(
            "Using built-in font ROM ({} bytes)",
            machine_98::BUILTIN_FONT_ROM.len()
        );
        return Ok(machine_98::BUILTIN_FONT_ROM);
    };
    let Some(font_rom) = roms.font.as_deref() else {
        bail!(
            "no font ROM for {} in {}: install one of the font dumps (accepted digests: {})",
            model,
            rom_dir.display(),
            machine_98::accepted_font_digests(model).join(", "),
        );
    };
    info!("Loaded font ROM ({} bytes) for {}", font_rom.len(), model);
    Ok(font_rom)
}

/// Builds the concrete untraced PC-88 machine inside `machine_88`.
#[cfg(feature = "pc88")]
fn initialize_pc88_machine(
    config: &EmulatorConfig,
    sample_rate: u32,
) -> Result<Box<dyn Machine>, InitError> {
    initialize_pc88_machine_with(
        config,
        sample_rate,
        NoTrace,
        |model, clock_select, sample_rate, _| Pc8801Bus::new(model, clock_select, sample_rate),
        machine_88::build_untraced_machine,
    )
}

/// Applies shared PC-88 setup before selecting a concrete machine.
#[cfg(feature = "pc88")]
fn initialize_pc88_machine_with<T, R, BuildBus, BuildMachine>(
    config: &EmulatorConfig,
    sample_rate: u32,
    tracer: T,
    build_bus: BuildBus,
    build_machine: BuildMachine,
) -> Result<R, InitError>
where
    T: TraceSink + 'static,
    BuildBus: FnOnce(Pc8801Model, ClockSelect, u32, T) -> Pc8801Bus<T>,
    BuildMachine: FnOnce(Pc8801Bus<T>) -> R,
{
    let model = Pc8801Model::PC8801MC;
    info!("Selected machine model {model}");

    let rom_dir = config.pc88_roms.as_ref().ok_or_else(|| {
        InitError::rom_missing("PC-8801MC requires a ROM directory (--pc88-roms <DIR>)")
    })?;

    let roms = machine_88::load_rom_set(rom_dir).map_err(|error| {
        StringError(format!(
            "Failed to load PC-8801MC ROM set from {}: {error}",
            rom_dir.display()
        ))
    })?;

    // The shared --boot-mode field carries every family's values; reject an
    // FM-7-only choice here and fall back to V2 when unset.
    let boot_mode = config
        .boot_mode
        .map(|mode| mode.to_pc88())
        .transpose()
        .map_err(StringError)?
        .unwrap_or(machine_88::BootMode::V2);

    roms.validate_for_boot_mode(boot_mode).map_err(|error| {
        StringError(format!(
            "PC-8801MC boot mode '{boot_mode}' requires a ROM missing from {}: {error}",
            rom_dir.display()
        ))
    })?;

    let clock_select = match config.cpu_mode {
        CpuMode::Low => ClockSelect::FourMhz,
        CpuMode::High => ClockSelect::EightMhz,
    };

    let mut bus = build_bus(model, clock_select, sample_rate, tracer);
    configure_pc88_bus(&mut bus, config, boot_mode, &roms);

    info!(
        "PC-8801MC configured: {} clock, boot mode {}, monitor {}, memory wait {}, 8 MHz wait {}, CD-ROM BIOS {}",
        match config.cpu_mode {
            CpuMode::Low => "4 MHz",
            CpuMode::High => "8 MHz",
        },
        boot_mode,
        config.monitor,
        config.pc88_memory_wait,
        config.pc88_8mhz_wait,
        if config.pc88_cdrom_bios { "on" } else { "off" }
    );

    Ok(build_machine(bus))
}

/// Applies the PC-88 settings of `config` to a new bus and loads its ROM set.
#[cfg(feature = "pc88")]
fn configure_pc88_bus<T: TraceSink>(
    bus: &mut Pc8801Bus<T>,
    config: &EmulatorConfig,
    boot_mode: machine_88::BootMode,
    roms: &machine_88::LoadedRoms,
) {
    bus.set_boot_mode(boot_mode);
    bus.set_monitor_timing(config.monitor);
    bus.set_memory_wait(config.pc88_memory_wait);
    bus.set_eight_mhz_wait(config.pc88_8mhz_wait);
    bus.set_cdrom_bios_bank(config.pc88_cdrom_bios);
    bus.load_roms(roms);
}

/// Builds the concrete untraced PC-88VA machine inside `machine_88va`.
#[cfg(feature = "pc88va")]
fn initialize_pc88va_machine(
    config: &EmulatorConfig,
    sample_rate: u32,
) -> Result<Box<dyn Machine>, InitError> {
    initialize_pc88va_machine_with(
        config,
        sample_rate,
        NoTrace,
        |model, roms, sample_rate, _| Pc88VaBus::new(model, roms, sample_rate),
        machine_88va::build_untraced_machine,
    )
}

/// Loads the PC-88VA ROM set and builds the machine with it.
#[cfg(feature = "pc88va")]
fn initialize_pc88va_machine_with<T, R, BuildBus, BuildMachine>(
    config: &EmulatorConfig,
    sample_rate: u32,
    tracer: T,
    build_bus: BuildBus,
    build_machine: BuildMachine,
) -> Result<R, InitError>
where
    T: TraceSink + 'static,
    BuildBus: FnOnce(Pc88VaModel, machine_88va::LoadedRoms, u32, T) -> Pc88VaBus<T>,
    BuildMachine: FnOnce(Pc88VaBus<T>) -> R,
{
    info!("Selected machine model {}", config.pc88va_model);

    let rom_dir = config.pc88va_roms.as_ref().ok_or_else(|| {
        InitError::rom_missing("PC-88VA requires a ROM directory (--pc88va-roms <DIR>)")
    })?;

    let roms = machine_88va::load_rom_set(rom_dir).map_err(|error| {
        StringError(format!(
            "Failed to load PC-88VA ROM set from {}: {error}",
            rom_dir.display()
        ))
    })?;

    if !config.cdrom.is_empty() {
        warn!("CD-ROM options are ignored for the PC-88VA target");
    }

    Ok(build_pc88va_machine_with(
        config,
        roms,
        sample_rate,
        tracer,
        build_bus,
        build_machine,
    ))
}

/// Applies shared PC-88VA setup before selecting a concrete machine.
#[cfg(feature = "pc88va")]
fn build_pc88va_machine_with<T, R, BuildBus, BuildMachine>(
    config: &EmulatorConfig,
    roms: machine_88va::LoadedRoms,
    sample_rate: u32,
    tracer: T,
    build_bus: BuildBus,
    build_machine: BuildMachine,
) -> R
where
    T: TraceSink + 'static,
    BuildBus: FnOnce(Pc88VaModel, machine_88va::LoadedRoms, u32, T) -> Pc88VaBus<T>,
    BuildMachine: FnOnce(Pc88VaBus<T>) -> R,
{
    let mut bus = build_bus(config.pc88va_model, roms, sample_rate, tracer);
    bus.set_line_count(config.line_count);
    build_machine(bus)
}

/// Builds the concrete untraced PC-6000 machine inside `machine_60`.
#[cfg(feature = "pc60")]
fn initialize_pc60_machine(
    config: &EmulatorConfig,
    sample_rate: u32,
) -> Result<Box<dyn Machine>, InitError> {
    initialize_pc60_machine_with(
        config,
        sample_rate,
        NoTrace,
        |model, sample_rate, _| Pc6000Bus::new(model, sample_rate),
        machine_60::build_untraced_machine,
    )
}

/// Applies shared PC-6000 setup before selecting a concrete machine.
#[cfg(feature = "pc60")]
fn initialize_pc60_machine_with<T, R, BuildBus, BuildMachine>(
    config: &EmulatorConfig,
    sample_rate: u32,
    tracer: T,
    build_bus: BuildBus,
    build_machine: BuildMachine,
) -> Result<R, InitError>
where
    T: TraceSink + 'static,
    BuildBus: FnOnce(Pc6000Model, u32, T) -> Pc6000Bus<T>,
    BuildMachine: FnOnce(Pc6000Bus<T>) -> R,
{
    let model = config.pc60_model;
    info!("Selected machine model {model}");

    let rom_dir = config.pc6000_roms.as_ref().ok_or_else(|| {
        InitError::rom_missing(format!(
            "{model} requires a ROM directory (--pc6000-roms <DIR>)"
        ))
    })?;

    let roms = machine_60::load_rom_set(model, rom_dir).map_err(|error| {
        StringError(format!(
            "Failed to load {model} ROM set from {}: {error}",
            rom_dir.display()
        ))
    })?;

    let mut bus = build_bus(model, sample_rate, tracer);
    bus.load_roms(&roms);

    if let Some(cart_path) = config.cartridge.as_ref() {
        let image = std::fs::read(cart_path).map_err(|error| {
            StringError(format!(
                "Failed to read PC-6000 cartridge {}: {error}",
                cart_path.display()
            ))
        })?;
        info!(
            "Loaded cartridge {} ({} bytes)",
            cart_path.display(),
            image.len()
        );
        bus.load_cartridge(&image);
    }

    Ok(build_machine(bus))
}

/// Builds the concrete untraced MSX machine inside `machine_msx`.
#[cfg(feature = "msx")]
fn initialize_msx_machine(
    config: &EmulatorConfig,
    sample_rate: u32,
) -> Result<Box<dyn Machine>, InitError> {
    initialize_msx_machine_with(
        config,
        sample_rate,
        NoTrace,
        MsxBus::new_with_trace_sink,
        machine_msx::build_untraced_machine,
    )
}

/// Applies shared MSX setup before selecting a concrete machine.
#[cfg(feature = "msx")]
fn initialize_msx_machine_with<T, R, BuildBus, BuildMachine>(
    config: &EmulatorConfig,
    sample_rate: u32,
    tracer: T,
    build_bus: BuildBus,
    build_machine: BuildMachine,
) -> Result<R, InitError>
where
    T: TraceSink + 'static,
    BuildBus: FnOnce(MsxModel, u32, T) -> MsxBus<T>,
    BuildMachine: FnOnce(MsxBus<T>) -> R,
{
    let model = config.msx_model;
    info!("Selected machine model {model}");

    let rom_directory = config.msx_roms.as_ref().ok_or_else(|| {
        InitError::rom_missing(format!(
            "{model} requires a ROM directory (--msx-roms <DIR>)"
        ))
    })?;
    let firmware = machine_msx::load_firmware_set(model, rom_directory).map_err(|error| {
        StringError(format!(
            "Failed to load {model} ROM set from {}: {error}",
            rom_directory.display()
        ))
    })?;

    let mut bus = build_bus(model, sample_rate, tracer);
    bus.load_firmware(&firmware)
        .map_err(|error| StringError(format!("Failed to install {model} firmware: {error}")))?;
    info!(
        "{model} configured: RAM {} KiB, mapper RAM {} KiB, VRAM {} KiB, MSX-AUDIO {}",
        model.work_ram_size() / 1024,
        if model.mapper_readback().is_some() {
            model.work_ram_size() / 1024
        } else {
            0
        },
        model.vram_size() / 1024,
        if bus.has_msx_audio() {
            "Panasonic FS-CA1"
        } else {
            "disabled"
        }
    );

    if let Some(cartridge_path) = config.cartridge.as_ref() {
        let image = std::fs::read(cartridge_path).map_err(|error| {
            StringError(format!(
                "Failed to read MSX cartridge {}: {error}",
                cartridge_path.display()
            ))
        })?;
        let info = bus
            .insert_cartridge_from_path(0, &image, cartridge_path)
            .map_err(|error| {
                StringError(format!(
                    "Failed to insert MSX cartridge {}: {error}",
                    cartridge_path.display()
                ))
            })?;
        info!(
            "Loaded cartridge {} ({} bytes, BLAKE3 {}, {}, {:?})",
            cartridge_path.display(),
            image.len(),
            info.digest,
            info.mapper,
            info.identification
        );
        if let Some(warning) = info.warning {
            warn!("{warning}");
        }
    }

    Ok(build_machine(bus))
}

/// Builds the concrete untraced FM Towns machine inside `machine_towns`.
#[cfg(feature = "towns")]
fn initialize_towns_machine(
    config: &EmulatorConfig,
    sample_rate: u32,
) -> Result<Box<dyn Machine>, InitError> {
    initialize_towns_machine_with(
        config,
        sample_rate,
        NoTrace,
        |model, cpu_mode, roms, sample_rate, _| TownsBus::new(model, cpu_mode, roms, sample_rate),
        machine_towns::build_untraced_machine,
    )
}

/// Applies shared FM Towns setup before selecting a concrete machine.
#[cfg(feature = "towns")]
fn initialize_towns_machine_with<T, R, BuildBus, BuildMachine>(
    config: &EmulatorConfig,
    sample_rate: u32,
    tracer: T,
    build_bus: BuildBus,
    build_machine: BuildMachine,
) -> Result<R, InitError>
where
    T: TraceSink + 'static,
    BuildBus: FnOnce(TownsModel, CpuMode, machine_towns::LoadedRoms, u32, T) -> TownsBus<T>,
    BuildMachine: FnOnce(TownsModel, TownsBus<T>, TownsBootDevice, TownsPadType, bool) -> R,
{
    let model = config.towns_model;
    info!("Selected machine model {model}");

    let roms = if config.bios {
        let rom_dir = config
            .towns_roms
            .as_ref()
            .ok_or_else(|| InitError::rom_missing("--bios requires --towns-roms <DIR>"))?;
        let roms = machine_towns::load_rom_set(model, rom_dir).map_err(|error| {
            StringError(format!(
                "Failed to load FM Towns ROM set from {}: {error}",
                rom_dir.display()
            ))
        })?;
        info!("Loaded FM Towns ROM set from {}", rom_dir.display());
        roms
    } else {
        info!("No BIOS ROM selected - running in HLE BIOS mode with the built-in font ROM");
        machine_towns::LoadedRoms::builtin_hle_set(model)
    };

    let boot_device = match config.boot_device {
        BootDevice::Auto => TownsBootDevice::Auto,
        BootDevice::Fdd1 | BootDevice::Fdd2 => TownsBootDevice::Floppy,
        BootDevice::Hdd1 | BootDevice::Hdd2 => TownsBootDevice::Hdd,
        BootDevice::Dos => {
            warn!("'dos' boot is not available for the FM Towns; using the default boot device");
            TownsBootDevice::Auto
        }
    };

    let bus = build_bus(model, config.cpu_mode, roms, sample_rate, tracer);
    let cpu_name = match model {
        TownsModel::FmTowns => "i386SX",
        TownsModel::FmTownsIICx => "i386DX",
        TownsModel::FmTownsIIMx => "i486DX2",
    };
    info!(
        "FM Towns configured: {} MHz {cpu_name}",
        model.cpu_clock_hz(config.cpu_mode) / 1_000_000,
    );
    Ok(build_machine(
        model,
        bus,
        boot_device,
        config.towns_pad,
        config.cdrom_compat,
    ))
}

/// Builds the concrete untraced PC/AT machine inside `machine_at`.
#[cfg(feature = "at")]
fn initialize_at_machine(
    config: &EmulatorConfig,
    sample_rate: u32,
) -> Result<Box<dyn Machine>, InitError> {
    initialize_at_machine_with(
        config,
        sample_rate,
        NoTrace,
        |cpu_clock_hz, ram_size, roms, sample_rate, _| {
            AtBus::new(cpu_clock_hz, ram_size, roms, sample_rate)
        },
        machine_at::build_untraced_machine,
    )
}

/// Applies shared PC/AT setup before selecting a concrete machine.
#[cfg(feature = "at")]
fn initialize_at_machine_with<T, R, BuildBus, BuildMachine>(
    config: &EmulatorConfig,
    sample_rate: u32,
    tracer: T,
    build_bus: BuildBus,
    build_machine: BuildMachine,
) -> Result<R, InitError>
where
    T: TraceSink + 'static,
    BuildBus: FnOnce(u32, u32, machine_at::LoadedRoms, u32, T) -> AtBus<T>,
    BuildMachine: FnOnce(AtBus<T>, AtBootDevice) -> R,
{
    let model = config.at_model;
    let cpu_clock_hz = model.cpu_clock_hz(config.cpu_mode);
    info!(
        "PC/AT configured: {} MHz i486DX2, {} MiB RAM",
        cpu_clock_hz / 1_000_000,
        model.ram_size() / (1024 * 1024),
    );

    let roms = if config.bios {
        let rom_dir = config
            .at_roms
            .as_ref()
            .ok_or_else(|| StringError("--bios requires --at-roms <DIR>".into()))?;
        let roms = machine_at::load_rom_set(rom_dir).map_err(|error| {
            StringError(format!(
                "Failed to load PC/AT ROM set from {}: {error}",
                rom_dir.display()
            ))
        })?;
        info!("Loaded PC/AT ROM set from {}", rom_dir.display());
        roms
    } else {
        info!("No BIOS ROM selected - running in HLE BIOS mode");
        machine_at::LoadedRoms::hle_stub_set()
    };

    let (boot_device, boot_warning) = resolve_at_boot_device(config.boot_device);
    if let Some(message) = boot_warning {
        warn!("{message}");
    }

    let bus = build_bus(cpu_clock_hz, model.ram_size(), roms, sample_rate, tracer);
    Ok(build_machine(bus, boot_device))
}

/// Converts the shared boot selection into the two orders exposed by the AMI BIOS.
#[cfg(feature = "at")]
fn resolve_at_boot_device(device: BootDevice) -> (AtBootDevice, Option<&'static str>) {
    match device {
        BootDevice::Auto | BootDevice::Fdd1 => (AtBootDevice::FloppyFirst, None),
        BootDevice::Fdd2 => (
            AtBootDevice::FloppyFirst,
            Some("The PC/AT BIOS cannot select drive B: for boot. Using A: then C:"),
        ),
        BootDevice::Hdd1 => (AtBootDevice::HddFirst, None),
        BootDevice::Hdd2 => (
            AtBootDevice::HddFirst,
            Some("The PC/AT BIOS cannot select the second HDD for boot. Using C: then A:"),
        ),
        BootDevice::Dos => (
            AtBootDevice::FloppyFirst,
            Some("'dos' boot is not available for the PC/AT. Using A: then C:"),
        ),
    }
}

/// Builds the concrete untraced X1 machine inside `machine_x1`.
#[cfg(feature = "x1")]
fn initialize_x1_machine(
    config: &EmulatorConfig,
    sample_rate: u32,
) -> Result<Box<dyn Machine>, InitError> {
    initialize_x1_machine_with(
        config,
        sample_rate,
        NoTrace,
        |model, sample_rate, _| X1Bus::new(model, sample_rate),
        machine_x1::build_untraced_machine,
    )
}

/// Applies shared X1 setup before selecting a concrete machine.
#[cfg(feature = "x1")]
fn initialize_x1_machine_with<T, R, BuildBus, BuildMachine>(
    config: &EmulatorConfig,
    sample_rate: u32,
    tracer: T,
    build_bus: BuildBus,
    build_machine: BuildMachine,
) -> Result<R, InitError>
where
    T: TraceSink + 'static,
    BuildBus: FnOnce(X1Model, u32, T) -> X1Bus<T>,
    BuildMachine: FnOnce(X1Bus<T>) -> R,
{
    let model = config.x1_model;
    info!("Selected machine model {model}");
    if model.is_turbo() {
        info!("X1 turbo monitor {}", config.monitor);
    }

    let rom_dir = config.x1_roms.as_ref().ok_or_else(|| {
        InitError::rom_missing(format!(
            "{model} requires a ROM directory (--x1-roms <DIR>)"
        ))
    })?;

    let roms = machine_x1::load_rom_set(model, rom_dir).map_err(|error| {
        StringError(format!(
            "Failed to load {model} ROM set from {}: {error}",
            rom_dir.display()
        ))
    })?;

    let mut bus = build_bus(model, sample_rate, tracer);
    bus.set_monitor_timing(config.monitor);
    bus.set_keyboard_mode(config.x1_keyboard);
    bus.load_roms(&roms);

    Ok(build_machine(bus))
}

/// Builds an FM-7 / FM-77AV machine: loads the ROM set, resolves the shared
/// boot mode to an FM-7 mode, wires the two MC6809 cores (main and sub) and the
/// bus, and returns the boxed machine.
#[cfg(feature = "fm7")]
fn initialize_fm7_machine(
    config: &EmulatorConfig,
    sample_rate: u32,
) -> Result<Box<dyn Machine>, InitError> {
    initialize_fm7_machine_with(
        config,
        sample_rate,
        NoTrace,
        |model, boot_mode, joystick_port_device, sample_rate, _| {
            Fm7Bus::new(model, boot_mode, joystick_port_device, sample_rate)
        },
        machine_fm7::build_untraced_machine,
    )
}

/// Applies shared FM-7 setup before selecting a concrete machine.
#[cfg(feature = "fm7")]
fn initialize_fm7_machine_with<T, R, BuildBus, BuildMachine>(
    config: &EmulatorConfig,
    sample_rate: u32,
    tracer: T,
    build_bus: BuildBus,
    build_machine: BuildMachine,
) -> Result<R, InitError>
where
    T: TraceSink + 'static,
    BuildBus: FnOnce(Fm7Model, machine_fm7::BootMode, JoystickPortDevice, u32, T) -> Fm7Bus<T>,
    BuildMachine: FnOnce(Fm7Model, Fm7Bus<T>) -> R,
{
    let model = config.fm7_model;
    info!("Selected machine model {model}");

    let rom_dir = config.fm7_roms.as_ref().ok_or_else(|| {
        InitError::rom_missing(format!(
            "{model} requires a ROM directory (--fm7-roms <DIR>)"
        ))
    })?;

    let roms = machine_fm7::load_rom_set(model, rom_dir).map_err(|error| {
        StringError(format!(
            "Failed to load {model} ROM set from {}: {error}",
            rom_dir.display()
        ))
    })?;

    // The shared --boot-mode field carries every family's values; reject a
    // PC-88-only choice here and default to BASIC when unset.
    let boot_mode = config
        .boot_mode
        .map(|mode| mode.to_fm7())
        .transpose()
        .map_err(StringError)?
        .unwrap_or(machine_fm7::BootMode::Basic);

    let joystick_port_device = if config.fm7_mouse {
        JoystickPortDevice::Mouse
    } else {
        JoystickPortDevice::Joystick
    };

    let mut bus = build_bus(model, boot_mode, joystick_port_device, sample_rate, tracer);
    bus.load_roms(&roms);

    info!("FM-7 configured: model {model}, boot mode {boot_mode}");

    Ok(build_machine(model, bus))
}

/// Builds the concrete untraced X68000 machine inside `machine_x68k`.
#[cfg(feature = "x68k")]
fn initialize_x68k_machine(
    config: &EmulatorConfig,
    sample_rate: u32,
) -> Result<Box<dyn Machine>, InitError> {
    initialize_x68k_machine_with(
        config,
        sample_rate,
        NoTrace,
        |model, cpu_mode, roms, sample_rate, _| X68kBus::new(model, cpu_mode, roms, sample_rate),
        machine_x68k::build_untraced_machine,
    )
}

/// Applies shared X68000 setup before selecting a concrete machine.
#[cfg(feature = "x68k")]
fn initialize_x68k_machine_with<T, R, BuildBus, BuildMachine>(
    config: &EmulatorConfig,
    sample_rate: u32,
    tracer: T,
    build_bus: BuildBus,
    build_machine: BuildMachine,
) -> Result<R, InitError>
where
    T: TraceSink + 'static,
    BuildBus:
        FnOnce(X68kModel, CpuMode, machine_x68k::LoadedRoms, u32, T) -> Result<X68kBus<T>, String>,
    BuildMachine: FnOnce(X68kModel, CpuMode, X68kBus<T>) -> R,
{
    let model = config.x68k_model;
    info!("Selected machine model {model}");
    let rom_directory = config.x68k_roms.as_ref().ok_or_else(|| {
        InitError::rom_missing(format!(
            "{model} requires a ROM directory (--x68k-roms <DIR>)"
        ))
    })?;
    let roms = machine_x68k::load_rom_set(model, rom_directory).map_err(|error| {
        StringError(format!(
            "Failed to load {model} ROM set from {}: {error}",
            rom_directory.display()
        ))
    })?;
    if roms.uses_compatibility_scsi {
        warn!("X68000 XVI is using the compatible internal SCSI ROM image");
    }
    info!(
        "{model} configured at {:.3} MHz",
        f64::from(model.cpu_clock_hz(config.cpu_mode)) / 1_000_000.0
    );
    let bus = build_bus(model, config.cpu_mode, roms, sample_rate, tracer).map_err(StringError)?;
    Ok(build_machine(model, config.cpu_mode, bus))
}

#[cfg(test)]
mod tests {
    #[cfg(any(feature = "msx", feature = "pc98", feature = "towns"))]
    use super::initialize_machine;
    #[cfg(feature = "at")]
    use super::resolve_at_boot_device;
    #[cfg(feature = "pc98")]
    use super::select_pc98_font_rom;
    #[cfg(any(
        feature = "msx",
        feature = "pc88",
        feature = "pc88va",
        feature = "pc98",
        feature = "towns"
    ))]
    use crate::config::{EmulatorConfig, MachineSelection};

    /// Verifies that the PC-8801MC starts in its CD-ROM BIOS by default and in the BASIC ROM of
    /// the boot mode with the CD-ROM BIOS off. Port 0x99 switches the bank with both values.
    #[cfg(feature = "pc88")]
    #[test]
    fn the_pc88_cdrom_bios_setting_selects_the_start_rom_of_every_boot_mode() {
        use common::NoTrace;
        use machine_88::{BootMode, ClockSelect, LoadedRoms, Pc8801Bus, Pc8801Model};

        const N88_BYTE: u8 = 0x11;
        const N_BASIC_BYTE: u8 = 0x22;
        const N80_MKII_BYTE: u8 = 0x33;
        const N80SR_BYTE: u8 = 0x44;
        const CDROM_BIOS_BYTE: u8 = 0x55;
        const ROM_BANK_PORT: u16 = 0x99;
        const CDROM_BIOS_ENABLE: u8 = 0x10;

        let roms = LoadedRoms {
            n88: vec![N88_BYTE; 0x8000],
            n88_ext: std::array::from_fn(|_| vec![0; 0x2000]),
            n_basic: vec![N_BASIC_BYTE; 0x8000],
            n80_mkii: Some(vec![N80_MKII_BYTE; 0x8000]),
            n80_mkiisr: Some(vec![0; 0x8000]),
            n80sr: Some(vec![N80SR_BYTE; 0xA000]),
            dictionary: vec![0; 0x8_0000],
            kanji1: vec![0; 0x2_0000],
            kanji2: vec![0; 0x2_0000],
            disk: vec![0; 0x2000],
            cdrom_bios: vec![CDROM_BIOS_BYTE; 0x1_0000],
        };
        let default_config =
            EmulatorConfig::for_model(MachineSelection::Pc88(Pc8801Model::PC8801MC));
        let config_without_bios = EmulatorConfig {
            pc88_cdrom_bios: false,
            ..default_config.clone()
        };

        for (boot_mode, basic_byte) in [
            (BootMode::V1S, N88_BYTE),
            (BootMode::V1H, N88_BYTE),
            (BootMode::V2, N88_BYTE),
            (BootMode::N, N_BASIC_BYTE),
            (BootMode::N80, N80_MKII_BYTE),
            (BootMode::N80SR, N80SR_BYTE),
        ] {
            for (config, start_byte, guest_bank, guest_byte) in [
                (&default_config, CDROM_BIOS_BYTE, 0, basic_byte),
                (
                    &config_without_bios,
                    basic_byte,
                    CDROM_BIOS_ENABLE,
                    CDROM_BIOS_BYTE,
                ),
            ] {
                let mut bus = Pc8801Bus::new_with_trace_sink(
                    Pc8801Model::PC8801MC,
                    ClockSelect::EightMhz,
                    48_000,
                    NoTrace,
                );
                super::configure_pc88_bus(&mut bus, config, boot_mode, &roms);
                assert_eq!(bus.peek_byte(0x0000), start_byte, "{boot_mode}");
                bus.io_write(ROM_BANK_PORT, guest_bank);
                assert_eq!(bus.peek_byte(0x0000), guest_byte, "{boot_mode}");
            }
        }
    }

    /// Verifies that the configured line count reaches the memory switches of the PC-88VA.
    #[cfg(feature = "pc88va")]
    #[test]
    fn pc88va_line_count_reaches_the_memory_switches() {
        use common::{LineCount, NoTrace};
        use machine_88va::{LoadedRoms, Pc88VaBus, Pc88VaModel};

        const LINE_COUNT_OFFSET: usize = 0x1FC2;

        for (line_count, expected) in [(LineCount::Lines20, 0xDB), (LineCount::Lines25, 0xD3)] {
            let config = EmulatorConfig {
                line_count,
                ..EmulatorConfig::for_model(MachineSelection::Pc88Va(Pc88VaModel::PC88VA2))
            };
            let roms = LoadedRoms {
                rom00: vec![0; 0x8_0000],
                rom08: vec![0; 0x2_0000],
                rom1: vec![0; 0x2_0000],
                font: vec![0; 0x5_0000],
                dictionary: vec![0; 0x8_0000],
                subsys: vec![0; 0x2000],
            };
            let machine = super::build_pc88va_machine_with(
                &config,
                roms,
                48_000,
                NoTrace,
                |model, roms, sample_rate, _| Pc88VaBus::new(model, roms, sample_rate),
                machine_88va::build_untraced_machine,
            );
            let battery_memory = machine.battery_memory().expect("battery memory");
            assert_eq!(battery_memory[LINE_COUNT_OFFSET], expected, "{line_count}");
        }
    }

    #[cfg(feature = "at")]
    #[test]
    fn pc_at_boot_devices_resolve_to_supported_bios_orders() {
        use common::BootDevice;
        use machine_at::AtBootDevice;

        let cases = [
            (BootDevice::Auto, AtBootDevice::FloppyFirst, false),
            (BootDevice::Fdd1, AtBootDevice::FloppyFirst, false),
            (BootDevice::Fdd2, AtBootDevice::FloppyFirst, true),
            (BootDevice::Hdd1, AtBootDevice::HddFirst, false),
            (BootDevice::Hdd2, AtBootDevice::HddFirst, true),
            (BootDevice::Dos, AtBootDevice::FloppyFirst, true),
        ];
        for (requested, expected, warns) in cases {
            let (resolved, warning) = resolve_at_boot_device(requested);
            assert_eq!(resolved, expected, "requested {requested}");
            assert_eq!(warning.is_some(), warns, "requested {requested}");
        }
    }

    #[cfg(feature = "msx")]
    #[test]
    fn msx_requires_its_rom_directory() {
        let config = EmulatorConfig::for_model(MachineSelection::Msx(machine_msx::MsxModel::Msx));
        let error = initialize_machine(&config, 48_000, common::default_host_date_time_source())
            .err()
            .expect("MSX without a ROM directory must fail");

        assert!(
            error
                .to_string()
                .contains("MSX requires a ROM directory (--msx-roms <DIR>)")
        );
    }

    #[cfg(feature = "towns")]
    #[test]
    fn towns_hle_firmware_reads_no_rom_directory() {
        for model in [
            machine_towns::TownsModel::FmTowns,
            machine_towns::TownsModel::FmTownsIICx,
            machine_towns::TownsModel::FmTownsIIMx,
        ] {
            let config = EmulatorConfig::for_model(MachineSelection::Towns(model));
            assert!(!config.bios);
            assert!(config.towns_roms.is_none());
            let absent_folder = EmulatorConfig {
                towns_roms: Some(std::path::PathBuf::from("/absent/towns/roms")),
                ..config.clone()
            };
            for config in [config, absent_folder] {
                assert!(
                    initialize_machine(&config, 48_000, common::default_host_date_time_source())
                        .is_ok(),
                    "{model}"
                );
            }
        }
    }

    #[cfg(feature = "towns")]
    #[test]
    fn towns_real_firmware_requires_its_rom_directory() {
        let config = EmulatorConfig {
            bios: true,
            ..EmulatorConfig::for_model(MachineSelection::Towns(
                machine_towns::TownsModel::FmTownsIIMx,
            ))
        };
        let error = initialize_machine(&config, 48_000, common::default_host_date_time_source())
            .err()
            .expect("the real FM Towns firmware without a ROM directory must fail");

        assert!(
            error
                .to_string()
                .contains("--bios requires --towns-roms <DIR>")
        );
    }

    /// Returns a PC-98 ROM set that holds only a font ROM filled with `fill`.
    #[cfg(feature = "pc98")]
    fn pc98_roms_with_font(fill: u8) -> machine_98::LoadedRoms {
        machine_98::LoadedRoms {
            bios: None,
            font: Some(vec![fill; machine_98::BUILTIN_FONT_ROM.len()]),
            sound: None,
        }
    }

    #[cfg(feature = "pc98")]
    #[test]
    fn pc98_hle_bios_takes_the_built_in_font_rom() {
        for model in [
            common::MachineModel::PC9801VM,
            common::MachineModel::PC9821AP,
        ] {
            let font_rom =
                select_pc98_font_rom(model, None).expect("the built-in font ROM is selected");
            assert_eq!(font_rom, machine_98::BUILTIN_FONT_ROM);
        }
    }

    #[cfg(feature = "pc98")]
    #[test]
    fn pc98_hle_bios_reads_no_rom_directory() {
        for model in [
            common::MachineModel::PC9801VM,
            common::MachineModel::PC9821AP,
        ] {
            let config = EmulatorConfig {
                pc98_roms: Some(std::path::PathBuf::from("/absent/pc98/roms")),
                ..EmulatorConfig::for_model(MachineSelection::Pc98(model))
            };
            assert!(!config.bios);
            assert!(
                initialize_machine(&config, 48_000, common::default_host_date_time_source())
                    .is_ok(),
                "{model}"
            );
        }
    }

    #[cfg(feature = "pc98")]
    #[test]
    fn pc98_real_bios_takes_the_font_rom_of_the_rom_folder() {
        let roms = pc98_roms_with_font(0x55);
        for model in [
            common::MachineModel::PC9801VM,
            common::MachineModel::PC9821AP,
        ] {
            let font_rom =
                select_pc98_font_rom(model, Some((std::path::Path::new("/pc98/roms"), &roms)))
                    .expect("the font ROM of the folder is selected");
            assert_eq!(font_rom, roms.font.as_deref().unwrap());
        }
    }

    #[cfg(feature = "pc98")]
    #[test]
    fn pc98_real_bios_without_a_font_rom_names_the_accepted_dumps() {
        let roms = machine_98::LoadedRoms {
            bios: None,
            font: None,
            sound: None,
        };
        for model in [
            common::MachineModel::PC9801RA,
            common::MachineModel::PC9821AS,
        ] {
            let error =
                select_pc98_font_rom(model, Some((std::path::Path::new("/pc98/roms"), &roms)))
                    .expect_err("a real-BIOS run without a font ROM must fail");
            let message = error.to_string();
            assert!(message.contains("no font ROM"), "{message}");
            assert!(message.contains("/pc98/roms"), "{message}");
            for digest in machine_98::accepted_font_digests(model) {
                assert!(message.contains(digest), "{message}");
            }
        }
    }

    #[cfg(feature = "pc98")]
    #[test]
    fn pc98_real_bios_on_a_pc9821_requires_the_flash_rom_in_the_folder() {
        let folder = common::temporary::TemporaryFolder::new("machines_test_pc98_font");
        folder.write_file("stray.bin", &[0u8; 16]);
        let config = EmulatorConfig {
            bios: true,
            pc98_roms: Some(folder.path().to_path_buf()),
            ..EmulatorConfig::for_model(MachineSelection::Pc98(common::MachineModel::PC9821AS))
        };
        let error = initialize_machine(&config, 48_000, common::default_host_date_time_source())
            .err()
            .expect("a real-BIOS PC-9821 without a flash ROM must fail");

        let message = error.to_string();
        assert!(message.contains("MAME `pc9821as` ROM set"), "{message}");
        for digest in machine_98::accepted_bios_digests(common::MachineModel::PC9821AS) {
            assert!(message.contains(&digest), "{message}");
        }
    }

    /// A machine that records the line doubling it receives.
    struct LineDoublingProbe {
        line_doubling: Option<common::LineDoubling>,
    }

    impl common::Machine for LineDoublingProbe {
        fn cpu_clock_hz(&self) -> f64 {
            1.0
        }

        fn run_for(&mut self, budget: u64) -> u64 {
            budget
        }

        fn shutdown_requested(&self) -> bool {
            false
        }

        fn display_framebuffer(&self) -> &[u8] {
            &[]
        }

        fn display_dimensions(&self) -> (u32, u32) {
            (0, 0)
        }

        fn push_keyboard_scancode(&mut self, _code: u8) {}

        fn generate_audio_samples(&mut self, _volume: f32, _output: &mut [f32]) -> usize {
            0
        }

        fn set_line_doubling(&mut self, line_doubling: common::LineDoubling) {
            self.line_doubling = Some(line_doubling);
        }

        fn insert_floppy(
            &mut self,
            _drive: usize,
            _image: common::MediaImage<'_>,
            _backing: common::MediaBacking,
        ) -> Result<String, String> {
            Err("no floppy drive".to_owned())
        }

        fn eject_floppy(&mut self, _drive: usize) {}

        fn floppy_inserted(&self, _drive: usize) -> bool {
            false
        }

        fn flush_floppies(&mut self) -> Result<(), common::FlushError> {
            Ok(())
        }
    }

    /// Verifies that the interactive and the headless configuration both hand the configured line
    /// doubling to the machine.
    #[test]
    fn configuration_applies_the_line_doubling() {
        for line_doubling in [
            common::LineDoubling::Auto,
            common::LineDoubling::On,
            common::LineDoubling::Off,
        ] {
            let mut config = crate::config::first_system_config();
            config.line_doubling = line_doubling;

            let mut interactive = LineDoublingProbe {
                line_doubling: None,
            };
            super::configure_machine(
                &mut interactive,
                &config,
                common::default_host_date_time_source(),
            )
            .expect("the probe configures");
            assert_eq!(interactive.line_doubling, Some(line_doubling));

            let mut headless = LineDoublingProbe {
                line_doubling: None,
            };
            super::configure_common(
                &mut headless,
                &config,
                common::default_host_date_time_source(),
            );
            assert_eq!(headless.line_doubling, Some(line_doubling));
        }
    }
}
