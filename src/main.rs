//! `prsync`: run an rsync transfer in parallel chunks.
//!
//! The binary performs a dry-run listing pass, greedily assigns the listed
//! entries to chunks, then runs one `rsync --files-from=<chunk>` process per
//! chunk with at most `--parallel` processes alive at once.

use std::ffi::OsString;
use std::fs::{self, File};
use std::io::{self, BufReader, BufWriter, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitCode, ExitStatus, Stdio};
use std::sync::atomic::{AtomicI32, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use prsync::chunks;
use prsync::cli;
use prsync::listing::{self, FileEntry};
use prsync::tempdir::TempDir;

const RED: &str = "\x1b[0;31m";
const ORANGE: &str = "\x1b[0;33m";
const GREEN: &str = "\x1b[0;32m";
const RESET: &str = "\x1b[0m";

/// How often child processes and the interrupt flag are polled.
const POLL_INTERVAL: Duration = Duration::from_millis(25);

/// Non-zero after SIGINT or SIGTERM has been received.
static INTERRUPT_SIGNAL: AtomicI32 = AtomicI32::new(0);

fn main() -> ExitCode {
    match run() {
        Ok(code) => ExitCode::from(code),
        Err(failure) => {
            eprintln!("{RED}ERROR: {}{RESET}", failure.message);
            ExitCode::from(failure.code)
        }
    }
}

fn run() -> Result<u8, Failure> {
    let options = cli::parse(std::env::args_os().skip(1)).map_err(Failure::usage)?;
    install_signal_handlers()?;

    let temp = TempDir::new("prsync")
        .map_err(|error| io_failure("could not create a temporary directory", error))?;

    println!(
        "{GREEN}INFO: Using up to {} processes for transfer ...{RESET}",
        options.parallelism
    );
    println!("{GREEN}INFO: Determining file list for transfer ...{RESET}");

    let started = Instant::now();
    let files = list_files(&options.rsync_args, &temp)?;
    let total_size: u64 = files.iter().map(|file| file.size).sum();
    println!(
        "{GREEN}INFO: {} ({} MB) files to transfer.{RESET}",
        files.len(),
        total_size / (1024 * 1024)
    );

    if files.is_empty() {
        println!("{ORANGE}WARN: Nothing to transfer :){RESET}");
        return Ok(0);
    }

    println!("{GREEN}INFO: Distributing files into chunks ...{RESET}");
    let chunks = chunks::assign(&files, options.parallelism);
    let outcome = run_transfers(&chunks, &options.rsync_args, &temp, options.parallelism)?;

    println!("{GREEN}DONE ({}s){RESET}", started.elapsed().as_secs());

    match outcome.first_code {
        None => Ok(0),
        Some(code) => {
            eprintln!(
                "{RED}ERROR: {} of {} chunks failed; first rsync exit code: {code}{RESET}",
                outcome.failures,
                chunks.len()
            );
            Ok(code)
        }
    }
}

/// Runs the dry-run listing pass and parses its result.
///
/// stdout and stderr are redirected to files in `temp` so the child can be
/// polled for interrupts. rsync's diagnostics are forwarded to our stderr,
/// unlike the original script which discarded them.
fn list_files(args: &[OsString], temp: &TempDir) -> Result<Vec<FileEntry>, Failure> {
    let listing_path = temp.path().join("files.all");
    let diagnostics_path = temp.path().join("rsync-stderr");

    let listing = File::create(&listing_path)
        .map_err(|error| io_failure("could not create the listing file", error))?;
    let diagnostics = File::create(&diagnostics_path)
        .map_err(|error| io_failure("could not create the diagnostics file", error))?;

    let mut child = Command::new("rsync")
        .args(args)
        .arg("--out-format=%l %n")
        .arg("--no-v")
        .arg("--dry-run")
        .stdin(Stdio::inherit())
        .stdout(Stdio::from(listing))
        .stderr(Stdio::from(diagnostics))
        .spawn()
        .map_err(|error| Failure::runtime(format!("could not run rsync: {error}")))?;

    let status = match wait_for(&mut child)? {
        WaitResult::Exited(status) => status,
        WaitResult::Interrupted(signal) => return Err(Failure::interrupted(signal)),
    };

    let diagnostics = fs::read(&diagnostics_path)
        .map_err(|error| io_failure("could not read rsync diagnostics", error))?;
    if !diagnostics.is_empty() {
        eprint!("{}", String::from_utf8_lossy(&diagnostics));
    }

    if !status.success() {
        let code = status_code(status);
        return Err(Failure::new(
            format!("rsync listing pass failed with exit code {code}"),
            code,
        ));
    }

    let listing = File::open(&listing_path)
        .map_err(|error| io_failure("could not open the listing file", error))?;
    listing::read(BufReader::new(listing))
        .map_err(|error| io_failure("could not read the rsync listing", error))
}

/// Writes the chunk files, then runs the transfers with bounded concurrency.
fn run_transfers(
    chunks: &[chunks::Chunk],
    args: &[OsString],
    temp: &TempDir,
    parallelism: usize,
) -> Result<Outcome, Failure> {
    let listing_paths: Vec<PathBuf> = (0..chunks.len())
        .map(|index| temp.path().join(format!("chunk.{index}")))
        .collect();

    for (path, chunk) in listing_paths.iter().zip(chunks) {
        write_chunk(path, &chunk.paths)?;
    }

    println!("{GREEN}INFO: Starting transfers ...{RESET}");

    // One worker thread per chunk slot gives the requested concurrency
    // without ever starting more rsync processes than there are chunks.
    let worker_count = parallelism.min(listing_paths.len());
    let next = AtomicUsize::new(0);

    let outcome = std::thread::scope(|scope| {
        let mut workers = Vec::with_capacity(worker_count);
        for _ in 0..worker_count {
            workers.push(scope.spawn(|| transfer_worker(&next, &listing_paths, args)));
        }

        let mut outcome = Outcome::default();
        for worker in workers {
            match worker.join() {
                Ok(worker_outcome) => outcome.merge(worker_outcome),
                Err(_) => {
                    eprintln!("{RED}ERROR: a transfer worker panicked{RESET}");
                    outcome.record_failure(1);
                }
            }
        }
        outcome
    });

    if let Some(signal) = interrupted() {
        return Err(Failure::interrupted(signal));
    }

    Ok(outcome)
}

/// Claims chunk indices until none remain, running one rsync at a time.
fn transfer_worker(next: &AtomicUsize, listing_paths: &[PathBuf], args: &[OsString]) -> Outcome {
    let mut outcome = Outcome::default();

    loop {
        if interrupted().is_some() {
            break;
        }

        let index = next.fetch_add(1, Ordering::SeqCst);
        if index >= listing_paths.len() {
            break;
        }

        match spawn_transfer(&listing_paths[index], args) {
            Ok(mut child) => match wait_for(&mut child) {
                Ok(WaitResult::Exited(status)) => {
                    if !status.success() {
                        outcome.record_failure(status_code(status));
                    }
                }
                Ok(WaitResult::Interrupted(_)) => break,
                Err(error) => {
                    eprintln!(
                        "{RED}ERROR: failed while waiting for rsync for chunk {index}: {}{RESET}",
                        error.message
                    );
                    outcome.record_failure(1);
                }
            },
            Err(error) => {
                eprintln!("{RED}ERROR: could not start rsync for chunk {index}: {error}{RESET}");
                outcome.record_failure(1);
            }
        }
    }

    outcome
}

fn write_chunk(path: &Path, files: &[OsString]) -> Result<(), Failure> {
    let file =
        File::create(path).map_err(|error| io_failure("could not create a chunk file", error))?;
    let mut writer = BufWriter::new(file);
    for entry in files {
        writer
            .write_all(entry.as_bytes())
            .and_then(|()| writer.write_all(b"\n"))
            .map_err(|error| io_failure("could not write a chunk file", error))?;
    }
    writer
        .flush()
        .map_err(|error| io_failure("could not write a chunk file", error))
}

fn spawn_transfer(listing: &Path, args: &[OsString]) -> io::Result<Child> {
    let mut files_from = OsString::from("--files-from=");
    files_from.push(listing.as_os_str());

    Command::new("rsync")
        .arg(files_from)
        .args(args)
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .spawn()
}

/// How waiting for a child ended.
enum WaitResult {
    Exited(ExitStatus),
    Interrupted(i32),
}

/// Waits for a child while remaining responsive to SIGINT and SIGTERM.
///
/// When a signal arrives the child is killed and reaped before returning
/// [`WaitResult::Interrupted`].
fn wait_for(child: &mut Child) -> Result<WaitResult, Failure> {
    loop {
        if let Some(signal) = interrupted() {
            let _ = child.kill();
            let _ = child.wait();
            return Ok(WaitResult::Interrupted(signal));
        }

        match child.try_wait() {
            Ok(Some(status)) => return Ok(WaitResult::Exited(status)),
            Ok(None) => std::thread::sleep(POLL_INTERVAL),
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(io_failure("failed while waiting for rsync", error));
            }
        }
    }
}

fn status_code(status: ExitStatus) -> u8 {
    status
        .code()
        .and_then(|code| u8::try_from(code).ok())
        .or_else(|| {
            status
                .signal()
                .and_then(|signal| u8::try_from(128 + signal).ok())
        })
        .unwrap_or(1)
}

fn interrupted() -> Option<i32> {
    match INTERRUPT_SIGNAL.load(Ordering::SeqCst) {
        0 => None,
        signal => Some(signal),
    }
}

extern "C" fn record_signal(signal: libc::c_int) {
    // Only an atomic store happens here, which is async-signal-safe.
    INTERRUPT_SIGNAL.store(signal, Ordering::SeqCst);
}

fn install_signal_handlers() -> Result<(), Failure> {
    // SAFETY: `action` is fully initialised before use, `record_signal` only
    // performs an atomic store, and the syscall result is checked.
    unsafe {
        let mut action: libc::sigaction = std::mem::zeroed();
        action.sa_sigaction = record_signal as *const () as libc::sighandler_t;
        if libc::sigemptyset(&mut action.sa_mask) != 0 {
            return Err(io_failure(
                "could not initialise the signal mask",
                io::Error::last_os_error(),
            ));
        }
        action.sa_flags = 0;

        for signal in [libc::SIGINT, libc::SIGTERM] {
            if libc::sigaction(signal, &action, std::ptr::null_mut()) != 0 {
                return Err(io_failure(
                    "could not install a signal handler",
                    io::Error::last_os_error(),
                ));
            }
        }
    }

    Ok(())
}

fn io_failure(context: &str, error: io::Error) -> Failure {
    Failure::runtime(format!("{context}: {error}"))
}

#[derive(Debug, Default)]
struct Outcome {
    failures: usize,
    first_code: Option<u8>,
}

impl Outcome {
    fn record_failure(&mut self, code: u8) {
        self.failures += 1;
        self.first_code.get_or_insert(code);
    }

    fn merge(&mut self, other: Self) {
        self.failures += other.failures;
        if self.first_code.is_none() {
            self.first_code = other.first_code;
        }
    }
}

#[derive(Debug)]
struct Failure {
    message: String,
    code: u8,
}

impl Failure {
    fn new(message: impl Into<String>, code: u8) -> Self {
        Self {
            message: message.into(),
            code,
        }
    }

    fn runtime(message: impl Into<String>) -> Self {
        Self::new(message, 1)
    }

    fn usage(error: cli::Error) -> Self {
        Self::new(error.to_string(), 2)
    }

    fn interrupted(signal: i32) -> Self {
        let code = u8::try_from(128 + signal).unwrap_or(130);
        Self::new(format!("interrupted by signal {signal}"), code)
    }
}
