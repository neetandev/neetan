//! Shared code of the SingleStepTests verification harness.

pub mod clock_slip;
pub mod halt_injection;
pub mod metadata;
pub mod moo;
pub mod open_traces;
pub mod single_step;
pub mod single_step_bus;

/// Declares the pass list: the suite files in which every test passes the gate. Creates one
/// test function per file and a check that every listed file exists.
macro_rules! pass_list {
    ($($name:ident => $stem:literal,)*) => {
        /// Stems of the files of the pass list.
        const PASS_LIST: &[&str] = &[$($stem,)*];

        /// Checks that every file of the pass list exists in the suite.
        #[test]
        fn every_pass_list_file_exists() {
            $crate::common::single_step::check_pass_list(PASS_LIST);
        }

        $(
            #[doc = concat!("Runs the suite file ", $stem, ".MOO.gz through the gate.")]
            #[test]
            fn $name() {
                $crate::common::single_step::run_suite_file($stem);
            }
        )*
    };
}
