//! Lab 6 用户态自检程序：根进程 + 两次 fork 形成的四条执行流。
//!
//! 输出分工：用户态只打印它自己能证明的结论（fork 之后的代码路径、继承来的内存
//! 内容、wait 拿到的退出码），进程表 / 调度 / 抢占 / 睡眠锁这类只有内核看得到的
//! 事实由内核侧打印。

#![no_std]
#![no_main]

use core::panic::PanicInfo;

const SYS_PRINT_STR: usize = 7;
const SYS_PRINT_INT: usize = 8;
const SYS_GETPID: usize = 9;
const SYS_FORK: usize = 10;
const SYS_WAIT: usize = 11;
const SYS_EXIT: usize = 12;
const SYS_SLEEP: usize = 13;
const SYS_LOCK_TEST: usize = 14;
const SYS_BRK: usize = 4;
const SYS_MMAP: usize = 5;

/// fork 之前写在父进程栈上的图案，子进程要能读到同样的值。
const STACK_PATTERN: u64 = 0x0f1e_2d3c_4b5a_6978;
/// 写在父进程堆上的图案。
const HEAP_PATTERN: u64 = 0x1122_3344_5566_7788;
/// 写在父进程 mmap 区域里的图案。
const MMAP_PATTERN: u64 = 0x8877_6655_4433_2211;
/// 每轮空转的次数：要足够长，让时钟中断有机会在两个 hart 上反复抢占。
const SPIN_ROUNDS: usize = 12_000_000;

#[inline(always)]
fn syscall2(number: usize, arg0: usize, arg1: usize) -> isize {
    let result;
    // Safety：ecall 是唯一进入内核的通道，a7 放调用号，a0/a1 放参数。
    unsafe {
        core::arch::asm!(
            "ecall",
            inlateout("a0") arg0 => result,
            in("a1") arg1,
            in("a7") number,
            options(nostack)
        );
    }
    result
}

fn syscall(number: usize, arg0: usize) -> isize {
    syscall2(number, arg0, 0)
}

fn print_str(text: &'static [u8]) -> isize {
    syscall(SYS_PRINT_STR, text.as_ptr() as usize)
}

fn print_int(value: i32) -> isize {
    syscall(SYS_PRINT_INT, value as usize)
}

fn getpid() -> isize {
    syscall(SYS_GETPID, 0)
}

fn fork() -> isize {
    syscall(SYS_FORK, 0)
}

fn wait(exit_code_addr: usize) -> isize {
    syscall(SYS_WAIT, exit_code_addr)
}

fn exit(code: i32) -> ! {
    // 合法退出不会返回；返回说明内核拒绝了本次退出请求。
    syscall(SYS_EXIT, code as usize);
    loop {
        core::hint::spin_loop();
    }
}

fn sleep(ticks: usize) -> isize {
    syscall(SYS_SLEEP, ticks)
}

/// 空转一段可观测的时间。
///
/// 用 volatile 写把结果留住，避免被优化掉；这段时间正是时钟中断抢占的窗口。
fn spin(rounds: usize) {
    let mut accumulator = 0usize;
    for index in 0..rounds {
        accumulator = accumulator.wrapping_add(index ^ accumulator.rotate_left(7));
    }
    unsafe {
        core::ptr::write_volatile(core::ptr::addr_of_mut!(SINK), accumulator);
    }
}

static mut SINK: usize = 0;

/// 三处图案的虚拟地址：fork 之后父子进程读到的是同一组地址，
/// 但落在各自私有的页上，因此既能校验内容，也能校验地址空间隔离。
static mut STACK_PATTERN_ADDR: usize = 0;
static mut HEAP_PATTERN_ADDR: usize = 0;
static mut MMAP_PATTERN_ADDR: usize = 0;

#[unsafe(link_section = ".text.entry")]
#[unsafe(no_mangle)]
pub extern "C" fn _start() -> ! {
    print_str(b"proczero: hello world!\n\0");

    let root_pid = getpid();
    if root_pid != 1 {
        print_str(b"proczero: root pid is not 1\0");
        exit(1);
    }

    // fork 之前先准备好三处可校验的内存：栈、堆、mmap 区域。
    // `stack_marker` 是 _start 栈帧里的局部量，被调用的流程在更低的栈上活动，
    // 不会覆盖它，所以它稳定地代表“父进程栈上的一格”。
    let stack_marker: u64 = STACK_PATTERN;
    unsafe {
        STACK_PATTERN_ADDR = core::ptr::addr_of!(stack_marker) as usize;
    }
    prepare_heap();
    prepare_mmap();

    // 第一次 fork：产生“中间进程”。
    let first = fork();
    if first == 0 {
        child_flow();
    }
    if first < 0 {
        print_str(b"proczero: first fork failed\0");
        exit(2);
    }

    // 第二次 fork：产生“兄弟进程”，与中间进程并发跑在不同的 hart 上。
    let second = fork();
    if second == 0 {
        sibling_flow();
    }
    if second < 0 {
        print_str(b"proczero: second fork failed\0");
        exit(2);
    }

    parent_flow(first as usize, second as usize)
}

/// 在堆上写图案。brk 失败就跳过，不让自检因为环境问题整体失败。
fn prepare_heap() {
    let top = syscall(SYS_BRK, 0);
    if top <= 0 {
        return;
    }
    let grown = syscall(SYS_BRK, top as usize + 64);
    if grown <= top {
        return;
    }
    unsafe {
        HEAP_PATTERN_ADDR = top as usize;
        core::ptr::write_volatile(top as *mut u64, HEAP_PATTERN);
    }
}

/// 在 mmap 区域写图案。
fn prepare_mmap() {
    let address = syscall2(SYS_MMAP, 0, 8192);
    if address <= 0 {
        return;
    }
    unsafe {
        MMAP_PATTERN_ADDR = address as usize;
        core::ptr::write_volatile(address as *mut u64, MMAP_PATTERN);
    }
}

/// 校验从父进程复制过来的三处内容。
fn verify_inherited() -> bool {
    let mut ok = true;
    unsafe {
        let stack_address = STACK_PATTERN_ADDR;
        if stack_address == 0
            || core::ptr::read_volatile(stack_address as *const u64) != STACK_PATTERN
        {
            ok = false;
        }
        let heap_address = HEAP_PATTERN_ADDR;
        if heap_address == 0 || core::ptr::read_volatile(heap_address as *const u64) != HEAP_PATTERN
        {
            ok = false;
        }
        let mmap_address = MMAP_PATTERN_ADDR;
        if mmap_address == 0 || core::ptr::read_volatile(mmap_address as *const u64) != MMAP_PATTERN
        {
            ok = false;
        }
    }
    ok
}

/// 中间进程：fork 出孙进程、等它退出，然后自己带着退出码 1234 结束。
fn child_flow() -> ! {
    print_str(b"child: alive\n\0");
    spin(SPIN_ROUNDS);
    if !verify_inherited() {
        print_str(b"child: inherited memory mismatch\n\0");
    } else {
        print_str(b"child: inherited stack/heap ok\n\0");
    }

    // 和兄弟进程抢同一把睡眠锁：持锁者睡 2 个 tick，另一个必然进等待队列。
    for _ in 0..4 {
        syscall(SYS_LOCK_TEST, 0);
    }
    print_str(b"child: sleep lock stressed\n\0");

    let grandchild = fork();
    if grandchild == 0 {
        grandchild_flow();
    }
    if grandchild < 0 {
        print_str(b"child: fork grandchild failed\n\0");
        exit(5);
    }

    let mut code: i32 = 0;
    let reaped = wait(core::ptr::addr_of_mut!(code) as usize);
    print_str(b"child: wait returned \0");
    print_int(reaped as i32);
    print_str(b" code \0");
    print_int(code);
    print_str(b"\n\0");

    if reaped as usize == grandchild as usize && code == 1234 {
        print_str(b"child: reaped grandchild correctly\n\0");
    } else {
        print_str(b"child: wrong wait result\n\0");
    }
    // 中间进程同样以 1234 退出，方便根进程核对延迟回收链。
    exit(1234)
}

/// 孙进程：睡满 30 个 tick 后再退出，用来证明父进程会真的阻塞在 wait 上。
fn grandchild_flow() -> ! {
    if !verify_inherited() {
        print_str(b"grandchild: inherited memory mismatch\n\0");
    }
    let slept = sleep(30);
    print_str(b"grandchild: slept \0");
    print_int(slept as i32);
    print_str(b" ticks\n\0");
    exit(1234)
}

/// 兄弟进程：反复抢同一把睡眠锁，制造真实竞争。
fn sibling_flow() -> ! {
    spin(SPIN_ROUNDS);
    for _ in 0..8 {
        syscall(SYS_LOCK_TEST, 0);
    }
    print_str(b"sibling: sleep lock stressed\n\0");
    exit(1234)
}

/// 根进程：观察四条执行流并发，然后回收两个孩子。
fn parent_flow(first: usize, second: usize) -> ! {
    print_str(b"proczero: two forks done\n\0");
    spin(SPIN_ROUNDS);

    let mut codes = [0i32; 2];
    let mut reaped = 0usize;
    let mut children = [0usize; 2];
    for _ in 0..2 {
        let mut code: i32 = 0;
        let pid = wait(core::ptr::addr_of_mut!(code) as usize);
        if pid > 0 {
            children[reaped] = pid as usize;
            codes[reaped] = code;
            reaped += 1;
        }
    }

    // 父进程自己也做一次定时睡眠：这样内核侧的“定时睡眠按时返回”计数在
    // 打印最终结论之前就够数，`lab-6 sleep-wakeup test: PASS` 一定先于本行出现。
    sleep(5);

    // 子进程改的是自己的副本，父进程这三处内容必须原样不动。
    let untouched = verify_inherited();
    let pids_match = reaped == 2
        && codes.iter().all(|code| *code == 1234)
        && children.contains(&first)
        && children.contains(&second);

    if untouched && pids_match {
        print_str(b"proczero: lab-6 syscall test: PASS\n\0");
    } else {
        print_str(b"proczero: lab-6 syscall test: FAIL\n\0");
    }

    // 机器还要继续跑：根进程守着中断，让时钟和 UART 保持工作。
    loop {
        sleep(20);
    }
}

#[panic_handler]
fn panic(_info: &PanicInfo<'_>) -> ! {
    loop {
        core::hint::spin_loop();
    }
}
