// SPDX-License-Identifier: BSD-3-Clause

// Copyright 2026 Open Trust Group. All rights reserved.

use std::fmt;

pub trait Itertools: Iterator + Sized {
    fn join(self, separator: &str) -> String
    where
        Self::Item: fmt::Display,
    {
        let mut output = String::new();
        for item in self {
            if !output.is_empty() {
                output.push_str(separator);
            }
            output.push_str(&item.to_string());
        }
        output
    }

    fn format(self, separator: &str) -> Format
    where
        Self::Item: fmt::Display,
    {
        Format { output: self.join(separator) }
    }
}

impl<I: Iterator> Itertools for I {}

pub struct Format {
    output: String,
}

impl fmt::Display for Format {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.output)
    }
}
