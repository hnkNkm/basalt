//! `memcpy`/`memmove`/`memset`/`memcmp`/`bcmp` for the freestanding user
//! target. The compiler emits calls to these for struct/array copies, zeroing
//! initializers, slice `==` (`bcmp`) and `core::ptr` helpers, and neither the
//! target nor `compiler_builtins` (its `mem` feature is off here) provides
//! them. Same routines as `kernel/src/memfuncs.rs`: `rep movsb`/`rep stosb`
//! (DF is clear on entry per the SysV ABI), a backward copy for overlapping
//! `memmove`, and a byte loop for `memcmp`/`bcmp`.
//!
//! Programs that do not link `ulib` (`crash`) are unaffected.

use core::arch::global_asm;

global_asm!(
    r#"
.global memcpy
memcpy:
    mov rax, rdi
    mov rcx, rdx
    rep movsb
    ret

.global memset
memset:
    mov r8, rdi
    mov eax, esi
    mov rcx, rdx
    rep stosb
    mov rax, r8
    ret

.global memcmp
.global bcmp
memcmp:
bcmp:
    xor eax, eax
    test rdx, rdx
    je 3f
1:
    mov cl, [rdi]
    mov r8b, [rsi]
    cmp cl, r8b
    jne 2f
    inc rdi
    inc rsi
    dec rdx
    jnz 1b
    jmp 3f
2:
    sbb eax, eax
    or al, 1
3:
    ret

.global memmove
memmove:
    mov rax, rdi
    mov rcx, rdx
    test rcx, rcx
    je 1f
    cmp rdi, rsi
    je 1f
    jb 2f
    lea rdi, [rdi + rcx - 1]
    lea rsi, [rsi + rcx - 1]
    std
    rep movsb
    cld
    jmp 1f
2:
    rep movsb
1:
    ret
"#,
);
