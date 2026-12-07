use clap::{Args, Parser, Subcommand, ValueEnum};

/// the program
#[derive(Parser, Debug)]
#[command(name = "x")]
struct Cli {
    /// a flag
    #[arg(long)]
    flag: bool,
    // an ordinary note inside clap
    #[command(subcommand)]
    cmd: Cmd,
}

/// subcommands
#[derive(Subcommand)]
enum Cmd {
    /// run it
    Run {
        /// nested field
        #[arg(long)]
        fast: bool,
    },
    /// stop it
    Stop(StopArgs),
}

#[derive(Debug, clap::Args)]
/// doc after the derive
struct StopArgs {
    /// the id
    id: String,
}

/// mode
#[derive(Clone, ValueEnum)]
enum Mode {
    /// first
    A,
    /// second
    B,
}

/// not clap
struct Plain {
    /// not clap either
    field: u8,
}

/// derived something else
#[derive(Debug, Clone)]
struct Other {
    /// field of other
    x: u8,
}

fn after_clap() {
    /// a doc comment inside a function body
    let x = 1;
}

/// tuple args
#[derive(Args)]
struct Tup(
    /// tuple field
    String,
);
