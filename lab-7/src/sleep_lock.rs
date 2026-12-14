//! 睡眠锁：临界区里允许睡眠，等待者不空转，而是登记条件后让出 CPU。
//!
//! 与自旋锁的区别：自旋锁的临界区里不能睡眠（会拿不到锁的 hart 一直空转），
//! 而这里等待者进入 `Sleeping`，把 CPU 交给别的进程。

use core::{
    cell::UnsafeCell,
    sync::atomic::{AtomicUsize, Ordering},
};

use crate::{process, process_table, sync::SpinLock};

struct SleepLockState {
    locked: bool,
    owner_pid: usize,
}

pub struct SleepLock {
    guard: SpinLock,
    state: UnsafeCell<SleepLockState>,
    /// 因为竞争而睡眠的次数，用来证明等待路径真的被走到过。
    contended: AtomicUsize,
}

unsafe impl Sync for SleepLock {}

impl SleepLock {
    pub const fn new() -> Self {
        Self {
            guard: SpinLock::new(),
            state: UnsafeCell::new(SleepLockState {
                locked: false,
                owner_pid: 0,
            }),
            contended: AtomicUsize::new(0),
        }
    }

    /// 等待通道就是这把锁自身的地址：每把睡眠锁天然有独立的等待队列。
    fn channel(&self) -> usize {
        self as *const Self as usize
    }

    /// 获取锁。竞争失败时按锁地址睡眠，醒来后必须重新检查而不是直接进入。
    pub fn acquire(&self) {
        loop {
            let guard = self.guard.lock();
            // Safety：内部状态由 `guard` 保护。
            let state = unsafe { &mut *self.state.get() };
            if !state.locked {
                state.locked = true;
                state.owner_pid = current_pid();
                return;
            }
            self.contended.fetch_add(1, Ordering::AcqRel);
            // `sleep_guarded` 会先拿表锁、再放开 `guard`，保证“登记等待 + 让出 CPU”
            // 与 `release` 的“清标志 + 唤醒”不会互相漏掉对方。
            process_table::sleep_guarded(self.channel(), guard);
        }
    }

    /// 释放锁：校验持有者身份，然后唤醒所有在本锁通道上等待的进程。
    pub fn release(&self) {
        let pid = current_pid();
        let guard = self.guard.lock();
        // Safety：内部状态由 `guard` 保护。
        let owner_pid = unsafe { (*self.state.get()).owner_pid };
        {
            let state = unsafe { &mut *self.state.get() };
            let valid = state.locked && state.owner_pid == pid;
            if valid {
                state.locked = false;
                state.owner_pid = 0;
            }
            drop(guard);
            if !valid {
                println!(
                    "lab-6 sleep lock: release by a non-owner pid={} owner={}",
                    pid, owner_pid
                );
                return;
            }
        }
        process_table::wakeup(self.channel());
    }

    /// 当前进程是否持有这把锁。
    #[allow(dead_code)]
    pub fn holding(&self) -> bool {
        let pid = current_pid();
        let _guard = self.guard.lock();
        // Safety：内部状态由 `guard` 保护。
        let state = unsafe { &*self.state.get() };
        state.locked && state.owner_pid == pid
    }

    /// 因为竞争而睡眠的累计次数。
    pub fn contended(&self) -> usize {
        self.contended.load(Ordering::Acquire)
    }
}

fn current_pid() -> usize {
    match process::current() {
        Some(process) => process.pid(),
        None => 0,
    }
}
