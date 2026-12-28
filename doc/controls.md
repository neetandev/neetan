# Controls

## Emulator shortcuts

Right Ctrl is the shortcut modifier of the emulator. The emulated machine uses
Left Ctrl.

| Key                | Action                                                 |
| ------------------ | ------------------------------------------------------ |
| Right Ctrl + H     | Show the shortcut list                                 |
| Right Ctrl + Esc   | Quit the emulator. A game of the manager returns to it |
| Right Ctrl + Enter | Toggle fullscreen                                      |
| Right Ctrl + M     | Toggle mouse capture                                   |
| Right Ctrl + J     | Switch between joystick 1 and 2                        |
| Right Ctrl + R     | Hard reset                                             |
| Right Ctrl + F     | Fast forward 8x (hold)                                 |
| Right Ctrl + C     | Toggle CRT effect                                      |
| Right Ctrl + S     | Cycle scaling method                                   |
| Right Ctrl + P     | Cycle composite phase (PC-6000)                        |
| Right Ctrl + L     | Cycle line doubling (PC-98, PC-88VA)                   |
| Right Ctrl + 1     | Open floppy selector for drive 1                       |
| Right Ctrl + 2     | Open floppy selector for drive 2                       |
| Right Ctrl + 3     | Open CD-ROM selector                                   |
| Right Ctrl + 5     | Quick save                                             |
| Right Ctrl + 9     | Quick load                                             |

## Hard reset

`Right Ctrl + R` restarts the machine. The disks in the drives stay inserted and an
empty drive stays empty. Keys held during the reset stay held on the restarted
machine. Some games ask for a key held at boot, for example Ctrl on the MSX.
Hold Left Ctrl, press `Right Ctrl + R` and release Left Ctrl after the boot.

## Mouse

Games with mouse support need a captured mouse pointer. `Right Ctrl + M` captures
the pointer and a second `Right Ctrl + M` releases it.

## Joystick

A gamepad controls the joystick of the machine. Without a gamepad, the arrow keys
give the directions and Z and X the two triggers. Every game starts with joystick 1.

`Right Ctrl + J` switches between joystick 1 and joystick 2 on a machine with two
joystick ports. The console shows the selected joystick. The other joystick is
disconnected.

These machines have two joystick ports: the PC-6000 series, the MSX family, the FM
Towns family, the X68000 family, the X1 family, the FM-77AV and the PC/AT.

The joystick ports of the PC-98 belong to the sound board. The number of ports depends
on the installed board. See [Joystick ports](machine-pc98.md#joystick-ports).

The Sound Blaster 16 of the PC-98 and the PC/AT have an analog game port. It needs a
gamepad with an analog stick. The keyboard does not control a joystick on this port.

On the FM Towns, joystick 2 and the mouse share one port. The selection of joystick 2
releases the mouse and disables it. Select joystick 1 to capture the mouse again.

## Quick save

The quick save is one runtime snapshot kept only in memory. `Right Ctrl + 5`
replaces the previous snapshot and `Right Ctrl + 9` restores it. A restore switches
the removable drives back to the floppy, CD-ROM and cassette images that were mounted
at capture time. Guest writes to writable media remain on the media.

The snapshot is never written to disk and is lost when Neetan exits. A quick save
does not replace the save function of the emulated software or a save to disk.

## Key bindings

Keys are remapped in a configuration file. See
[Key bindings](configuration.md#key-bindings).
