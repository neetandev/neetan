<p align="center">
  <img src="artwork/logo.png" alt="Neetan (ねーたん)">
</p>

Neetan is an emulator of Japanese personal computers of the 1980s and 1990s
written in Rust. We strive to provide an easy-to-use emulator with a good out
of the box experience. Our prime emulator for the PC-98 does not need any
BIOS or OS files to run the vast majority of the games for that system.

[Website](https://neetandev.github.io/neetan/) |
[Discord](https://discord.gg/zgDrJXT6p) |
[Download](https://github.com/neetandev/neetan/releases) |
[Documentation](#documentation) |
[Building](#building) |
[License](#license)

## Supported systems

| Family                                         | Compatibility                                                           |
| ---------------------------------------------- | ----------------------------------------------------------------------- |
| [NEC PC-9801 / PC-9821](doc/machine-pc98.md)   | [List](https://neetandev.github.io/neetan/compatibility/?system=pc98)   |
| [NEC PC-88VA2](doc/machine-pc88va.md)          | [List](https://neetandev.github.io/neetan/compatibility/?system=pc88va) |
| [NEC PC-8001 / PC-8801](doc/machine-pc88.md)   | [List](https://neetandev.github.io/neetan/compatibility/?system=pc88)   |
| [NEC PC-6001 / PC-6601](doc/machine-pc6000.md) | [List](https://neetandev.github.io/neetan/compatibility/?system=pc6000) |
| [MSX / MSX2 / MSX2+](doc/machine-msx.md)       | [List](https://neetandev.github.io/neetan/compatibility/?system=msx)    |
| [Fujitsu FM Towns](doc/machine-towns.md)       | [List](https://neetandev.github.io/neetan/compatibility/?system=towns)  |
| [Fujitsu FM-7 / FM-77AV](doc/machine-fm7.md)   | [List](https://neetandev.github.io/neetan/compatibility/?system=fm7)    |
| [Sharp X68000](doc/machine-x68k.md)            | [List](https://neetandev.github.io/neetan/compatibility/?system=x68k)   |
| [Sharp X1](doc/machine-x1.md)                  | [List](https://neetandev.github.io/neetan/compatibility/?system=x1)     |
| [IBM PC/AT (DOS/V)](doc/machine-at.md)         | [List](https://neetandev.github.io/neetan/compatibility/?system=at)     |

Neetan contains no ROM files. The PC-98, FM Towns and the PC/AT run without ROM
files on a built-in HLE BIOS. All other families need a ROM set dumped from the
real machine. [ROMs](doc/roms.md) lists the files of each set. The PC-98 even
does not need an operating system, since it ships with an MS-DOS compatible DOS.

## Features

- Game manager with one library for each system.
- Built-in MS-DOS compatible DOS with EMS, XMS and MSCDEX drivers for the PC-98.
- Runtime savestates for fast saving and loading.
- CRT effect, pixel-art scaling and a choice of 4:3 or square pixel aspect.
- Yamaha FM synthesis (OPN, OPNA, OPM, OPL, SSG).
- MIDI Roland MT-32 and SC-55 emulation.
- User interface in English, Japanese, German, French, Spanish, Simplified Chinese and Traditional Chinese.
- Copy of on-screen Japanese text to the clipboard on the PC-98, for use with translation tools.
- Commands to create disk images, convert hard disk images and copy files into FAT-formatted images.
- A headless frontend, `neetan-auto`, that runs R7RS Scheme scripts against an emulated machine.

## Screenshots

<p align="center">
  <img src="assets/01-Manager.png" alt="The game manager showing the PC-98 library">
  <img src="assets/02-Software.png" alt="Japanese Windows 3.1 running in Neetan">
</p>

## CPU cores

We try to provide the best possible accuracy for CPUs where game software actually
depended on exact timing behaviour. The older the CPUs are, the more important cycle
exact timings become.

| CPU     | Systems                        | Timing                                                                  |
| ------- | ------------------------------ | ----------------------------------------------------------------------- |
| Z80     | PC-88, PC-6000, MSX, X1        | Cycle-count accurate                                                    |
| MC6809  | FM-7                           | Cycle-count accurate against test data of the MAME core                 |
| MC68000 | X68000                         | Cycle-exact, microcoded. Port of the MAME core                          |
| 8086    | PC-9801F                       | Cycle-exact, microcoded. Port of the XTCE Blue core                     |
| V30     | PC-9801VM, PC-88VA             | Cycle-exact, microcoded. Port of the XTCE Blue core                     |
| 80286   | PC-9801VX                      | Cycle-exact, microcoded                                                 |
| 80386SX | PC-9801RS, FM Towns            | Calibrated against real 386EX traces, within 1% of the real cycle count |
| 80386DX | PC-9801RA, FM Towns II CX      | Datasheet timings                                                       |
| 80486   | PC-9821, FM Towns II MX, PC/AT | Datasheet timings                                                       |

The tests are the [SingleStepTests](https://github.com/SingleStepTests) per-instruction
suites, [test286.asm](https://github.com/dbalsom/test286.asm) and
[test386.asm](https://github.com/barotto/test386.asm). The 80386 and 80486 cores include
an x87 FPU with 80-bit floating point.

## Getting started

Release archives for Windows (x86-64) and Linux (x86-64 AppImage) are available on the
[releases page](https://github.com/neetandev/neetan/releases). An archive holds a
portable installation:

```
neetan.conf      settings file
config/<system>/ game files of each system
roms/<system>/   ROM set of each system
```

1. Unpack the archive.
2. Copy the ROM sets into the folders below `roms/`. See [ROMs](doc/roms.md).
3. Start `neetan`. The game manager opens. Add games to the library of a system and
   launch them.

Windows can show the SmartScreen warning "Windows protected your PC" at the first start.
Select "More info" and then "Run anyway" to start a file from the releases page.

Right Ctrl is the shortcut key of the emulator. Inside a game, `Right Ctrl + H` shows
the shortcuts of the machine, `Right Ctrl + Esc` returns to the manager and
`Right Ctrl + M` captures the mouse. [Controls](doc/controls.md) lists all shortcuts.

Neetan can also start a machine and game directly from the command line:

```bash
neetan --machine PC9801RA --fdd1 disk.d88
neetan --config config/pc98/albatross.conf
```

We suggest that you store game files under `games/`. Its organisation is not enforced
by the emulator.

## Documentation

- Systems: [PC-9801 / PC-9821](doc/machine-pc98.md),
  [PC-88VA2](doc/machine-pc88va.md),
  [PC-8001 / PC-8801](doc/machine-pc88.md),
  [PC-6001 / PC-6601](doc/machine-pc6000.md),
  [MSX](doc/machine-msx.md),
  [FM Towns](doc/machine-towns.md),
  [FM-7 / FM-77AV](doc/machine-fm7.md),
  [X68000](doc/machine-x68k.md),
  [X1](doc/machine-x1.md),
  [PC/AT (DOS/V)](doc/machine-at.md)
- [ROMs](doc/roms.md): the ROM files of every system
- [Controls](doc/controls.md): shortcuts, mouse capture and quick save
- [Command line](doc/command-line.md): options, machine types and commands
- [Configuration](doc/configuration.md): settings file, folder layout, game files and
  key bindings
- [Disk images](doc/disk-images.md): image formats and disk image tools
- [Automation](doc/api.md): `neetan-auto` and its Scheme API
- [Building](doc/building.md): requirements, build features and binary license
- [Code signing](doc/code-signing.md): setup and renewal of the Windows signing

## Building

Neetan needs [Rust 1.101](https://rustup.rs/), [SDL3](https://github.com/libsdl-org/SDL)
and on Linux the [mold linker](https://github.com/rui314/mold).

```bash
cargo build --release
```

[Building](doc/building.md) describes the SDL3 options and the build features that
select machine families and frontends.

## Contributing

Compatibility reports, bug reports and pull requests are welcome. Issues and pull
requests can be written in English or Japanese. See [CONTRIBUTING.md](CONTRIBUTING.md).

IssueとPull Requestは日本語でも英語でも受け付けています。

## Acknowledgements

These projects provided references and test vectors for the implementation:

- [Common Source Code Project](https://takeda-toshiya.my.coocan.jp/common/index.html)
- [MAME](https://www.mamedev.org/)
- [MartyPC](https://github.com/dbalsom/martypc)
- [XTCE-Blue](https://github.com/dbalsom/XTCE-Blue)
- [NP21W](https://simk98.github.io/np21w/)
- [openMSX](https://openmsx.org/)
- [Tsugaru](https://github.com/captainys/TOWNSEMU)
- [XEiJ](https://stdkmd.net/xeij/)
- [SingleStepTests](https://github.com/SingleStepTests)
- [test286.asm](https://github.com/dbalsom/test286.asm)
- [test386.asm](https://github.com/barotto/test386.asm)
- [undoc98](https://www.webtech.co.jp/company/doc/undocumented_mem/index.html)

Neetan contains Rust ports of these projects:

- [ymfm](https://github.com/aaronsgiles/ymfm): Yamaha OPM, OPN and OPL emulation
- [Nuked-SC55](https://github.com/nukeykt/Nuked-SC55): Roland SC-55 emulation
- [munt](https://github.com/munt/munt): Roland MT-32 emulation

This artist contributed the artwork for Neetan:

- [WaWa（わわ）](https://88wawa88wawa.github.io/88wawa88wawa/): logo and icon

## License

The source code of Neetan is licensed under the
[3-clause BSD](https://opensource.org/license/bsd-3-clause) license.

The logo and the icon were created by
[Wawa (わわ)](https://88wawa88wawa.github.io/88wawa88wawa/) and are licensed under the
[CC BY-SA 4.0](https://creativecommons.org/licenses/by-sa/4.0/) license. The originals
are in the [`artwork/`](artwork/) folder.

The optional SC-55 and MT-32 emulations are licensed under the
[GPL 2.0 or later](https://www.gnu.org/licenses/old-licenses/gpl-2.0.html) and the
[LGPL 2.1](https://www.gnu.org/licenses/old-licenses/lgpl-2.1.html). Both are part of
the default build and of the release binaries. These binaries are licensed under the
GPL 2.0 or later. [Building](doc/building.md#midi-features-and-binary-license) shows
the license of each build configuration. The source code of the BSD 3-Clause licensed
components remains available under BSD 3-Clause in every build configuration.

The license notices of the embedded third-party components are collected in the
[`licenses/`](licenses/) folder, which is included in every release.
