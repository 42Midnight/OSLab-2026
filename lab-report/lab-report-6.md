# 实验报告 Lab 6：进程调度与生命周期

**实验环境**：WSL2（Ubuntu 24.04.3 LTS）· Rust 1.98.0 · `riscv64gc-unknown-none-elf` · QEMU 8.2.2（`-smp 2`）

## 一、实验目的

把 Lab 5 的单个用户进程扩展成固定容量的多进程系统：用一张受锁保护的进程表管理 32 个槽位，实现循环扫描调度、时钟抢占、`fork/exit/wait` 生命周期、条件睡眠唤醒和睡眠锁。双 hart 上必须保证同一个进程不会被两个 CPU 同时执行，槽位、内核栈、页表、mmap 节点在申请、复制、回收各条失败路径上都不能泄漏。

## 二、实验内容

- **进程表与内核栈**：`ProcessSlot` 保存 `pid/state/parent/exit_code/sleep_channel/wake_pending`，状态机沿用 `Unused → Embryo → Runnable → Running → Sleeping/Zombie → Unused`，并用 `SwitchingRunnable/SwitchingSleep/SwitchingZombie` 表示“旧 hart 还没收尾”的过渡态。所有关于调度资格和父子关系的读写都在 `TABLE_LOCK` 内完成；地址空间的建立与销毁放在锁外，因为此时进程一定不可被调度。32 个槽位各有 128 KiB 静态内核栈（`#[repr(align(4096))]`），PID 来自全局计数器、回收后不复用。
- **每 hart 当前进程与 trap context 改造**：`scheduler::CURRENT_SLOT[hart]` 取代 Lab 5 的全局 `CURRENT`，`process::current()` 变成“先问本 hart 当前槽位、再取该槽的 `UserProcess`”。Lab 5 用内核页表里唯一一处固定映射 `TRAP_CONTEXT` 传现场，多进程下必然冲突，因此删掉该映射并把 `UserTrapContext` 从 37 字扩到 39 字：新增 `trap_ctx_pa`（现场页物理地址，`user_vector` 用它作为 `a0` 交给内核）和 `kernel_tp`（`trap_return` 每轮写入 hart id，`user_vector` 在进入内核后恢复 `tp`）。用户 trap 入口第一次执行就把 `stvec` 换回内核向量，`trap_return` 再换回 trampoline，避免内核态被时钟打断时误入用户入口。
- **循环扫描调度**：每个 hart 有独立的调度器 `TaskContext` 和扫描游标，`scheduler()` 从游标处轮转全表，只挑 `Runnable`，持表锁改成 `Running` 后 `__switch` 过去；进程让出后回到本 hart 的调度器，`finish_switch` 把过渡态落定为 `Runnable/Sleeping/Zombie`。没有可运行进程时才开中断 `wfi`。绝不做 A→B 的直接切换。
- **时钟抢占**：M 模式时钟只清 `mtip`、装下一拍并置 SSIP；S 态内核路径 `timer::update` 增加 tick（仅 hart 0）、唤醒定时睡眠通道，再清 SSIP。进入用户态后的每个 tick 都会走 `on_user_timer`→`yield_now()`，把当前进程改回 `Runnable` 再 `sched`，于是两条 hart 上的进程都能被按 10 ms 的时间片轮转。
- **fork**：`clone_for_fork` 遍历父进程页表叶子，除共享只读 trampoline 外每页申请新帧并复制 4 KiB，trap context 页也作为私有页转移，同时深复制 mmap 链表；子进程的 `a0` 被写成 0、`kernel_sp` 指向自己的内核栈、`TaskContext.ra` 指向首次返回用户态的入口，父进程拿到子 PID。任一步失败都由 `ForkParts` 逐项回滚，槽位退回 `Unused`，父进程状态不变。
- **exit 与 wait**：`exit_current` 拒绝根进程退出，把直接子进程重挂到根进程，记录退出码、唤醒父进程，置 `SwitchingZombie` 后 `sched`，永不返回，也不释放自己的内核栈；`wait_current` 只扫描 `parent == 当前槽位` 的进程，先 `copy_to_user` 退出码（写失败就不回收），再 `free` 释放页表、数据帧与 mmap 节点并返回 PID；有子进程但都不是僵尸时睡眠等待，没有子进程返回 -1。
- **睡眠唤醒与睡眠锁**：`sleep_guarded(channel, guard)` 在表锁内登记 channel、放开条件锁、置 `SwitchingSleep`、放开表锁再 `sched`，这样“登记等待”和“清标志+唤醒”不会互相漏掉；唤醒若落在切换完成之前，由 `wake_pending` 在 `finish_switch` 里直接改回 `Runnable`。定时睡眠用 ticks 的稳定地址当通道，并用 `checked_add` 防溢出。睡眠锁用持有者 PID 校验身份、用 `while` 重试而不是 `if`，释放时唤醒整条通道；持锁期间睡 2 个 tick，让竞争真实发生。
- **系统调用与自检**：实现 `print_str/print_int/getpid/fork/wait/exit/sleep`（7～13 号）。由于各进程地址空间私有，用户态没有共享内存可以保护，故增加 14 号 `SYS_LOCK_TEST` 让多个进程抢同一把内核睡眠锁。内核侧在启动阶段并发跑进程表与调度器自检，用户侧用“根进程 + 两次 fork + 孙进程”的四条执行流验证抢占、fork、wait 与睡眠唤醒。

## 三、实验结果

`make clean && make check` 在双 hart QEMU 上完整通过：

```text
lab-6 process-table test: PASS
lab-6 scheduler test: PASS
lab-6 root process: pid=1 entry=0x1000 segments=3 heap_base=0x3020 heap_top=0x3020 user_sp=0x40000000 stack_pages=1 pages=4
proczero: hello world!
lab-6 fork test: PASS parent_pid=1 child_pid=2 roots=Some(556985)/Some(556969)
child: inherited stack/heap ok
lab-6 preemption test: PASS
lab-6 sleeplock test: PASS entered=8 max_inside=1 slept_waiters=7
lab-6 wait-exit test: PASS pid=3 exit_code=1234
grandchild: slept 30 ticks
child: wait returned 4 code 1234
lab-6 sleep-wakeup test: PASS
proczero: lab-6 syscall test: PASS
lab-6 check: PASS
```

静态检查：`cargo fmt --check`（内核与 `user/`）无差异，`rg -n TODO src user/src` 无输出，`make disasm` 通过，OpenSpec strict 校验 7 个规格全部通过；`user_vector` 在 `0x80001000`、`user_restore` 在 `0x8000106a`，两者同页且页内含 `sret`。

![Lab 6 make check 输出](images/lab6-1.png)

**图 1**：`make clean && make check` 的完整输出，进程表、调度器、抢占、fork、wait-exit、睡眠唤醒、睡眠锁与系统调用八项全部 PASS，末行 `lab-6 check: PASS`。

![Lab 6 双 hart QEMU 运行](images/lab6-2.png)

**图 2**：`make qemu` 下四条执行流在两个 hart 上被时钟抢占轮转，父进程回收两个子进程并得到退出码 1234。
