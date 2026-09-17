// SPDX-License-Identifier: BSD-3-Clause

// Copyright 2026 Open Trust Group. All rights reserved.

//! Derive macros for the minimal `zerocopy` shim. These emit real
//! `unsafe impl` blocks so `AsBytes::as_bytes` works on the derived type. The
//! caller is responsible for the safety contract (the real (F6) FIDL crate only
//! derives these on `#[repr(C)]` types with no padding).

extern crate proc_macro;

use proc_macro::TokenStream;
use quote::quote;
use syn::{parse_macro_input, DeriveInput};

/// Emits `unsafe impl zerocopy::AsBytes for T {}`, enabling the default
/// `as_bytes` byte-slice view for the derived type.
#[proc_macro_derive(AsBytes)]
pub fn derive_as_bytes(input: TokenStream) -> TokenStream {
    let ast = parse_macro_input!(input as DeriveInput);
    let name = &ast.ident;
    let (impl_generics, ty_generics, where_clause) = ast.generics.split_for_impl();
    quote! {
        unsafe impl #impl_generics zerocopy::AsBytes for #name #ty_generics #where_clause {}
    }
    .into()
}

/// Emits `unsafe impl zerocopy::FromBytes for T {}`.
#[proc_macro_derive(FromBytes)]
pub fn derive_from_bytes(input: TokenStream) -> TokenStream {
    let ast = parse_macro_input!(input as DeriveInput);
    let name = &ast.ident;
    let (impl_generics, ty_generics, where_clause) = ast.generics.split_for_impl();
    quote! {
        unsafe impl #impl_generics zerocopy::FromBytes for #name #ty_generics #where_clause {}
    }
    .into()
}

/// Emits `unsafe impl zerocopy::IntoBytes for T {}`. `IntoBytes` is the modern
/// name for `AsBytes`; the emitted impl enables the byte-slice view.
#[proc_macro_derive(IntoBytes)]
pub fn derive_into_bytes(input: TokenStream) -> TokenStream {
    let ast = parse_macro_input!(input as DeriveInput);
    let name = &ast.ident;
    let (impl_generics, ty_generics, where_clause) = ast.generics.split_for_impl();
    quote! {
        unsafe impl #impl_generics zerocopy::IntoBytes for #name #ty_generics #where_clause {}
    }
    .into()
}

/// Emits `unsafe impl zerocopy::Immutable for T {}` (a marker trait).
#[proc_macro_derive(Immutable)]
pub fn derive_immutable(input: TokenStream) -> TokenStream {
    let ast = parse_macro_input!(input as DeriveInput);
    let name = &ast.ident;
    let (impl_generics, ty_generics, where_clause) = ast.generics.split_for_impl();
    quote! {
        unsafe impl #impl_generics zerocopy::Immutable for #name #ty_generics #where_clause {}
    }
    .into()
}

/// Emits `unsafe impl zerocopy::KnownLayout for T {}` (a marker trait).
#[proc_macro_derive(KnownLayout)]
pub fn derive_known_layout(input: TokenStream) -> TokenStream {
    let ast = parse_macro_input!(input as DeriveInput);
    let name = &ast.ident;
    let (impl_generics, ty_generics, where_clause) = ast.generics.split_for_impl();
    quote! {
        unsafe impl #impl_generics zerocopy::KnownLayout for #name #ty_generics #where_clause {}
    }
    .into()
}
