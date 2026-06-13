//! Verify that two Zebra state caches contain exactly the same data.
//!
//! Zebra keeps its block state in a RocksDB database. Two nodes that have synced
//! and validated the same chain will agree on the *logical* contents of that
//! database — every key/value pair in every column family — even though their
//! on-disk SST files differ (SST files embed timestamps and depend on compaction
//! history, so they are never reproducible byte-for-byte).
//!
//! This tool reads the logical contents in RocksDB's canonical sorted key order
//! and either compares two caches directly, or produces a digest manifest that
//! can be PGP-signed to enable trustless snapshot sharing.
//!
//! The cache is always opened **read-only**: it is never modified, and a running
//! `zebrad` does not need to be stopped (read-only opens don't take the lock).
//!
//! For usage please refer to the program help: `zebra-cache-check --help`

// This is a command-line tool whose entire purpose is to print results.
#![allow(clippy::print_stdout, clippy::print_stderr)]

use std::{
    cmp::Ordering,
    fs,
    io::{BufReader, BufWriter, Read, Write},
    path::{Path, PathBuf},
};

use color_eyre::{
    eyre::{bail, ensure, eyre, Context, Result},
    Help,
};
use rocksdb::{
    DBWithThreadMode, IngestExternalFileOptions, IteratorMode, Options, SingleThreaded,
    SstFileWriter, DB,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use structopt::StructOpt;

use zebra_utils::init_tracing;

pub mod args;

use args::Args;

/// The format identifier written into manifests, bumped on breaking changes.
const MANIFEST_FORMAT: &str = "zebra-cache-check-manifest/1";

/// The digest algorithm used for column families and the root digest.
const DIGEST_ALGORITHM: &str = "sha256";

/// How often to log progress while scanning a column family, in entries.
const PROGRESS_INTERVAL: u64 = 5_000_000;

/// Magic bytes at the start of every export stream.
const EXPORT_MAGIC: &[u8; 16] = b"zebracacheexport";

/// The export stream format version, bumped on breaking changes.
const EXPORT_FORMAT_VERSION: u32 = 1;

/// Record tag: a column family header follows (`u32` name length, then name).
const TAG_CF: u8 = b'C';
/// Record tag: an entry follows (`u64` key length, key, `u64` value length, value).
const TAG_ENTRY: u8 = b'K';
/// Record tag: end of stream.
const TAG_END: u8 = b'E';

/// A key/value pair read from RocksDB.
type Entry = (Box<[u8]>, Box<[u8]>);

/// A digest manifest for a single cache.
///
/// This is the artifact a snapshot provider signs with PGP.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
struct Manifest {
    /// The manifest format identifier, see [`MANIFEST_FORMAT`].
    format: String,

    /// The digest algorithm, see [`DIGEST_ALGORITHM`].
    algorithm: String,

    /// The Zebra database format version string, if a `version` file was present.
    #[serde(skip_serializing_if = "Option::is_none")]
    db_format_version: Option<String>,

    /// The single digest covering every column family and its entry count.
    ///
    /// This is the value to compare when checking that two caches match.
    root_digest: String,

    /// A per-column-family digest, sorted by column family name.
    column_families: Vec<ColumnFamilyDigest>,
}

/// The digest and statistics for a single column family.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
struct ColumnFamilyDigest {
    /// The column family name.
    name: String,

    /// The number of key/value pairs in the column family.
    entries: u64,

    /// The total number of key and value bytes hashed (excludes framing).
    key_value_bytes: u64,

    /// The hex-encoded SHA-256 digest of the column family's contents.
    digest: String,
}

fn main() -> Result<()> {
    init_tracing();
    color_eyre::install()?;

    let args = Args::from_args();

    match args {
        Args::Compare {
            ours,
            theirs,
            limit,
        } => compare(&ours, &theirs, limit),
        Args::Digest { cache, output } => digest(&cache, output.as_deref()),
        Args::Verify { cache, manifest } => verify(&cache, &manifest),
        Args::Dump { cache, output } => dump(&cache, output.as_deref()),
        Args::Load {
            input,
            cache,
            chunk_size_mb,
            force,
        } => load(input.as_deref(), &cache, chunk_size_mb, force),
    }
}

// Compare mode

/// Compare the two caches at `ours` and `theirs` key-by-key, printing the first
/// `limit` differing keys per column family. Returns an error if they differ.
fn compare(ours: &Path, theirs: &Path, limit: usize) -> Result<()> {
    let ours_dir = resolve_db_dir(ours)?;
    let theirs_dir = resolve_db_dir(theirs)?;

    eprintln!("Opening our cache:   {}", ours_dir.display());
    eprintln!("Opening their cache: {}", theirs_dir.display());

    let ours_db = open_read_only(&ours_dir)?;
    let theirs_db = open_read_only(&theirs_dir)?;

    let ours_cfs = list_column_families(&ours_dir)?;
    let theirs_cfs = list_column_families(&theirs_dir)?;

    let mut all_match = true;

    // Report column families that only exist on one side.
    for name in &ours_cfs {
        if !theirs_cfs.contains(name) {
            all_match = false;
            println!("MISMATCH: column family {name:?} exists in ours but not theirs");
        }
    }
    for name in &theirs_cfs {
        if !ours_cfs.contains(name) {
            all_match = false;
            println!("MISMATCH: column family {name:?} exists in theirs but not ours");
        }
    }

    // Compare the column families present on both sides, in sorted order.
    let mut shared: Vec<&String> = ours_cfs.iter().filter(|n| theirs_cfs.contains(n)).collect();
    shared.sort();

    for name in shared {
        eprintln!("Comparing column family {name:?} ...");
        let report = compare_column_family(&ours_db, &theirs_db, name, limit)?;

        if report.is_match() {
            println!(
                "OK:       column family {name:?} matches ({} entries)",
                report.matched
            );
        } else {
            all_match = false;
            println!(
                "MISMATCH: column family {name:?}: \
                 {} value differences, {} keys only in ours, {} keys only in theirs \
                 ({} matched entries)",
                report.value_differs, report.only_ours, report.only_theirs, report.matched,
            );

            for example in &report.examples {
                println!("            {example}");
            }

            let shown = report.examples.len() as u64;
            let total = report.value_differs + report.only_ours + report.only_theirs;
            if total > shown {
                println!(
                    "            ... and {} more differences (raise --limit to see more)",
                    total - shown
                );
            }
        }
    }

    if all_match {
        println!("\nRESULT: caches are IDENTICAL — every key/value pair matches.");
        Ok(())
    } else {
        bail!("caches DIFFER — see the MISMATCH lines above");
    }
}

/// The result of comparing a single column family across two caches.
#[derive(Default)]
struct CfCompareReport {
    /// Keys present in both caches with equal values.
    matched: u64,
    /// Keys present in both caches with different values.
    value_differs: u64,
    /// Keys present only in our cache.
    only_ours: u64,
    /// Keys present only in their cache.
    only_theirs: u64,
    /// Human-readable descriptions of the first differences found.
    examples: Vec<String>,
}

impl CfCompareReport {
    fn is_match(&self) -> bool {
        self.value_differs == 0 && self.only_ours == 0 && self.only_theirs == 0
    }

    /// Record a difference description, keeping at most `limit` of them.
    fn add_example(&mut self, limit: usize, example: String) {
        if self.examples.len() < limit {
            self.examples.push(example);
        }
    }
}

/// Walks the `name` column family in both databases in lockstep — both iterators
/// yield entries in sorted key order — and records the first `limit` differences.
fn compare_column_family(
    ours_db: &DBWithThreadMode<SingleThreaded>,
    theirs_db: &DBWithThreadMode<SingleThreaded>,
    name: &str,
    limit: usize,
) -> Result<CfCompareReport> {
    let ours_cf = ours_db
        .cf_handle(name)
        .ok_or_else(|| eyre!("missing column family {name:?} in our cache"))?;
    let theirs_cf = theirs_db
        .cf_handle(name)
        .ok_or_else(|| eyre!("missing column family {name:?} in their cache"))?;

    let mut ours_iter = ours_db.iterator_cf(&ours_cf, IteratorMode::Start);
    let mut theirs_iter = theirs_db.iterator_cf(&theirs_cf, IteratorMode::Start);

    let mut report = CfCompareReport::default();

    // Two-pointer merge: hold the current entry from each side, only advancing
    // the side(s) we consume.
    let mut ours_cur = next_entry(&mut ours_iter, name, "ours")?;
    let mut theirs_cur = next_entry(&mut theirs_iter, name, "theirs")?;

    loop {
        match (&ours_cur, &theirs_cur) {
            (None, None) => break,

            (Some((ok, _)), None) => {
                report.only_ours += 1;
                report.add_example(limit, format!("only in ours:   key {}", hex_preview(ok)));
                ours_cur = next_entry(&mut ours_iter, name, "ours")?;
            }

            (None, Some((tk, _))) => {
                report.only_theirs += 1;
                report.add_example(limit, format!("only in theirs: key {}", hex_preview(tk)));
                theirs_cur = next_entry(&mut theirs_iter, name, "theirs")?;
            }

            (Some((ok, ov)), Some((tk, tv))) => match ok.cmp(tk) {
                Ordering::Equal => {
                    if ov != tv {
                        report.value_differs += 1;
                        report.add_example(
                            limit,
                            format!(
                                "value differs:  key {} (ours {} bytes, theirs {} bytes)",
                                hex_preview(ok),
                                ov.len(),
                                tv.len()
                            ),
                        );
                    } else {
                        report.matched += 1;
                    }
                    ours_cur = next_entry(&mut ours_iter, name, "ours")?;
                    theirs_cur = next_entry(&mut theirs_iter, name, "theirs")?;
                }
                Ordering::Less => {
                    // Our key sorts first, so it is missing from their cache.
                    report.only_ours += 1;
                    report.add_example(limit, format!("only in ours:   key {}", hex_preview(ok)));
                    ours_cur = next_entry(&mut ours_iter, name, "ours")?;
                }
                Ordering::Greater => {
                    // Their key sorts first, so it is missing from ours.
                    report.only_theirs += 1;
                    report.add_example(limit, format!("only in theirs: key {}", hex_preview(tk)));
                    theirs_cur = next_entry(&mut theirs_iter, name, "theirs")?;
                }
            },
        }
    }

    Ok(report)
}

// Digest mode

/// Compute the digest manifest for `cache` and write it to `output` (or stdout).
fn digest(cache: &Path, output: Option<&Path>) -> Result<()> {
    let dir = resolve_db_dir(cache)?;
    eprintln!("Digesting cache: {}", dir.display());

    let manifest = digest_cache(&dir)?;
    let json = serde_json::to_string_pretty(&manifest)?;

    match output {
        Some(path) => {
            fs::write(path, format!("{json}\n"))
                .wrap_err_with(|| format!("failed to write manifest to {}", path.display()))?;
            eprintln!("Wrote manifest to {}", path.display());
            eprintln!(
                "Sign it for publication with:\n  gpg --detach-sign --armor {}",
                path.display()
            );
        }
        None => println!("{json}"),
    }

    eprintln!("root digest: {}", manifest.root_digest);
    Ok(())
}

/// Read every column family of the cache at `dir` and build its [`Manifest`].
fn digest_cache(dir: &Path) -> Result<Manifest> {
    let db = open_read_only(dir)?;
    let cf_names = list_column_families(dir)?;

    let mut column_families = Vec::with_capacity(cf_names.len());
    // Hash the column families in sorted name order for a deterministic root.
    let mut sorted = cf_names.clone();
    sorted.sort();

    for name in &sorted {
        eprintln!("Digesting column family {name:?} ...");
        column_families.push(digest_column_family(&db, name)?);
    }

    Ok(Manifest {
        format: MANIFEST_FORMAT.to_string(),
        algorithm: DIGEST_ALGORITHM.to_string(),
        db_format_version: read_db_version(dir),
        root_digest: root_digest(&column_families),
        column_families,
    })
}

/// Compute the SHA-256 digest and statistics of a single column family.
///
/// Each entry is hashed as `len(key) || key || len(value) || value` with 8-byte
/// little-endian lengths, so that no two different key/value sequences can
/// produce the same digest.
fn digest_column_family(
    db: &DBWithThreadMode<SingleThreaded>,
    name: &str,
) -> Result<ColumnFamilyDigest> {
    let cf = db
        .cf_handle(name)
        .ok_or_else(|| eyre!("missing column family {name:?}"))?;

    let mut hasher = Sha256::new();
    let mut entries: u64 = 0;
    let mut key_value_bytes: u64 = 0;

    let mut iter = db.iterator_cf(&cf, IteratorMode::Start);
    while let Some((key, value)) = next_entry(&mut iter, name, "cache")? {
        hasher.update((key.len() as u64).to_le_bytes());
        hasher.update(&key);
        hasher.update((value.len() as u64).to_le_bytes());
        hasher.update(&value);

        entries += 1;
        key_value_bytes += key.len() as u64 + value.len() as u64;

        if entries % PROGRESS_INTERVAL == 0 {
            eprintln!("  ... {entries} entries");
        }
    }

    Ok(ColumnFamilyDigest {
        name: name.to_string(),
        entries,
        key_value_bytes,
        digest: hex::encode(hasher.finalize()),
    })
}

/// Combine the per-column-family digests into a single root digest.
///
/// The name and entry count are folded in too, so a renamed or truncated column
/// family also changes the root.
fn root_digest(column_families: &[ColumnFamilyDigest]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(MANIFEST_FORMAT.as_bytes());
    for cf in column_families {
        hasher.update((cf.name.len() as u64).to_le_bytes());
        hasher.update(cf.name.as_bytes());
        hasher.update(cf.entries.to_le_bytes());
        hasher.update(
            hex::decode(&cf.digest).expect("column family digests are produced as valid hex"),
        );
    }
    hex::encode(hasher.finalize())
}

// Verify mode

/// Re-derive the digest of `cache` and check it against the manifest at `manifest_path`.
fn verify(cache: &Path, manifest_path: &Path) -> Result<()> {
    let expected: Manifest = serde_json::from_slice(
        &fs::read(manifest_path)
            .wrap_err_with(|| format!("failed to read manifest {}", manifest_path.display()))?,
    )
    .wrap_err("failed to parse manifest JSON")?;

    if expected.format != MANIFEST_FORMAT {
        bail!(
            "unsupported manifest format {:?}, this tool understands {:?}",
            expected.format,
            MANIFEST_FORMAT
        );
    }
    if expected.algorithm != DIGEST_ALGORITHM {
        bail!(
            "unsupported digest algorithm {:?}, this tool understands {:?}",
            expected.algorithm,
            DIGEST_ALGORITHM
        );
    }

    let dir = resolve_db_dir(cache)?;
    eprintln!("Verifying cache: {}", dir.display());
    eprintln!(
        "Reminder: verify the manifest's PGP signature first, e.g.\n  gpg --verify {}.asc {}",
        manifest_path.display(),
        manifest_path.display()
    );

    let actual = digest_cache(&dir)?;

    if actual.root_digest == expected.root_digest {
        println!(
            "\nRESULT: cache MATCHES the manifest.\n  root digest: {}",
            actual.root_digest
        );
        return Ok(());
    }

    // The roots differ — pinpoint which column families are responsible.
    println!("\nRESULT: cache does NOT match the manifest.");
    println!("  expected root digest: {}", expected.root_digest);
    println!("  actual root digest:   {}", actual.root_digest);

    report_manifest_differences(&expected, &actual);

    bail!("cache does not match the manifest");
}

/// Print which column families differ between an expected and actual manifest.
fn report_manifest_differences(expected: &Manifest, actual: &Manifest) {
    let find = |manifest: &Manifest, name: &str| -> Option<ColumnFamilyDigest> {
        manifest.column_families.iter().find(|c| c.name == name).cloned()
    };

    let mut names: Vec<String> = expected
        .column_families
        .iter()
        .chain(&actual.column_families)
        .map(|c| c.name.clone())
        .collect();
    names.sort();
    names.dedup();

    for name in names {
        match (find(expected, &name), find(actual, &name)) {
            (Some(e), Some(a)) if e == a => {}
            (Some(e), Some(a)) => println!(
                "  MISMATCH {name:?}: expected {} entries / {}, got {} entries / {}",
                e.entries, e.digest, a.entries, a.digest
            ),
            (Some(_), None) => println!("  MISSING  {name:?}: in manifest but not in cache"),
            (None, Some(_)) => println!("  EXTRA    {name:?}: in cache but not in manifest"),
            (None, None) => unreachable!("name came from one of the manifests"),
        }
    }
}

// Dump mode (canonical, reproducible export)

/// A [`Write`] wrapper that SHA-256-hashes and counts everything written through
/// it, so we can fingerprint the export stream without buffering it.
struct HashWriter<W> {
    inner: W,
    hasher: Sha256,
    bytes: u64,
}

impl<W: Write> HashWriter<W> {
    fn new(inner: W) -> Self {
        Self {
            inner,
            hasher: Sha256::new(),
            bytes: 0,
        }
    }
}

impl<W: Write> Write for HashWriter<W> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let written = self.inner.write(buf)?;
        self.hasher.update(&buf[..written]);
        self.bytes += written as u64;
        Ok(written)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

/// Export the cache at `cache` as a canonical stream to `output` (or stdout).
fn dump(cache: &Path, output: Option<&Path>) -> Result<()> {
    let dir = resolve_db_dir(cache)?;
    eprintln!("Exporting cache: {}", dir.display());

    let (stream_digest, bytes, entries) = match output {
        Some(path) => {
            let file = fs::File::create(path)
                .wrap_err_with(|| format!("failed to create {}", path.display()))?;
            let result = write_export(&dir, BufWriter::new(file))?;
            eprintln!("Wrote export stream to {}", path.display());
            result
        }
        None => {
            let stdout = std::io::stdout();
            write_export(&dir, BufWriter::new(stdout.lock()))?
        }
    };

    eprintln!(
        "Exported {entries} entries, {} of stream.",
        human_bytes(bytes)
    );
    eprintln!("stream sha256: {stream_digest}");
    eprintln!(
        "Sign this exact stream for publication, e.g.\n  gpg --detach-sign --armor <stream-file>"
    );
    Ok(())
}

/// Write the canonical export of the database at `dir` to `writer`, returning the
/// stream's SHA-256, its byte length, and the total entry count.
fn write_export<W: Write>(dir: &Path, writer: W) -> Result<(String, u64, u64)> {
    let db = open_read_only(dir)?;
    let mut cf_names = list_column_families(dir)?;
    // Emit column families in a deterministic order.
    cf_names.sort();

    let mut writer = HashWriter::new(writer);

    // Header: magic, format version, and the optional Zebra `version` file.
    writer.write_all(EXPORT_MAGIC)?;
    writer.write_all(&EXPORT_FORMAT_VERSION.to_le_bytes())?;
    match read_db_version(dir) {
        Some(version) => {
            writer.write_all(&[1u8])?;
            write_bytes_u32(&mut writer, version.as_bytes())?;
        }
        None => writer.write_all(&[0u8])?,
    }

    let mut total_entries: u64 = 0;
    for name in &cf_names {
        eprintln!("Exporting column family {name:?} ...");
        writer.write_all(&[TAG_CF])?;
        write_bytes_u32(&mut writer, name.as_bytes())?;

        let cf = db
            .cf_handle(name)
            .ok_or_else(|| eyre!("missing column family {name:?}"))?;
        let mut iter = db.iterator_cf(&cf, IteratorMode::Start);
        let mut cf_entries: u64 = 0;
        while let Some((key, value)) = next_entry(&mut iter, name, "cache")? {
            writer.write_all(&[TAG_ENTRY])?;
            write_bytes_u64(&mut writer, &key)?;
            write_bytes_u64(&mut writer, &value)?;
            cf_entries += 1;
            if cf_entries % PROGRESS_INTERVAL == 0 {
                eprintln!("  ... {cf_entries} entries");
            }
        }
        total_entries += cf_entries;
    }

    writer.write_all(&[TAG_END])?;
    writer.flush()?;

    let bytes = writer.bytes;
    Ok((hex::encode(writer.hasher.finalize()), bytes, total_entries))
}

// Load mode (streaming reconstruction)

/// Reconstruct a cache at `target` from the export stream at `input` (or stdin).
fn load(input: Option<&Path>, target: &Path, chunk_size_mb: u64, force: bool) -> Result<()> {
    ensure!(chunk_size_mb > 0, "--chunk-size-mb must be greater than zero");
    let chunk_bytes = chunk_size_mb.saturating_mul(1024 * 1024);

    // Refuse to clobber an existing database.
    if target.join("CURRENT").exists() {
        bail!(
            "target {} already contains a database; refusing to overwrite",
            target.display()
        );
    }
    if target.exists() && !force {
        let non_empty = fs::read_dir(target)
            .map(|mut d| d.next().is_some())
            .unwrap_or(false);
        ensure!(
            !non_empty,
            "target directory {} is not empty; pass --force to load into it anyway",
            target.display()
        );
    }
    fs::create_dir_all(target)
        .wrap_err_with(|| format!("failed to create target directory {}", target.display()))?;

    eprintln!("Loading export into {}", target.display());

    let stats = match input {
        Some(path) => {
            let file = fs::File::open(path)
                .wrap_err_with(|| format!("failed to open {}", path.display()))?;
            load_stream(BufReader::new(file), target, chunk_bytes)?
        }
        None => {
            let stdin = std::io::stdin();
            load_stream(BufReader::new(stdin.lock()), target, chunk_bytes)?
        }
    };

    eprintln!(
        "\nRESULT: loaded {} entries across {} column families into {}",
        stats.entries,
        stats.column_families,
        target.display()
    );
    Ok(())
}

/// Statistics from a [`load_stream`] run.
struct LoadStats {
    entries: u64,
    column_families: u64,
}

/// Read a canonical export from `reader` and build a RocksDB cache at `target`,
/// ingesting each column family in chunks of about `chunk_bytes`.
fn load_stream<R: Read>(mut reader: R, target: &Path, chunk_bytes: u64) -> Result<LoadStats> {
    // Header.
    let mut magic = [0u8; 16];
    reader
        .read_exact(&mut magic)
        .wrap_err("failed to read export header")?;
    ensure!(&magic == EXPORT_MAGIC, "not a zebra-cache-check export stream");
    let format_version = read_u32(&mut reader)?;
    ensure!(
        format_version == EXPORT_FORMAT_VERSION,
        "unsupported export format version {format_version}, this tool writes {EXPORT_FORMAT_VERSION}"
    );
    let db_version = match read_u8(&mut reader)? {
        0 => None,
        1 => Some(read_bytes_u32(&mut reader)?),
        other => bail!("invalid version-present flag {other} in export header"),
    };

    // Open a fresh database with just the default column family.
    let mut opts = Options::default();
    opts.create_if_missing(true);
    let mut db = DB::open(&opts, target)
        .wrap_err_with(|| format!("failed to create database at {}", target.display()))?;

    let mut ingest_opts = IngestExternalFileOptions::default();
    ingest_opts.set_move_files(true);

    // A temporary directory on the same filesystem as the target, so ingested
    // SST files can be moved (hard-linked) rather than copied.
    let tmp_dir = target.join(".zebra-cache-import-tmp");
    fs::create_dir_all(&tmp_dir).wrap_err("failed to create import temp directory")?;

    let mut current_cf: Option<String> = None;
    let mut buffer: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
    let mut buffer_bytes: u64 = 0;
    let mut chunk_index: u64 = 0;
    let mut total_entries: u64 = 0;
    let mut cf_count: u64 = 0;

    loop {
        match read_u8(&mut reader)? {
            TAG_CF => {
                // Flush the previous column family before switching.
                if let Some(name) = &current_cf {
                    flush_chunk(&db, name, &mut buffer, &mut buffer_bytes, &tmp_dir, &opts, &ingest_opts, &mut chunk_index)?;
                }

                let name = String::from_utf8(read_bytes_u32(&mut reader)?)
                    .wrap_err("column family name is not valid UTF-8")?;
                if name != "default" && db.cf_handle(&name).is_none() {
                    db.create_cf(&name, &opts)
                        .wrap_err_with(|| format!("failed to create column family {name:?}"))?;
                }
                eprintln!("Loading column family {name:?} ...");
                current_cf = Some(name);
                cf_count += 1;
            }

            TAG_ENTRY => {
                let cf = current_cf
                    .as_ref()
                    .ok_or_else(|| eyre!("entry record before any column family in stream"))?
                    .clone();
                let key = read_bytes_u64(&mut reader)?;
                let value = read_bytes_u64(&mut reader)?;
                buffer_bytes += (key.len() + value.len()) as u64;
                buffer.push((key, value));
                total_entries += 1;

                if buffer_bytes >= chunk_bytes {
                    flush_chunk(&db, &cf, &mut buffer, &mut buffer_bytes, &tmp_dir, &opts, &ingest_opts, &mut chunk_index)?;
                }
            }

            TAG_END => {
                if let Some(name) = current_cf.take() {
                    flush_chunk(&db, &name, &mut buffer, &mut buffer_bytes, &tmp_dir, &opts, &ingest_opts, &mut chunk_index)?;
                }
                break;
            }

            other => bail!("invalid record tag {other:#x} in export stream"),
        }
    }

    // Write Zebra's version file so zebrad recognises the database format.
    if let Some(version) = db_version {
        fs::write(target.join("version"), version).wrap_err("failed to write version file")?;
    }

    drop(db);
    fs::remove_dir_all(&tmp_dir).ok();

    Ok(LoadStats {
        entries: total_entries,
        column_families: cf_count,
    })
}

/// Write the buffered entries as one SST file and ingest it into `cf_name`.
///
/// The buffer is already in sorted key order (it came from a sorted export), and
/// successive chunks for a column family hold disjoint, ascending key ranges, so
/// each ingests cleanly into the bottom level.
#[allow(clippy::too_many_arguments)]
fn flush_chunk(
    db: &DBWithThreadMode<SingleThreaded>,
    cf_name: &str,
    buffer: &mut Vec<(Vec<u8>, Vec<u8>)>,
    buffer_bytes: &mut u64,
    tmp_dir: &Path,
    opts: &Options,
    ingest_opts: &IngestExternalFileOptions,
    chunk_index: &mut u64,
) -> Result<()> {
    if buffer.is_empty() {
        return Ok(());
    }

    let cf = db
        .cf_handle(cf_name)
        .ok_or_else(|| eyre!("missing column family {cf_name:?} while loading"))?;

    let sst_path = tmp_dir.join(format!("chunk-{chunk_index:08}.sst"));
    {
        let mut writer = SstFileWriter::create(opts);
        writer
            .open(&sst_path)
            .wrap_err("failed to open SST chunk for writing")?;
        for (key, value) in buffer.iter() {
            writer.put(key, value).wrap_err("failed to write SST entry")?;
        }
        writer.finish().wrap_err("failed to finalize SST chunk")?;
    }

    db.ingest_external_file_cf_opts(&cf, ingest_opts, vec![&sst_path])
        .wrap_err_with(|| format!("failed to ingest chunk into column family {cf_name:?}"))?;

    // With move_files the SST is consumed, but clean up if a copy was made.
    fs::remove_file(&sst_path).ok();

    *chunk_index += 1;
    buffer.clear();
    *buffer_bytes = 0;
    Ok(())
}

// Shared helpers

/// Pull the next entry from a RocksDB iterator, turning iteration errors into a
/// descriptive [`Result`]. `side` is a label for error messages (e.g. "ours").
fn next_entry(
    iter: &mut rocksdb::DBIteratorWithThreadMode<'_, DBWithThreadMode<SingleThreaded>>,
    cf_name: &str,
    side: &str,
) -> Result<Option<Entry>> {
    match iter.next() {
        None => Ok(None),
        Some(Ok(entry)) => Ok(Some(entry)),
        Some(Err(error)) => Err(eyre!("{error}"))
            .wrap_err(format!("error reading {side} column family {cf_name:?}")),
    }
}

/// Open the RocksDB database at `dir` read-only, opening every column family.
///
/// Read-only opens do not take the database lock, so a running `zebrad` does not
/// need to be stopped, and the cache is never modified.
fn open_read_only(dir: &Path) -> Result<DBWithThreadMode<SingleThreaded>> {
    let cf_names = list_column_families(dir)?;
    let opts = Options::default();

    // `false` means we tolerate existing WAL/log files (e.g. from a snapshot
    // copied while zebrad was running); we still only read committed data.
    DB::open_cf_for_read_only(&opts, dir, &cf_names, false)
        .wrap_err_with(|| format!("failed to open RocksDB cache at {}", dir.display()))
        .with_suggestion(|| {
            "Make sure the path points at a Zebra state database directory \
             (the one containing the RocksDB `CURRENT` file)."
        })
}

/// List the column families of the RocksDB database at `dir`.
fn list_column_families(dir: &Path) -> Result<Vec<String>> {
    DB::list_cf(&Options::default(), dir)
        .wrap_err_with(|| format!("failed to list column families at {}", dir.display()))
}

/// Resolve a user-supplied path to the directory that actually holds the RocksDB
/// database (the one containing the `CURRENT` file).
///
/// If `input` itself contains `CURRENT`, it is returned unchanged. Otherwise the
/// directory tree is searched (a few levels deep) so users can point at a parent
/// such as their Zebra cache directory. An error is returned if zero, or more
/// than one, databases are found.
fn resolve_db_dir(input: &Path) -> Result<PathBuf> {
    if !input.exists() {
        bail!("path does not exist: {}", input.display());
    }

    if input.join("CURRENT").is_file() {
        return Ok(input.to_path_buf());
    }

    let mut found = Vec::new();
    find_db_dirs(input, 4, &mut found);

    match found.len() {
        0 => Err(eyre!(
            "no RocksDB database found in or under {}",
            input.display()
        ))
        .with_suggestion(|| {
            "Point at the directory containing the RocksDB `CURRENT` file, \
             e.g. `~/.cache/zebra/state/v26/mainnet`."
        }),
        1 => {
            eprintln!("Found database at {}", found[0].display());
            Ok(found.into_iter().next().unwrap())
        }
        _ => {
            let list: Vec<String> = found.iter().map(|p| p.display().to_string()).collect();
            Err(eyre!(
                "multiple RocksDB databases found under {}:\n  {}",
                input.display(),
                list.join("\n  ")
            ))
            .with_suggestion(|| "Point at a single database directory instead of a parent.")
        }
    }
}

/// Recursively collect directories that contain a `CURRENT` file, up to `depth`
/// levels below `dir`.
fn find_db_dirs(dir: &Path, depth: usize, found: &mut Vec<PathBuf>) {
    if dir.join("CURRENT").is_file() {
        found.push(dir.to_path_buf());
        return;
    }
    if depth == 0 {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        if entry.file_type().map(|t| t.is_dir()).unwrap_or(false) {
            find_db_dirs(&entry.path(), depth - 1, found);
        }
    }
}

/// Read Zebra's `version` file from the database directory, if present.
fn read_db_version(dir: &Path) -> Option<String> {
    fs::read_to_string(dir.join("version"))
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

/// Write a `u32` length prefix (little-endian) followed by `bytes`.
fn write_bytes_u32<W: Write>(writer: &mut W, bytes: &[u8]) -> std::io::Result<()> {
    writer.write_all(&(bytes.len() as u32).to_le_bytes())?;
    writer.write_all(bytes)
}

/// Write a `u64` length prefix (little-endian) followed by `bytes`.
fn write_bytes_u64<W: Write>(writer: &mut W, bytes: &[u8]) -> std::io::Result<()> {
    writer.write_all(&(bytes.len() as u64).to_le_bytes())?;
    writer.write_all(bytes)
}

/// Read a single byte from `reader`.
fn read_u8<R: Read>(reader: &mut R) -> Result<u8> {
    let mut buf = [0u8; 1];
    reader
        .read_exact(&mut buf)
        .wrap_err("unexpected end of export stream")?;
    Ok(buf[0])
}

/// Read a little-endian `u32` from `reader`.
fn read_u32<R: Read>(reader: &mut R) -> Result<u32> {
    let mut buf = [0u8; 4];
    reader
        .read_exact(&mut buf)
        .wrap_err("unexpected end of export stream")?;
    Ok(u32::from_le_bytes(buf))
}

/// Read a little-endian `u64` from `reader`.
fn read_u64<R: Read>(reader: &mut R) -> Result<u64> {
    let mut buf = [0u8; 8];
    reader
        .read_exact(&mut buf)
        .wrap_err("unexpected end of export stream")?;
    Ok(u64::from_le_bytes(buf))
}

/// Read a `u32`-length-prefixed byte string.
fn read_bytes_u32<R: Read>(reader: &mut R) -> Result<Vec<u8>> {
    let len = read_u32(reader)? as usize;
    let mut buf = vec![0u8; len];
    reader
        .read_exact(&mut buf)
        .wrap_err("unexpected end of export stream")?;
    Ok(buf)
}

/// Read a `u64`-length-prefixed byte string.
fn read_bytes_u64<R: Read>(reader: &mut R) -> Result<Vec<u8>> {
    let len = read_u64(reader)? as usize;
    let mut buf = vec![0u8; len];
    reader
        .read_exact(&mut buf)
        .wrap_err("unexpected end of export stream")?;
    Ok(buf)
}

/// Format a byte count in human-readable units.
fn human_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{value:.2} {}", UNITS[unit])
    }
}

/// Format up to 32 bytes of `key` as hex for display, with an ellipsis if longer.
fn hex_preview(key: &[u8]) -> String {
    const MAX: usize = 32;
    if key.len() <= MAX {
        hex::encode(key)
    } else {
        format!("{}… ({} bytes)", hex::encode(&key[..MAX]), key.len())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering as AtomicOrdering};

    /// A column family with its key/value pairs, for building a test database.
    type TestCf<'a> = (&'a str, Vec<(Vec<u8>, Vec<u8>)>);

    /// Returns a fresh, unique temporary directory path (not yet created).
    fn temp_db_path() -> PathBuf {
        static COUNTER: AtomicU32 = AtomicU32::new(0);
        let n = COUNTER.fetch_add(1, AtomicOrdering::Relaxed);
        std::env::temp_dir().join(format!(
            "zebra-cache-check-test-{}-{n}",
            std::process::id()
        ))
    }

    /// Writes `cfs` into a new RocksDB at `dir`, inserting keys in the given order,
    /// then closes the database so it can be reopened read-only.
    fn write_db(dir: &Path, cfs: &[TestCf]) {
        let mut opts = Options::default();
        opts.create_if_missing(true);
        opts.create_missing_column_families(true);

        let cf_names: Vec<&str> = cfs.iter().map(|(name, _)| *name).collect();
        let db = DB::open_cf(&opts, dir, &cf_names).expect("test db opens");

        for (name, entries) in cfs {
            let cf = db.cf_handle(name).expect("cf exists");
            for (key, value) in entries {
                db.put_cf(&cf, key, value).expect("put succeeds");
            }
        }
        // Dropping the DB flushes and closes it.
        drop(db);
    }

    fn kv(key: &str, value: &str) -> (Vec<u8>, Vec<u8>) {
        (key.as_bytes().to_vec(), value.as_bytes().to_vec())
    }

    /// The digest is independent of the order keys were inserted in, because
    /// RocksDB always iterates in sorted key order. This is the core property
    /// that makes two independently-synced caches comparable.
    #[test]
    fn digest_is_insertion_order_independent() {
        let a = temp_db_path();
        let b = temp_db_path();

        write_db(
            &a,
            &[
                ("default", vec![]),
                ("blocks", vec![kv("a", "1"), kv("b", "2"), kv("c", "3")]),
            ],
        );
        // Same logical contents, inserted in a different order.
        write_db(
            &b,
            &[
                ("default", vec![]),
                ("blocks", vec![kv("c", "3"), kv("a", "1"), kv("b", "2")]),
            ],
        );

        let manifest_a = digest_cache(&a).expect("digest a");
        let manifest_b = digest_cache(&b).expect("digest b");

        assert_eq!(manifest_a.root_digest, manifest_b.root_digest);
        assert_eq!(manifest_a.column_families, manifest_b.column_families);

        let report =
            compare_column_family(&open_read_only(&a).unwrap(), &open_read_only(&b).unwrap(), "blocks", 10)
                .unwrap();
        assert!(report.is_match());
        assert_eq!(report.matched, 3);

        fs::remove_dir_all(&a).ok();
        fs::remove_dir_all(&b).ok();
    }

    /// A changed value, an extra key, and a missing key are all detected and
    /// counted correctly.
    #[test]
    fn compare_detects_differences() {
        let a = temp_db_path();
        let b = temp_db_path();

        write_db(
            &a,
            &[("blocks", vec![kv("a", "1"), kv("b", "2"), kv("c", "3")])],
        );
        write_db(
            &b,
            &[
                ("blocks", vec![kv("a", "1"), kv("b", "CHANGED"), kv("d", "4")]),
            ],
        );

        let db_a = open_read_only(&a).unwrap();
        let db_b = open_read_only(&b).unwrap();
        let report = compare_column_family(&db_a, &db_b, "blocks", 10).unwrap();

        assert!(!report.is_match());
        assert_eq!(report.matched, 1, "only `a` matches");
        assert_eq!(report.value_differs, 1, "`b` value changed");
        assert_eq!(report.only_ours, 1, "`c` is only in ours");
        assert_eq!(report.only_theirs, 1, "`d` is only in theirs");

        // Digests of differing caches must differ.
        assert_ne!(
            digest_cache(&a).unwrap().root_digest,
            digest_cache(&b).unwrap().root_digest
        );

        fs::remove_dir_all(&a).ok();
        fs::remove_dir_all(&b).ok();
    }

    /// Identical caches produce matching reports across every column family.
    #[test]
    fn identical_caches_match() {
        let a = temp_db_path();
        let b = temp_db_path();

        let data: &[TestCf] = &[
            ("default", vec![]),
            ("headers", vec![kv("h1", "x"), kv("h2", "y")]),
            ("tx", vec![kv("t1", "data"), kv("t2", "more")]),
        ];
        write_db(&a, data);
        write_db(&b, data);

        let db_a = open_read_only(&a).unwrap();
        let db_b = open_read_only(&b).unwrap();
        for name in ["default", "headers", "tx"] {
            let report = compare_column_family(&db_a, &db_b, name, 10).unwrap();
            assert!(report.is_match(), "cf {name} should match");
        }

        fs::remove_dir_all(&a).ok();
        fs::remove_dir_all(&b).ok();
    }

    /// A manifest written by `digest` verifies against the same cache and fails
    /// against a modified one — the full publish/verify workflow.
    #[test]
    fn digest_then_verify_roundtrip() {
        let a = temp_db_path();
        write_db(&a, &[("blocks", vec![kv("a", "1"), kv("b", "2")])]);

        let manifest = digest_cache(&a).unwrap();
        let manifest_path = temp_db_path().with_extension("json");
        fs::write(&manifest_path, serde_json::to_vec(&manifest).unwrap()).unwrap();

        // Same cache verifies.
        verify(&a, &manifest_path).expect("matching cache verifies");

        // A modified cache does not.
        let b = temp_db_path();
        write_db(&b, &[("blocks", vec![kv("a", "1"), kv("b", "CHANGED")])]);
        let _ = verify(&b, &manifest_path).expect_err("modified cache fails verification");

        fs::remove_file(&manifest_path).ok();
        fs::remove_dir_all(&a).ok();
        fs::remove_dir_all(&b).ok();
    }

    /// `resolve_db_dir` finds a database nested under a parent directory, so
    /// users can point at their Zebra cache root rather than the exact db dir.
    #[test]
    fn resolve_db_dir_descends_into_nested_db() {
        let root = temp_db_path();
        let nested = root.join("state").join("v26").join("mainnet");
        write_db(&nested, &[("blocks", vec![kv("a", "1")])]);

        let resolved = resolve_db_dir(&root).expect("finds the nested db");
        assert_eq!(resolved, nested);

        // Pointing directly at the db dir also works.
        assert_eq!(resolve_db_dir(&nested).unwrap(), nested);

        fs::remove_dir_all(&root).ok();
    }

    /// Export a database directory to an in-memory byte stream.
    fn export_to_vec(dir: &Path) -> (Vec<u8>, String) {
        let mut buf = Vec::new();
        let (digest, _bytes, _entries) = write_export(dir, &mut buf).unwrap();
        (buf, digest)
    }

    /// The export stream is byte-identical for two databases with the same
    /// logical contents, regardless of insertion order or RocksDB internals.
    /// This is the property that makes the artifact reproducible across nodes.
    #[test]
    fn export_is_reproducible() {
        let a = temp_db_path();
        let b = temp_db_path();

        write_db(
            &a,
            &[
                ("default", vec![]),
                ("blocks", vec![kv("a", "1"), kv("b", "2"), kv("c", "3")]),
                ("headers", vec![kv("h2", "y"), kv("h1", "x")]),
            ],
        );
        // Same logical contents, different insertion order and CF order.
        write_db(
            &b,
            &[
                ("headers", vec![kv("h1", "x"), kv("h2", "y")]),
                ("blocks", vec![kv("c", "3"), kv("a", "1"), kv("b", "2")]),
                ("default", vec![]),
            ],
        );

        let (stream_a, digest_a) = export_to_vec(&a);
        let (stream_b, digest_b) = export_to_vec(&b);

        assert_eq!(stream_a, stream_b, "export streams must be byte-identical");
        assert_eq!(digest_a, digest_b, "stream digests must match");
        assert!(stream_a.starts_with(EXPORT_MAGIC));

        fs::remove_dir_all(&a).ok();
        fs::remove_dir_all(&b).ok();
    }

    /// dump -> load -> dump round-trips: the reconstructed cache has identical
    /// logical contents and produces the same export stream and digest. A tiny
    /// chunk size forces multiple SSTs per column family during ingest.
    #[test]
    fn dump_load_roundtrip_is_lossless() {
        let src = temp_db_path();
        write_db(
            &src,
            &[
                ("default", vec![]),
                (
                    "blocks",
                    (0u32..50)
                        .map(|i| kv(&format!("block-{i:04}"), &format!("value-{i}")))
                        .collect(),
                ),
                ("empty_cf", vec![]),
                ("tx", vec![kv("t1", "data"), kv("t2", "more")]),
            ],
        );

        let (src_stream, src_digest) = export_to_vec(&src);

        // Load with a 1 KiB chunk so the 50-entry "blocks" CF spans many SSTs.
        let target = temp_db_path();
        let stats =
            load_stream(std::io::Cursor::new(src_stream.clone()), &target, 1024).unwrap();
        assert_eq!(stats.entries, 52);

        let (target_stream, target_digest) = export_to_vec(&target);
        assert_eq!(src_stream, target_stream, "round-tripped stream differs");
        assert_eq!(src_digest, target_digest);

        // The logical digests also match, and every CF compares equal.
        assert_eq!(
            digest_cache(&src).unwrap().root_digest,
            digest_cache(&target).unwrap().root_digest
        );
        let db_src = open_read_only(&src).unwrap();
        let db_target = open_read_only(&target).unwrap();
        for name in ["default", "blocks", "tx"] {
            assert!(compare_column_family(&db_src, &db_target, name, 10)
                .unwrap()
                .is_match());
        }

        fs::remove_dir_all(&src).ok();
        fs::remove_dir_all(&target).ok();
    }

    /// `load` writes Zebra's `version` file through so the cache is recognised.
    #[test]
    fn load_restores_version_file() {
        let src = temp_db_path();
        write_db(&src, &[("blocks", vec![kv("a", "1")])]);
        fs::write(src.join("version"), "0.0").unwrap();

        let (stream, _digest) = export_to_vec(&src);

        let target = temp_db_path();
        load_stream(std::io::Cursor::new(stream), &target, 1 << 20).unwrap();
        assert_eq!(fs::read_to_string(target.join("version")).unwrap(), "0.0");

        fs::remove_dir_all(&src).ok();
        fs::remove_dir_all(&target).ok();
    }
}
