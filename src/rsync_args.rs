//! Parsing and rewriting of rsync command lines.
//!
//! `--files-from` accepts exactly one source directory and interprets every
//! entry relative to that directory. A dry-run listing, however, emits paths
//! relative to the source's parent when the source does not end in a slash.
//! Chunk invocations therefore cannot reuse the original source argument
//! verbatim: this module finds the source and replaces it with the root that
//! matches the listing.
//!
//! The module intentionally does not understand what every option means. It
//! only needs to know which options consume a following argument so that it
//! can identify the positional source and destination reliably.

use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::OsStringExt;

/// Whether `prsync` is going to transfer or only list entries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// A normal transfer: one source and one destination are required.
    Transfer,
    /// A listing pass: a destination is optional and ignored.
    List,
}

/// A malformed or unsupported rsync command line.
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
}

impl std::fmt::Display for Error {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for Error {}

/// The source/destination position of an rsync command line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Invocation {
    positionals: Vec<usize>,
    has_rsh: bool,
    has_recursion: bool,
    has_no_recursion: bool,
}

impl Invocation {
    /// Parses `args` and locates the source and destination.
    ///
    /// # Errors
    ///
    /// Returns an error when the source is missing, when multiple sources are
    /// given (`--files-from` cannot combine them), or when an option that
    /// conflicts with chunked transfers is present.
    pub fn parse(args: &[OsString], mode: Mode) -> Result<Self, Error> {
        let mut positionals = Vec::new();
        let mut has_rsh = false;
        let mut has_recursion = false;
        let mut has_no_recursion = false;
        let mut end_of_options = false;
        let mut index = 0;

        while index < args.len() {
            let token = args[index].as_encoded_bytes();

            if end_of_options || token == b"-" || !token.starts_with(b"-") {
                positionals.push(index);
                index += 1;
                continue;
            }

            if token == b"--" {
                end_of_options = true;
                index += 1;
                continue;
            }

            if let Some(long) = token.strip_prefix(b"--") {
                let (name, has_value) = split_long_option(long);
                check_long_option(name)?;

                match name {
                    b"rsh" => has_rsh = true,
                    b"recursive" | b"archive" => has_recursion = true,
                    b"no-recursive" | b"no-r" => has_no_recursion = true,
                    _ => {}
                }

                index += if !has_value && long_option_takes_argument(name) {
                    2
                } else {
                    1
                };
                continue;
            }

            let mut short_index = 1;
            while short_index < token.len() {
                let option = token[short_index];
                match option {
                    b'e' => has_rsh = true,
                    b'r' | b'a' => has_recursion = true,
                    b'R' => {
                        return Err(Error::new(
                            "--relative/--no-relative conflicts with prsync's chunked transfers",
                        ));
                    }
                    b'0' => {
                        return Err(Error::new(
                            "--from0 conflicts with prsync's line-based chunk files",
                        ));
                    }
                    _ => {}
                }

                if short_option_takes_argument(option) {
                    if short_index + 1 == token.len() {
                        index += 1;
                    }
                    break;
                }
                short_index += 1;
            }
            index += 1;
        }

        if positionals.is_empty() {
            return Err(Error::new("missing rsync source argument"));
        }
        if positionals.len() > 2 {
            return Err(Error::new(
                "prsync supports exactly one rsync source and one destination \
                 (rsync --files-from cannot combine multiple sources)",
            ));
        }
        if mode == Mode::Transfer && positionals.len() < 2 {
            return Err(Error::new("missing rsync destination argument"));
        }

        Ok(Self {
            positionals,
            has_rsh,
            has_recursion,
            has_no_recursion,
        })
    }

    /// Index of the source argument in the original slice.
    pub fn source_index(&self) -> usize {
        self.positionals[0]
    }

    /// Index of the destination argument, if one was supplied.
    pub fn destination_index(&self) -> Option<usize> {
        self.positionals.get(1).copied()
    }

    /// Whether the user supplied `-e` or `--rsh`.
    pub fn has_rsh(&self) -> bool {
        self.has_rsh
    }

    /// Whether a listing pass should add `--recursive`.
    ///
    /// An explicit recursion choice by the user is always respected.
    pub fn should_add_recursion(&self) -> bool {
        !self.has_recursion && !self.has_no_recursion
    }

    /// Whether either endpoint uses a remote shell (`host:path`).
    ///
    /// Daemon endpoints (`host::module` and `rsync://`) are not remote-shell
    /// endpoints and do not use `ssh`.
    pub fn is_remote_shell(&self, args: &[OsString]) -> bool {
        is_remote_shell_spec(&args[self.source_index()])
            || self
                .destination_index()
                .is_some_and(|index| is_remote_shell_spec(&args[index]))
    }

    /// Returns the arguments for a chunk transfer.
    ///
    /// The source is replaced by the directory that the listing paths are
    /// relative to, and recursion is disabled because every entry is already
    /// listed explicitly. Listed directory entries are created without
    /// recursing into them, which prevents chunks from transferring each
    /// other's files.
    pub fn transfer_args(&self, args: &[OsString]) -> Vec<OsString> {
        let mut out = args.to_vec();
        let source_index = self.source_index();
        out[source_index] = transfer_root(&args[source_index]);
        insert_option(&mut out, OsString::from("--no-r"));
        out
    }
}

/// Builds the arguments for a listing-only pass.
///
/// The supplied destination argument, if any, is discarded and replaced by
/// `destination` so the dry run lists every entry rather than only the
/// entries that differ from the user's destination. `--recursive` is added
/// when the user made no explicit recursion choice.
pub fn listing_only_args(
    args: &[OsString],
    invocation: &Invocation,
    destination: &OsStr,
) -> Vec<OsString> {
    let mut out = Vec::with_capacity(args.len() + 2);
    for (index, arg) in args.iter().enumerate() {
        if Some(index) == invocation.destination_index() {
            continue;
        }
        out.push(arg.clone());
    }

    if invocation.should_add_recursion() {
        insert_option(&mut out, OsString::from("--recursive"));
    }
    out.push(destination.to_owned());
    out
}

/// Inserts an option before a `--` terminator, or appends it.
fn insert_option(args: &mut Vec<OsString>, option: OsString) {
    if let Some(index) = args.iter().position(|arg| arg.as_encoded_bytes() == b"--") {
        args.insert(index, option);
    } else {
        args.push(option);
    }
}

fn split_long_option(option: &[u8]) -> (&[u8], bool) {
    match option.iter().position(|&byte| byte == b'=') {
        Some(index) => (&option[..index], true),
        None => (option, false),
    }
}

fn check_long_option(name: &[u8]) -> Result<(), Error> {
    if name == b"files-from" {
        return Err(Error::new(
            "prsync manages --files-from; remove it from the rsync arguments",
        ));
    }
    if name == b"from0" {
        return Err(Error::new(
            "--from0 conflicts with prsync's line-based chunk files",
        ));
    }
    if name == b"list-only" {
        return Err(Error::new(
            "use `prsync --list` instead of rsync's --list-only",
        ));
    }
    if name == b"no-relative" || name == b"relative" {
        return Err(Error::new(
            "--relative/--no-relative conflicts with prsync's chunked transfers",
        ));
    }
    if name == b"del" || name.starts_with(b"delete") {
        return Err(Error::new(
            "--delete conflicts with chunked transfers and can remove files \
             outside the current chunk",
        ));
    }
    Ok(())
}

/// Options that consume the following argument when no `=` value is present.
///
/// Keep this in sync with the "Options" section of `rsync --help`.
const LONG_OPTIONS_WITH_ARGUMENT: &[&str] = &[
    "address",
    "backup-dir",
    "block-size",
    "bwlimit",
    "cc",
    "checksum-choice",
    "checksum-seed",
    "chmod",
    "chown",
    "compare-dest",
    "compress-choice",
    "compress-level",
    "compress-threads",
    "confine-root",
    "contimeout",
    "copy-as",
    "copy-dest",
    "debug",
    "early-input",
    "exclude",
    "exclude-from",
    "files-from",
    "filter",
    "groupmap",
    "iconv",
    "include",
    "include-from",
    "info",
    "link-dest",
    "log-file",
    "log-file-format",
    "max-alloc",
    "max-delete",
    "max-size",
    "min-size",
    "modify-window",
    "nice",
    "only-write-batch",
    "out-format",
    "outbuf",
    "partial-dir",
    "password-file",
    "port",
    "protocol",
    "read-batch",
    "remote-option",
    "rsh",
    "rsync-path",
    "skip-compress",
    "sockopts",
    "stderr",
    "stop-after",
    "stop-at",
    "suffix",
    "temp-dir",
    "timeout",
    "usermap",
    "write-batch",
    "zc",
    "zl",
    "zt",
];

fn long_option_takes_argument(name: &[u8]) -> bool {
    std::str::from_utf8(name).is_ok_and(|name| LONG_OPTIONS_WITH_ARGUMENT.contains(&name))
}

/// Short options that consume the rest of the cluster or the next argument.
fn short_option_takes_argument(option: u8) -> bool {
    matches!(option, b'e' | b'B' | b'T' | b'f' | b'M' | b'@')
}

/// Returns the directory that dry-run listing paths are relative to.
///
/// A source ending in `/` (or naming `.`, `..`, `~`, or an empty remote path)
/// lists its contents; every other source is listed under its own basename,
/// so its parent directory is the root that `--files-from` needs.
fn transfer_root(source: &OsStr) -> OsString {
    let bytes = source.as_encoded_bytes();

    if bytes.starts_with(b"rsync://") {
        return OsString::from_vec(daemon_root(bytes));
    }
    if let Some(separator) = daemon_separator(bytes) {
        return OsString::from_vec(daemon_root_with_separator(bytes, separator));
    }
    if let Some(colon) = remote_shell_separator(bytes) {
        let (prefix, path) = bytes.split_at(colon + 1);
        let mut root = prefix.to_vec();
        root.extend_from_slice(&path_root(path));
        return OsString::from_vec(root);
    }

    OsString::from_vec(path_root(bytes))
}

fn path_root(path: &[u8]) -> Vec<u8> {
    if path.is_empty() {
        return b".".to_vec();
    }
    if path == b"/" {
        return b"/".to_vec();
    }
    if path.ends_with(b"/") {
        let trimmed = trim_trailing_slashes(path);
        return if trimmed.is_empty() {
            b"/".to_vec()
        } else {
            trimmed.to_vec()
        };
    }

    let last_component = path.rsplit(|&byte| byte == b'/').next().unwrap_or(path);
    if matches!(last_component, b"." | b".." | b"~") {
        return path.to_vec();
    }

    match path.iter().rposition(|&byte| byte == b'/') {
        Some(0) => b"/".to_vec(),
        Some(index) => path[..index].to_vec(),
        None => b".".to_vec(),
    }
}

fn daemon_root(bytes: &[u8]) -> Vec<u8> {
    if bytes.ends_with(b"/") {
        return path_root(bytes);
    }
    let trimmed = bytes;
    let Some(scheme) = trimmed.windows(3).position(|window| window == b"://") else {
        return trimmed.to_vec();
    };
    let authority_start = scheme + 3;
    let Some(slash) = trimmed[authority_start..]
        .iter()
        .position(|&byte| byte == b'/')
    else {
        return trimmed.to_vec();
    };
    let path_start = authority_start + slash + 1;

    if path_start >= trimmed.len() || !trimmed[path_start..].contains(&b'/') {
        return trimmed.to_vec();
    }

    match trimmed.iter().rposition(|&byte| byte == b'/') {
        Some(index) if index >= path_start => trimmed[..index].to_vec(),
        _ => trimmed.to_vec(),
    }
}

fn daemon_root_with_separator(bytes: &[u8], separator: usize) -> Vec<u8> {
    if bytes.ends_with(b"/") {
        return path_root(bytes);
    }
    let trimmed = bytes;
    let path_start = separator + 2;
    if path_start >= trimmed.len() || !trimmed[path_start..].contains(&b'/') {
        return trimmed.to_vec();
    }

    match trimmed.iter().rposition(|&byte| byte == b'/') {
        Some(index) if index >= path_start => trimmed[..index].to_vec(),
        _ => trimmed.to_vec(),
    }
}

fn trim_trailing_slashes(path: &[u8]) -> &[u8] {
    let end = path
        .iter()
        .rposition(|&byte| byte != b'/')
        .map_or(0, |index| index + 1);
    &path[..end]
}

/// Returns the colon of a `host:path` source, if the source uses a remote shell.
fn remote_shell_separator(bytes: &[u8]) -> Option<usize> {
    if bytes.starts_with(b"rsync://") {
        return None;
    }
    let colon = bytes.iter().position(|&byte| byte == b':')?;
    if bytes.get(colon + 1) == Some(&b':') {
        return None;
    }
    let slash = bytes.iter().position(|&byte| byte == b'/');
    if slash.is_some_and(|slash| slash < colon) {
        return None;
    }
    Some(colon)
}

/// Returns the first colon of a `host::module` source, if it is a daemon path.
fn daemon_separator(bytes: &[u8]) -> Option<usize> {
    let separator = bytes.windows(2).position(|window| window == b"::")?;
    let slash = bytes.iter().position(|&byte| byte == b'/');
    if slash.is_some_and(|slash| slash < separator) {
        return None;
    }
    Some(separator)
}

fn is_remote_shell_spec(spec: &OsStr) -> bool {
    let bytes = spec.as_encoded_bytes();
    !bytes.starts_with(b"rsync://")
        && daemon_separator(bytes).is_none()
        && remote_shell_separator(bytes).is_some()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn os_strings(args: &[&str]) -> Vec<OsString> {
        args.iter().map(OsString::from).collect()
    }

    #[test]
    fn finds_positionals_past_option_arguments() {
        let args = os_strings(&[
            "-av",
            "--exclude",
            "raw_reads",
            "-e",
            "ssh -p 22",
            "host:html",
            ".",
        ]);
        let invocation = Invocation::parse(&args, Mode::Transfer).expect("valid");
        assert_eq!(invocation.source_index(), 5);
        assert_eq!(invocation.destination_index(), Some(6));
        assert!(invocation.has_rsh());
        assert!(invocation.has_recursion);
    }

    #[test]
    fn handles_attached_option_values() {
        let args = os_strings(&["--exclude=raw", "-essh", "-B1024", "src", "dst"]);
        let invocation = Invocation::parse(&args, Mode::Transfer).expect("valid");
        assert_eq!(invocation.source_index(), 3);
        assert_eq!(invocation.destination_index(), Some(4));
        assert!(invocation.has_rsh());
    }

    #[test]
    fn rejects_multiple_sources() {
        let args = os_strings(&["a", "b", "dest"]);
        assert!(Invocation::parse(&args, Mode::Transfer).is_err());
    }

    #[test]
    fn rejects_managed_or_dangerous_options() {
        for args in [
            &["--files-from=list", "src", "dst"][..],
            &["--from0", "src", "dst"],
            &["-0", "src", "dst"],
            &["--delete", "src", "dst"],
            &["--delete-after", "src", "dst"],
            &["--no-relative", "src", "dst"],
            &["--relative", "src", "dst"],
            &["-R", "src", "dst"],
        ] {
            assert!(
                Invocation::parse(&os_strings(args), Mode::Transfer).is_err(),
                "expected {args:?} to be rejected"
            );
        }
    }

    #[test]
    fn replaces_the_source_and_disables_recursion() {
        let args = os_strings(&["-r", "host:html", "."]);
        let invocation = Invocation::parse(&args, Mode::Transfer).expect("valid");
        let transfer = invocation.transfer_args(&args);
        assert_eq!(transfer, os_strings(&["-r", "host:.", ".", "--no-r"]));
    }

    #[test]
    fn inserts_options_before_a_terminator() {
        let args = os_strings(&["-r", "--", "host:html", "."]);
        let invocation = Invocation::parse(&args, Mode::Transfer).expect("valid");
        let transfer = invocation.transfer_args(&args);
        assert_eq!(transfer, os_strings(&["-r", "--no-r", "--", "host:.", "."]));
    }

    #[test]
    fn builds_listing_arguments_without_the_user_destination() {
        let args = os_strings(&["-v", "host:html", "dst"]);
        let invocation = Invocation::parse(&args, Mode::List).expect("valid");
        let listing = listing_only_args(&args, &invocation, OsStr::new("/tmp/empty"));
        assert_eq!(
            listing,
            os_strings(&["-v", "host:html", "--recursive", "/tmp/empty"])
        );
    }

    #[test]
    fn computes_local_roots() {
        let cases = [
            ("src/html", "src"),
            ("src/html/", "src/html"),
            ("src/html//", "src/html"),
            ("html", "."),
            ("file.txt", "."),
            ("/a/b", "/a"),
            ("/a/b/", "/a/b"),
            ("/a", "/"),
            ("/", "/"),
            (".", "."),
            ("./", "."),
            ("..", ".."),
            ("../", ".."),
            ("./html", "."),
        ];
        for (source, expected) in cases {
            assert_eq!(
                transfer_root(OsStr::new(source)),
                OsString::from(expected),
                "source {source}"
            );
        }
    }

    #[test]
    fn computes_remote_roots() {
        let cases = [
            ("host:html", "host:."),
            ("host:html/", "host:html"),
            ("host:/a/b", "host:/a"),
            ("host:/a/b/", "host:/a/b"),
            ("host:/", "host:/"),
            ("host:~/html", "host:~"),
            ("host:~/html/", "host:~/html"),
            ("host:..", "host:.."),
            ("user@host:dir/file", "user@host:dir"),
        ];
        for (source, expected) in cases {
            assert_eq!(
                transfer_root(OsStr::new(source)),
                OsString::from(expected),
                "source {source}"
            );
        }
    }

    #[test]
    fn computes_daemon_roots() {
        let cases = [
            ("host::module/dir", "host::module"),
            ("host::module/dir/", "host::module/dir"),
            ("host::module", "host::module"),
            ("host::module/", "host::module"),
            ("rsync://host/module/dir", "rsync://host/module"),
            ("rsync://host/module/dir/", "rsync://host/module/dir"),
            ("rsync://host/module", "rsync://host/module"),
            ("rsync://host/module/", "rsync://host/module"),
        ];
        for (source, expected) in cases {
            assert_eq!(
                transfer_root(OsStr::new(source)),
                OsString::from(expected),
                "source {source}"
            );
        }
    }

    #[test]
    fn distinguishes_remote_shell_from_daemon_endpoints() {
        assert!(is_remote_shell_spec(OsStr::new("host:path")));
        assert!(is_remote_shell_spec(OsStr::new("user@host:path")));
        assert!(!is_remote_shell_spec(OsStr::new("host::module")));
        assert!(!is_remote_shell_spec(OsStr::new("rsync://host/module")));
        assert!(!is_remote_shell_spec(OsStr::new("/local/path")));
        assert!(!is_remote_shell_spec(OsStr::new("local/file:with/colon")));
        assert!(is_remote_shell_spec(OsStr::new("local:looks/remote")));
    }
}
