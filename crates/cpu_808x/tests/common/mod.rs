//! Shared code of the SingleStepTests verification harness.

pub mod moo;
pub mod single_step;
pub mod single_step_bus;

/// Declares the stems of the files of the suite `$suite` that the model `$model` runs, the
/// listing check and one test function per suite file. `$suite` is the directory of the suite
/// relative to the SingleStepTests submodule.
macro_rules! suite_files {
    ($model:ident, $cpu:literal, $suite:literal; $($name:ident => $stem:literal,)*) => {
        /// Directory of the suite relative to the SingleStepTests submodule.
        const SUITE: &str = $suite;

        /// Stems of the suite files that have a test function.
        const SUITE_FILES: &[&str] = &[$($stem,)*];

        /// Checks that every file of the suite has a test function.
        #[test]
        fn every_suite_file_has_a_test() {
            $crate::common::single_step::check_suite_listing(SUITE, SUITE_FILES);
        }

        $(
            #[doc = concat!("Runs the file ", $stem, ".MOO.gz of ", $suite, " on the ", $cpu, ".")]
            #[test]
            fn $name() {
                $crate::common::single_step::run_suite_file(
                    ::cpu_808x::Intel808xModel::$model,
                    SUITE,
                    $stem,
                );
            }
        )*
    };
}
