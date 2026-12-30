# Disk images

## Floppy disk image formats

| Format  | Extensions                     | Description                                         |
| ------- | ------------------------------ | --------------------------------------------------- |
| D88     | `.d88`, `.d98`, `.88d`, `.98d` | Standard PC-98 disk image with per-sector metadata  |
| HDM     | `.hdm`                         | Headerless raw sector image (2HD only)              |
| NFD     | `.nfd`                         | T98Next format with per-sector metadata             |
| FDI     | `.fdi`                         | Anex86 PC-98 image: geometry header and raw sectors |
| 2D      | `.2d`                          | Headerless raw sector image (Sharp X1, 2D only)     |
| D77     | `.d77`                         | Fujitsu FM-7 disk image, byte-compatible with D88   |
| MSX DSK | `.dsk`                         | Headerless raw MSX floppy image                     |
| 1D DSK  | `.dsk`                         | Headerless raw sector image (PC-6601, 160 KB)       |
| DIM     | `.dim`                         | X68000 DIFC.X container                             |
| XDF     | `.xdf`, `.2hd`                 | Headerless raw sector image (X68000, 2HD only)      |
| IMG     | `.img`, `.ima`                 | Headerless raw IBM PC floppy image                  |
| IBM XDF | `.xdf`, `.img`, `.ima`         | IBM Extended Density Format, detected by file size  |

Writes made by the emulated software, for example game saves, are written back to the
source file for all formats.

### Compressed floppy images

Every floppy disk image can have a compression around it. The last ending of the file name
selects the compression. The ending before it selects the image format, for example
`game.d88.gz`.

| Compression | Ending |
| ----------- | ------ |
| lzip        | `.lz`  |
| gzip        | `.gz`  |
| Zstandard   | `.zst` |

The emulator decompresses the image when it inserts the disk and keeps all writes in memory.
It compresses the image and replaces the file when a disk is swapped or ejected, at a hard
reset and at the end of the game.

### Write protection

The emulator inserts a read-only floppy image file as a write-protected disk. This works for
every format and for compressed images. These commands make an image file read-only:

```bash
chmod a-w game.hdm     # Linux and macOS
attrib +r game.hdm     # Windows
```

The D88 and NFD formats also store a write protection of their own in the image.

## CD-ROM disc image formats

CD-ROM discs apply to the PC-9821, PC-8801, PC/AT, FM Towns, and X68000 SUPER/XVI targets.

| Format       | Extensions | Description                                                                                          |
| ------------ | ---------- | ---------------------------------------------------------------------------------------------------- |
| CUE          | `.cue`     | CUE sheet with its BIN, FLAC and WAVE files                                                          |
| CloneCD      | `.ccd`     | CloneCD control file with sibling `.img` (raw 2352-byte sectors) and optional `.sub` subchannel data |
| Alcohol 120% | `.mds`     | Control file with its `.mdf` data file and optional subchannel data                                  |
| Nero         | `.nrg`     | CD-ROM image in one file with optional subchannel data                                               |
| CHD          | `.chd`     | Compressed CD-ROM image in one file, as `chdman createcd` writes it. Must be version 5               |
| ISO          | `.iso`     | Single data track of 2048-byte or raw 2352-byte sectors                                              |

## Cartridge and cassette images

The PC-6000 and the MSX take cartridge ROM images with `--cartridge`. The MSX selects
the cartridge mapper automatically. The cassette formats are `.cas` on the MSX,
`.cas`, `.p6` and `.p6t` on the PC-6000, `.tap` on the X1 and `.t77` on the FM-7.

## Multiple disk images

Many games ship on several floppy disks and ask for a disk swap during play. Some
CD-ROM games come as several disc images. Each drive takes a list of images. The
first image of each list is inserted at startup.

Use the `--fdd1`, `--fdd2` and `--cdrom` options more than once to register all
images of a drive:

```bash
neetan --fdd1 floppy_disk1.d88 --fdd1 floppy_disk2.d88 --fdd1 floppy_disk3.d88
neetan --cdrom disc1.cue --cdrom disc2.cue
```

The same in a configuration file:

```ini
fdd1 = floppy_disk1.d88
fdd1 = floppy_disk2.d88
fdd1 = floppy_disk3.d88
cdrom = disc1.cue
cdrom = disc2.cue
```

Press `Right Ctrl + 1` (drive 1), `Right Ctrl + 2` (drive 2), or `Right Ctrl + 3`
(CD-ROM) to open the image selector and swap disks at runtime.

## Disk image tools

The game editor of the manager creates blank floppy and hard disk images. The
command line offers the same and more.

### create-fdd

`create-fdd <PATH> [--type <TYPE>]` creates an empty floppy disk image. The default type
is `2hd`. The extension of the path selects the format. A `.d88` path creates a D88 image
of every type. A `.fdi` path creates an FDI image of every type except `1d` and `1dd`. A
raw extension creates a headerless image. Format the disk in the emulated system before
`copy` writes to it. A path with a second ending, for example `.d88.gz`, creates a
[compressed image](#compressed-floppy-images).

| Type     | Size    | Systems                                           | Raw extensions                 |
| -------- | ------- | ------------------------------------------------- | ------------------------------ |
| `2hd`    | 1232 KB | PC-98, PC-88, PC-88VA, FM Towns, X68000, PC/AT    | `.xdf`, `.2hd`, `.img`, `.ima` |
| `2hc`    | 1200 KB | PC/AT, PC-98, FM Towns, X68000                    | `.img`, `.ima`                 |
| `2hd256` | 1001 KB | PC-88, PC-88VA, PC-98, X1 turbo (BASIC)           | -                              |
| `2hd144` | 1440 KB | PC/AT, PC-9821, FM Towns II MX                    | `.img`, `.ima`                 |
| `2dd`    | 640 KB  | PC-98, PC-88, PC-88VA, X1 turbo (BASIC and games) | -                              |
| `2dd512` | 640 KB  | PC-98, FM Towns, X68000 (DOS)                     | -                              |
| `2dd720` | 720 KB  | MSX, PC/AT, PC-98, FM Towns, X68000               | `.dsk`, `.img`, `.ima`         |
| `2d`     | 320 KB  | PC-88, PC-88VA, X1, FM-7, PC-6601, PC-6601SR      | -                              |
| `2d360`  | 360 KB  | PC/AT                                             | `.img`, `.ima`                 |
| `1dd`    | 320 KB  | PC-6601SR                                         | -                              |
| `1d`     | 160 KB  | PC-6601, PC-6601SR                                | -                              |

### create-hdd

`create-hdd <PATH> --type <TYPE>` creates an empty hard disk image. Use a `.hdi`
path for SASI/IDE images, a `.h0`-`.h4` path for raw SCSI images, a `.hdf` path
for the headerless X68000 types, and a `.hdd` path for the PC/AT flat images.
`--type` is required.

| Interface   | `--type` values                                                |
| ----------- | -------------------------------------------------------------- |
| SASI        | `sasi5`, `sasi10`, `sasi15`, `sasi20`, `sasi30`, `sasi40`      |
| IDE         | `ide40`, `ide80`, `ide120`, `ide200`, `ide500`                 |
| SCSI        | `scsi20`, `scsi40`, `scsi100`, `scsi200`, `scsi340`, `scsi540` |
| X68000 SASI | `x68sasi10`, `x68sasi20`, `x68sasi40`                          |
| X68000 SCSI | `x68scsi20`, `x68scsi40`                                       |
| PC/AT IDE   | `at40`, `at100`, `at250`, `at504`                              |

### convert-hdd

`convert-hdd <INPUT> <OUTPUT>` converts a PC-98 hard disk image between the SASI and
IDE formats. The input may be an HDI, NHD, or THD image. The output is always an HDI
image and its path must end in `.hdi`.

The sector size of the input selects the direction: 256 bytes is SASI and 512 bytes
is IDE. The command picks the smallest target geometry that holds the data. Every
SASI image fits into `ide40`. An IDE image larger than `sasi40` (about 40 MB) cannot
be converted to SASI.

### convert-cd

`convert-cd <INPUT> <OUTPUT> [--zstd]` converts a CD-ROM image to a CHD file. The input
is a `.cue`, `.ccd`, `.mds`, `.nrg` or `.iso` file, and the command reads the data files
that belong to it. The path of the output must end in `.chd`. An existing output is replaced.

```bash
neetan convert-cd disc.ccd disc.chd
neetan convert-cd disc.cue disc.chd --zstd
```

| Option   | Codecs              | Description                                                                       |
| -------- | ------------------- | --------------------------------------------------------------------------------- |
| (none)   | LZMA, Deflate, FLAC | The smallest file. Every program with support for CHD version 5 reads it          |
| `--zstd` | Zstandard, FLAC     | A larger file with a faster conversion and a faster start. Old programs reject it |

Use the default for an archive and for files that other programs read. Use `--zstd` when
the loading time of a game matters more than the size of the file.

Use the CCD file as the input when an image has a CCD and a CUE file. The CCD file gives
the subchannel data of the SUB file to the CHD file. Many of these CUE sheets also declare
a `PREGAP` that the data file already holds. Their audio tracks then start 2 seconds early.

The command verifies every conversion. It writes a temporary file in the folder of the
output, reads this file from the disk again, and compares the tracks, all sectors and the
subchannel data with the source image. The file gets the name of the output only when both
discs are equal. After an error the command deletes the temporary file, keeps an existing
output and ends with the exit code 1. A killed command can leave a file behind whose name
starts with a dot and ends in `.tmp`. Delete this file.

Wait for the message that the verification succeeded before you delete the source files.
A warning before this message names sectors of the data files that belong to no track.
Another warning names an ISO file that is shorter than its volume, for example after an
incomplete download.
On Windows the prompt can come back while the command still works.

The command refuses an output that is a file of the source image, directly or through
a link.

### copy

`copy <SOURCE> <DEST>` copies files and directories between the host filesystem and
the FAT volumes of disk images. Each argument is either a host path or an
`IMAGE:DOSPATH` reference such as `roms/dos620.hdi:A:\PROGS\FILE.EXE`. At least one
side must be an image. Image-to-image copies are supported.

```bash
neetan copy ./readme.txt roms/disk.hdi:A:\README.TXT
neetan copy roms/disk.hdi:A:\PROGS\FOO.EXE ./extracted/
neetan copy src.hdi:A:\FOO.EXE dst.hdi:A:\FOO.EXE
```

Directories are copied recursively. There is no `-r` flag. DOS paths and host names
written into an image must fit 8.3 ASCII. A name that does not fit fails the copy
before any file is written. Image-to-image copies write the 8.3 part of each name.
Files extracted to the host keep their Shift-JIS and Human68k 18.3 names and follow
the Windows file name rules on every host.

`copy` reads FAT volumes only. A disk without a FAT volume, for example an F-BASIC
disk, fails with an error. The recognized image extensions are `hdi`, `nhd`, `thd`,
`hdd` (hard disks) and `d88`, `d98`, `88d`, `98d`, `d77`, `hdm`, `nfd`, `fdi`, `2d`,
`dim`, `xdf`, `2hd`, `img`, `ima`, `dsk` (floppies).
