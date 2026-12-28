# PC-9801 / PC-9821

Select a PC-98 machine with `--machine`; the default is `PC9801RA`. neetan aims to
support all 16-bit era DOS games and emulates them accurately for 7 idealized
machine targets:

| Machine   | `--machine` | CPU      | CPU Speed  | FPU (x87) | Extended RAM | Graphics | Interface | CD-ROM |
| --------- | ----------- | -------- | ---------- | --------- | ------------ | -------- | --------- | ------ |
| PC-9801F  | `PC9801F`   | 8086     | 5 / 8 MHz  | No        | None         | GDC      | SASI      | No     |
| PC-9801VM | `PC9801VM`  | V30      | 8 / 10 MHz | No        | None         | GRCG     | SASI      | No     |
| PC-9801VX | `PC9801VX`  | 80286    | 8 / 10 MHz | No        | 4 MiB        | EGC      | SASI      | No     |
| PC-9801RS | `PC9801RS`  | 80386SX  | 16 MHz     | Yes       | 12 MiB       | EGC      | SASI      | No     |
| PC-9801RA | `PC9801RA`  | 80386DX  | 20 MHz     | Yes       | 12 MiB       | EGC      | SASI      | No     |
| PC-9821AS | `PC9821AS`  | 80486DX  | 33 MHz     | Yes       | 14 MiB       | PEGC     | IDE       | Yes    |
| PC-9821AP | `PC9821AP`  | 80486DX2 | 66 MHz     | Yes       | 14 MiB       | PEGC     | IDE       | Yes    |

All targets have the full 640 KiB conventional RAM. The 8086, V30 and 286 are emulated
cycle-exact by microcoded cores. The 386SX shares the 386 timings but adds a 16-bit bus
and prefetch penalty model calibrated on aggregate against real traces, so it matches
the real chip on overall throughput. The 386DX and 486 use their datasheet instruction
timings, which calibration against test suites shows already track real throughput closely.

The default for the CLI is the PC-9801RA machine with the PC-9801-86 + PC-9801-26k combo soundboards.

Games of the PC-98 normally do not require any ROM files, with the rare exception of
games that used the PC-98's N88 (86) BASIC ROM.

## Sound cards

We support the following sound cards via `--soundboard`:

- PC beeper
- PC-9801-14 Music Generator (TMS3631 8-channel synth)
- PC-9801-26k
- PC-9801-86
- PC-9801-86 + PC-9801-26k combo
- Sound Blaster 16
- Sound Blaster 16 + PC-9801-26k combo
- System Sacom AMD-98
- Roland MT-32 using the MPU-PC98II interface
- Roland SC-55 using the MPU-PC98II interface

The MT-32 and SC-55 modules are configured separately via `--midi`; see
[MIDI sound modules](#midi-sound-modules).

## Joystick ports

The joystick ports belong to the sound board:

| Sound board                    | `--soundboard` | Joystick ports       |
| ------------------------------ | -------------- | -------------------- |
| PC-9801-26k                    | `26k`          | 2                    |
| PC-9801-86                     | `86`           | 1                    |
| PC-9801-86 + PC-9801-26k       | `86+26k`       | 2                    |
| System Sacom AMD-98            | `amd98`        | 2                    |
| Sound Blaster 16               | `sb16`         | 2 (analog game port) |
| Sound Blaster 16 + PC-9801-26k | `sb16+26k`     | 2                    |
| PC-9801-14 Music Generator     | `14`           | 0                    |
| No sound board                 | `none`         | 0                    |

Joystick 1 is connected to the first port of every installed board. Joystick 2 is
connected to the second port of every board with two ports. `Right Ctrl + J` selects
joystick 1 or joystick 2 (see [Controls](controls.md#joystick)).

With `86+26k`, a game that reads only the PC-9801-86 detects joystick 1 only. Select
`26k` to use joystick 2 in such a game.

The game port of the Sound Blaster 16 needs a gamepad with an analog stick. The keyboard
does not control a joystick on this port.

## Platform options

| Option                       | Description                                                                   | Default  |
| ---------------------------- | ----------------------------------------------------------------------------- | -------- |
| `--soundboard <TYPE>`        | Sound board: `none`, `14`, `26k`, `86`, `86+26k`, `sb16`, `sb16+26k`, `amd98` | `86+26k` |
| `--adpcm-ram [on\|off]`      | ADPCM RAM option for the PC-9801-86                                           | `on`     |
| `--ems [on\|off]`            | Enable EMS expanded memory                                                    | `on`     |
| `--xms [on\|off]`            | Enable XMS extended memory                                                    | `on`     |
| `--force-gdc-clock <2.5\|5>` | Force GDC clock to 2.5 or 5 MHz (VX and later only)                           | auto     |
| `--line-doubling <MODE>`     | Gap lines of 200-line graphics: `auto`, `on`, `off`                           | `auto`   |
| `--graphicboard <TYPE>`      | Graphics accelerator board: `none`, `ga1280a`                                 | `none`   |
| `--pc98-roms <PATH>`         | Directory with the PC-98 ROM set (BIOS, font, sound), by content hash         | -        |
| `--bios [on\|off]`           | Boot the real BIOS from `--pc98-roms` instead of the HLE BIOS                 | HLE BIOS |
| `--boot-device <DEVICE>`     | Boot device: `auto`, `fdd1`, `fdd2`, `hdd1`, `hdd2`, `dos`                    | `auto`   |
| `--dos-version <3.10\|6.20>` | DOS version of NEETAN DOS                                                     | `6.20`   |
| `--printer <PATH>`           | Output file of the printer. The file must exist                               | -        |

The floppy drives (`--fdd1`, `--fdd2`) read every format in
[Floppy disk image formats](disk-images.md#floppy-disk-image-formats).

CD-ROM disc images (`--cdrom`) are supported on the PC-9821 targets only. The drive
reads every format in [CD-ROM disc image formats](disk-images.md#cd-rom-disc-image-formats).

## Boot device and HLE DOS

With `--boot-device auto` the machine tries the floppy drives, the CD-ROM drive and
the hard disks in this order. Without a bootable disk it starts NEETAN DOS, a
built-in DOS with EMS, XMS and MSCDEX drivers. `fdd1`, `fdd2`, `hdd1` and `hdd2` boot
from that drive only. `dos` skips all disks and starts NEETAN DOS directly. `--ems` and
`--xms` configure the memory drivers of NEETAN DOS.

NEETAN DOS emulates the behavior of two DOS versions: NEC MS-DOS 3.1 and NEC MS-DOS
6.20. `--dos-version` selects the version. The default `6.20` suits most software.
Choose `3.10` for old software that requires DOS 3.1.

With `3.10` the kernel has no UMB and no HMA functions. The XMS driver still serves the
HMA. `CONFIG.SYS` matches a directive by the start of its keyword, so `DEVICEHIGH=` loads
a driver like `DEVICE=`.

With `6.20` the kernel provides UMBs with `--ems` or `--xms` and the HMA with `--xms`.
`CONFIG.SYS` matches the full keyword of a directive.

## Graphic acceleration board

neetan can emulate the I-O DATA GA-1280A graphics accelerator board, the high-end
variant to the GA-1024A. All GA-1024A software is compatible with the GA-1280A.

The board is primarily useful for Windows 3.1, where it unlocks higher resolutions
than the stock EGC/PEGC video paths (up to 1600x1024 pixel).

Enable it on the CLI with `--graphicboard ga1280a`, or in a configuration file with
`graphicboard = ga1280a`. The default is `none`.

Official I-O DATA drivers for MS-DOS, Windows 3.1, and Windows 95 are still
available from the manufacturer:
<https://www.iodata.jp/lib/software/g/106.htm#MS-DOS>

## MIDI sound modules

The PC-98 reaches a MIDI sound module through the emulated MPU-PC98II interface (a
C-Bus MPU-401). Two modules are supported:

- Roland MT-32 - using a Rust port of [munt](https://github.com/munt/munt)
- Roland SC-55 - using a Rust port of [Nuked-SC55](https://github.com/nukeykt/Nuked-SC55)

Both require external ROM files. Set the device and point at the ROM directory:

```bash
neetan --midi mt32 --mt32-roms /path/to/mt32_roms [other options...]
neetan --midi sc55 --sc55-roms /path/to/sc55_roms [other options...]
```

Or in a configuration file:

```ini
midi = mt32
mt32-roms = /path/to/mt32_roms
```

MIDI emulation is only activated when the `--midi` device is set and its ROM folder
holds a ROM set. The ROM folders default to `roms/mt32` and `roms/sc55` below the root.
Keep the ROM paths in the settings file `neetan.conf` and toggle MIDI per game with
`--midi`.

See [MIDI: Roland MT-32](roms.md#midi-roland-mt-32) and
[MIDI: Roland SC-55](roms.md#midi-roland-sc-55) for the ROM files. Both modules are
optional build features; see [Building](building.md#midi-features-and-binary-license).

## Text extraction

When started with `--enable-extractor` (or `enable-extractor = on` in a
configuration file), neetan observes glyph fetches from the CGROM and copies
on-screen text to the system clipboard, one completed line at a time. This is
intended for use with external machine-translation tools such as Textractor,
Translator++, or other translation tools that watch the clipboard.

Text extraction is supported by the PC-98 targets only.

Limitations:

- This covers games that render text by reading the CGROM (visual novels and similar
  engines). Titles that draw text solely from the text VRAM (most DOS prompts and
  menus) are not captured yet.
- Characters that the JIS-to-Unicode conversion cannot map (custom user-defined
  glyphs, etc.) are silently dropped.

## ROM set

Unlike the other families, the PC-98 targets run on a built-in HLE BIOS and a
built-in font by default, so a ROM set is mostly optional. Point `--pc98-roms` at a
directory of dumps and pass `--bios` to boot the model's real BIOS instead of the
HLE BIOS. ROMs are identified by their BLAKE3 content hash rather than by file name,
so any dump layout works.

If a game doesn't boot or has strange errors, then you might need to use a real
PC-98 BIOS file. Please open an issue in such cases, since outside BASIC games we
want to have full compatibility with the HLE BIOS.

With `--bios` the model's BIOS and a font ROM are required. Without `--bios` the
machine reads no ROM file. The built-in font reproduces the original NEC typeface.

See the [PC-9801 / PC-9821 ROMs](roms.md#pc-9801--pc-9821) section for the exact
BIOS, font, and sound ROM hashes.
