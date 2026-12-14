//! 系统调用 ABI：从 TrapContext 读取 a0..a7，并把返回值写回 a0。
//!
//! 所有参数都来自不可信的用户态。这里只做协议层分派，地址校验、页表修改和
//! 资源回收分别由 `user_access`、`user_vm`、`mmap` 与 `process_table` 完成。

use core::sync::atomic::{AtomicUsize, Ordering};

use crate::{
    disk_syscall, lab6_test, mmap, process, process_table, sleep_lock::SleepLock, timer,
    trap_user::UserTrapContext, user_access, user_vm,
};

// Lab 5 遗留的通用系统调用：本实验继续保留，行为不变。
pub const SYS_COPYOUT: usize = 1;
pub const SYS_COPYIN: usize = 2;
pub const SYS_COPYINSTR: usize = 3;
pub const SYS_BRK: usize = 4;
pub const SYS_MMAP: usize = 5;
pub const SYS_MUNMAP: usize = 6;

// Lab 6 新增：进程生命周期与调度相关。
pub const SYS_PRINT_STR: usize = 7;
pub const SYS_PRINT_INT: usize = 8;
pub const SYS_GETPID: usize = 9;
pub const SYS_FORK: usize = 10;
pub const SYS_WAIT: usize = 11;
pub const SYS_EXIT: usize = 12;
pub const SYS_SLEEP: usize = 13;
/// 自检专用：进程之间没有共享内存，只能借内核里的同一把睡眠锁制造真实竞争。
///
/// Lab 7 把 14–24 划给磁盘系统调用，原来的锁自检顺延到 25；它不再是验收路径，
/// 保留下来是为了在手工实验时仍能单独验证睡眠锁。
pub const SYS_LOCK_TEST: usize = 25;

/// 从 `a7` 取系统调用号，从 `a0`/`a1` 取参数，返回值写入 `a0`。
pub fn dispatch(context: &mut UserTrapContext) -> isize {
    let number = context.x[17];
    let a0 = context.x[10];
    let a1 = context.x[11];

    let result = match number {
        SYS_COPYOUT => sys_copyout(a0),
        SYS_COPYIN => sys_copyin(a0, a1),
        SYS_COPYINSTR => sys_copyinstr(a0),
        SYS_BRK => sys_brk(a0),
        SYS_MMAP => sys_mmap(a0, a1),
        SYS_MUNMAP => sys_munmap(a0, a1),
        SYS_PRINT_STR => sys_print_str(a0),
        SYS_PRINT_INT => sys_print_int(a0 as i32),
        SYS_GETPID => sys_getpid(),
        SYS_FORK => sys_fork(),
        SYS_WAIT => sys_wait(a0),
        SYS_EXIT => sys_exit(a0 as i32),
        SYS_SLEEP => sys_sleep(a0),
        // Lab 7：14–24 是磁盘系统调用，统一由 disk_syscall 处理。
        disk_syscall::SYS_ALLOC_BLOCK..=disk_syscall::SYS_FLUSH_BUFFER => {
            disk_syscall::dispatch(number, a0, a1)
        }
        SYS_LOCK_TEST => sys_lock_test(),
        // 未知编号只返回错误，不能 panic，也不能把内核地址暴露给用户。
        _ => -1,
    };
    context.x[10] = result as usize;
    result
}

// ------------------------------------------------------------ Lab 5 兼容部分

fn sys_copyout(user_addr: usize) -> isize {
    let values = [1u32, 2, 3, 4, 5];
    let mut bytes = [0u8; 20];
    for (index, value) in values.iter().enumerate() {
        bytes[index * 4..index * 4 + 4].copy_from_slice(&value.to_le_bytes());
    }
    match user_access::copy_to_user(user_addr, &bytes) {
        Ok(()) => 0,
        Err(_) => -1,
    }
}

fn sys_copyin(user_addr: usize, count: usize) -> isize {
    if count == 0 || count > 16 {
        return -1;
    }
    let bytes = match count.checked_mul(4) {
        Some(bytes) => bytes,
        None => return -1,
    };
    let mut buffer = [0u8; 64];
    if user_access::copy_from_user(user_addr, &mut buffer[..bytes]).is_err() {
        return -1;
    }
    count as isize
}

fn sys_copyinstr(user_addr: usize) -> isize {
    let mut buffer = [0u8; 64];
    match user_access::copy_string_from_user(user_addr, &mut buffer) {
        Ok(length) => length as isize,
        Err(_) => -1,
    }
}

fn sys_brk(new_top: usize) -> isize {
    match user_vm::set_brk(new_top) {
        Ok(top) => top as isize,
        Err(_) => -1,
    }
}

fn sys_mmap(begin: usize, len: usize) -> isize {
    match mmap::map(begin, len) {
        Ok(address) => address as isize,
        Err(_) => -1,
    }
}

fn sys_munmap(begin: usize, len: usize) -> isize {
    match mmap::unmap(begin, len) {
        Ok(()) => 0,
        Err(_) => -1,
    }
}

// ------------------------------------------------------------ Lab 6 进程相关

/// 打印锁：把用户态输出也变成一次真实的睡眠锁临界区。
///
/// 多个进程会同时写同一块 UART，字符可能交错；这里用睡眠锁串行化。持锁期间
/// 主动睡一个 tick，保证其它进程来抢锁时走睡眠路径而不是忙等，因此这条路径
/// 同时为 Lab 6 的睡眠锁回归提供跨进程证据（`inside` 永远不应超过 1）。
static PRINT_LOCK: SleepLock = SleepLock::new();
static PRINT_INSIDE: AtomicUsize = AtomicUsize::new(0);
static PRINT_MAX_INSIDE: AtomicUsize = AtomicUsize::new(0);
static PRINT_ENTERED: AtomicUsize = AtomicUsize::new(0);

/// 打印用户态缓冲区里的字符串；用户指针必须逐页校验后才复制。
fn sys_print_str(user_addr: usize) -> isize {
    let mut buffer = [0u8; 256];
    let length = match user_access::copy_string_from_user(user_addr, &mut buffer) {
        Ok(length) => length,
        Err(_) => return -1,
    };
    let text = match core::str::from_utf8(&buffer[..length]) {
        Ok(text) => text,
        Err(_) => return -1,
    };

    PRINT_LOCK.acquire();
    let inside = PRINT_INSIDE.fetch_add(1, Ordering::AcqRel) + 1;
    PRINT_MAX_INSIDE.fetch_max(inside, Ordering::AcqRel);
    PRINT_ENTERED.fetch_add(1, Ordering::AcqRel);
    print!("{}", text);
    // 持锁睡到下一个 tick：等待者会在这段时间里进入睡眠，而不是自旋。
    process_table::sleep(timer::ticks_address());
    PRINT_INSIDE.fetch_sub(1, Ordering::AcqRel);
    PRINT_LOCK.release();

    lab6_test::note_sleeplock(
        PRINT_MAX_INSIDE.load(Ordering::Acquire),
        PRINT_ENTERED.load(Ordering::Acquire),
        PRINT_LOCK.contended(),
    );
    // 用户态把 0 当作成功（负值才是错误），字符串长度不外传。
    0
}

/// 十进制打印一个整数，供用户态拼接测试输出。
fn sys_print_int(value: i32) -> isize {
    print!("{}", value);
    1
}

fn sys_getpid() -> isize {
    match process::current() {
        Some(current) => current.pid() as isize,
        None => -1,
    }
}

fn sys_fork() -> isize {
    match process_table::fork_current() {
        Ok(slot) => process_table::pid_of(slot) as isize,
        Err(_) => -1,
    }
}

fn sys_wait(exit_code_addr: usize) -> isize {
    process_table::wait_current(exit_code_addr)
}

fn sys_exit(code: i32) -> isize {
    // 只有根进程会被拒绝；合法退出不会再回到用户态。
    process_table::exit_current(code);
    -1
}

/// 定时睡眠：以全局 tick 计数为等待通道，`sleep(0)` 立即返回。
fn sys_sleep(ticks: usize) -> isize {
    if ticks == 0 {
        return 0;
    }
    let start = timer::ticks();
    let deadline = match start.checked_add(ticks) {
        Some(deadline) => deadline,
        // 溢出时按“睡到计数回绕”处理太危险，直接拒绝。
        None => return -1,
    };
    while timer::ticks() < deadline {
        process_table::sleep(timer::ticks_address());
    }
    let elapsed = timer::ticks().saturating_sub(start);
    lab6_test::note_timed_sleep(elapsed, ticks);
    // 成功统一返回 0（用户态按“负值才是错误”判断）；实际睡了多久只用于自检。
    0
}

static TEST_LOCK: SleepLock = SleepLock::new();
static LOCK_INSIDE: AtomicUsize = AtomicUsize::new(0);
static LOCK_MAX_INSIDE: AtomicUsize = AtomicUsize::new(0);
static LOCK_ENTERED: AtomicUsize = AtomicUsize::new(0);

/// 睡眠锁自检：持锁睡两个 tick。
///
/// 如果锁没有生效，另一个进程会同时进入临界区，`LOCK_MAX_INSIDE` 就会被顶到 2；
/// 等待者走的是睡眠路径而不是自旋，所以睡眠锁的争用次数也会大于 0。
fn sys_lock_test() -> isize {
    TEST_LOCK.acquire();

    let inside = LOCK_INSIDE.fetch_add(1, Ordering::AcqRel) + 1;
    LOCK_MAX_INSIDE.fetch_max(inside, Ordering::AcqRel);
    LOCK_ENTERED.fetch_add(1, Ordering::AcqRel);

    // 持锁睡眠：这段时间足够别的进程来抢锁并进入等待。
    let start = timer::ticks();
    let deadline = start.saturating_add(2);
    while timer::ticks() < deadline {
        process_table::sleep(timer::ticks_address());
    }

    LOCK_INSIDE.fetch_sub(1, Ordering::AcqRel);
    TEST_LOCK.release();

    let entered = LOCK_ENTERED.load(Ordering::Acquire);
    lab6_test::note_sleeplock(
        LOCK_MAX_INSIDE.load(Ordering::Acquire),
        entered,
        TEST_LOCK.contended(),
    );
    entered as isize
}
