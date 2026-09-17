// SPDX-License-Identifier: BSD-3-Clause

// Copyright 2026 Open Trust Group. All rights reserved.

pub enum Void {}

pub fn unreachable(void: Void) -> ! {
    match void {}
}

pub trait ResultVoidExt<T> {
    fn void_unwrap(self) -> T;
}

impl<T> ResultVoidExt<T> for Result<T, Void> {
    fn void_unwrap(self) -> T {
        match self {
            Ok(value) => value,
            Err(void) => unreachable(void),
        }
    }
}

pub trait ResultVoidErrExt<E> {
    fn void_unwrap_err(self) -> E;
}

impl<E> ResultVoidErrExt<E> for Result<Void, E> {
    fn void_unwrap_err(self) -> E {
        match self {
            Ok(void) => unreachable(void),
            Err(error) => error,
        }
    }
}
