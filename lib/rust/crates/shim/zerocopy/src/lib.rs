// SPDX-License-Identifier: BSD-3-Clause

// Copyright 2026 Open Trust Group. All rights reserved.

//! Minimal `zerocopy` shim providing the small surface the real (F6) Rust FIDL
//! runtime uses: the `AsBytes`/`FromBytes` traits, `AsBytes::as_bytes`, impls for
//! the primitive integers and slices, and derives that emit real impls for
//! `#[repr(C)]` types. This intentionally omits the endian (`byteorder`) types,
//! SIMD support, and the rest of upstream zerocopy 0.1.0, none of which the FIDL
//! crate references.

#![no_std]

pub use zerocopy_derive::{AsBytes, FromBytes, Immutable, IntoBytes, KnownLayout};

/// Types that can be viewed as a slice of their raw bytes.
///
/// # Safety
///
/// Implementing `AsBytes` asserts that every byte of `Self` is initialized —
/// i.e. `Self` contains no padding and no uninitialized fields — so that reading
/// its representation as `&[u8]` is sound.
pub unsafe trait AsBytes {
    /// Returns a byte-slice view of this value's in-memory representation.
    fn as_bytes(&self) -> &[u8] {
        // Safety: the `AsBytes` contract guarantees `Self` is fully initialized
        // with no padding, so the `size_of_val` bytes at `self` are valid to read.
        unsafe {
            core::slice::from_raw_parts(
                self as *const Self as *const u8,
                core::mem::size_of_val(self),
            )
        }
    }
}

/// Types for which any byte pattern of the correct length is a valid value.
///
/// # Safety
///
/// Implementing `FromBytes` asserts that any appropriately-sized and -aligned
/// sequence of bytes is a valid `Self`.
pub unsafe trait FromBytes {
    /// Reads a `Self` from the prefix of `bytes`, returning `Err` if `bytes` is
    /// too short. The value is copied, so no alignment guarantee is required of
    /// the source. Mirrors the modern zerocopy `read_from_bytes` signature.
    fn read_from_bytes(bytes: &[u8]) -> Result<Self, ()>
    where
        Self: Sized,
    {
        if bytes.len() < core::mem::size_of::<Self>() {
            return Err(());
        }
        let mut val = core::mem::MaybeUninit::<Self>::uninit();
        // Safety: `FromBytes` guarantees any byte pattern of the right length is
        // a valid `Self`; we copy exactly `size_of::<Self>()` bytes into it.
        unsafe {
            core::ptr::copy_nonoverlapping(
                bytes.as_ptr(),
                val.as_mut_ptr() as *mut u8,
                core::mem::size_of::<Self>(),
            );
            Ok(val.assume_init())
        }
    }
}

/// The modern name for `AsBytes`; asserts `Self` is fully initialized so it can
/// be viewed as raw bytes.
pub unsafe trait IntoBytes {
    /// Returns a byte-slice view of this value's in-memory representation.
    fn as_bytes(&self) -> &[u8] {
        // Safety: the `IntoBytes` contract guarantees `Self` is fully
        // initialized with no padding.
        unsafe {
            core::slice::from_raw_parts(
                self as *const Self as *const u8,
                core::mem::size_of_val(self),
            )
        }
    }
}

/// Marker trait asserting `Self` contains no interior mutability, so shared
/// byte views are sound. Emitted unconditionally by the derive.
pub unsafe trait Immutable {}

/// Marker trait asserting `Self` has a layout known at compile time. The shim
/// only supports `Sized` types, for which this is always true.
pub unsafe trait KnownLayout {}

macro_rules! impl_for_primitives {
    ($($t:ty),* $(,)?) => {
        $(
            // Safety: primitive integers/floats have no padding and every bit
            // pattern of the correct width is a valid value.
            unsafe impl AsBytes for $t {}
            unsafe impl FromBytes for $t {}
            unsafe impl IntoBytes for $t {}
            unsafe impl Immutable for $t {}
            unsafe impl KnownLayout for $t {}
        )*
    };
}

impl_for_primitives!(u8, u16, u32, u64, u128, usize, i8, i16, i32, i64, i128, isize, f32, f64);

// Safety: a slice of `IntoBytes` elements is itself made entirely of
// initialized bytes; `as_bytes` is overridden for the same fat-pointer reason
// as the `AsBytes` slice impl.
unsafe impl<T: IntoBytes> IntoBytes for [T] {
    fn as_bytes(&self) -> &[u8] {
        // Safety: `self.as_ptr()` points at `size_of_val(self)` initialized bytes.
        unsafe {
            core::slice::from_raw_parts(self.as_ptr() as *const u8, core::mem::size_of_val(self))
        }
    }
}

// Safety: marker traits propagate element-wise to slices.
unsafe impl<T: Immutable> Immutable for [T] {}

// Safety: a slice of `AsBytes` elements is itself made entirely of initialized
// bytes. `as_bytes` is overridden because the default uses `*const Self`, which
// for a slice is a fat pointer that would lose the length when cast to `*u8`.
unsafe impl<T: AsBytes> AsBytes for [T] {
    fn as_bytes(&self) -> &[u8] {
        // Safety: `self.as_ptr()` points at `size_of_val(self)` initialized bytes.
        unsafe {
            core::slice::from_raw_parts(self.as_ptr() as *const u8, core::mem::size_of_val(self))
        }
    }
}

// Safety: if each element accepts any byte pattern, so does a slice of them.
unsafe impl<T: FromBytes> FromBytes for [T] {}

/// Endian-aware integer types, mirroring `zerocopy::byteorder`.
pub mod byteorder {
    /// Little-endian integer wrappers. Each stores its value as a `[u8; N]` in
    /// little-endian order, so it is `FromBytes`/`IntoBytes` on any host and has
    /// alignment 1 (safe to embed in `#[repr(C, packed)]` structs). Accessors
    /// mirror the modern zerocopy `new`/`get`/`set` surface.
    pub mod little_endian {
        use crate::{AsBytes, FromBytes, Immutable, IntoBytes, KnownLayout};

        macro_rules! le_int {
            ($name:ident, $prim:ty, $n:expr) => {
                #[repr(transparent)]
                #[derive(Default, Debug, Copy, Clone, PartialEq, Eq, Hash)]
                pub struct $name([u8; $n]);

                impl $name {
                    /// Creates a little-endian value from a native integer.
                    pub fn new(v: $prim) -> Self {
                        $name(v.to_le_bytes())
                    }
                    /// Returns the value as a native integer.
                    pub fn get(&self) -> $prim {
                        <$prim>::from_le_bytes(self.0)
                    }
                    /// Sets the value from a native integer.
                    pub fn set(&mut self, v: $prim) {
                        self.0 = v.to_le_bytes();
                    }
                }

                impl From<$prim> for $name {
                    fn from(v: $prim) -> Self {
                        $name::new(v)
                    }
                }

                // Safety: a fixed-size byte array has no padding and accepts any
                // byte pattern of its length.
                unsafe impl AsBytes for $name {}
                unsafe impl FromBytes for $name {}
                unsafe impl IntoBytes for $name {}
                unsafe impl Immutable for $name {}
                unsafe impl KnownLayout for $name {}
            };
        }

        le_int!(U16, u16, 2);
        le_int!(U32, u32, 4);
        le_int!(U64, u64, 8);
    }
}
