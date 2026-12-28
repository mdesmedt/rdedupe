use std::num::NonZeroUsize;
use std::path::PathBuf;
use std::process::ExitCode;

use clap::Parser;

use rdedupe::Options;
use rdedupe::dedupe::Optimize;
use rdedupe::report::Stats;

#[derive(Parser)]
#[command(
    version,
    about = "Deduplicate identical files with FIDEDUPERANGE, keeping their hashes in a database",
    next_line_help = true,
    after_help = "\
        Every regular file of 4 KiB or more under each DIR is found, staying on DIR's \
        filesystem. Those with the size of another file found on the same filesystem are \
        hashed, unless the database already holds a hash for one with the same size and \
        modification time. Files found with the same contents, on the same filesystem, are \
        then made to share their storage, whichever DIR they are under. The kernel compares \
        the files itself before sharing anything, and no file is ever replaced or hard \
        linked."
)]
struct Args {
    /// The hash database, an SQLite file. Created if it doesn't exist.
    #[arg(value_name = "DB")]
    db: PathBuf,
    /// The directories to deduplicate.
    #[arg(value_name = "DIR", required = true)]
    dirs: Vec<PathBuf>,
    /// Do everything except the deduplication itself: find, hash and update
    /// the database, and report what would be deduped.
    #[arg(long)]
    dry_run: bool,
    /// Print every file deduped, as `source -> destination (size)`, and
    /// every file skipped because it changed or went away during the run.
    #[arg(short, long)]
    verbose: bool,
    /// How many files to work on at once. Defaults to one per CPU, or to 1
    /// when any DIR is on a hard disk.
    #[arg(short, long, value_name = "N")]
    jobs: Option<NonZeroUsize>,
    /// Which of several identical files the others are made to share the
    /// storage of. Defaults to contiguity for files on a hard disk, and to
    /// space for all others.
    #[arg(long, value_name = "FOR")]
    optimize: Option<Optimize>,
}

fn main() -> ExitCode {
    let args = Args::parse();
    // Every phase runs on rayon's thread pool, which has one thread per CPU
    // unless told otherwise here.
    let jobs = args.jobs.map(NonZeroUsize::get).or_else(|| {
        let spinning = args
            .dirs
            .iter()
            .any(|dir| rdedupe::sys::is_rotational(dir) == Some(true));
        spinning.then_some(1)
    });
    if let Some(jobs) = jobs {
        rayon::ThreadPoolBuilder::new()
            .num_threads(jobs)
            .build_global()
            .expect("the thread pool is set up once, before anything uses it");
    }
    let options = Options {
        db: args.db,
        dirs: args.dirs,
        dry_run: args.dry_run,
        verbose: args.verbose,
        optimize: args.optimize,
    };
    let stats = Stats::new(options.verbose);
    let result = rdedupe::run(&options, &stats);

    stats.snapshot().print_summary(&options);
    // Only a run that couldn't go on fails. Files skipped along the way,
    // such as ones it may not read, were warned about: rdedupe dedupes what
    // it can.
    if let Err(e) = result {
        eprintln!("rdedupe: {e:#}");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}

#[cfg(test)]
mod tests {
    use super::*;

    fn optimize(args: &[&str]) -> Result<Option<Optimize>, clap::Error> {
        let args = ["rdedupe", "db", "dir"].iter().chain(args);
        Args::try_parse_from(args).map(|args| args.optimize)
    }

    #[test]
    fn the_version_is_the_one_in_cargo_toml() {
        let Err(shown) = Args::try_parse_from(["rdedupe", "--version"]) else {
            panic!("--version must not need the other arguments");
        };
        assert_eq!(shown.kind(), clap::error::ErrorKind::DisplayVersion);
        let expected = concat!("rdedupe ", env!("CARGO_PKG_VERSION"), "\n");
        assert_eq!(shown.to_string(), expected);
    }

    #[test]
    fn the_optimize_option() {
        assert_eq!(optimize(&[]).unwrap(), None);
        assert_eq!(
            optimize(&["--optimize", "space"]).unwrap(),
            Some(Optimize::Space)
        );
        assert_eq!(
            optimize(&["--optimize=contiguity"]).unwrap(),
            Some(Optimize::Contiguity)
        );
        assert!(optimize(&["--optimize", "speed"]).is_err());
    }
}
