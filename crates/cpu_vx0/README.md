# cpu_vx0

A cycle-exact, microcode based NEC V20 and V30 CPU core with the 8080 emulation mode, ported from the
microcoded VX0 core by Daniel Balsom. The original C++ code is in `src/core/generated_VX0` of
https://github.com/dbalsom/XTCE-Blue.

From this directory, regenerate the microcode file with Python 3:

```bash
python3 codegen/transpile_vx0.py codegen/microcode_dispatch.inc codegen/microcode_tables.cpp codegen/microcode_conditions.inc src/necvx0/microcode_generated.rs
cargo +nightly fmt --all
```

## Verification

The feature `verification` runs the SingleStepTests suites of the V20 and the V30 with cycle traces. Fetch the
submodules `tests/SingleStepTests/v20` and `tests/SingleStepTests/v30` first.

```bash
cargo nextest run --release -p cpu_vx0 --features verification
```

## License

This project is licensed under [MIT](https://opensource.org/license/mit) license.
