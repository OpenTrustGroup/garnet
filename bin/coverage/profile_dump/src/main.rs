// Copyright 2026 Open Trust Group. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Hands the coverage profiles an instrumented rust test binary left in
//! /tmp/llvm-profile to whoever is driving the console.
//!
//! A profile is binary, and the only way off this target is the serial console
//! the HEE shell sits on, so each file is framed and base64 encoded. The frame
//! carries the byte count and a CRC-32 of the decoded bytes, because a console
//! is a lossy thing to send half a megabyte through and a silently truncated
//! profile would show up as missing coverage rather than as an error.
//!
//! `fx coverage` runs this after each test binary; see
//! //build/config/rust/rust_coverage.md.

use std::env;
use std::fs;
use std::io::{self, Write};
use std::path::PathBuf;
use std::process;

const PROFILE_DIR: &str = "/tmp/llvm-profile";
const BASE64_LINE_LEN: usize = 76;

fn usage() -> ! {
    eprintln!("usage: profile_dump [--reset]");
    eprintln!("  --reset  delete the collected profiles instead of printing them");
    process::exit(2);
}

fn main() {
    let mut reset = false;
    for argument in env::args().skip(1) {
        match argument.as_str() {
            "--reset" => reset = true,
            _ => usage(),
        }
    }

    let mut profiles = collect_profiles();
    profiles.sort();

    if reset {
        for profile in &profiles {
            if let Err(error) = fs::remove_file(profile) {
                eprintln!("profile_dump: cannot remove {}: {}", profile.display(), error);
                process::exit(1);
            }
        }
        return;
    }

    if profiles.is_empty() {
        println!("===PROFILE-NONE===");
        return;
    }

    for profile in &profiles {
        let name = profile
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        let contents = match fs::read(profile) {
            Ok(contents) => contents,
            Err(error) => {
                eprintln!("profile_dump: cannot read {}: {}", profile.display(), error);
                process::exit(1);
            }
        };
        if let Err(error) = emit(&name, &contents) {
            eprintln!("profile_dump: cannot write {}: {}", name, error);
            process::exit(1);
        }
        // Drop each profile as it leaves, so a second run does not send it
        // again and a test binary that runs next starts from an empty
        // directory.
        if let Err(error) = fs::remove_file(profile) {
            eprintln!("profile_dump: cannot remove {}: {}", profile.display(), error);
            process::exit(1);
        }
    }
}

fn collect_profiles() -> Vec<PathBuf> {
    let entries = match fs::read_dir(PROFILE_DIR) {
        Ok(entries) => entries,
        // A missing directory means no instrumented test has run, which is not
        // this tool's business to complain about; the empty frame says so.
        Err(_) => return Vec::new(),
    };

    let mut profiles = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().map(|extension| extension == "profraw").unwrap_or(false) {
            profiles.push(path);
        }
    }
    profiles
}

fn emit(name: &str, contents: &[u8]) -> io::Result<()> {
    let stdout = io::stdout();
    let mut out = stdout.lock();
    writeln!(out, "===PROFILE-BEGIN {} {} {:08x}===", name, contents.len(), crc32(contents))?;
    let encoded = base64_encode(contents);
    for line in encoded.as_bytes().chunks(BASE64_LINE_LEN) {
        out.write_all(line)?;
        out.write_all(b"\n")?;
    }
    writeln!(out, "===PROFILE-END===")?;
    out.flush()
}

fn base64_encode(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] =
        b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

    let mut encoded = String::with_capacity((bytes.len() + 2) / 3 * 4);
    for chunk in bytes.chunks(3) {
        let mut group = [0u8; 3];
        group[..chunk.len()].copy_from_slice(chunk);
        let packed = (group[0] as u32) << 16 | (group[1] as u32) << 8 | group[2] as u32;
        encoded.push(ALPHABET[(packed >> 18 & 0x3f) as usize] as char);
        encoded.push(ALPHABET[(packed >> 12 & 0x3f) as usize] as char);
        encoded.push(if chunk.len() > 1 {
            ALPHABET[(packed >> 6 & 0x3f) as usize] as char
        } else {
            '='
        });
        encoded.push(if chunk.len() > 2 {
            ALPHABET[(packed & 0x3f) as usize] as char
        } else {
            '='
        });
    }
    encoded
}

fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = 0xffff_ffffu32;
    for &byte in bytes {
        crc ^= byte as u32;
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xedb8_8320 & mask);
        }
    }
    !crc
}
