use archetect_core::errors::ArchetectError;
use archetect_core::Archetect;
use clap::ArgMatches;

pub fn handle_check_subcommand(_matches: &ArgMatches, archetect: &Archetect) -> Result<(), ArchetectError> {
    archetect.check()
}
