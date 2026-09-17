// SPDX-License-Identifier: BSD-3-Clause

// Copyright 2026 Open Trust Group. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Minimal port of upstream Fuchsia's entry-point attribute macros for the 2018
//! tree: `#[fuchsia::main]` and `#[fuchsia::test]`.
//!
//! `#[fuchsia::main]` wraps an `async fn main` in the fuchsia_async
//! single-threaded executor and, unless `logging = false`, initializes the
//! syslog logger (honoring `logging_minimum_severity`). `#[fuchsia::test]` wraps
//! an async test the same way, or runs a synchronous test body directly, and
//! initializes logging idempotently. This lets ported device code keep upstream's
//! `#[fuchsia::main(...)]` / `#[fuchsia::test]` spellings instead of the
//! lower-level `#[fasync::run_singlethreaded]` plus a manual syslog init.

extern crate proc_macro;

use {
    proc_macro::TokenStream,
    quote::quote,
    syn::{parse::Error, parse_macro_input},
};

// Expands the syslog initialization for an entry point. `info` is the logger's
// default, so only a non-default severity emits a `set_max_level` call.
fn logging_init(logging: bool, severity: Option<&str>) -> proc_macro2::TokenStream {
    if !logging {
        return quote! {};
    }
    let set_level = match severity {
        Some("trace") => quote! { ::log::set_max_level(::log::LevelFilter::Trace); },
        Some("debug") => quote! { ::log::set_max_level(::log::LevelFilter::Debug); },
        Some("warn") => quote! { ::log::set_max_level(::log::LevelFilter::Warn); },
        Some("error") => quote! { ::log::set_max_level(::log::LevelFilter::Error); },
        _ => quote! {},
    };
    quote! {
        ::fuchsia_syslog::init().expect("Failed to initialize syslog");
        #set_level
    }
}

/// The entry point for an async `main`, mirroring
/// `#[fuchsia::main(logging = <bool>, logging_minimum_severity = "<level>")]`.
#[proc_macro_attribute]
pub fn main(attr: TokenStream, item: TokenStream) -> TokenStream {
    let args = parse_macro_input!(attr as syn::AttributeArgs);
    let mut logging = true;
    let mut severity: Option<String> = None;
    for arg in args {
        if let syn::NestedMeta::Meta(syn::Meta::NameValue(nv)) = arg {
            if nv.path.is_ident("logging") {
                if let syn::Lit::Bool(b) = &nv.lit {
                    logging = b.value;
                }
            } else if nv.path.is_ident("logging_minimum_severity") {
                if let syn::Lit::Str(s) = &nv.lit {
                    severity = Some(s.value());
                }
            }
        }
    }

    let item = parse_macro_input!(item as syn::ItemFn);
    let syn::ItemFn { attrs, sig, vis: _, block } = item;
    if sig.asyncness.is_none() {
        return Error::new(sig.ident.span(), "fuchsia::main must be declared 'async'")
            .to_compile_error()
            .into();
    }
    let ret = sig.output;
    let init = logging_init(logging, severity.as_deref());
    let output = quote! {
        #(#attrs)*
        fn main() #ret {
            // `ItemFn::block` includes the function-body braces, so it forms the
            // inner async function's body without additional wrapping.
            async fn func() #ret #block
            #init
            ::fuchsia_async::LocalExecutor::new()
                .expect("Failed to create executor")
                .run_singlethreaded(func())
        }
    };
    output.into()
}

/// The entry point for a test, mirroring `#[fuchsia::test]`. An async test is run
/// on a single-threaded executor; a synchronous test body runs directly (it may
/// build its own executor, e.g. `TestExecutor::new_with_fake_time`).
#[proc_macro_attribute]
pub fn test(_attr: TokenStream, item: TokenStream) -> TokenStream {
    let item = parse_macro_input!(item as syn::ItemFn);
    let syn::ItemFn { attrs, sig, vis: _, block } = item;
    let ident = sig.ident;
    let ret = sig.output;
    // Logging is initialized idempotently: many tests share one process, so only
    // the first installs the logger and the rest ignore the "already set" error.
    let init = quote! { let _ = ::fuchsia_syslog::init(); };
    let body = if sig.asyncness.is_some() {
        quote! {
            async fn func() #ret #block
            #init
            ::fuchsia_async::LocalExecutor::new()
                .expect("Failed to create executor")
                .run_singlethreaded(func())
        }
    } else {
        let stmts = &block.stmts;
        quote! {
            #init
            #(#stmts)*
        }
    };
    let output = quote! {
        #(#attrs)*
        #[test]
        fn #ident() #ret {
            #body
        }
    };
    output.into()
}
