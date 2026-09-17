// SPDX-License-Identifier: BSD-3-Clause

pub mod fdio_sys {
    pub const V_TYPE_FILE: u32 = 0o100000;
    pub const V_TYPE_DIR: u32 = 0o040000;
    pub const V_IRWXU: u32 = 0o700;
    pub const V_IRUSR: u32 = 0o400;
    pub const V_IWUSR: u32 = 0o200;
    pub const V_IRGRP: u32 = 0o040;
    pub const V_IXGRP: u32 = 0o010;
    pub const V_IROTH: u32 = 0o004;
    pub const V_IXOTH: u32 = 0o001;
}
