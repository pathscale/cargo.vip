# cargo.vip

Use a **private** S3-compatible bucket as a Cargo registry. No server to run, no
public bucket, no proxy in front of your artifacts.

```sh
cargo install cargo-vip
cargo vip build
```

## Build artifact cleanup

Run `cargo vip clean` from a workspace or member crate to delete its project target directory. Use `--manifest-path PATH` to select the workspace explicitly. A custom target must be inside the workspace and have a Cargo cache tag.

On macOS and Linux, `cargo vip purge 30` removes shared dependency files last accessed at least 30 days ago. `cargo vip purge all` clears the shared store. Both commands leave the store lock in place and refuse when a compiler holds the lifecycle lock. Filesystem access times determine age.

## The problem

Cargo authenticates to a registry with `Authorization: <token>`. Every
S3-compatible store wants an AWS SigV4 signature and accepts nothing else, and
cargo has no signing code. So pointing cargo at a private bucket gives you a
`403`, and the usual answers are to make the bucket public or to stand up a
registry server in front of it.

## What this does instead

`cargo vip` serves the sparse index on loopback, signs each index read with
**your own** access key, and answers tarball fetches with a `307` to a presigned
URL, so the crate bytes travel straight from the bucket and never pass through
this process.

```
cargo ──▶ 127.0.0.1  ──signed GET──▶  bucket        (index, kilobytes)
             │
             └──307 presigned──▶ cargo ──▶ bucket   (tarball, direct)
```

Access is exactly what your key is scoped to. Grant someone a read-only key for
one bucket or prefix and that is what they get; revoke the key and they are out.
There is no shared token. Tarball downloads use short-lived presigned URLs;
treat them as credentials while valid.

## Setup

By default the tool holds **no object-store credential at all**:

```sh
cargo vip login
```

stores a token for the registry management API in
`~/.config/cargo-vip/credentials.toml` (mode `0600`), keyed by the bucket that
issued it. Each run exchanges the selected token for a scoped access key, kept
**in memory only** and never written to disk. Revoking the token at the
registry ends access at the next build.

Then depend on a private crate as usual:

```toml
[dependencies]
my-crate = { version = "1.0", registry = "vip" }
```

and build through the wrapper:

```sh
cargo vip build
cargo vip test
cargo vip update
```

### Using a build driver

For `build`, `check`, and `plan`, you can select an executable to receive the Cargo arguments while
`cargo.vip` keeps the registry proxies active:

```sh
cargo vip --build-driver /path/to/build-driver build --release
CARGO_VIP_BUILD_DRIVER=/path/to/build-driver cargo vip check
```

The driver is started directly, without a shell, with the original arguments (`build`,
`--release`, and so on). `CARGO_VIP_CARGO_CONFIG_JSON` contains a JSON array of strings: the
Cargo `--config` arguments that point each selected registry at its loopback proxy. The driver
also receives the registry index environment variables and inherits the caller's environment,
including `CARGO` when set. It is responsible for interpreting the JSON configuration. Use a
trusted driver: it receives access to the active registry proxies and inherits the caller's
environment, which may include exported credentials. The driver's numeric exit code becomes the
`cargo vip` exit code. If no numeric code is available, such as when a signal terminates the
driver on Unix, `cargo vip` exits with code 1.

Selecting a build driver supports only `build`, `check`, and `plan`; `test`, `publish`, `login`,
`env`, and other commands fail with an error instead of falling back to Cargo. Without a selected
driver, the existing Cargo invocation is unchanged.

### Source-graph planning

`cargo vip plan` resolves Cargo's unit graph (`build -Z unstable-options --unit-graph`) without
starting a full compilation and optionally writes `eko.source-graph/1` JSON closures or forwards
them sequentially to a resident compiler client:

```sh
cargo vip plan --offline --manifest-path Cargo.toml -p my-crate \
  --target aarch64-apple-darwin \
  --emit-source-graph ./graphs --every-unit-root
```

Additional `plan` options (`--language-roots <DIR>`, `--opt-level <O0..O3|Os|Oz|Ofast>`,
`--compile-with <CLIENT>`, `--socket <SOCK>`, `--out-dir <DIR>`, `--timing`) are consumed by
`cargo vip plan`; all remaining flags are forwarded to Cargo's unit-graph query. When `--offline`
or `--frozen` is passed and no registry credentials are configured, `cargo vip` skips broker
credential exchange so local/offline builds and plans work without stored tokens.

### Stage 0 builds against an empty sysroot

`cargo vip build --language-roots <DIR>` and `cargo vip check --language-roots <DIR>` build a
package with rustc against an empty sysroot, taking `core`, `alloc` and `compiler_builtins` from
`<DIR>/core`, `<DIR>/alloc` and `<DIR>/compiler_builtins` and from nowhere else:

```sh
cargo vip build --language-roots ../bootstrap --manifest-path my-crate/Cargo.toml --bins --release
cargo vip check --language-roots ../bootstrap --manifest-path my-crate/Cargo.toml \
  --keep-going --bin my-bin --summary survey.txt
```

It refuses `RUSTFLAGS`, a rustc wrapper and `RUSTC_BOOTSTRAP=1` in the environment or in a cargo
config, and a build script or proc macro in the unit graph (`check --keep-going` lists them
instead). It builds the three language crates inside the package's own graph, reads their rlib
paths from cargo's artifact messages, and builds the package with `cargo-vip` itself as the rustc
wrapper (`RUSTC_WRAPPER`, the pins in `CARGO_VIP_STAGE0`). The wrapper refuses a rustc call
without exactly one `--sysroot /dev/null` and `-Cpanic=abort`, or one that compiles a build
script, a proc macro or a test harness (`cargo vip stage0: refused: <reason>`, exit 101); it
gives `RUSTC_BOOTSTRAP=1` to the three language crates only and every other unit exactly the
pinned rlibs. The flags come from the package's cargo configuration: the wrapper checks them and
adds none. Stage 0 builds always run `--offline`. Logs, the units marked for rebuild and the
survey summary go to `<target-dir>/stage0-logs/`. Exit codes: 0 built, 2 refused or failed; the
survey exits 0 when cargo succeeded and 1 when it did not.

#### Collect an N3 cold reference

On the reserved Apple Silicon Mac, use an unchanged checkout, a populated offline Cargo cache,
Bun, the project's rustup toolchain and a cargo-vip executable built from this revision.
Start collection once the host is uncontended. Set `N3_PLANNER` to the Cargo executable with
`eko-plan`, `N3_MANIFEST` to the workspace's absolute package manifest, `N3_LANGUAGE_ROOTS`
to the absolute bootstrap directory and `N3_BIN` to the binary whose closure covers the cohort.
Run from the project root.

```sh
run=$(mktemp -d)
unset RUSTFLAGS CARGO_ENCODED_RUSTFLAGS CARGO_BUILD_RUSTFLAGS RUSTC_WRAPPER
unset RUSTC_WORKSPACE_WRAPPER CARGO_BUILD_RUSTC_WRAPPER CARGO_BUILD_RUSTC_WORKSPACE_WRAPPER
unset RUSTC RUSTC_BOOTSTRAP CARGO_VIP_BUILD_DRIVER
RUSTFLAGS=-Cpanic=abort CARGO_PROFILE_RELEASE_OPT_LEVEL=0 CARGO_INCREMENTAL=0 \
  "$N3_PLANNER" eko-plan --offline --locked --release --manifest-path "$N3_MANIFEST" \
  --target aarch64-apple-darwin --language-roots "$N3_LANGUAGE_ROOTS" \
  --every-unit-root --emit-source-graph "$run/plan" >"$run/plan.log" 2>&1

cargo vip build --language-roots "$N3_LANGUAGE_ROOTS" --n3-plan "$run/plan" \
  --n3-match-bootstrap --manifest-path "$N3_MANIFEST" --bin "$N3_BIN" \
  --target aarch64-apple-darwin --offline --locked --release --target-dir "$run/stage0"

bun scripts/stage1-failfast.ts "$run/stage0/matched-plan" \
  --n3-reference "$run/stage0/reference.json" --validate-only
```

The last command belongs to the comparison checkout. Use that same plan for both validation
and comparison. The optional `--n3-match-bootstrap` writes new graphs that include the
`compiler_builtins` extern supplied to each ordinary unit and the observed capability cfgs
of the three language crates. The receipt hashes both sets of graphs. To measure an already
matched plan byte for byte, omit the flag and pass `"$run/plan"` to the consumer. A missing
bootstrap cost or a cfg mismatch fails collection.

Each root gets a fresh Cargo output directory and one monotonic wall interval, from the
language build through the selected library or final binary link. The builtins root uses
the language invocation alone. The interval includes Cargo startup, wrapper work and the
handoff of the three rlibs between invocations. Graph queries, capability discovery, cfg
verification and input hashing run outside it. The collector sets one Cargo job, release
O0, abort and incremental off. Cold refers to compiler outputs. The OS file cache and
offline package cache can be warm.

Keep the run directory. It contains Cargo's JSON messages and unit graphs, compiler arguments
and working directories, dep-info, cfg observations, driver log and receipt. Source hashes
cover the files named by compiler dep-info, including included data, plus the observed
manifests, lockfile, Cargo configs, graph files and executables. Reproduction also requires
preserving the linker SDK, dynamic toolchain libraries and host environment. A failed run retains its
diagnostics. A retry requires a new target directory. Run the synthetic producer checks in
this checkout with `bun test scripts/n3.test.mjs`.

With one saved token, the wrapper can select it without a registry index in
Cargo config. When you have tokens for multiple products, add an index entry to
each repository so `cargo vip` knows which bucket that project uses.

## Several products on one machine

Each crates.vip app issues tokens for its own bucket. Run `cargo vip login`
once for each product and paste that product's token. Login adds or replaces
only the entry for the bucket returned by the registry; tokens for other
products stay in `~/.config/cargo-vip/credentials.toml`.

In each repository, configure the registry name used by its dependencies. For
the default name, `vip`:

```toml
# .cargo/config.toml
[registries.vip]
index = "sparse+https://crates.vip/<bucket>/"
```

Cargo config is found by walking up from the current directory, so this also
works when you run `cargo vip` from a nested folder. Set
`CARGO_REGISTRIES_VIP_INDEX` to override that index for a run. If a project
uses another registry name, pass it to the wrapper and configure that name:

```toml
[registries.backend]
index = "sparse+https://crates.vip/<backend-bucket>/"
```

```sh
cargo vip --registry backend build
```

The saved credentials file has one `[[registry]]` entry per bucket. A previous
single-token file can still be used when it records the token’s verified broker
issuer. If no issuer is recorded, record the verified original issuer or explicitly
re-enter the same token during `cargo vip login` against that issuer; changing the
broker for a normal command does not bind an existing saved token to it. Login can
migrate the legacy token after successful verification. If a different legacy token
cannot be resolved, it is retained in legacy form. If the selected bucket has no
saved token, `cargo vip` reports the bucket and asks you to run `cargo vip login`
with a token for it.

### Using a key directly

CI, and any bucket with no broker in front of it, can pass the key directly.
This skips the broker entirely. Prefer environment variables so the secret is
not included in the process arguments:

```sh
CARGO_VIP_KEY_ID="$KEY" CARGO_VIP_KEY_SECRET="$SECRET" \
  cargo vip --bucket my-crates build
```

Environment input keeps the secret out of argv, though it can still reach child
process environments. The `--key-id` and `--key-secret` flags remain supported,
but their values appear in process arguments, and literal secret values may
remain in shell history.

You can also set `CARGO_VIP_KEY_ID`, `CARGO_VIP_KEY_SECRET`, and
`CARGO_VIP_BUCKET`, or put the values in `~/.config/cargo-vip/credentials.toml`:

```toml
key_id = "tid_…"
key_secret = "tsec_…"
bucket = "my-crates"
# endpoint = "https://fly.storage.tigris.dev"   # default; any S3 store works
# region = "auto"
```

An explicit key always wins over the broker.

### Keeping it running instead

```sh
cargo vip --serve
```

prints a stanza for `.cargo/config.toml` and stays in the foreground, for when
you would rather use plain `cargo`. The port changes per run, so the wrapper is
usually easier.

## Bucket layout

Whatever wrote your crates must use the standard sparse layout:

| Key | Contents |
|---|---|
| `1/a`, `2/ab`, `3/a/abc`, `ab/cd/name` | index entries, newline-delimited JSON |
| `crates/{name}-{version}_{sha256}.tar.gz` | the `.crate` tarballs |

`config.json` is **not** read from the bucket. It is generated per run, because
`dl` has to name this process, and writing a loopback address into the bucket
would impose one machine's port on everybody.

## Publishing

```
cargo vip publish [--manifest-path PATH] [--target TRIPLE] [--features FEATURES] [--dry-run]
```

Publishing works like `cargo publish`: Cargo packages the crate and the publisher uploads it. The ekod compile check is optional. To enable it, set `EKOD_SOCKET` to a running compiler socket and `CARGO_VIP_EKO_CARGO` to a Cargo executable that supports `eko-plan --unit-graph`. The publisher uses `ekors` from PATH or `EKORS_BIN`. Use `--language-roots DIR` to select the compiler language sources. Cargo packages the crate, then the publisher extracts those archive bytes in a fresh directory and checks each package root with ekod. A failed check stops the upload. A dry run performs the same verification.

Authenticate with a `Publish` token (from `cargo vip login` or `CARGO_VIP_TOKEN`). The
registry hands that token a read-write key on its app's bucket, and the crate
goes in as two writes: the tarball under `If-None-Match: *`, so a published
version is immutable, then the index entry read-modify-written under
`If-Match`, retried if another publisher got there first. Publishing the same
commit again is a no-op; changing a published version is refused.

**A crate must explicitly allow the selected registry in `package.publish`.**
For a private crate, use `publish = ["vip"]`; do not include `crates-io`.
The default unrestricted `publish` could send private source to crates.io, so
`cargo vip publish` refuses it. An explicit list can allow multiple registries
for a package intended for those audiences; publishing to one does not publish
to the others. The version comes from the Cargo manifest.

A dependency on another crate in this registry is written as
`{ version = "…", registry = "vip" }`. Its index entry omits `registry`, which
means "this registry"; a crates.io dependency names crates.io explicitly.

## CI

One secret, the registry token, and no object-store key:

```yaml
- run: cargo install cargo-vip --locked
- run: cargo vip build --release
  env:
    CARGO_VIP_TOKEN: ${{ secrets.CRATES_VIP_TOKEN }}
```

A `ReadOnly` token builds; a `Publish` token also runs `cargo vip publish`.

## Lockfiles

A crate names the registry by a stable URL, `sparse+https://crates.vip/<bucket>/`,
which cargo replaces with this run's loopback source. Lockfiles and packaged
crates record the stable URL, so neither changes with the port.

## Security notes

- The listener binds `127.0.0.1` on an ephemeral port. Your key stays in the
  process; nothing off the machine can borrow it.
- Presigned download URLs last 5 minutes.
- TLS is rustls with compiled-in webpki roots. No OpenSSL, no system trust
  store, no C toolchain.

## Publishing this crate

Change the package version in `Cargo.toml`, complete local checks and review, then
rebase-merge the change. Publishing is manual:

```sh
gh workflow run publish.yml --repo pathscale/cargo.vip --ref master
```

The workflow runs `cargo publish --registry crates-io` for the manifest version.
It does not require or create a release tag. CI is also manual. Publishing an
already published version fails; a new release requires a new manifest version.

## Licence

MIT OR Apache-2.0.
