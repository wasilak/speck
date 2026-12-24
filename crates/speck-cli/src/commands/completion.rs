use clap::CommandFactory;
use clap_complete::generate;

use crate::Cli;
use crate::CompletionArgs;

pub fn run_completion(args: CompletionArgs) {
    let mut cmd = Cli::command();
    let name = cmd.get_name().to_owned();
    generate(args.shell, &mut cmd, name, &mut std::io::stdout());
}
