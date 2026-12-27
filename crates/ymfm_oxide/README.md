# ymfm_oxide 

Memory safe Rust reimplementation of [ymfm](https://github.com/aaronsgiles/ymfm) for Yamaha FM synthesis chips and for
programmable sound generators by General Instrument and Yamaha.

## Supported chips

| Chip      | Family    | Features                                                      |
|-----------|-----------|---------------------------------------------------------------|
| AY-3-8910 | PSG       | 3-ch square wave + noise + envelope with 16 levels, I/O ports |
| YM2149    | SSG       | 3-ch square wave + noise + envelope with 32 levels, I/O ports |
| YM2203    | OPN       | 3-ch FM + SSG, prescaler, I/O ports                           |
| YM2608    | OPNA      | 6-ch stereo FM + SSG + ADPCM-A + ADPCM-B, prescaler           |
| YM2610    | OPNB      | 4-ch stereo FM + SSG + ADPCM-A + ADPCM-B                      |
| YM2610B   | OPNB2     | 6-ch stereo FM + SSG + ADPCM-A + ADPCM-B                      |
| YM2612    | OPN2      | 6-ch stereo FM + channel-6 DAC, 9-bit DAC output              |
| YM3438    | OPN2C     | 6-ch stereo FM + channel-6 DAC                                |
| YMF276    | OPN2L     | 6-ch stereo FM + channel-6 DAC, 16-bit output                 |
| YMF288    | OPN3L     | 6-ch stereo FM + SSG + ADPCM-A                                |
| YM2151    | OPM       | 8-ch stereo FM + noise + LFO                                  |
| YM2164    | OPP       | YM2151 variant                                                |
| YM2414    | OPZ       | 8-ch stereo FM, 8 waveforms, 2 LFOs, fixed frequency          |
| YM3806    | OPQ       | 8-ch stereo FM, 2 waveforms, reverb                           |
| YM3533    | OPQ       | YM3806 variant                                                |
| YM3526    | OPL       | 9-ch mono FM                                                  |
| Y8950     | MSX-Audio | 9-ch mono FM + ADPCM-B                                        |
| YM3812    | OPL2      | 9-ch mono FM, 4 waveforms                                     |
| YMF262    | OPL3      | 18-ch 4-output FM, 8 waveforms, 4-op mode                     |
| YMF289B   | OPL3L     | 18-ch 2-output FM, readable registers                         |
| YMF278B   | OPL4      | OPL3 FM + 24-ch wavetable PCM                                 |
| YM2413    | OPLL      | 9-ch mono FM + rhythm, 15 instruments                         |
| YM2423    | OPLL-X    | YM2413 with its own instrument set                            |
| YMF281    | OPLLP     | YM2413 with its own instrument set                            |
| DS1001    | VRC7      | YM2413 with the Konami VRC7 instrument set                    |

## Key-on crossfade

The crossfade is no behavior of the real chips. It is a workaround for badly behaving software.

A key-on resets the phase of the operators. Some software restarts a note while the old note is still
loud. The waveform then jumps, and the attack of the new note is harsh. The real chips play this harsh
attack, and the cores play it by default.

`set_crossfade_samples()` turns on a short crossfade from the old to the new note. The output then
differs from the output of the real chip. A note that starts from silence, the key-ons of the CSM mode
and the rhythm channels have no crossfade.

## License

This project is licensed under [3-clause BSD](https://opensource.org/license/bsd-3-clause) license.
