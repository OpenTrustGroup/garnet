<!-- SPDX-License-Identifier: BSD-3-Clause -->

# cargo-gnaw (OTGOS in-tree fork)

`gnaw` reads a Cargo manifest + lockfile and generates GN targets for the
dependency closure, so vendored Rust crates can be built by GN. It is the tool
that generates `//third_party/rust-crates/BUILD.gn` (the shared crate
pool), and its own dependency closure is vendored in that same pool.

## Provenance

Forked from upstream Fuchsia `//tools/cargo-gnaw` (tree rev
`972880a9464d663c3281ff53e78f7c730044e343`). Upstream gnaw is GN-built with no
`Cargo.toml`; this fork is built the same way here (`BUILD.gn`, no `Cargo.toml`)
as a GN-native host rust target.

## Local modifications vs upstream

- `src/graph.rs`: compatibility with the modern `cargo_metadata` 0.18 API
  (`Utf8PathBuf`→`PathBuf`, `edition.as_str()`, `src_path.as_std_path()`).
- `src/cfg.rs`: empty `any()`→false / `all()`→true; any unrecognized target
  cfg predicate evaluates to false (crates in this closure never set custom
  cfgs such as `getrandom_backend` / `rustix_use_libc`, and `features = "..."`
  is a known upstream typo).
- `src/gn.rs`: sanitize `+` (semver build metadata) to `_` in target names for
  ninja; emit the `CARGO_PKG_*` environment as `rustenv`.

The `rust_library` / `rust_proc_macro` targets gnaw emits are the GN built-in
rust targets: the Fuchsia rust configs come from `set_defaults` in
`//build/config/BUILDCONFIG.gn`, and `fx update-rustc-third-party` bakes each
crate's `OUT_DIR` (pointed at the committed `compat/` copy) into the generated
`BUILD.gn`.

## Build

```
fx build garnet/tools/cargo-gnaw:install-cargo-gnaw
# or: ninja -C out/<dir> garnet/tools/cargo-gnaw:cargo-gnaw-bin($host_toolchain)
```
Produces the `gnaw` host tool under the build's host-tools directory.

## Regenerate the pool (when the Cargo closure changes)

Run `fx update-rustc-third-party`, which drives cargo vendor + a host cargo
build + gnaw over `//third_party/rust-crates`. To invoke gnaw directly:
```
gnaw --manifest-path <ABS Cargo.toml> --project-root <FUCHSIA_DIR base tree> \
     --cargo <rust-modern cargo> --output <ABS BUILD.gn> --skip-root
```
Run with the rust-modern `bin` on `PATH` (cargo metadata needs rustc) and
`--project-root` set to the base tree the crates resolve under. Then re-run
`gn gen`.
