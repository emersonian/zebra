# Zebra Utilities

Tools for maintaining and testing Zebra:

- [zebra-checkpoints](#zebra-checkpoints)
- [zebrad-hash-lookup](#zebrad-hash-lookup)
- [zebrad-log-filter](#zebrad-log-filter)
- [zcash-rpc-diff](#zcash-rpc-diff)
- [scanning-results-reader](#scanning-results-reader)
- [openapi-generator](#openapi-generator)
- [zebra-cache-check](#zebra-cache-check)

Binaries are easier to use if they are located in your system execution path.

## zebra-checkpoints

This command generates a list of zebra checkpoints, and writes them to standard output. Each checkpoint consists of a block height and hash.

#### Automatic Checkpoint Generation in CI

Zebra's GitHub workflows automatically generate checkpoints after every `main` branch update.
These checkpoints can be copied into the `main-checkpoints.txt` and `test-checkpoints.txt` files.

To find the latest checkpoints on the `main` branch:
1. Find the [latest completed `CI Docker` workflow run on `main`](https://github.com/ZcashFoundation/zebra/actions/workflows/ci-integration-tests-gcp.yml?query=branch%3Amain).
   Due to GitHub UI issues, some runs will show as waiting, cancelled, or failed,
   but the checkpoints have still been generated.
2. Go to the `Result of checkpoints-mainnet` step in the
   `Run checkpoints-mainnet` job, in the `Generate checkpoints mainnet` job
3. Scroll down until you see the list of checkpoints, it should start around line 200
4. Add those checkpoints to the end of `zebra-consensus/src/checkpoint/main-checkpoints.txt`
5. Repeat steps 2 to 4 for `Generate checkpoints testnet`
6. Open a pull request at https://github.com/ZcashFoundation/zebra/pulls

#### Manual Checkpoint Generation

To create checkpoints, you need a synchronized instance of `zebrad` or `zcashd`.
`zebrad` can be queried directly or via an installed `zcash-cli` RPC client.
`zcashd` must be queried via `zcash-cli`, which performs the correct RPC authentication.

#### Checkpoint Generation Setup

Make sure your `zebrad` or `zcashd` is [listening for RPC requests](https://doc-internal.zebra.zfnd.org/zebra_rpc/config/struct.Config.html#structfield.listen_addr),
and synced to the network tip.

If you are on a Debian system, `zcash-cli` [can be installed as a package](https://zcash.readthedocs.io/en/master/rtd_pages/install_debian_bin_packages.html).

`zebra-checkpoints` is a standalone rust binary, you can compile it using:

```sh
cargo install --locked --features zebra-checkpoints --git https://github.com/ZcashFoundation/zebra zebra-utils
```

#### Checkpoint Generation Commands

You can update the checkpoints using these commands:
```sh
zebra-checkpoints --last-checkpoint $(tail -1 zebra-consensus/src/checkpoint/main-checkpoints.txt | cut -d" " -f1) | tee --append zebra-consensus/src/checkpoint/main-checkpoints.txt &
zebra-checkpoints --last-checkpoint $(tail -1 zebra-consensus/src/checkpoint/test-checkpoints.txt | cut -d" " -f1) -- -testnet | tee --append zebra-consensus/src/checkpoint/test-checkpoints.txt &
wait
```

When updating the lists there is no need to start from the genesis block. The program option
`--last-checkpoint` will let you specify at what block height you want to start. Usually, the
maintainers will copy the last height from each list, and start from there.

Other useful options are:
- `--transport direct`: connect directly to a `zebrad` instance
- `--addr`: supply a custom RPC address and port for the node
- `-- -testnet`: connect the `zcash-cli` binary to a testnet node instance

You can see all the `zebra-checkpoints` options using:

```sh
target/release/zebra-checkpoints --help
```

For more details about checkpoint lists, see the [`zebra-checkpoints` README.](https://github.com/ZcashFoundation/zebra/tree/main/zebra-consensus/src/checkpoint/README.md)

#### Checkpoint Generation for Testnet

To update the testnet checkpoints, `zebra-checkpoints` needs to connect to a testnet node.

To launch a testnet node, you can either:
- start `zebrad` [with a `zebrad.toml` with `network.network` set to `Testnet`](https://docs.rs/zebra-network/latest/zebra_network/struct.Config.html#structfield.network), or
- run `zcashd -testnet`.

Then use the commands above to regenerate the checkpoints.

#### Submit new checkpoints as pull request

- If you started from the last checkpoint in the current list, add the checkpoint list to the end
  of the existing checkpoint file. If you started from genesis, replace the entire file.
- Open a pull request with the updated Mainnet and Testnet lists at:
  https://github.com/ZcashFoundation/zebra/pulls

## zebrad-hash-lookup

Given a block hash the script will get additional information using `zcash-cli`.

```sh
$ echo "00000001f53a5e284393dfecf2a2405f62c07e2503047a28e2d1b6e76b25f863" | zebrad-hash-lookup
high: 3299
time: 2016-11-02T13:24:26Z
hash: 00000001f53a5e284393dfecf2a2405f62c07e2503047a28e2d1b6e76b25f863
prev: 00000001dbbb8b26eb92003086c5bd854e16d9f16e2e5b4fcc007b6b0ae57be3
next: 00000001ff3ac2b4ccb57d9fd2d1187475156489ae22337ca866bbafe62991a2
$
```
This program is commonly used as part of `zebrad-log-filter` where hashes will be captured from `zebrad` output.

## zebrad-log-filter

The program is designed to filter the output from the zebra terminal or log file. Each time a hash is seen the script will capture it and get the additional information using `zebrad-hash-lookup`.

Assuming `zebrad`, `zcash-cli`, `zebrad-hash-lookup` and `zebrad-log-filter` are in your path the program can used as:

```sh
$ zebrad -v start | zebrad-log-filter
...
block::Hash("
high: 2800
time: 2016-11-01T16:17:16Z
hash: 00000001ecd754790237618cb79c4cd302e52571ecda7a80e6113c5e423c0e55
prev: 00000003ed8623d9499f4bf80f8bc410066194bf6813762b31560f9319205bf8
next: 00000001436277884eef900772f0fcec9566becccebaab4713fd665b60fab309
"))) max_checkpoint_height=Height(419581)
...
```

## zcash-rpc-diff

This program compares `zebrad` and `zcashd` RPC responses.

Make sure you have zcashd and zebrad installed and synced.

The script:
1. gets the `zebrad` and `zcashd` tip height and network
2. sends the RPC request to both of them using `zcash-cli`
3. compares the responses using `diff`
4. leaves the full responses in files in a temporary directory, so you can check them in detail
5. if possible, compares different RPC methods for consistency

Assuming `zebrad`'s RPC port is 28232, you should be able to run:
```sh
$ zebra-utils/zcash-rpc-diff 28232 getinfo
Checking zebrad network and tip height...
Checking zcashd network and tip height...

Request:
getinfo

Querying zebrad main chain at height 1649797...
Querying zcashd main chain at height 1649797...

Response diff (between zcashd port and port 28232):
--- /run/user/1000/tmp.g9CJecu2Wo/zebrad-main-1649797-getinfo.json      2022-04-29 14:08:46.766240355 +1000
+++ /run/user/1000/tmp.g9CJecu2Wo/zcashd-main-1649797-getinfo.json      2022-04-29 14:08:46.769240315 +1000
@@ -1,4 +1,16 @@
 {
-  "build": "1.0.0-beta.8+54.ge83e93a",
-  "subversion": "/Zebra:1.0.0-beta.8/"
+  "version": 4070050,
+  "build": "v4.7.0-gitian",
+  "subversion": "/MagicBean:4.7.0/",
... more extra zcashd fields ...
 }
```

Sometimes zcashd will have extra fields (`+`) or different data (`-` and `+`).
And sometimes it will have the same data, but in a different order.

The script will warn you if the heights or networks are different,
then display the results of querying the mismatched node states.

The script accepts any RPC, with any number of arguments.
If a node doesn't implement an RPC, the script will exit with an error.

#### Configuration

The script uses the configured `zcash-cli` RPC port,
and the `zebrad` port supplied on the command-line.

It doesn't actually check what kind of node it is talking to,
so you can compare two `zcashd` or `zebrad` nodes if you want.
(Just edit the `zcash.conf` file used by `zcash-cli`, or edit the script.)

You can override the binaries the script calls using these environmental variables:
- `$ZCASH_CLI`
- `$DIFF`
- `$JQ`

## Scanning Results Reader

A utility for displaying Zebra's scanning results.

### How It Works

1. Opens Zebra's scanning storage and reads the results containing scanning keys
   and TXIDs.
2. Fetches the transactions by their TXIDs from Zebra using the
   `getrawtransaction` RPC.
3. Decrypts the tx outputs using the corresponding scanning key.
4. Prints the memos in the outputs.

### How to Try It

#### Scan the Block Chain with Zebra

1. Follow the [Build & Install](https://zebra.zfnd.org/user/shielded-scan.html#build--install)
   and [Configuration](https://zebra.zfnd.org/user/shielded-scan.html#configuration)
   instructions in the Zebra Book.

2. Make sure Zebra runs on Mainnet and listens on the default RPC port by having
   the following in the config file:

    ``` toml
    [network]
    network = 'Mainnet'

    [rpc]
    listen_addr = "127.0.0.1:8232"
    ```

3. Run Zebra with your config file. You can follow the
   [Scanning the Block Chain](https://zebra.zfnd.org/user/shielded-scan.html#scanning-the-block-chain)
   section in the book for more details.

#### Run the Reader

4. To print the memos in outputs decryptable by the provided scanning keys, run
   the reader while also running Zebra. For example:

   ``` bash
   cargo run --release --features shielded-scan --bin scanning-results-reader
   ```

## OpenAPI generator

This utility generates an `openapi.yaml` specification by extracting information from RPC method documentation in the `zebra-rpc` crate code.

### Usage

To use the generator tool, build and run it with the following command:

```console
cargo run --bin openapi-generator --features="openapi-generator"
```

This command will create or update an `openapi.yaml` file at the root of the Zebra project repository.

The latest specification generated using this utility can be found [here](https://github.com/ZcashFoundation/zebra/blob/main/openapi.yaml).

### Documentation standard

In order for the script to work, each RPC method documentation needs to follow a specific well-defined format. For example, here is the in-code documentation for the `getblock` method, which takes arguments:

```rust
/// Returns the requested block by hash or height, as a [`GetBlock`] JSON string.
/// If the block is not in Zebra's state, returns
/// [error code `-8`.](https://github.com/zcash/zcash/issues/5758)
///
/// zcashd reference: [`getblock`](https://zcash.github.io/rpc/getblock.html)
/// method: post
/// tags: blockchain
///
/// # Parameters
///
/// - `hash_or_height`: (string, required, example="1") The hash or height for the block to be returned.
/// - `verbosity`: (number, optional, default=1, example=1) 0 for hex encoded data, 1 for a json object, and 2 for json object with transaction data.
///
/// # Notes
///
/// With verbosity=1, [`lightwalletd` only reads the `tx` field of the
/// result](https://github.com/zcash/lightwalletd/blob/dfac02093d85fb31fb9a8475b884dd6abca966c7/common/common.go#L152),
/// and other clients only read the `hash` and `confirmations` fields,
/// so we only return a few fields for now.
///
/// `lightwalletd` and mining clients also do not use verbosity=2, so we don't support it.
#[rpc(name = "getblock")]
fn get_block(
   &self,
   hash_or_height: String,
   verbosity: Option<u8>,
) -> BoxFuture<Result<GetBlock>>;
```

An example of a method with no arguments can be the `getinfo` call:


```rust
#[rpc(name = "getinfo")]
/// Returns software information from the RPC server, as a [`GetInfo`] JSON struct.
///
/// zcashd reference: [`getinfo`](https://zcash.github.io/rpc/getinfo.html)
/// method: post
/// tags: control
///
/// # Notes
///
/// [The zcashd reference](https://zcash.github.io/rpc/getinfo.html) might not show some fields
/// in Zebra's [`GetInfo`]. Zebra uses the field names and formats from the
/// [zcashd code](https://github.com/zcash/zcash/blob/v4.6.0-1/src/rpc/misc.cpp#L86-L87).
///
/// Some fields from the zcashd reference are missing from Zebra's [`GetInfo`]. It only contains the fields
/// [required for lightwalletd support.](https://github.com/zcash/lightwalletd/blob/v0.4.9/common/common.go#L91-L95)
fn get_info(&self) -> Result<GetInfo>;
```

Find more examples inside the `zebra-rpc/src/methods.rs` and the `zebra-rpc/src/methods/get_block_template_rpcs.rs` files.

The generator will detect new methods added if they are members of the `Rpc` trait for the `zebra-rpc/src/methods.rs` file and inside the `GetBlockTemplateRpc` in the file `zebra-rpc/src/methods/get_block_template_rpcs.rs`.


## zebra-cache-check

This utility verifies that two Zebra state caches contain exactly the same data,
and can produce digest manifests for PGP-signed snapshot sharing. It is designed
to let anyone publish a snapshot of their synced cache so others can sync faster,
without having to trust the publisher: the recipient can prove the data matches
their own node, or matches a signed digest.

Zebra stores its state in a RocksDB database. The on-disk SST files are **not**
reproducible byte-for-byte — they embed timestamps and depend on compaction
history, compression, and bloom-filter settings — so hashing the raw files is
useless for comparing two independently synced nodes. The *logical* contents,
however (every key/value pair in every column family, in RocksDB's canonical
sorted key order), are deterministic for a given validated chain. This tool reads
that logical content and compares or digests it. The cache is always opened
**read-only**, so it is never modified and `zebrad` does not need to be stopped.

### Building

```console
cargo install --bin zebra-cache-check --features zebra-cache-check --path zebra-utils
# or, from a checkout:
cargo run --bin zebra-cache-check --features zebra-cache-check -- --help
```

### Comparing two caches

Point `--ours` at your own cache and `--theirs` at a downloaded snapshot. The
paths are the directories that contain the RocksDB `CURRENT` file, e.g.
`~/.cache/zebra/state/v26/mainnet` (if you point at a parent directory the tool
will try to locate the database inside it):

```console
zebra-cache-check compare --ours ~/.cache/zebra/state/v26/mainnet --theirs /mnt/snapshot/state/v26/mainnet
```

It walks both databases in lockstep and reports, per column family, any value
differences and any keys present on only one side, printing the first differing
keys (raise `--limit` to see more). It exits non-zero if the caches differ.

### Publishing a signed snapshot

A snapshot provider computes a digest manifest and signs it with PGP:

```console
# 1. Compute a manifest: a SHA-256 digest of every column family plus one root digest
zebra-cache-check digest --cache ~/.cache/zebra/state/v26/mainnet --output manifest.json

# 2. Sign it with your PGP key
gpg --detach-sign --armor manifest.json

# 3. Publish the snapshot archive alongside manifest.json and manifest.json.asc
```

A downloader verifies the signature, then checks the cache against the manifest:

```console
# 1. Verify the manifest was signed by the expected key
gpg --verify manifest.json.asc manifest.json

# 2. Re-derive the cache's digest and confirm it matches the signed manifest
zebra-cache-check verify --cache /mnt/snapshot/state/v26/mainnet --manifest manifest.json
```

`verify` exits non-zero (and reports which column families differ) if the cache
does not match the manifest.

### Reproducible export / import (`dump` and `load`)

A live RocksDB directory is never byte-for-byte reproducible — its SST files
embed timestamps, random per-session ids, and history-dependent file numbers, so
two nodes that synced the same chain still produce different files on disk. The
`dump` subcommand sidesteps this by exporting the cache's *logical* contents to a
canonical stream (every column family's key/value pairs in sorted order, with no
timestamps, ids, or file numbers). Two nodes with the same finalized data produce
a **byte-identical** stream, so the export — not the database directory — is the
thing to publish and sign:

```console
# Provider: export to a reproducible stream and sign that exact stream
zebra-cache-check dump --cache ~/.cache/zebra/state/v26/mainnet --output mainnet.zcache
gpg --detach-sign --armor mainnet.zcache
```

Downloaders verify the signature and stream the export straight into a fresh
cache. `load` rebuilds the database by ingesting the stream in bounded chunks
(`--chunk-size-mb`, default 256), so peak extra disk use stays near one chunk
above the final size rather than doubling it:

```console
gpg --verify mainnet.zcache.asc mainnet.zcache
# Stream from a download with no intermediate file, low disk overhead:
curl -fsSL https://example/mainnet.zcache \
  | zebra-cache-check load --cache ~/.cache/zebra/state/v26/mainnet
```

The reconstructed database is a normal Zebra cache (Zebra's `version` file is
restored, so `zebrad` recognises the format). Because the export layer is
canonical, the import works with whatever RocksDB version the user's Zebra is
built against — there is no dependence on the provider's exact RocksDB build.

> Point `load --cache` at the version- and network-specific path
> (e.g. `state/v26/mainnet`) so `zebrad` finds the database.

### Notes on determinism

The root digest is a single hash over the entire logical state, so it is a
compact fingerprint of the whole cache — conceptually the same trick a blockchain
uses, where each block hash commits to all prior history. For a fast sanity check
of just the chain (not Zebra's derived indexes) you can instead compare the
`getbestblockhash` and `getblockcount` RPC results of the two nodes: the tip hash
already cryptographically commits to every block in the validated history.

For two caches to be byte-identical at the logical level they must contain the
same finalized data. To make a snapshot maximally reproducible:

- Snapshot only the **finalized** (on-disk) state, after stopping `zebrad`
  cleanly, so no non-finalized blocks or in-flight writes are included.
- Snapshot at a fixed, well-below-tip height (e.g. a checkpoint height) so every
  publisher who stops at that height has committed exactly the same blocks. The
  last ~100 blocks near the tip can still be reorged, so they may legitimately
  differ between nodes.
- Compact the database before snapshotting (`zebrad` does this on a clean
  shutdown) so the logical contents are fully flushed from the write-ahead log.

Under those conditions, every node that validated the same chain to the same
finalized height will produce the same root digest, regardless of sync order or
RocksDB internals.
