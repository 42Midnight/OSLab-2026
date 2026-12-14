//! 循环扫描调度器：每个 hart 一个调度上下文，每个槽位一块私有内核栈。
//!
//! 关键约束：
//!
//! - 调度器永不返回，进程只能通过 [`sched`] 或 [`yield_now`] 回到调度器；
//! - 绝不从进程 A 直接切到进程 B：中间一定经过本 hart 的调度上下文；
//! - 状态改写全部由 [`crate::process_table`] 在表锁内完成，调度器只负责切换。

use crate::{arch, process_table, task_context::TaskContext};

/// 机器 hart 数；本实验固定双核。
pub const NCPU: usize = 2;

unsafe extern "C" {
    fn __switch(current: *mut TaskContext, next: *const TaskContext);
}

/// 每个 hart 正在运行的槽位；`usize::MAX` 表示当前在调度器里。
static mut CURRENT_SLOT: [usize; NCPU] = [usize::MAX; NCPU];

/// 每个 hart 自己的调度上下文，是 `__switch` 的保存点。
static mut SCHED_CONTEXT: [TaskContext; NCPU] = [const { TaskContext::zero() }; NCPU];

fn hart_index() -> usize {
    let hart = arch::hart_id();
    if hart < NCPU {
        hart
    } else {
        0
    }
}

fn current_ptr(hart: usize) -> *mut usize {
    unsafe { (core::ptr::addr_of_mut!(CURRENT_SLOT) as *mut usize).add(hart) }
}

fn sched_context_ptr(hart: usize) -> *mut TaskContext {
    unsafe { (core::ptr::addr_of_mut!(SCHED_CONTEXT) as *mut TaskContext).add(hart) }
}

/// 本 hart 正在运行的槽位；在调度器里时返回 `None`。
pub fn current_slot() -> Option<usize> {
    let slot = unsafe { *current_ptr(hart_index()) };
    if slot == usize::MAX {
        None
    } else {
        Some(slot)
    }
}

/// 调度器主循环：永不返回。
pub fn scheduler() -> ! {
    let hart = hart_index();
    loop {
        match process_table::pick_next(hart) {
            Some(slot) => {
                // 只有在“真正要切走”的瞬间才清中断，避免扫描阶段被反复打断。
                arch::disable_interrupts();
                let next = process_table::task_context_ptr(slot) as *const TaskContext;
                unsafe {
                    *current_ptr(hart) = slot;
                    __switch(sched_context_ptr(hart), next);
                }
                // 进程通过 sched()/yield_now 回到这里：先把它让出 CPU 的收尾做完，
                // 再回到扫描循环。此刻它已经不再占用本 hart。
                let previous = unsafe { *current_ptr(hart) };
                if previous != usize::MAX {
                    process_table::finish_switch(previous);
                    unsafe { *current_ptr(hart) = usize::MAX };
                }
                arch::disable_interrupts();
            }
            None => {
                // 没有可运行进程：开中断等下一次时钟，避免两个 hart 空转抢总线。
                unsafe { *current_ptr(hart) = usize::MAX };
                arch::enable_interrupts();
                arch::wait_for_interrupt();
                arch::disable_interrupts();
            }
        }
    }
}

/// 主动切回本 hart 的调度器；重新被选中后从这里继续。
pub fn sched() {
    let hart = hart_index();
    let slot = match current_slot() {
        Some(slot) => slot,
        None => return,
    };
    arch::disable_interrupts();
    unsafe {
        __switch(
            process_table::task_context_ptr(slot),
            sched_context_ptr(hart) as *const TaskContext,
        );
    }
    // 重新被调度：调度器已经把状态置为 Running，并把 CURRENT_SLOT 指回本进程。
    arch::disable_interrupts();
}

/// 让出 CPU：状态回到 `Runnable` 后切回调度器。
///
/// 没有别的可运行进程时直接返回，省掉一次没有意义的上下文切换。
pub fn yield_now() {
    let hart = hart_index();
    let slot = match current_slot() {
        Some(slot) => slot,
        None => return,
    };
    if !process_table::mark_switching_runnable(slot) {
        return;
    }
    arch::disable_interrupts();
    unsafe {
        __switch(
            process_table::task_context_ptr(slot),
            sched_context_ptr(hart) as *const TaskContext,
        );
    }
    arch::disable_interrupts();
}

/// 用户态时钟中断：更新 tick（顺带唤醒定时睡眠者），然后抢占当前进程。
pub fn on_user_timer() {
    let hart = hart_index();
    let slot = current_slot();
    crate::timer::update(hart);
    if let Some(slot) = slot {
        crate::lab6_test::note_user_preemption(slot, hart);
    }
    yield_now();
}
