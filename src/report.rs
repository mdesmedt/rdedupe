//! Counting what a run did, and showing its progress.

use std::fmt::Display;
use std::io::{self, IsTerminal};
use std::path::Path;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use indicatif::{ProgressBar, ProgressStyle};

use crate::Options;

/// What a run did: a snapshot of [`Stats`].
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Counts {
    /// Regular files found, of at least the minimum size.
    pub files: u64,
    /// Their total size.
    pub file_bytes: u64,
    /// Paths left out as hard links to a file found through another path.
    pub hard_links: u64,
    /// Files no other file on their filesystem has the size of, which
    /// can't have a copy, and are left unhashed.
    pub unique_size: u64,
    /// Files whose hash came out of the database.
    pub cache_hits: u64,
    /// Files hashed this run.
    pub hashed: u64,
    /// Bytes read to hash them.
    pub hashed_bytes: u64,
    /// Database rows removed because the walk didn't find their file.
    pub pruned: u64,
    /// Groups of two or more files on one filesystem with the same contents.
    pub groups: u64,
    /// Files that already shared all their storage with their group's source.
    pub already_shared: u64,
    /// Files deduped (or that would be, under --dry-run).
    pub deduped: u64,
    /// Their total size.
    pub deduped_bytes: u64,
    /// Files that changed or went away during the run, left for the next.
    pub stale: u64,
    /// Files the kernel found to differ from their source after all.
    pub differs: u64,
    /// Files whose data is stored inline in the metadata, where it can't be
    /// shared, left out of phase 4.
    pub inline: u64,
    /// Files set to be overwritten in place (NOCOW), left out of phase 4.
    pub nocow: u64,
    /// Files FIEMAP couldn't say the storage of, deduped whether or not they
    /// already shared it.
    pub unknown_storage: u64,
    /// Files and directories skipped for an error, such as one rdedupe may
    /// not read. A run is opportunistic: these don't fail it.
    pub warnings: u64,
}

/// The counts of a run under way, and the progress bar of the phase it is
/// in. Every worker thread adds to the counts, through [`Stats::add`]. They
/// are atomics, so that no thread ever waits for another to do so.
#[derive(Default)]
pub struct Stats {
    pub files: AtomicU64,
    pub file_bytes: AtomicU64,
    pub hard_links: AtomicU64,
    pub unique_size: AtomicU64,
    pub cache_hits: AtomicU64,
    pub hashed: AtomicU64,
    pub hashed_bytes: AtomicU64,
    pub pruned: AtomicU64,
    pub groups: AtomicU64,
    pub already_shared: AtomicU64,
    pub deduped: AtomicU64,
    pub deduped_bytes: AtomicU64,
    pub stale: AtomicU64,
    pub differs: AtomicU64,
    pub inline: AtomicU64,
    pub nocow: AtomicU64,
    pub unknown_storage: AtomicU64,
    pub warnings: AtomicU64,
    /// Whether to report what's only worth knowing with --verbose.
    verbose: bool,
    /// The progress bar shown, if any.
    bar: Mutex<Option<ProgressBar>>,
}

impl Stats {
    /// Counts starting at zero. With `verbose`, minor matters are reported
    /// too, such as each file that changed during the run.
    pub fn new(verbose: bool) -> Stats {
        Stats {
            verbose,
            ..Stats::default()
        }
    }

    /// Adds `n` to a count: `Stats::add(&stats.hashed, 1)`.
    pub fn add(count: &AtomicU64, n: u64) {
        count.fetch_add(n, Ordering::Relaxed);
    }

    /// The value of a count right now.
    pub fn get(count: &AtomicU64) -> u64 {
        count.load(Ordering::Relaxed)
    }

    /// A copy of the counts as they are now.
    pub fn snapshot(&self) -> Counts {
        Counts {
            files: Stats::get(&self.files),
            file_bytes: Stats::get(&self.file_bytes),
            hard_links: Stats::get(&self.hard_links),
            unique_size: Stats::get(&self.unique_size),
            cache_hits: Stats::get(&self.cache_hits),
            hashed: Stats::get(&self.hashed),
            hashed_bytes: Stats::get(&self.hashed_bytes),
            pruned: Stats::get(&self.pruned),
            groups: Stats::get(&self.groups),
            already_shared: Stats::get(&self.already_shared),
            deduped: Stats::get(&self.deduped),
            deduped_bytes: Stats::get(&self.deduped_bytes),
            stale: Stats::get(&self.stale),
            differs: Stats::get(&self.differs),
            inline: Stats::get(&self.inline),
            nocow: Stats::get(&self.nocow),
            unknown_storage: Stats::get(&self.unknown_storage),
            warnings: Stats::get(&self.warnings),
        }
    }

    /// Makes `bar` the one shown, so messages are printed above it.
    pub fn show(&self, bar: &ProgressBar) {
        *self.bar.lock().unwrap() = Some(bar.clone());
    }

    /// Runs `print` with the progress bar, if any, out of the way.
    fn above_bar(&self, print: impl FnOnce()) {
        let bar = self.bar.lock().unwrap().clone();
        match bar {
            Some(bar) => bar.suspend(print),
            None => print(),
        }
    }

    /// Prints a line to stdout, above the progress bar.
    pub fn print(&self, line: impl Display) {
        self.above_bar(|| println!("{line}"));
    }

    /// Prints a message to stderr, above the progress bar.
    pub fn warn(&self, message: impl Display) {
        self.above_bar(|| eprintln!("{message}"));
    }

    /// Prints a message to stderr about `path`, only with --verbose.
    pub fn note(&self, path: &Path, message: impl Display) {
        if self.verbose {
            self.warn(format!("{}: {message}", path.display()));
        }
    }

    /// Counts a file that changed or went away during the run, which the
    /// next run will pick up. Not an error: files change all the time.
    pub fn stale(&self, path: &Path) {
        self.note(path, "changed during the run, skipped");
        Stats::add(&self.stale, 1);
    }

    /// Reports a problem with one file or directory, which is skipped, and
    /// counts it as a warning.
    pub fn warning(&self, path: &Path, error: impl Display) {
        self.warn(format!("{}: {error}", path.display()));
        Stats::add(&self.warnings, 1);
    }
}

/// Draws `template` with the line highlighted until [`finish`] is called,
/// unless the user has asked for no color by setting NO_COLOR. (Progress
/// bars only show on a terminal, so that needs no checking.)
fn styled(bar: ProgressBar, template: &str) -> ProgressBar {
    let color = std::env::var_os("NO_COLOR").is_none();
    // The prefix switches the highlight on, the end of the line off.
    let template = if color {
        format!("{{prefix}}{template}\x1b[0m")
    } else {
        template.to_string()
    };
    bar.set_style(
        ProgressStyle::with_template(&template)
            .unwrap()
            .progress_chars("=> "),
    );
    if color {
        bar.set_prefix("\x1b[1;34m");
    }
    bar
}

/// Finishes `bar`, and draws its line plain.
pub fn finish(bar: &ProgressBar) {
    bar.set_prefix("");
    bar.finish();
}

/// A spinner, for a phase whose amount of work isn't known in advance.
/// Put `{spinner}` last in the template: once finished, the spinner is
/// drawn as a blank, which at the front would indent the line.
/// Progress bars only show when stderr is a terminal.
pub fn spinner(template: &str) -> ProgressBar {
    let bar = styled(ProgressBar::new_spinner(), template);
    bar.enable_steady_tick(std::time::Duration::from_millis(100));
    bar
}

/// A progress bar for `total` bytes.
pub fn bytes_bar(name: &str, total: u64) -> ProgressBar {
    let template =
        format!("{name} [{{bar:40}}] {{bytes}}/{{total_bytes}} ({{bytes_per_sec}}, {{eta}} left)");
    styled(ProgressBar::new(total), &template)
}

/// A progress bar for `total` things, named by `unit`.
pub fn count_bar(name: &str, total: u64, unit: &str) -> ProgressBar {
    let template = format!("{name} [{{bar:40}}] {{pos}}/{{len}} {unit} ({{eta}} left)");
    styled(ProgressBar::new(total), &template)
}

/// Whether to color output: only when stdout is a terminal, and the user
/// hasn't asked for no color by setting NO_COLOR.
fn use_color() -> bool {
    io::stdout().is_terminal() && std::env::var_os("NO_COLOR").is_none()
}

/// `text` with the terminal's text attributes `code` (such as `34` for
/// blue), if output is colored.
fn paint(code: &str, text: impl Display) -> String {
    if use_color() {
        // `0` switches the attributes back off.
        format!("\x1b[{code}m{text}\x1b[0m")
    } else {
        text.to_string()
    }
}

/// `text` in bold blue: for important information
pub fn highlighted(text: impl Display) -> String {
    paint("1;34", text)
}

/// `bytes` in binary units, to three significant figures or so.
pub fn human(bytes: u64) -> String {
    const UNITS: [&str; 6] = ["B", "KiB", "MiB", "GiB", "TiB", "PiB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else if value < 10.0 {
        format!("{value:.2} {}", UNITS[unit])
    } else if value < 100.0 {
        format!("{value:.1} {}", UNITS[unit])
    } else {
        format!("{value:.0} {}", UNITS[unit])
    }
}

impl Counts {
    /// Prints the report at the end of a run. What was deduped comes last,
    /// highlighted: it matters most.
    pub fn print_summary(&self, options: &Options) {
        println!(
            "Scanned {} files ({}), skipped for their unique size: {}",
            self.files,
            human(self.file_bytes),
            self.unique_size
        );
        println!(
            "Database cache hits: {}, hashed: {} ({})",
            self.cache_hits,
            self.hashed,
            human(self.hashed_bytes)
        );
        println!(
            "Groups of identical files: {}, files already shared: {}",
            self.groups, self.already_shared
        );
        if self.hard_links > 0 {
            println!(
                "Hard links to a file already found, skipped: {}",
                self.hard_links
            );
        }
        if self.pruned > 0 {
            println!("Removed from the database: {}", self.pruned);
        }
        if self.stale > 0 {
            println!("Changed during the run, skipped: {}", self.stale);
        }
        if self.differs > 0 {
            println!("Found to differ by the kernel: {}", self.differs);
        }
        if self.inline > 0 {
            println!("Stored inline, can't be shared, skipped: {}", self.inline);
        }
        if self.nocow > 0 {
            println!("Set to NOCOW, skipped: {}", self.nocow);
        }
        if self.unknown_storage > 0 {
            println!(
                "Storage unknown to FIEMAP, deduped anyway: {}",
                self.unknown_storage
            );
        }
        if self.warnings > 0 {
            println!("Skipped with a warning: {}", self.warnings);
        }
        let verb = if options.dry_run {
            "Would dedupe"
        } else {
            "Deduped"
        };
        println!(
            "{verb} {} files ({})",
            self.deduped,
            highlighted(human(self.deduped_bytes))
        );
    }
}

#[cfg(test)]
mod tests {
    use super::human;

    #[test]
    fn human_sizes() {
        assert_eq!(human(0), "0 B");
        assert_eq!(human(1023), "1023 B");
        assert_eq!(human(1024), "1.00 KiB");
        assert_eq!(human(15 * 1024 * 1024), "15.0 MiB");
        assert_eq!(human(300 << 30), "300 GiB");
    }
}
