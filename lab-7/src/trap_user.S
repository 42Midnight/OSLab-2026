# 用户态陷阱的 trampoline：user_vector 与 user_restore 必须位于同一页。
#
# 现场布局与 src/trap_user.rs 的 UserTrapContext 严格对应（单位：8 字节）：
#   0..31  x0..x31      32 sstatus   33 sepc      34 kernel_satp
#   35 kernel_sp        36 trap_handler
#   37 trap_ctx_pa      38 kernel_tp
#
# Lab 6 的差异：现场页物理地址不再固定，入口把 sp（即 amd sscratch）直接交给
# Rust handler，并在跳转前恢复内核态 tp，这样进程被另一个 hart 选中也不会读错。

.section .text.trampoline
.align 12
.globl user_vector
.globl user_restore

# `%n` 形式的表达式替换需要 altmacro。
.altmacro

# 每个宏展开为“保存 / 恢复第 n 个通用寄存器”。
.macro SAVE_GP n
    sd x\n, \n*8(sp)
.endm

.macro LOAD_GP n
    ld x\n, \n*8(sp)
.endm

user_vector:
    # 交换 sp 与 sscratch：此时 sp 指向用户栈，sscratch 指向本进程的现场页。
    csrrw sp, sscratch, sp

    # x0 恒为 0 不必保存；x2 是用户栈，借 sscratch 中转保存到 2*8(sp)。
    sd x1, 1*8(sp)
    sd x3, 3*8(sp)
    sd x4, 4*8(sp)
    .set n, 5
    .rept 27
        SAVE_GP %n
        .set n, n+1
    .endr

    csrr t0, sstatus
    sd t0, 32*8(sp)
    csrr t0, sepc
    sd t0, 33*8(sp)
    csrr t0, sscratch
    sd t0, 2*8(sp)

    # 第 37 个字是现场页的物理地址：切到内核页表后 Rust handler 只能靠这个
    # 恒等映射的地址访问现场，因为当前 sp 仍是只在该进程页表里有效的虚拟地址。
    ld a0, 37*8(sp)

    # 先在用户栈上取回内核 satp、内核栈顶与 handler 地址，再切页表与栈。
    ld t0, 34*8(sp)
    ld t1, 35*8(sp)
    ld t2, 36*8(sp)
    ld a4, 38*8(sp)

    csrw satp, t0
    sfence.vma
    mv sp, t1
    mv tp, a4
    jr t2

user_restore:
    # a0 = 现场页虚拟地址（内核在用户页表里固定映射的 TRAP_CONTEXT），
    # a1 = 用户页表 token。切页表之后所有访问都必须走这个虚拟地址。
    csrw satp, a1
    sfence.vma
    csrw sscratch, a0
    mv sp, a0

    ld t0, 32*8(sp)
    csrw sstatus, t0
    ld t0, 33*8(sp)
    csrw sepc, t0

    ld x1, 1*8(sp)
    ld x3, 3*8(sp)
    ld x4, 4*8(sp)
    .set n, 5
    .rept 27
        LOAD_GP %n
        .set n, n+1
    .endr
    # x2 最后恢复：前面所有偏移都依赖当前 sp。
    ld sp, 2*8(sp)
    sret
