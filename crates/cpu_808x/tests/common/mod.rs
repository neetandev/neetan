//! Shared code of the SingleStepTests verification harness.

pub mod moo;
pub mod single_step;
pub mod single_step_bus;

/// Declares the stems of the suite files of the model `$model`, the listing check and one
/// test function per suite file.
macro_rules! suite_files {
    ($model:ident, $cpu:literal; $($name:ident => $stem:literal,)*) => {
        /// Stems of the suite files that have a test function.
        const SUITE_FILES: &[&str] = &[$($stem,)*];

        /// Checks that every file of the suite has a test function.
        #[test]
        fn every_suite_file_has_a_test() {
            $crate::common::single_step::check_suite_listing(
                ::cpu_808x::Intel808xModel::$model,
                SUITE_FILES,
            );
        }

        $(
            #[doc = concat!("Runs the suite file ", $stem, ".MOO.gz on the ", $cpu, ".")]
            #[test]
            fn $name() {
                $crate::common::single_step::run_suite_file(
                    ::cpu_808x::Intel808xModel::$model,
                    $stem,
                );
            }
        )*
    };
}
