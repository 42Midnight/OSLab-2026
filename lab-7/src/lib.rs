//! Lab 7 的磁盘侧公共库：块设备抽象、磁盘布局、块缓冲与文件系统。
//!
//! 这个 crate 同时被内核二进制（`lab1-rcore`）和宿主上的单元测试使用：
//! 内核里它跑在 `no_std` 下，`cargo test --lib` 时再引入标准库。

#![no_std]

#[cfg(test)]
extern crate std;

pub mod block;
pub mod buffer;
pub mod fs;
pub mod layout;
