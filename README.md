`prsync` is a simple drop-in replacement for `rsync` for parallelising your data transfer.

Rsync is the tool of choice for copying/syncing data between locations.
It is capable of only transfering files which have changed and resuming upload/downloads.
However, the transfer speed of a single `rsync` can be somewhat slow.
This is a problem when transfering a large amount of data as it will take some time to complete.

If your rsync contains lots of files, you can benefit from transfering files in parallel.
Thus benfiting from a more effective use of your available network bandwidth and gettging the job done faster.

# Requirements

* `rsync`, available on your `PATH`. This is the **only** runtime dependency.
* A Unix-like system for building and running the binary.

The original Bash script required GNU `parallel` and `awk`; `prsync` is now a
single Rust binary and needs neither. It still shells out to `rsync` for the
actual transfer — `prsync` only adds the parallel scheduling.

# Build and install

```bash
cargo build --release
# Optional: put the binary on your PATH
cargo install --path .
```

The compiled binary is `target/release/prsync`.

# Usage

If your `rsync` command looks like this:

```bash
rsync \
  --times --recursive --progress \
  --exclude "raw_reads" --exclude ".snakemake" \
  user@example.com:/my_remote_dir/ /my_local_dir/
```

Simply replace the `rsync` executable with `prsync`:

```bash
prsync \
  --times --recursive --progress \
  --exclude "raw_reads" --exclude ".snakemake" \
  user@example.com:/my_remote_dir/ /my_local_dir/
```

Every argument other than a leading `--parallel=N` is passed to `rsync`
verbatim, so rsync options such as `--progress` keep working.

## Number of Parallel Jobs

By default, `prsync` uses one parallel job for each available processor. If the
processor count cannot be determined, it falls back to `10` parallel jobs.
This behaviour can be overridden by using `--parallel` as the first command
line argument:

```bash
prsync \
  --parallel=20 \
  --times --recursive --progress \
  --exclude "raw_reads" --exclude ".snakemake" \
  user@example.com:/my_remote_dir/ /my_local_dir/
```

The value must be a positive integer. Zero, negative, and non-numeric values
are rejected with a usage message and exit code `2`, before `rsync` is run.
The effective parallelism is also clamped to the number of files to transfer,
so no empty transfer is ever started.

# Implementation

The list of files to be transferred is calculated by first running `rsync` in
dry-run mode (`rsync --out-format="%l %n" --no-v --dry-run`).
Files are sorted by decreasing filesize and greedily assigned to the chunk with
the least data so far, which keeps chunks of approximately the same size.
Each chunk is written to a temporary file and passed to its own
`rsync --files-from=<chunk file>`, with at most `N` rsync processes running at
once. The temporary directory is removed on every exit path.

Because the listing pass emits one line per file, **filenames containing
newlines are not supported**. Filenames containing spaces are supported.

Exit status is `0` when every chunk succeeds. Otherwise, `prsync` prints a
one-line summary (number of failed chunks and the first failing rsync exit
code) and exits with that rsync exit code. On `SIGINT` or `SIGTERM`, running
rsync children are terminated and temporary files are removed before `prsync`
exits with status `128 + signal`.

# Licence

MIT. See `LICENCE`.
