use anstyle_progress::{TermProgress, supports_term_progress};
use console::{Term, style};
use crossbeam_channel::Receiver;
use std::io::{self, Write};
use std::thread::{self, JoinHandle};

/// Progress events emitted by worker threads. Each worker owns a `slot`, so the
/// writer can keep one live line per worker.
pub enum Update {
    /// A worker slot started processing a repo.
    Start {
        slot: usize,
        label: &'static str,
        repo: String,
    },
    /// A worker slot finished its current repo, optionally with an error.
    Finish { slot: usize, error: Option<String> },
    /// Print a permanent line about the repo a worker slot is handling, e.g.
    /// to report what actually changed. Send it before the slot's `Finish`.
    #[allow(dead_code)] // this module is shared with remote-repo, which never sends notes
    Note {
        slot: usize,
        label: &'static str,
        message: String,
    },
}

/// Configuration for [`create_writer`].
#[derive(Clone, Copy, Default)]
pub struct Options {
    /// Emit OSC 9;4 terminal progress bar sequences when supported.
    pub term_progress: bool,
    /// Suppress progress output on stdout; still write failures to stderr.
    pub quiet: bool,
}

/// Spawn a writer that renders a summary line plus one live line per worker.
/// Failures are printed as permanent lines above the live block. The writer
/// returns the number of repositories that finished with an error.
pub fn create_writer(
    receiver: Receiver<Update>,
    total: usize,
    workers: usize,
    action: &'static str,
    options: Options,
) -> JoinHandle<io::Result<usize>> {
    thread::spawn(move || {
        if options.quiet {
            write_quiet(receiver, workers)
        } else {
            write_progress(receiver, total, workers, action, options.term_progress)
        }
    })
}

/// Drain progress updates silently, reporting only failures to stderr.
fn write_quiet(receiver: Receiver<Update>, workers: usize) -> io::Result<usize> {
    let term = Term::stderr();
    let mut slots: Vec<Option<String>> = vec![None; workers];
    let mut failed = 0usize;
    for update in receiver {
        match update {
            Update::Start { slot, repo, .. } => {
                if let Some(s) = slots.get_mut(slot) {
                    *s = Some(repo);
                }
            }
            Update::Finish { slot, error } => {
                if let Some(err) = error {
                    failed += 1;
                    let repo = slots.get(slot).and_then(|s| s.as_deref()).unwrap_or("");
                    term.write_line(&format_failure(repo, &err))?;
                }
                if let Some(s) = slots.get_mut(slot) {
                    *s = None;
                }
            }
            Update::Note { .. } => {}
        }
    }
    Ok(failed)
}

/// Render live progress to stdout and optionally emit OSC 9;4 sequences.
fn write_progress(
    receiver: Receiver<Update>,
    total: usize,
    workers: usize,
    action: &'static str,
    term_progress: bool,
) -> io::Result<usize> {
    let mut term = Term::stdout();
    let emit_progress = term_progress && total > 0 && supports_term_progress(term.is_term());
    term.hide_cursor()?;
    if emit_progress {
        write_term_progress(&mut term, format_term_progress(0, total, 0))?;
    }

    // Per-slot (label, repo) of the repo a worker is currently handling.
    let mut slots: Vec<Option<(&'static str, String)>> = vec![None; workers];
    let mut done = 0usize;
    let mut failed = 0usize;

    let mut height = draw(&term, action, total, done, &slots)?;

    for update in receiver {
        let mut permanent = None;
        let mut finished = false;

        match update {
            Update::Start { slot, label, repo } => {
                if let Some(s) = slots.get_mut(slot) {
                    *s = Some((label, repo));
                }
            }
            Update::Finish { slot, error } => {
                done += 1;
                finished = true;
                if let Some(err) = error {
                    failed += 1;
                    permanent = Some(format_failure(slot_repo(&slots, slot), &err));
                }
                if let Some(s) = slots.get_mut(slot) {
                    *s = None;
                }
            }
            Update::Note {
                slot,
                label,
                message,
            } => {
                permanent = Some(format!(
                    "    {} repo:{}: {}",
                    style(label).green().bold(),
                    style(slot_repo(&slots, slot)).bold(),
                    message
                ));
            }
        }

        // Clear the live block so a permanent line lands above it.
        term.clear_last_lines(height)?;
        if let Some(line) = permanent {
            term.write_line(&line)?;
        }
        height = draw(&term, action, total, done, &slots)?;
        if emit_progress && finished {
            write_term_progress(&mut term, format_term_progress(done, total, failed))?;
        }
    }

    term.clear_last_lines(height)?;
    if emit_progress {
        write_term_progress(&mut term, TermProgress::remove())?;
    }
    term.show_cursor()?;

    write_summary(&term, total, done, failed)?;
    Ok(failed)
}

fn format_failure(repo: &str, err: &str) -> String {
    format!(
        "    {} repo:{}: {}",
        style("Failed").red().bold(),
        style(repo).bold(),
        err
    )
}

fn write_summary(term: &Term, total: usize, done: usize, failed: usize) -> io::Result<()> {
    let summary = if failed == 0 {
        format!(
            "    {} {} repositories",
            style("Finished").green().bold(),
            total
        )
    } else {
        format!(
            "    {} {}/{} repositories ({} failed)",
            style("Finished").yellow().bold(),
            done - failed,
            total,
            failed
        )
    };
    term.write_line(&summary)
}

/// Name of the repo a worker slot is currently handling, or "" if idle.
fn slot_repo<'a>(slots: &'a [Option<(&'static str, String)>], slot: usize) -> &'a str {
    slots
        .get(slot)
        .and_then(|s| s.as_ref())
        .map(|(_, repo)| repo.as_str())
        .unwrap_or("")
}

fn format_term_progress(done: usize, total: usize, failed: usize) -> TermProgress {
    let percent = if total == 0 {
        100
    } else {
        ((done as u64 * 100) / total as u64).min(100) as u8
    };
    if failed > 0 {
        TermProgress::error().percent(percent)
    } else {
        TermProgress::start().percent(percent)
    }
}

fn write_term_progress(term: &mut Term, progress: TermProgress) -> io::Result<()> {
    write!(term, "{progress}")?;
    term.flush()
}

/// Render the summary line plus one line per worker slot; returns the block height.
fn draw(
    term: &Term,
    action: &str,
    total: usize,
    done: usize,
    slots: &[Option<(&'static str, String)>],
) -> io::Result<usize> {
    term.write_line(
        format!(
            "{} [{}/{}] repositories",
            style(action).green().bold(),
            done,
            total
        )
        .as_str(),
    )?;

    let mut active = 0usize;
    for (label, repo) in slots.iter().flatten() {
        term.write_line(format!("   {} {}", style(label).green().bold(), repo).as_str())?;
        active += 1;
    }

    Ok(active + 1)
}

#[cfg(test)]
mod tests {
    use super::format_term_progress;
    use anstyle_progress::TermProgress;

    #[test]
    fn formats_osc_9_4_progress_sequences() {
        assert_eq!(
            format_term_progress(0, 4, 0).to_string(),
            "\x1b]9;4;1;0\x1b\\"
        );
        assert_eq!(
            format_term_progress(1, 4, 0).to_string(),
            "\x1b]9;4;1;25\x1b\\"
        );
        assert_eq!(
            format_term_progress(2, 4, 1).to_string(),
            "\x1b]9;4;2;50\x1b\\"
        );
        assert_eq!(
            format_term_progress(4, 4, 0).to_string(),
            "\x1b]9;4;1;100\x1b\\"
        );
        assert_eq!(TermProgress::remove().to_string(), "\x1b]9;4;0;\x1b\\");
    }
}
