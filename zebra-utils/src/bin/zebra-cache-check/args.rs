//! `zebra-cache-check` arguments.
//!
//! For usage please refer to the program help: `zebra-cache-check --help`

use std::path::PathBuf;

use structopt::StructOpt;

/// Verify that two Zebra state caches contain exactly the same data, or produce
/// and check signed snapshot manifests.
///
/// Zebra stores its state in a RocksDB database. The on-disk SST files are *not*
/// reproducible byte-for-byte (they contain timestamps, depend on compaction
/// history, bloom filter settings, and compression), so hashing the raw files is
/// meaningless for comparing two independently-synced nodes.
///
/// The *logical* contents — every key/value pair in every column family, in
/// RocksDB's canonical sorted key order — are deterministic for a given set of
/// committed blocks. This tool reads that logical content (always read-only,
/// never modifying the cache) and compares or digests it.
#[derive(Clone, Debug, Eq, PartialEq, StructOpt)]
#[structopt(
    name = "zebra-cache-check",
    about = "Verify and digest Zebra state caches for trustless snapshot sharing"
)]
pub enum Args {
    /// Compare two caches key-by-key and report the first differences.
    ///
    /// Point `--ours` at your own cache and `--theirs` at a downloaded snapshot.
    /// Exits with a non-zero status if the caches differ.
    Compare {
        /// Path to your own Zebra state cache directory.
        ///
        /// This is the directory that contains the RocksDB `CURRENT` file, e.g.
        /// `~/.cache/zebra/state/v26/mainnet`. If you point at a parent
        /// directory, the tool will try to locate the database inside it.
        #[structopt(long)]
        ours: PathBuf,

        /// Path to the other Zebra state cache directory (e.g. a downloaded snapshot).
        #[structopt(long)]
        theirs: PathBuf,

        /// Maximum number of differing keys to print per column family.
        #[structopt(long, default_value = "10")]
        limit: usize,
    },

    /// Compute a deterministic digest manifest for a single cache.
    ///
    /// The manifest lists a SHA-256 digest of every column family plus a single
    /// root digest. Snapshot providers run this, then sign the resulting file
    /// with PGP (`gpg --detach-sign --armor manifest.json`) and publish the
    /// snapshot alongside `manifest.json` and `manifest.json.asc`.
    Digest {
        /// Path to the Zebra state cache directory to digest.
        #[structopt(long)]
        cache: PathBuf,

        /// Write the manifest JSON to this file instead of standard output.
        #[structopt(long)]
        output: Option<PathBuf>,
    },

    /// Re-derive a cache's digest and check it against a manifest.
    ///
    /// Downloaders run this after verifying the manifest's PGP signature with
    /// `gpg --verify manifest.json.asc manifest.json`. Exits with a non-zero
    /// status if the cache does not match the manifest.
    Verify {
        /// Path to the Zebra state cache directory to verify.
        #[structopt(long)]
        cache: PathBuf,

        /// Path to the (PGP-verified) manifest JSON file to check against.
        #[structopt(long)]
        manifest: PathBuf,
    },
}
