//! 用户态陷阱：TrapContext 布局、入口初始化、分派与返回。
//!
//! 进入内核的路径是 `user_vector`（trampoline 页）→ 保存现场 → 切换内核页表与
//! 本槽位的内核栈 → `user_trap_handler`；返回路径是 `trap_return` → `user_restore`
//! （同一 trampoline 页）→ 切回用户页表 → `sret`。
//!
//! Lab 6 相比 Lab 5 有三处关键变化：
//!
//! - 现场页不再共享一个固定虚拟地址：每个进程的现场页物理地址写在现场自身的
//!   `trap_ctx_pa` 字段里，trap 入口从现场读出它交给 Rust handler；
//! - 进入内核后立刻把 `stvec` 换回内核 trap 向量，否则调度器重新开中断时，
//!   内核态时钟中断会被当成用户 trap 再送进这里；
//! - 内核态的 `tp`（hart id）随上下文保存在 `kernel_tp` 里，进程换 hart 也不会读错。

use core::sync::atomic::{AtomicBool, Ordering};

use crate::{arch, plic, process, scheduler, syscall, uart, user_vm};

const SCAUSE_INTERRUPT: usize = 1usize << (usize::BITS - 1);
const SCAUSE_USER_ECALL: usize = 8;
const SCAUSE_LOAD_PAGE_FAULT: usize = 13;
const SCAUSE_STORE_PAGE_FAULT: usize = 15;
const S_INTERRUPT_SOFTWARE: usize = 1;
const S_INTERRUPT_EXTERNAL: usize = 9;

static UART_REPORTED: AtomicBool = AtomicBool::new(false);

extern "C" {
    fn user_vector();
    fn user_restore();
}

/// 用户态 trap 现场。字段顺序与 `trap_user.S` 的 `n*8(sp)` 偏移一一对应。
#[repr(C)]
#[derive(Clone, Copy)]
pub struct UserTrapContext {
    pub x: [usize; 32],
    pub sstatus: usize,
    pub sepc: usize,
    pub kernel_satp: usize,
    pub kernel_sp: usize,
    pub trap_handler: usize,
    /// 本现场页自己的物理地址。每个进程各不相同，所以不能再靠固定虚拟地址定位。
    pub trap_ctx_pa: usize,
    /// 进入内核时本 hart 的 hartid，返回用户态之前用它恢复 `tp`。
    pub kernel_tp: usize,
}

impl UserTrapContext {
    /// 构造首次进入用户态所需的现场。
    ///
    /// `SPP=0` 让 `sret` 回到 U-mode；`SPIE=1` 让 `sret` 后开启中断；`SIE=0`
    /// 保证返回流程在 trampoline 中不会被内核态中断打断。`x[2]` 是用户栈顶，
    /// 不能误写成内核栈顶。
    pub fn new(
        entry: usize,
        user_sp: usize,
        kernel_satp: usize,
        kernel_sp: usize,
        trap_handler: usize,
        trap_ctx_pa: usize,
    ) -> Self {
        let mut sstatus = arch::read_sstatus();
        sstatus &= !(arch::SSTATUS_SPP | arch::SSTATUS_SIE);
        sstatus |= arch::SSTATUS_SPIE;

        let mut context = Self {
            x: [0; 32],
            sstatus,
            sepc: entry,
            kernel_satp,
            kernel_sp,
            trap_handler,
            trap_ctx_pa,
            kernel_tp: 0,
        };
        context.x[2] = user_sp;
        context
    }
}

/// 结构大小与字段偏移必须和 `trap_user.S` 的 `n*8(sp)` 完全一致。
pub fn layout_ok() -> bool {
    let word = core::mem::size_of::<usize>();
    core::mem::size_of::<UserTrapContext>() == 39 * word
        && core::mem::offset_of!(UserTrapContext, x) == 0
        && core::mem::offset_of!(UserTrapContext, sstatus) == 32 * word
        && core::mem::offset_of!(UserTrapContext, sepc) == 33 * word
        && core::mem::offset_of!(UserTrapContext, kernel_satp) == 34 * word
        && core::mem::offset_of!(UserTrapContext, kernel_sp) == 35 * word
        && core::mem::offset_of!(UserTrapContext, trap_handler) == 36 * word
        && core::mem::offset_of!(UserTrapContext, trap_ctx_pa) == 37 * word
        && core::mem::offset_of!(UserTrapContext, kernel_tp) == 38 * word
}

/// 用户 trap 入口的初始化：检查 trampoline 布局与各处结构体尺寸。
pub fn init() {
    let vector = user_vector as *const () as usize;
    let offset = trampoline_restore_offset();
    assert!(
        vector % crate::mm::PAGE_SIZE == 0,
        "user_vector is not page aligned"
    );
    assert!(
        offset > 0 && offset < crate::mm::PAGE_SIZE,
        "user_restore is outside the trampoline page"
    );
    assert!(layout_ok(), "UserTrapContext layout is wrong");
    assert!(
        crate::task_context::TaskContext::layout_ok(),
        "TaskContext layout is wrong"
    );
}

/// `user_restore` 相对 `user_vector` 的页内偏移。
pub fn trampoline_restore_offset() -> usize {
    user_restore as *const () as usize - user_vector as *const () as usize
}

/// `user_trap_handler` 的地址，写入 TrapContext 供 trampoline 跳转。
pub fn handler_address() -> usize {
    user_trap_handler as *const () as usize
}

/// 从 trampoline 返回用户态：先设 `stvec`，再跳到 trampoline 页内的恢复代码。
///
/// 不能用普通函数调用进入 `user_restore`：它切换 satp 后仍要继续取指，
/// 只有同时映射在两个页表里的 trampoline 页才能保证下一条指令有效。
pub fn trap_return() -> ! {
    let (token, trap_ctx_pa) = match process::current() {
        Some(current) => (current.token(), current.trap_context_pa()),
        None => halt(),
    };

    // 内核态从这里到 sret 之间必须关中断，否则中断会以 trampoline 为入口
    // 重入，把内核寄存器写进用户现场。
    arch::disable_interrupts();
    // 进入用户态之前，陷阱入口必须换成 trampoline。
    unsafe { arch::set_stvec(process::TRAMPOLINE) };

    // 内核态的 `tp` 跟着上下文走：进程可能已经被另一个 hart 选中。
    unsafe {
        core::ptr::addr_of_mut!((*(trap_ctx_pa as *mut UserTrapContext)).kernel_tp)
            .write(arch::hart_id());
    }

    let restore = process::TRAMPOLINE + trampoline_restore_offset();
    unsafe {
        core::arch::asm!(
            "fence.i",
            "jr {restore}",
            restore = in(reg) restore,
            // 切到用户页表之后只能访问固定的 TRAP_CONTEXT 虚拟地址，
            // 所以这里传虚拟地址；物理地址已经在上面用于写 kernel_tp。
            in("a0") process::TRAP_CONTEXT,
            in("a1") token,
            options(noreturn)
        );
    }
}

/// 用户态 trap 的统一分发入口。
#[no_mangle]
pub extern "C" fn user_trap_handler(context: &mut UserTrapContext) -> ! {
    // 第一步就把陷阱入口换回内核向量：此后本 hart 在内核态被打断走的是
    // `kernel_trap_handler`，不会再次误入这里。
    unsafe { arch::set_stvec(crate::trap::kernel_vector_address()) };

    let scause = arch::read_scause();
    let is_interrupt = scause & SCAUSE_INTERRUPT != 0;
    let code = scause & !SCAUSE_INTERRUPT;

    if is_interrupt {
        match code {
            // M-mode 时钟转发来的 S-mode 软件中断：更新 tick 并抢占当前进程。
            S_INTERRUPT_SOFTWARE => scheduler::on_user_timer(),
            // UART 经 PLIC 送来的外部中断。
            S_INTERRUPT_EXTERNAL => handle_external(),
            _ => unexpected("interrupt", code),
        }
    } else if code == SCAUSE_USER_ECALL {
        // 一条 ecall 只推进一次 sepc，返回值由 `dispatch` 写回 a0。
        context.sepc += 4;
        syscall::dispatch(context);
    } else if code == SCAUSE_LOAD_PAGE_FAULT || code == SCAUSE_STORE_PAGE_FAULT {
        // 合法的用户栈缺页：映射所需页面后不推进 sepc，让 sret 重试原指令。
        let fault_addr = arch::read_stval();
        if user_vm::grow_stack(fault_addr).is_err() {
            println!(
                "lab-6 invalid stack fault scause={:#x} sepc={:#x} stval={:#x}",
                arch::read_scause(),
                arch::read_sepc(),
                arch::read_stval()
            );
            halt();
        }
    } else {
        unexpected("exception", code);
    }

    // 返回用户态必须走 trampoline，普通 return 会继续使用内核栈。
    trap_return()
}

/// 处理用户态外部中断：claim → 分派 UART / VirtIO → complete。
fn handle_external() {
    let irq = plic::claim();
    if irq == plic::UART_IRQ {
        if uart::handle_receive_interrupt() && !UART_REPORTED.swap(true, Ordering::AcqRel) {
            println!("lab-6 user uart: PASS");
        }
    } else if irq == plic::VIRTIO_IRQ {
        // 磁盘完成中断：ack 设备并让 virtio 的等待循环观察到完成。
        crate::virtio::interrupt();
    } else if irq != 0 {
        println!("lab-6 unexpected external irq {} ignored", irq);
    }
    // 每个非零 claim 都必须配对一次 complete，未知 IRQ 也不例外。
    if irq != 0 {
        plic::complete(irq);
    }
}

/// 未知 trap 不能通过修改 sepc 跳过：打印现场后停机。
fn unexpected(kind: &str, code: usize) -> ! {
    arch::disable_interrupts();
    println!(
        "lab-6 unhandled {} code={} scause={:#x} sepc={:#x} stval={:#x}",
        kind,
        code,
        arch::read_scause(),
        arch::read_sepc(),
        arch::read_stval()
    );
    halt()
}

fn halt() -> ! {
    arch::disable_interrupts();
    loop {
        arch::wait_for_interrupt();
    }
}
