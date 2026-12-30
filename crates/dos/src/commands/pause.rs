//! PAUSE command.

use crate::{
    DosState, DriveIo, IoAccess,
    commands::{Command, RunningCommand, StepResult, is_help_request},
};

pub(crate) struct Pause;

impl Command for Pause {
    fn name(&self) -> &'static str {
        "PAUSE"
    }

    fn start(&self, args: &[u8]) -> Box<dyn RunningCommand> {
        Box::new(RunningPause {
            args: args.to_vec(),
            waits_for_key: false,
        })
    }
}

#[derive(Clone)]
/// Serializable state of an executing PAUSE command.
pub(crate) struct RunningPause {
    args: Vec<u8>,
    waits_for_key: bool,
}

state_struct_codec!(RunningPause {
    args,
    waits_for_key
});

impl RunningCommand for RunningPause {
    fn step(
        &mut self,
        state: &mut DosState,
        io: &mut IoAccess,
        _drive: &mut dyn DriveIo,
    ) -> StepResult {
        if self.waits_for_key {
            if io.read_key().is_none() {
                return StepResult::Continue;
            }
            io.discard_waiting_keys(state);
            return StepResult::DonePreserve;
        }

        if is_help_request(&self.args) {
            print_help(io);
            return StepResult::Done(0);
        }

        io.println(b"Press any key to continue . . .");
        io.discard_waiting_keys(state);
        self.waits_for_key = true;
        StepResult::Continue
    }

    fn waits_for_key(&self) -> bool {
        self.waits_for_key
    }
}

fn print_help(io: &mut IoAccess) {
    io.println(b"Suspends processing and waits for a key.");
    io.println(b"");
    io.println(b"PAUSE");
}
