# 实验报告 Lab 7：磁盘管理

**实验环境**：WSL2（Ubuntu 24.04.3 LTS）· Rust 1.98.0 · `riscv64gc-unknown-none-elf` · QEMU 8.2.2（`-smp 2`，`-device virtio-blk-device`）

## 一、实验目的

给 Lab 6 的多进程内核接上一块真实的 VirtIO 磁盘：用页表映射设备寄存器、用 PLIC 的 IRQ 1 收尾中断，在块缓冲之上实现超级块校验与 inode/数据块位图分配，最后把磁盘操作暴露成 11 个系统调用，使内核和用户进程都能在持久化镜像上安全读写。

## 二、实验内容

- **镜像与布局**：`tools/mkfs.rs` 在宿主生成 8211 块 × 4 KiB 的 `disk.img`（超级块 0、inode 位图 1、inode 区 2–17、数据位图 18、数据区 19–8210）。超级块以 `0x12341234` 为 magic，`SuperBlock::decode/validate` 逐字段校验五段范围与不重叠，布局与总块数由宿主单测固定。
- **VirtIO 驱动**：`src/virtio.rs` 走 legacy MMIO，`QUEUE_PFN` 交出一页对齐的 8 项 virtqueue，请求由 header/data/status 三个描述符串成链，notify 后用 `wfi` 等 used ring 前进；`virtio::interrupt()` 读并 ACK `INTERRUPT_STATUS` 并累加中断计数。内核页表新增 `0x1000_1000` 一页 R|W 映射，`plic::init` 把 IRQ 1 的优先级设为 1，两个 hart 的 S-mode context 都使能该中断；内核 trap 与用户 trap 的外部中断分支都先 claim，再按中断号分派给 UART 或 VirtIO，最后 complete。
- **块缓冲**：8 个 4 KiB 页加 10 项元数据组成 active/inactive 两条双向链表。同一块号在 active 链上唯一命中；`put` 减引用后挂到 inactive 头；复用 inactive 尾槽改块号时**必须重新读盘**；只有 `write` 才下发 `write_block`，`flush_inactive_pages` 释放页，供“写回后重读”的自检使用。
- **文件系统**：`FileSystem::open` 经缓冲区读第 0 块并校验超级块；`alloc_bitmap/free_bitmap` 逐块扫描 0 位（每块只看 `BITS_PER_BLOCK` 位，跨块由剩余位数收敛），置位后立即 `write` 落盘，重复释放返回 `AlreadyFree`；全局块号由 `data_firstblock + index` 换算。宿主 `cargo test --lib` 用假设备覆盖跨位图块边界、持久化、重复释放、坏超级块与缓冲命中统计。
- **系统调用与启动自检**：14–24 共 11 个调用（分配/释放 inode 与数据块、显示位图、get/read/write/put 块、显示缓冲、flush），块号与 inode 先做 `u32::try_from` 越界检查，用户缓冲区全部走 Lab 5 的 `copy_to_user`/`copy_from_user`，句柄在用户态用 `handle+1` 编码以保留 0 为无效值。文件系统放在 `SleepLock` 保护的全局单元里；hart0 在发布根进程之前完成 `VirtioBlock::init → FileSystem::open → 布局打印 → 位图/缓冲自检 → 中断计数断言 → install`，根进程第一次执行磁盘系统调用时不会看到半初始化状态。

## 三、实验结果

`cargo fmt --check`、`cargo test --lib`（10 项宿主单测）、OpenSpec strict 与 `make clean && make check` 全部通过：

```text
lab-7 layout: blocks=8211 inodes=1024 data_start=19
lab-7 bitmap test: PASS
lab-7 buffer read-write test: PASS
lab-7 virtio irq test: PASS count=10
lab-6 fork test: PASS parent_pid=1 child_pid=2
lab-6 sleeplock test: PASS entered=8 max_inside=1 slept_waiters=21
lab-6 preemption test: PASS
lab-6 wait-exit test: PASS pid=3 exit_code=1234
lab-6 sleep-wakeup test: PASS
lab-6 syscall test: PASS
lab-7 bitmap allocation test: PASS
lab-7 persistent read-write test: PASS
lab-7 buffer cache test: PASS
lab-7 user syscall test: PASS
lab-7 check: PASS
```

![Lab 7 make check 输出](images/lab7-1.png)

**图 1**：`make clean && make check` 的完整输出：磁盘布局、位图、VirtIO 中断、缓冲写回四项内核自检，加四项用户态磁盘系统调用自检全部 PASS，Lab 6 的全部回归项一并保留，末行 `lab-7 check: PASS`。

![Lab 7 QEMU 运行](images/lab7-2.png)

**图 2**：`make qemu` 下用户进程经 14–24 号调用分配 inode 与数据块、写入 4096 字节并 flush 后重新读回；同一块两次 `GET_BLOCK` 拿到同一句柄，归还后两类位图归零。
