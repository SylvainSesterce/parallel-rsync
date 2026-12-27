//! `prsync`: run an rsync transfer in parallel chunks.
//!
//! The binary performs a dry-run listing pass, greedily assigns the listed
//! entries to chunks, then runs one `rsync --files-from=<chunk>` process per
//! chunk with at most `--parallel` processes alive at once.
//!
//! Every transfer also writes a hidden timestamped log file in the current
//! directory. `help`/`--help` and `version`/`--version` print prsync's own
//! documentation and version without starting a transfer.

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
use prsync::logger::{LogLevel, Logger};
use prsync::rsync_args::{self, Invocation, Mode};
use prsync::tempdir::TempDir;

const RED: &str = "\x1b[0;31m";
const ORANGE: &str = "\x1b[0;33m";
const GREEN: &str = "\x1b[0;32m";
const RESET: &str = "\x1b[0m";

/// How often child processes and the interrupt flag are polled.
const POLL_INTERVAL: Duration = Duration::from_millis(25);

/// Base delay between retries of a transiently failed chunk.
const RETRY_BASE_DELAY: Duration = Duration::from_secs(1);

/// Non-zero after SIGINT or SIGTERM has been received.
static INTERRUPT_SIGNAL: AtomicI32 = AtomicI32::new(0);

/// Commands that are handled before any logging or transfer setup.
enum EarlyCommand {
    Help,
    Version,
}

fn main() -> ExitCode {
    let args: Vec<OsString> = std::env::args_os().skip(1).collect();

    if let Some(command) = early_command(&args) {
        match command {
            EarlyCommand::Help => print_help(),
            EarlyCommand::Version => print_version(),
        }
        return ExitCode::SUCCESS;
    }

    let logger = create_logger();
    let code = match run(args, &logger) {
        Ok(code) => code,
        Err(failure) => {
            logger.log(LogLevel::Error, format!("ERROR: {}", failure.message));
            eprintln!("{RED}ERROR: {}{RESET}", failure.message);
            failure.code
        }
    };
    logger.flush();
    ExitCode::from(code)
}

fn early_command(args: &[OsString]) -> Option<EarlyCommand> {
    if let Some(first) = args.first() {
        match first.as_encoded_bytes() {
            b"help" => return Some(EarlyCommand::Help),
            b"version" => return Some(EarlyCommand::Version),
            _ => {}
        }
    }

    if args.iter().any(|arg| arg.as_encoded_bytes() == b"--help")
        || (args.len() == 1 && args[0].as_encoded_bytes() == b"-h")
    {
        return Some(EarlyCommand::Help);
    }
    if args
        .iter()
        .any(|arg| matches!(arg.as_encoded_bytes(), b"--version" | b"-V"))
    {
        return Some(EarlyCommand::Version);
    }

    None
}

fn print_help() {
    println!(
        "\
prsync {version}
{description}

Usage:
  prsync [PRSYNC OPTIONS] [rsync args...]
  prsync help
  prsync version

PRSYNC OPTIONS (must come before rsync arguments):
  --parallel=N    Run at most N rsync processes at once
                  (default: available CPUs, fallback {fallback})
  --retries=N     Retry transient rsync failures N times (default: {retries})
  --list          List the entries that would be transferred, then exit
  -h, --help      Show this help
  -V, --version   Show version information

All other arguments are passed to rsync verbatim. Exactly one source and one
destination are supported, matching rsync --files-from semantics.

Examples:
  prsync --parallel=8 -av --progress user@example.com:/data/ /backup/
  prsync --list --recursive user@example.com:/data/
  prsync -av /local/html user@example.com:/backup/

Every transfer writes a hidden timestamped log file in the current directory:
  .prsync-YYYYMMDDTHHMMSSZ-PID-N.log

Exit status: 0 on success, 1 on a runtime error, 2 on a usage error, otherwise
the first failing rsync exit code. SIGINT/SIGTERM exit with 128+signal.",
        version = env!("CARGO_PKG_VERSION"),
        description = env!("CARGO_PKG_DESCRIPTION"),
        fallback = cli::FALLBACK_PARALLELISM,
        retries = cli::FALLBACK_RETRIES,
    );
}

fn print_version() {
    println!("prsync {}", env!("CARGO_PKG_VERSION"));
    println!("{}", env!("CARGO_PKG_DESCRIPTION"));
    if let Some(repository) = option_env!("CARGO_PKG_REPOSITORY")
        && !repository.is_empty()
    {
        println!("repository: {repository}");
    }
    println!("license: {}", env!("CARGO_PKG_LICENSE"));
}

fn create_logger() -> Logger {
    match Logger::create(Path::new(".")) {
        Ok(logger) => {
            if let Some(path) = logger.path() {
                eprintln!("{GREEN}INFO: Writing log to {}{RESET}", path.display());
            }
            logger
        }
        Err(error) => {
            eprintln!("{ORANGE}WARN: could not create a log file: {error}{RESET}");
            Logger::disabled()
        }
    }
}

fn run(args: Vec<OsString>, logger: &Logger) -> Result<u8, Failure> {
    logger.log(
        LogLevel::Info,
        format!("prsync {} starting", env!("CARGO_PKG_VERSION")),
    );
    logger.log(LogLevel::Info, format!("argv: {args:?}"));
    if let Ok(cwd) = std::env::current_dir() {
        logger.log(
            LogLevel::Info,
            format!("working directory: {}", cwd.display()),
        );
    }

    let options = cli::parse(args).map_err(|error| Failure::usage(error.to_string()))?;
    logger.log(
        LogLevel::Info,
        format!(
            "parallelism={} retries={} list={}",
            options.parallelism, options.retries, options.list
        ),
    );

    install_signal_handlers(logger)?;

    let temp = TempDir::new("prsync")
        .map_err(|error| io_failure("could not create a temporary directory", error))?;
    logger.log(
        LogLevel::Info,
        format!("temporary directory: {}", temp.path().display()),
    );

    let mode = if options.list {
        Mode::List
    } else {
        Mode::Transfer
    };
    let original = Invocation::parse(&options.rsync_args, mode)
        .map_err(|error| Failure::usage(format!("{error}\n{}", cli::USAGE)))?;
    let multiplex = should_multiplex(&original, &options.rsync_args);
    let args = if multiplex {
        logger.log(LogLevel::Info, "ssh connection multiplexing: enabled");
        inject_ssh_multiplexing(&options.rsync_args, &temp.path().join("ssh-%C"))
    } else {
        options.rsync_args.clone()
    };
    let mut args = args;
    if let Some(name) = logger.path().and_then(|path| path.file_name()) {
        let mut exclude = OsString::from("--exclude=");
        exclude.push(name);
        args.insert(0, exclude);
        logger.log(
            LogLevel::Info,
            format!("excluding own log file: {}", name.to_string_lossy()),
        );
    }
    let invocation = Invocation::parse(&args, mode)
        .map_err(|error| Failure::usage(format!("{error}\n{}", cli::USAGE)))?;

    if options.list {
        return list(&args, &invocation, &temp, logger);
    }

    println!(
        "{GREEN}INFO: Using up to {} processes for transfer ...{RESET}",
        options.parallelism
    );
    println!("{GREEN}INFO: Determining file list for transfer ...{RESET}");

    let started = Instant::now();
    let files = list_files(&args, &temp, logger)?;
    let total_size: u64 = files.iter().map(|file| file.size).sum();
    println!(
        "{GREEN}INFO: {} ({} MB) files to transfer.{RESET}",
        files.len(),
        total_size / (1024 * 1024)
    );
    logger.log(
        LogLevel::Info,
        format!("{} files, {} bytes to transfer", files.len(), total_size),
    );

    if files.is_empty() {
        println!("{ORANGE}WARN: Nothing to transfer :){RESET}");
        logger.log(LogLevel::Warn, "nothing to transfer");
        return Ok(0);
    }

    println!("{GREEN}INFO: Distributing files into chunks ...{RESET}");
    let chunks = chunks::assign(&files, options.parallelism);
    for (index, chunk) in chunks.iter().enumerate() {
        logger.log(
            LogLevel::Info,
            format!(
                "chunk {index}: {} files, {} bytes",
                chunk.paths.len(),
                chunk.total_size
            ),
        );
    }

    let transfer_args = invocation.transfer_args(&args);
    logger.log(
        LogLevel::Info,
        format!("chunk command: rsync --files-from=<chunk> {transfer_args:?}"),
    );
    let outcome = run_transfers(
        &chunks,
        &transfer_args,
        &temp,
        options.parallelism,
        options.retries,
        logger,
    )?;

    let elapsed = started.elapsed().as_secs();
    println!("{GREEN}DONE ({elapsed}s){RESET}");
    logger.log(
        LogLevel::Info,
        format!(
            "finished in {elapsed}s; {} of {} chunks failed",
            outcome.failures,
            chunks.len()
        ),
    );

    match outcome.first_code {
        None => Ok(0),
        Some(code) => {
            eprintln!(
                "{RED}ERROR: {} of {} chunks failed; first rsync exit code: {code}{RESET}",
                outcome.failures,
                chunks.len()
            );
            logger.log(
                LogLevel::Error,
                format!(
                    "{} of {} chunks failed; first rsync exit code: {code}",
                    outcome.failures,
                    chunks.len()
                ),
            );
            Ok(code)
        }
    }
}

/// Runs the dry-run listing pass for `--list` and prints every entry.
///
/// Informational lines go to stderr so stdout stays a machine-readable
/// `size<TAB>path` stream.
fn list(
    args: &[OsString],
    invocation: &Invocation,
    temp: &TempDir,
    logger: &Logger,
) -> Result<u8, Failure> {
    let destination = temp.path().join("list-destination");
    fs::create_dir(&destination)
        .map_err(|error| io_failure("could not create the listing destination", error))?;

    eprintln!("{GREEN}INFO: Determining file list for transfer ...{RESET}");
    logger.log(LogLevel::Info, "listing mode");
    let listing_args = rsync_args::listing_only_args(args, invocation, destination.as_os_str());
    let files = list_files(&listing_args, temp, logger)?;
    let total_size: u64 = files.iter().map(|file| file.size).sum();

    eprintln!(
        "{GREEN}INFO: {} ({} MB) files.{RESET}",
        files.len(),
        total_size / (1024 * 1024)
    );
    logger.log(
        LogLevel::Info,
        format!("listed {} entries, {} bytes", files.len(), total_size),
    );
    for file in &files {
        println!("{}\t{}", file.size, file.path.to_string_lossy());
    }

    Ok(0)
}

/// Whether a remote-shell transfer should share one SSH connection.
fn should_multiplex(invocation: &Invocation, args: &[OsString]) -> bool {
    !invocation.has_rsh()
        && std::env::var_os("RSYNC_RSH").is_none()
        && invocation.is_remote_shell(args)
}

/// Injects an SSH control master so all chunk processes share one connection.
///
/// The listing pass runs before the chunks, so it establishes the master
/// serially. That avoids the connection storm that makes servers reset or
/// drop simultaneous SSH handshakes.
fn inject_ssh_multiplexing(args: &[OsString], control_path: &Path) -> Vec<OsString> {
    let mut command = OsString::from("ssh -o ControlMaster=auto -o ControlPath=");
    command.push(control_path.as_os_str());
    command.push(" -o ControlPersist=30s");

    let mut out = Vec::with_capacity(args.len() + 2);
    out.push(OsString::from("-e"));
    out.push(command);
    out.extend(args.iter().cloned());
    out
}

/// Runs the dry-run listing pass and parses its result.
///
/// stdout and stderr are redirected to files in `temp` so the child can be
/// polled for interrupts. rsync's diagnostics are forwarded to our stderr,
/// unlike the original script which discarded them.
fn list_files(
    args: &[OsString],
    temp: &TempDir,
    logger: &Logger,
) -> Result<Vec<FileEntry>, Failure> {
    let listing_path = temp.path().join("files.all");
    let diagnostics_path = temp.path().join("rsync-stderr");

    logger.log(
        LogLevel::Info,
        format!("run listing: rsync {args:?} --out-format=%l %n --no-v --dry-run"),
    );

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
        WaitResult::Interrupted(signal) => {
            logger.log(
                LogLevel::Warn,
                format!("listing interrupted by signal {signal}"),
            );
            return Err(Failure::interrupted(signal));
        }
    };
    logger.log(LogLevel::Info, format!("listing exit status: {status}"));

    let diagnostics = fs::read(&diagnostics_path)
        .map_err(|error| io_failure("could not read rsync diagnostics", error))?;
    if !diagnostics.is_empty() {
        eprint!("{}", String::from_utf8_lossy(&diagnostics));
        log_bytes(logger, LogLevel::Warn, "listing stderr", &diagnostics);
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
    let entries = listing::read(BufReader::new(listing))
        .map_err(|error| io_failure("could not read the rsync listing", error))?;
    logger.log(
        LogLevel::Info,
        format!("listing produced {} entries", entries.len()),
    );
    Ok(entries)
}

fn log_bytes(logger: &Logger, level: LogLevel, prefix: &str, bytes: &[u8]) {
    for line in String::from_utf8_lossy(bytes).lines() {
        logger.log(level, format!("{prefix}: {line}"));
    }
}

/// Writes the chunk files, then runs the transfers with bounded concurrency.
fn run_transfers(
    chunks: &[chunks::Chunk],
    args: &[OsString],
    temp: &TempDir,
    parallelism: usize,
    retries: usize,
    logger: &Logger,
) -> Result<Outcome, Failure> {
    let listing_paths: Vec<PathBuf> = (0..chunks.len())
        .map(|index| temp.path().join(format!("chunk.{index}")))
        .collect();

    for (path, chunk) in listing_paths.iter().zip(chunks) {
        write_chunk(path, &chunk.paths)?;
    }

    println!("{GREEN}INFO: Starting transfers ...{RESET}");
    logger.log(
        LogLevel::Info,
        format!(
            "starting transfers: {} chunks, up to {} workers, {} retries",
            chunks.len(),
            parallelism,
            retries
        ),
    );

    // One worker thread per chunk slot gives the requested concurrency
    // without ever starting more rsync processes than there are chunks.
    let worker_count = parallelism.min(listing_paths.len());
    let next = AtomicUsize::new(0);

    let outcome =
        std::thread::scope(|scope| {
            let mut workers = Vec::with_capacity(worker_count);
            for _ in 0..worker_count {
                workers.push(scope.spawn(|| {
                    transfer_worker(&next, chunks, &listing_paths, args, retries, logger)
                }));
            }

            let mut outcome = Outcome::default();
            for worker in workers {
                match worker.join() {
                    Ok(worker_outcome) => outcome.merge(worker_outcome),
                    Err(_) => {
                        eprintln!("{RED}ERROR: a transfer worker panicked{RESET}");
                        logger.log(LogLevel::Error, "a transfer worker panicked");
                        outcome.record_failure(1);
                    }
                }
            }
            outcome
        });

    if let Some(signal) = interrupted() {
        logger.log(
            LogLevel::Warn,
            format!("transfers interrupted by signal {signal}"),
        );
        return Err(Failure::interrupted(signal));
    }

    Ok(outcome)
}

/// Claims chunk indices until none remain, running one rsync at a time.
fn transfer_worker(
    next: &AtomicUsize,
    chunks: &[chunks::Chunk],
    listing_paths: &[PathBuf],
    args: &[OsString],
    retries: usize,
    logger: &Logger,
) -> Outcome {
    let mut outcome = Outcome::default();

    loop {
        if interrupted().is_some() {
            break;
        }

        let index = next.fetch_add(1, Ordering::SeqCst);
        if index >= listing_paths.len() {
            break;
        }

        match run_chunk(index, &listing_paths[index], args, retries, logger) {
            ChunkResult::Succeeded => {
                logger.log(LogLevel::Info, format!("chunk {index}: succeeded"));
            }
            ChunkResult::Failed(code) => {
                logger.log(
                    LogLevel::Error,
                    format!("chunk {index}: failed with rsync exit code {code}"),
                );
                for path in &chunks[index].paths {
                    logger.log(
                        LogLevel::Error,
                        format!("chunk {index} path: {}", path.to_string_lossy()),
                    );
                }
                outcome.record_failure(code);
            }
            ChunkResult::Interrupted => {
                logger.log(LogLevel::Warn, format!("chunk {index}: interrupted"));
                break;
            }
        }
    }

    outcome
}

/// How a single chunk transfer ended.
enum ChunkResult {
    Succeeded,
    Failed(u8),
    Interrupted,
}

/// Runs one chunk, retrying transiently failing rsync invocations.
fn run_chunk(
    index: usize,
    listing: &Path,
    args: &[OsString],
    retries: usize,
    logger: &Logger,
) -> ChunkResult {
    let mut attempt = 0;

    loop {
        if interrupted().is_some() {
            return ChunkResult::Interrupted;
        }

        logger.log(
            LogLevel::Info,
            format!(
                "chunk {index}: run: rsync --files-from={} {args:?}",
                listing.display()
            ),
        );

        match spawn_transfer(listing, args) {
            Ok(mut child) => match wait_for(&mut child) {
                Ok(WaitResult::Exited(status)) => {
                    if status.success() {
                        return ChunkResult::Succeeded;
                    }

                    let code = status_code(status);
                    if attempt < retries && is_retryable(code) {
                        attempt += 1;
                        if !retry_delay(logger, index, code, attempt, retries) {
                            return ChunkResult::Interrupted;
                        }
                        continue;
                    }
                    return ChunkResult::Failed(code);
                }
                Ok(WaitResult::Interrupted(_)) => return ChunkResult::Interrupted,
                Err(error) => {
                    eprintln!("{RED}ERROR: chunk {index}: {}{RESET}", error.message);
                    logger.log(
                        LogLevel::Error,
                        format!("chunk {index}: wait error: {}", error.message),
                    );
                    if attempt < retries {
                        attempt += 1;
                        if !retry_delay(logger, index, 1, attempt, retries) {
                            return ChunkResult::Interrupted;
                        }
                        continue;
                    }
                    return ChunkResult::Failed(1);
                }
            },
            Err(error) => {
                eprintln!("{RED}ERROR: could not start rsync for chunk {index}: {error}{RESET}");
                logger.log(
                    LogLevel::Error,
                    format!("chunk {index}: spawn error: {error}"),
                );
                if attempt < retries && error.kind() != io::ErrorKind::NotFound {
                    attempt += 1;
                    if !retry_delay(logger, index, 1, attempt, retries) {
                        return ChunkResult::Interrupted;
                    }
                    continue;
                }
                return ChunkResult::Failed(1);
            }
        }
    }
}

fn is_retryable(code: u8) -> bool {
    // 10: socket I/O error, 12: protocol stream error, 30/35: timeouts,
    // 255: ssh or other remote-shell failure.
    matches!(code, 10 | 12 | 30 | 35 | 255)
}

fn retry_delay(logger: &Logger, index: usize, code: u8, attempt: usize, retries: usize) -> bool {
    let factor = u32::try_from(attempt.min(5)).unwrap_or(5);
    let delay = RETRY_BASE_DELAY * factor;
    eprintln!(
        "{ORANGE}WARN: chunk {index} failed (rsync exit code {code}); \
         retrying in {}s ({attempt}/{retries}){RESET}",
        delay.as_secs()
    );
    logger.log(
        LogLevel::Warn,
        format!(
            "chunk {index}: rsync exit code {code}; retry {attempt}/{retries} in {}s",
            delay.as_secs()
        ),
    );
    sleep_unless_interrupted(delay)
}

fn sleep_unless_interrupted(duration: Duration) -> bool {
    let deadline = Instant::now() + duration;
    loop {
        if interrupted().is_some() {
            return false;
        }
        let now = Instant::now();
        if now >= deadline {
            return true;
        }
        std::thread::sleep((deadline - now).min(POLL_INTERVAL));
    }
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

fn install_signal_handlers(logger: &Logger) -> Result<(), Failure> {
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
                let error = io::Error::last_os_error();
                logger.log(
                    LogLevel::Error,
                    format!("could not install signal handler: {error}"),
                );
                return Err(io_failure("could not install a signal handler", error));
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

    fn usage(message: impl Into<String>) -> Self {
        Self::new(message, 2)
    }

    fn interrupted(signal: i32) -> Self {
        let code = u8::try_from(128 + signal).unwrap_or(130);
        Self::new(format!("interrupted by signal {signal}"), code)
    }
}
