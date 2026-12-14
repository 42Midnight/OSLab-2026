//! PLIC（平台级中断控制器）驱动：服务 UART（IRQ 10）与 VirtIO 块设备（IRQ 1）。
//!
//! QEMU virt 的 PLIC context 按“hart × 特权级”编号：hart0 的 M/S 是 0/1，
//! hart1 的 M/S 是 2/3。本实验只使用 S-mode context，所以 hart `h` 的
//! context 号是 `2h + 1`。每个 context 有独立的使能位、threshold 和
//! claim/complete 寄存器，claim 必须在“当前 hart”的 context 上做。

use core::ptr::{read_volatile, write_volatile};

use crate::arch;

const PLIC: usize = 0x0c00_0000;
pub const UART_IRQ: u32 = 10;
/// VirtIO-MMIO 在 QEMU virt 上固定接 PLIC 的 IRQ 1。
pub const VIRTIO_IRQ: u32 = 1;

/// hart `hart` 的 S-mode context 编号。
fn s_context(hart: usize) -> usize {
    hart * 2 + 1
}

/// S-mode 中断使能位图：每个 context 0x80 字节。
fn enable_address(hart: usize) -> usize {
    PLIC + 0x2000 + s_context(hart) * 0x80
}

/// S-mode context 的寄存器区：`+0` 是 threshold，`+4` 才是 claim/complete。
fn context_base(hart: usize) -> usize {
    PLIC + 0x20_0000 + s_context(hart) * 0x1000
}

/// claim 与 complete 共用同一个寄存器，位置是 context 区偏移 4。
fn claim_address(hart: usize) -> usize {
    context_base(hart) + 4
}

/// 读取寄存器地址对应的 `*mut u32`。
fn reg(address: usize) -> *mut u32 {
    address as *mut u32
}

/// 全局初始化：把两个中断源的优先级设为 1（0 表示屏蔽该中断源）。
pub fn init() {
    unsafe {
        write_volatile(reg(PLIC + UART_IRQ as usize * 4), 1);
        write_volatile(reg(PLIC + VIRTIO_IRQ as usize * 4), 1);
    }
}

/// 初始化当前 hart 的 PLIC context。
///
/// UART 只由 hart 0 处理，避免同一个字符被两个核各取一次；VirtIO 中断
/// 两个核都要使能——根进程可能被调度到任意一个 hart，磁盘完成中断必须
/// 能在它正在等待的那个 hart 上被响应。
pub fn init_hart(hart_id: usize) {
    let mut enables = 1_u32 << VIRTIO_IRQ;
    if hart_id == 0 {
        enables |= 1 << UART_IRQ;
    }
    unsafe {
        write_volatile(reg(enable_address(hart_id)), enables);
        write_volatile(reg(context_base(hart_id)), 0);
    }
}

/// 在当前 hart 的 context 上取走一个待处理中断号；返回 0 表示没有。
pub fn claim() -> u32 {
    unsafe { read_volatile(claim_address(arch::hart_id()) as *const u32) }
}

/// 通知 PLIC 该中断已处理完，允许同一中断源再次上报。
///
/// 必须写回 `claim` 刚取出的那个非零 IRQ，不能写死成某个中断号。
pub fn complete(irq: u32) {
    unsafe { write_volatile(reg(claim_address(arch::hart_id())), irq) };
}
