<!-- SPDX-License-Identifier: BSD-3-Clause -->

# Rust Compatibility

This directory is the landing area for compatibility crates that adapt modern
Fuchsia Rust code to the F6/2018 Fuchsia runtime.

Shim crates must stay separate from upstream Fuchsia crate imports under
`//garnet/lib/rust/crates`. They may provide crate names such as
`fidl`, `fuchsia_component`, `fuchsia_runtime`, or `fuchsia_zircon` when modern
Fuchsia code expects that API, but their GN labels must remain under
`compatible` to make the compatibility boundary visible.

Targets in this tree may either host local compatibility source directly or
act as transitional aliases to staged implementations under
`//build/rust/modern_*` while migration is in progress. Move compatibility
source into this tree before switching Rust `extern_deps` labels.
