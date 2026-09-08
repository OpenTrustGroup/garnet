<!-- SPDX-License-Identifier: BSD-3-Clause -->

# Rust Compatibility

This directory is the landing area for compatibility crates that adapt modern
Fuchsia Rust code to the F6/2018 Fuchsia runtime.

Shim crates must stay separate from upstream Fuchsia crate imports under
`//garnet/lib/rust/crates`. They may provide crate names such as
`fidl`, `fuchsia_component`, `fuchsia_runtime`, or `fuchsia_zircon` when modern
Fuchsia code expects that API, but their GN labels must remain under `shim` to
make the compatibility boundary visible.

A shim declares itself with `rustc_library()`, not the cargo-driven
`rust_library()` the older crates next door use, and depends on third-party
crates by their `//third_party/rust_crates:<name>` labels. Where a shim has
unit tests, `with_unit_tests` builds a package that runs them on the target;
`shim_validation` gathers those packages.
