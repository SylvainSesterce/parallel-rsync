//! Command-line parsing for `prsync`.
//!
//! The surface deliberately mirrors the original shell script: an optional
//! leading `--parallel=N` argument is consumed by `prsync`, and every other
//! argument is forwarded to rsync untouched.

use std::ffi::OsString;
use std::num::NonZeroUsize;

/// Parallelism used when the CPU count cannot be determined.
pub const FALLBACK_PARALLELISM: usize = 10;

/// Short usage line shown when a `--parallel` value is rejected.
pub const USAGE: &str = "usage: prsync [--parallel=N] [rsync args...]";

const PARALLEL_PREFIX: &[u8] = b"--parallel=";

/// Parsed command line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Options {
    /// Maximum number of rsync processes to run at once.
    pub parallelism: usize,
    /// Arguments forwarded verbatim to every rsync invocation.
    pub rsync_args: Vec<OsString>,
}

/// A command-line error. The message already contains the usage hint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Error {
    message: String,
}

impl Error {
    fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }

    /// The human-readable error text.
    pub fn message(&self) -> &str {
        &self.message
    }
}

impl std::fmt::Display for Error {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for Error {}

/// Parses the arguments that follow the program name.
///
/// A leading `--parallel=N` is consumed; anything else, including a
/// `--parallel` occurrence in another position, is passed through to rsync.
///
/// # Errors
///
/// Returns an error when a leading `--parallel=N` is not a positive integer.
pub fn parse(args: impl IntoIterator<Item = OsString>) -> Result<Options, Error> {
    let mut args: Vec<OsString> = args.into_iter().collect();
    let mut parallelism = default_parallelism();

    if let Some(value) = args
        .first()
        .and_then(|arg| arg.as_encoded_bytes().strip_prefix(PARALLEL_PREFIX))
    {
        parallelism = parse_parallelism(value)?;
        args.remove(0);
    }

    Ok(Options {
        parallelism,
        rsync_args: args,
    })
}

fn parse_parallelism(raw: &[u8]) -> Result<usize, Error> {
    let value = std::str::from_utf8(raw)
        .ok()
        .and_then(|text| text.parse::<usize>().ok());

    match value {
        Some(value) if value > 0 => Ok(value),
        _ => Err(Error::new(format!(
            "invalid --parallel value `{}`: expected a positive integer\n{USAGE}",
            String::from_utf8_lossy(raw)
        ))),
    }
}

/// Returns the number of available CPUs, or [`FALLBACK_PARALLELISM`].
pub fn default_parallelism() -> usize {
    std::thread::available_parallelism()
        .map(NonZeroUsize::get)
        .unwrap_or(FALLBACK_PARALLELISM)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_strs(args: &[&str]) -> Result<Options, Error> {
        parse(args.iter().map(OsString::from))
    }

    #[test]
    fn forwards_rsync_arguments_verbatim() {
        let options = parse_strs(&["--parallel=4", "--archive", "a b", "host:/src/", "/dst/"])
            .expect("valid command line");
        assert_eq!(options.parallelism, 4);
        assert_eq!(
            options.rsync_args,
            ["--archive", "a b", "host:/src/", "/dst/"]
                .map(OsString::from)
                .to_vec()
        );
    }

    #[test]
    fn only_consumes_a_leading_parallel_option() {
        let options =
            parse_strs(&["--archive", "--parallel=4", "src", "dst"]).expect("valid command line");
        assert_eq!(options.parallelism, default_parallelism());
        assert_eq!(
            options.rsync_args,
            ["--archive", "--parallel=4", "src", "dst"]
                .map(OsString::from)
                .to_vec()
        );
    }

    #[test]
    fn rejects_zero() {
        assert!(parse_strs(&["--parallel=0", "src", "dst"]).is_err());
    }

    #[test]
    fn rejects_negative_and_non_numeric() {
        assert!(parse_strs(&["--parallel=-1", "src", "dst"]).is_err());
        assert!(parse_strs(&["--parallel=two", "src", "dst"]).is_err());
        assert!(parse_strs(&["--parallel=", "src", "dst"]).is_err());
    }

    #[test]
    fn accepts_large_positive_value() {
        let options = parse_strs(&["--parallel=1000"]).expect("valid command line");
        assert_eq!(options.parallelism, 1000);
        assert!(options.rsync_args.is_empty());
    }
}
