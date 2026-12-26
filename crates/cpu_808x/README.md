# cpu_808x

A cycle-exact, microcode based Intel 8088 and 8086 CPU core, ported from the microcoded 808X core by
Daniel Balsom. The original C++ code is in `src/core/generated_808X` of
https://github.com/dbalsom/XTCE-Blue.

From this directory, regenerate the microcode file with Python 3:

```bash
python3 codegen/transpile_808x.py codegen/microcode_dispatch.inc codegen/microcode_tables.cpp src/intel808x/microcode_generated.rs
cargo +nightly fmt --all
```

## Verification

The feature `verification` runs the SingleStepTests suites of the 8088 and the 8086 with cycle traces. Fetch the
submodules `tests/SingleStepTests/8088` and `tests/SingleStepTests/8086` first.

```bash
cargo nextest run --release -p cpu_808x --features verification
```

## License

This project is licensed under [MIT](https://opensource.org/license/mit) license.
