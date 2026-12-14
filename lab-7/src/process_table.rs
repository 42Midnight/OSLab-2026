//! 固定进程表：槽位、PID、状态机，以及 fork / exit / wait / sleep / wakeup 的核心逻辑。
//!
//! 表的每一项都是一个槽位；槽位持有进程的地址空间、私有内核栈和调度上下文。
//! 只有 `state`、`parent`、`exit_code`、`sleep_channel` 这类会被其他 hart 观察的
//! 字段才需要 `TABLE_LOCK` 保护，地址空间本身只在进程不可调度时被创建或销毁。

use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use crate::{
    process::UserProcess,
    scheduler,
    sync::{SpinLock, SpinLockGuard},
    task_context::TaskContext,
    user_access,
};

/// 槽位数量：与讲义一致，固定为 32。
pub const NPROC: usize = 32;
/// 每个槽位私有内核栈的大小：128 KiB。
pub const KERNEL_STACK_SIZE: usize = 128 * 1024;
/// 根进程固定使用槽位 0。
pub const ROOT_SLOT: usize = 0;
/// 进程状态机。
///
/// `Switching*` 是过渡态：旧 hart 已经把状态写进表，但还没有真正切走。
/// 这样别的 hart 在这些瞬间不会把同一个进程再调度一次。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ProcessState {
    Unused,
    Embryo,
    Runnable,
    Running,
    SwitchingRunnable,
    SwitchingSleep,
    Sleeping,
    SwitchingZombie,
    Zombie,
    Reaping,
}

impl ProcessState {
    /// 公开给自检使用，便于在报告里说明“可调度”集合。
    #[allow(dead_code)]
    pub const fn is_schedulable(self) -> bool {
        matches!(self, ProcessState::Runnable | ProcessState::Running)
    }
}

pub struct ProcessSlot {
    pub pid: usize,
    pub state: ProcessState,
    pub parent: Option<usize>,
    pub exit_code: i32,
    pub sleep_channel: Option<usize>,
    pub wake_pending: bool,
    pub process: Option<UserProcess>,
}

impl ProcessSlot {
    const EMPTY: Self = Self {
        pid: 0,
        state: ProcessState::Unused,
        parent: None,
        exit_code: 0,
        sleep_channel: None,
        wake_pending: false,
        process: None,
    };
}

/// 每个槽位一块 128 KiB、页对齐的内核栈。
#[repr(align(4096))]
#[allow(dead_code)]
struct KernelStack([u8; KERNEL_STACK_SIZE]);

static mut KERNEL_STACKS: [KernelStack; NPROC] =
    [const { KernelStack([0; KERNEL_STACK_SIZE]) }; NPROC];

static mut SLOTS: [ProcessSlot; NPROC] = [const { ProcessSlot::EMPTY }; NPROC];
static TABLE_LOCK: SpinLock = SpinLock::new();

/// 表是否已经初始化：时钟中断可能在自检之前就来，必须先挡住。
static TABLE_READY: AtomicBool = AtomicBool::new(false);
static NEXT_PID: AtomicUsize = AtomicUsize::new(1);
/// 每个 hart 的轮转游标：下一次扫描从这个槽位开始，避免总让 0 号槽位独占。
static mut CURSOR: [usize; scheduler::NCPU] = [0; scheduler::NCPU];

/// 槽位 `slot` 的内核栈顶（16 字节对齐，满足 RISC-V ABI）。
pub fn kernel_stack_top(slot: usize) -> usize {
    assert!(slot < NPROC, "kernel_stack_top: slot out of range");
    let base =
        unsafe { (core::ptr::addr_of!(KERNEL_STACKS) as *const u8).add(slot * KERNEL_STACK_SIZE) }
            as usize;
    (base + KERNEL_STACK_SIZE) & !0xf
}

fn slot_ptr(slot: usize) -> *mut ProcessSlot {
    unsafe { (core::ptr::addr_of_mut!(SLOTS) as *mut ProcessSlot).add(slot) }
}

/// # Safety
/// 调用者必须持有表锁，或者独占该槽位（自检和正在运行该进程的 hart）。
unsafe fn slot_mut(slot: usize) -> &'static mut ProcessSlot {
    unsafe { &mut *slot_ptr(slot) }
}

fn cursor_ptr(hart: usize) -> *mut usize {
    unsafe { (core::ptr::addr_of_mut!(CURSOR) as *mut usize).add(hart) }
}

/// 初始化表：所有槽位回到 `Unused`，PID 从 1 开始。
pub fn init() {
    let _guard = TABLE_LOCK.lock();
    for slot in 0..NPROC {
        let entry = unsafe { slot_mut(slot) };
        assert!(
            entry.process.is_none(),
            "process_table::init: slot {} still owns an address space",
            slot
        );
        *entry = ProcessSlot::EMPTY;
    }
    NEXT_PID.store(1, Ordering::Release);
    TABLE_READY.store(true, Ordering::Release);
}

/// 自检收尾：表已清空后把 PID 分配器拨回 1，让根进程拿到 PID 1。
pub fn reset_pid() -> Result<(), &'static str> {
    let _guard = TABLE_LOCK.lock();
    for slot in 0..NPROC {
        if unsafe { slot_mut(slot) }.state != ProcessState::Unused {
            return Err("process_table: reset_pid requires an empty table");
        }
    }
    NEXT_PID.store(1, Ordering::Release);
    Ok(())
}

/// 分配一个空槽位并占住它；返回槽位号，失败时表已满。
pub fn alloc() -> Result<usize, &'static str> {
    let _guard = TABLE_LOCK.lock();
    for slot in 0..NPROC {
        let entry = unsafe { slot_mut(slot) };
        if entry.state != ProcessState::Unused {
            continue;
        }
        if entry.process.is_some() {
            return Err("process_table: a free slot still owns an address space");
        }
        entry.pid = NEXT_PID.fetch_add(1, Ordering::AcqRel);
        entry.parent = None;
        entry.exit_code = 0;
        entry.sleep_channel = None;
        entry.wake_pending = false;
        entry.state = ProcessState::Embryo;
        return Ok(slot);
    }
    Err("process_table: no free slot")
}

/// 把刚构造好的地址空间放进 `Embryo` 槽位。此时还没有别的 hart 能看到它。
pub fn install(slot: usize, process: UserProcess) -> Result<(), &'static str> {
    if slot >= NPROC {
        return Err("process_table: slot out of range");
    }
    let entry = unsafe { slot_mut(slot) };
    if entry.state != ProcessState::Embryo {
        return Err("process_table: install expects an Embryo slot");
    }
    if entry.process.is_some() {
        return Err("process_table: slot already owns an address space");
    }
    entry.process = Some(process);
    Ok(())
}

/// 发布槽位：写入父进程并置为 `Runnable`，从此它可能被任意 hart 选中。
pub fn publish(slot: usize, parent: Option<usize>) -> Result<(), &'static str> {
    if slot >= NPROC {
        return Err("process_table: slot out of range");
    }
    let _guard = TABLE_LOCK.lock();
    let entry = unsafe { slot_mut(slot) };
    if entry.state != ProcessState::Embryo {
        return Err("process_table: publish expects an Embryo slot");
    }
    entry.parent = parent;
    entry.state = ProcessState::Runnable;
    Ok(())
}

/// 回收槽位：销毁地址空间（归还叶子帧、页表帧和 mmap 节点）并清空表项。
pub fn free(slot: usize) -> Result<(), &'static str> {
    if slot >= NPROC {
        return Err("process_table: slot out of range");
    }
    if scheduler::current_slot() == Some(slot) {
        return Err("process_table: cannot reap the running process");
    }

    // 第一步：在锁内把槽位钉成 Reaping，并把地址空间的所有权取出来。
    let process = {
        let _guard = TABLE_LOCK.lock();
        let entry = unsafe { slot_mut(slot) };
        match entry.state {
            ProcessState::Zombie | ProcessState::Embryo => {}
            ProcessState::Unused => return Err("process_table: slot is already free"),
            _ => return Err("process_table: slot is still schedulable"),
        }
        entry.state = ProcessState::Reaping;
        entry.process.take()
    };
    // 第二步：在锁外释放地址空间，避免长时间持锁拖慢其他 hart。
    drop(process);

    // 第三步：清空表项，槽位重新可用。
    let _guard = TABLE_LOCK.lock();
    let entry = unsafe { slot_mut(slot) };
    *entry = ProcessSlot::EMPTY;
    Ok(())
}

/// 仅供内核自检：丢弃一个还没有地址空间的槽位。
pub fn discard_test_slot(slot: usize) -> Result<(), &'static str> {
    if slot >= NPROC {
        return Err("process_table: slot out of range");
    }
    let _guard = TABLE_LOCK.lock();
    let entry = unsafe { slot_mut(slot) };
    if entry.process.is_some() {
        return Err("process_table: the slot still owns an address space");
    }
    if entry.state == ProcessState::Unused {
        return Err("process_table: slot is already free");
    }
    *entry = ProcessSlot::EMPTY;
    Ok(())
}

/// 槽位的地址空间；调用者负责保证不会并发销毁同一个槽位。
pub fn process_mut(slot: usize) -> Option<&'static mut UserProcess> {
    if slot >= NPROC {
        return None;
    }
    unsafe { slot_mut(slot) }.process.as_mut()
}

/// 槽位的内核调度上下文指针，直接交给 `__switch`。
pub fn task_context_ptr(slot: usize) -> *mut TaskContext {
    match process_mut(slot) {
        Some(process) => process.task_context_mut() as *mut TaskContext,
        None => core::ptr::null_mut(),
    }
}

/// 槽位的 trap context 物理地址（内核恒等映射，可直接当指针用）。
#[allow(dead_code)]
pub fn trap_context_pa(slot: usize) -> Option<usize> {
    process_mut(slot).map(|process| process.trap_context_pa())
}

/// 槽位当前登记的 PID。
pub fn pid_of(slot: usize) -> usize {
    if slot >= NPROC {
        return 0;
    }
    unsafe { slot_mut(slot) }.pid
}

/// 槽位当前的状态。
#[allow(dead_code)]
pub fn state_of(slot: usize) -> ProcessState {
    if slot >= NPROC {
        return ProcessState::Unused;
    }
    unsafe { slot_mut(slot) }.state
}

/// 自检用的状态快照。
pub fn snapshot(slot: usize) -> (ProcessState, usize) {
    let _guard = TABLE_LOCK.lock();
    let entry = unsafe { slot_mut(slot) };
    (entry.state, entry.pid)
}

/// 轮转扫描：从本 hart 的游标开始找一个 `Runnable` 槽位，并把它置为 `Running`。
///
/// 选择与状态改写必须在同一把锁内完成，否则两个 hart 可能同时选中同一进程。
pub fn pick_next(hart: usize) -> Option<usize> {
    if hart >= scheduler::NCPU {
        return None;
    }
    let _guard = TABLE_LOCK.lock();
    let start = unsafe { *cursor_ptr(hart) } % NPROC;
    for step in 0..NPROC {
        let slot = (start + step) % NPROC;
        let entry = unsafe { slot_mut(slot) };
        if entry.state != ProcessState::Runnable {
            continue;
        }
        entry.state = ProcessState::Running;
        unsafe { *cursor_ptr(hart) = (slot + 1) % NPROC };
        return Some(slot);
    }
    None
}

/// 进程让出 CPU 后、调度器重新获得控制权时调用：把过渡态收尾成稳定状态。
pub fn finish_switch(slot: usize) {
    if slot >= NPROC {
        return;
    }
    let _guard = TABLE_LOCK.lock();
    let entry = unsafe { slot_mut(slot) };
    match entry.state {
        ProcessState::SwitchingRunnable => entry.state = ProcessState::Runnable,
        ProcessState::SwitchingSleep => {
            if entry.wake_pending {
                // 唤醒在切换完成之前就到了：直接回到可调度状态，不丢事件。
                entry.wake_pending = false;
                entry.sleep_channel = None;
                entry.state = ProcessState::Runnable;
            } else {
                entry.state = ProcessState::Sleeping;
            }
        }
        ProcessState::SwitchingZombie => {
            entry.state = ProcessState::Zombie;
            entry.sleep_channel = None;
            entry.wake_pending = false;
        }
        _ => {}
    }
}

/// 主动让出：把 `Running` 改成 `SwitchingRunnable`。
///
/// 返回 `false` 表示没有别的可运行进程，直接返回用户态即可，不必切换。
pub fn mark_switching_runnable(slot: usize) -> bool {
    if slot >= NPROC {
        return false;
    }
    let _guard = TABLE_LOCK.lock();
    let mut peer = false;
    for other in 0..NPROC {
        if other == slot {
            continue;
        }
        if unsafe { slot_mut(other) }.state == ProcessState::Runnable {
            peer = true;
            break;
        }
    }
    if !peer {
        return false;
    }
    let entry = unsafe { slot_mut(slot) };
    if entry.state != ProcessState::Running {
        return false;
    }
    entry.state = ProcessState::SwitchingRunnable;
    true
}

/// 在表锁内登记睡眠：条件已满足的前提下，把进程置于 `SwitchingSleep`。
///
/// 返回 `false` 表示调用者不是正在运行的进程，或者已经不在可睡眠状态。
fn register_sleep_locked(channel: usize) -> bool {
    let slot = match scheduler::current_slot() {
        Some(slot) => slot,
        None => return false,
    };
    let entry = unsafe { slot_mut(slot) };
    if entry.state != ProcessState::Running {
        return false;
    }
    entry.sleep_channel = Some(channel);
    entry.wake_pending = false;
    entry.state = ProcessState::SwitchingSleep;
    true
}

/// 睡眠在 `channel` 上；唤醒只保证“被重新检查一次”，条件由调用者自己再验。
pub fn sleep(channel: usize) {
    let registered = {
        let guard = TABLE_LOCK.lock();
        let registered = register_sleep_locked(channel);
        drop(guard);
        registered
    };
    if registered {
        scheduler::sched();
    }
}

/// 带着一把外部锁进入睡眠：先拿表锁，再放开外部锁，保证“登记条件 + 让出 CPU”原子。
pub fn sleep_guarded(channel: usize, guard: SpinLockGuard<'_>) {
    let registered = {
        let table = TABLE_LOCK.lock();
        drop(guard);
        let registered = register_sleep_locked(channel);
        drop(table);
        registered
    };
    if registered {
        scheduler::sched();
    }
}

/// 唤醒所有睡在 `channel` 上的进程。
///
/// 只改状态、不直接切换：这样唤醒者可能正持着别的锁，也不会被拖进调度。
pub fn wakeup(channel: usize) {
    // 表还没建好时不会有任何进程在睡，直接返回即可。
    if !TABLE_READY.load(Ordering::Acquire) {
        return;
    }
    let _guard = TABLE_LOCK.lock();
    let mut woken = 0usize;
    for slot in 0..NPROC {
        let entry = unsafe { slot_mut(slot) };
        if entry.sleep_channel != Some(channel) {
            continue;
        }
        match entry.state {
            ProcessState::Sleeping => {
                entry.sleep_channel = None;
                entry.wake_pending = false;
                entry.state = ProcessState::Runnable;
                woken += 1;
            }
            ProcessState::SwitchingSleep => entry.wake_pending = true,
            _ => {}
        }
    }
    if woken > 0 {
        crate::lab6_test::note_wakeup(woken);
    }
}

/// fork：复制当前进程的地址空间，得到一个新的可调度子进程。
pub fn fork_current() -> Result<usize, &'static str> {
    let parent_slot = scheduler::current_slot().ok_or("fork: no current process")?;
    let child_slot = alloc()?;

    let result = build_child(parent_slot, child_slot);
    if let Err(message) = result {
        // 中途失败必须整体回滚：槽位回到 Unused，父进程不受影响。
        let _ = free(child_slot);
        return Err(message);
    }

    if let Err(message) = publish(child_slot, Some(parent_slot)) {
        let _ = free(child_slot);
        return Err(message);
    }
    crate::lab6_test::note_fork(parent_slot, child_slot);
    Ok(child_slot)
}

fn build_child(parent_slot: usize, child_slot: usize) -> Result<(), &'static str> {
    let child_pid = pid_of(child_slot);
    let parent = match process_mut(parent_slot) {
        Some(parent) => parent,
        None => return Err("fork: parent has no address space"),
    };
    let child = parent.clone_for_fork(child_pid, child_slot)?;
    // 发布之前先做一次只读隔离检查：不同物理页、内容一致、父子互不影响。
    crate::user_vm::verify_child_isolation(parent, &child)?;
    install(child_slot, child)
}

/// 退出当前进程：不会返回到用户态。
///
/// 根进程不允许退出；其余进程把自己变成僵尸，把子进程托付给根进程，
/// 然后保存退出码并唤醒父进程。
pub fn exit_current(code: i32) -> bool {
    let slot = match scheduler::current_slot() {
        Some(slot) => slot,
        None => return false,
    };
    if slot == ROOT_SLOT {
        println!("lab-6 exit: the root process may not exit, request ignored");
        return false;
    }

    let parent = {
        let guard = TABLE_LOCK.lock();
        // 子进程不能跟着一起变成孤儿：统一改挂到根进程下。
        for other in 0..NPROC {
            if other == slot {
                continue;
            }
            let entry = unsafe { slot_mut(other) };
            if entry.parent == Some(slot) {
                entry.parent = Some(ROOT_SLOT);
            }
        }
        let entry = unsafe { slot_mut(slot) };
        let pid = entry.pid;
        let parent = entry.parent;
        entry.exit_code = code;
        entry.sleep_channel = None;
        entry.wake_pending = false;
        entry.state = ProcessState::SwitchingZombie;
        drop(guard);
        let _ = pid;
        parent
    };

    if let Some(parent) = parent {
        // 父进程可能正睡在自己的槽位通道上等待子进程。
        wakeup(parent);
    }

    scheduler::sched();
    // 僵尸进程不会再被调度；走到这里说明状态机被破坏了。
    println!("lab-6 exit: zombie was scheduled again");
    false
}

/// wait：等待任意一个子进程退出，把它的退出码写回用户地址并回收槽位。
pub fn wait_current(exit_code_addr: usize) -> isize {
    let parent = match scheduler::current_slot() {
        Some(slot) => slot,
        None => return -1,
    };

    loop {
        // 先在锁内看一眼：有没有已经是僵尸的孩子。
        let zombie = {
            let _guard = TABLE_LOCK.lock();
            find_zombie_child(parent)
        };

        if let Some((slot, pid, code)) = zombie {
            // 顺序不能反：写回失败时绝不能回收槽位，否则父进程永远拿不到退出码。
            if user_access::copy_to_user(exit_code_addr, &code.to_ne_bytes()).is_err() {
                return -1;
            }
            if free(slot).is_err() {
                return -1;
            }
            crate::lab6_test::note_wait(pid, code);
            return pid as isize;
        }

        // 没有僵尸孩子：还有活着的孩子就睡一会儿，否则直接返回 -1。
        let registered = {
            let guard = TABLE_LOCK.lock();
            if find_zombie_child(parent).is_some() {
                drop(guard);
                continue;
            }
            let mut alive = false;
            for slot in 0..NPROC {
                let entry = unsafe { slot_mut(slot) };
                if entry.parent != Some(parent) {
                    continue;
                }
                if !matches!(
                    entry.state,
                    ProcessState::Unused | ProcessState::Reaping | ProcessState::Zombie
                ) {
                    alive = true;
                    break;
                }
            }
            if !alive {
                drop(guard);
                return -1;
            }
            let registered = register_sleep_locked(parent);
            drop(guard);
            registered
        };

        if !registered {
            return -1;
        }
        scheduler::sched();
    }
}

fn find_zombie_child(parent: usize) -> Option<(usize, usize, i32)> {
    for slot in 0..NPROC {
        let entry = unsafe { slot_mut(slot) };
        if entry.parent != Some(parent) {
            continue;
        }
        if entry.state == ProcessState::Zombie {
            return Some((slot, entry.pid, entry.exit_code));
        }
    }
    None
}
