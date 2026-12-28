//! Ring-3 leak probe: hand `write` pointers into the kernel image, the
//! physmap window and an unmapped user page. A hardened kernel rejects all of
//! them (return 0 or -1) without emitting a byte; any other return means
//! user-pointer translation leaked supervisor bytes (hence "LEAK").
#![no_std]
#![no_main]

use ulib::{
    bind, close, dup, dup2, exit, fcntl_getfd, ip4, lseek, puts, raw_syscall, read, recvfrom,
    sendto, write, SockAddr, FD_CLOEXEC, MMAP_BASE, MMAP_END, MSG_DONTWAIT, O_CLOEXEC, O_RDONLY,
    PROT_READ, PROT_WRITE, SIGUSR1, SOCK_DGRAM, SOCK_STREAM, STDOUT_FILENO, SYS_ACCEPT, SYS_CHDIR,
    SYS_CONNECT, SYS_ENV_DUMP, SYS_ENV_GET, SYS_ENV_SET, SYS_EXEC, SYS_FSTATX, SYS_FSYNC,
    SYS_FS_INFO, SYS_FTRUNCATE, SYS_GETCWD, SYS_GETPPID, SYS_GETRANDOM, SYS_GETSOCKNAME, SYS_IOCTL,
    SYS_LISTEN, SYS_MMAP, SYS_MPROTECT, SYS_MUNMAP, SYS_NET_CONFIG, SYS_NET_MAC, SYS_OPEN,
    SYS_READ, SYS_SIGACTION, SYS_SOCKET, SYS_STATX, SYS_TRUNCATE, SYS_UTIME, SYS_WRITE, TCGETS,
    TCSETS, TIOCGKANA, TIOCGPGRP, TIOCGWINSZ, TIOCSKANA, TIOCSPGRP,
};

static PROBE_OK: &str = "probe: no leak\n";
static PROBE_LEAK: &str = "probe: LEAK\n";

#[unsafe(no_mangle)]
pub extern "C" fn _start() -> ! {
    // Kernel text, physmap base, unmapped user address. One byte is enough:
    // a positive return means sys_write accepted a forbidden pointer.
    let bad = [0xffff_ffff_8010_0000u64, 0xffff_8000_0000_0000, 0xdead_0000];
    let mut leak = false;
    for &ptr in &bad {
        let ret = unsafe { raw_syscall(SYS_WRITE, STDOUT_FILENO, ptr, 1) };
        // 0 = old "nothing written" rejection, u64::MAX = ABI v2 error.
        if ret != 0 && ret != u64::MAX {
            leak = true;
        }
    }
    // ABI check (invariant 9): the memory syscalls reject kernel addresses
    // and anything outside the mmap window with -1 (they never touch a
    // pointer, but an accepted out-of-window address would map over the
    // image, heap, stack or kernel).
    let rw = PROT_READ | PROT_WRITE;
    let mut mm_bad = false;
    for &ptr in &bad {
        mm_bad |= unsafe { raw_syscall(SYS_MMAP, ptr, 4096, rw) } != u64::MAX;
        mm_bad |= unsafe { raw_syscall(SYS_MUNMAP, ptr, 4096, 0) } != u64::MAX;
        mm_bad |= unsafe { raw_syscall(SYS_MPROTECT, ptr, 4096, PROT_READ) } != u64::MAX;
    }
    for &ptr in &[
        0x40_0000u64,
        0x2000_0000,
        0x7fff_e000,
        MMAP_BASE - 4096,
        MMAP_END,
    ] {
        mm_bad |= unsafe { raw_syscall(SYS_MMAP, ptr, 4096, rw) } != u64::MAX;
        mm_bad |= unsafe { raw_syscall(SYS_MUNMAP, ptr, 4096, 0) } != u64::MAX;
        mm_bad |= unsafe { raw_syscall(SYS_MPROTECT, ptr, 4096, PROT_READ) } != u64::MAX;
    }
    if mm_bad {
        puts("probe: mmap FAIL\n");
        exit(1);
    }
    // `exec`, `chdir` and `getcwd` take user pointers too (invariant 9).
    let mut path_bad = false;
    for &ptr in &bad {
        path_bad |= unsafe { raw_syscall(SYS_EXEC, ptr, 0, 0) } != u64::MAX;
        path_bad |= unsafe { raw_syscall(SYS_CHDIR, ptr, 0, 0) } != u64::MAX;
        path_bad |= unsafe { raw_syscall(SYS_GETCWD, ptr, 64, 0) } != u64::MAX;
    }
    // `sigaction` with a kernel handler or restorer (the first two pointers).
    for &ptr in &bad[..2] {
        path_bad |= unsafe { raw_syscall(SYS_SIGACTION, SIGUSR1, ptr, 0x40_0000) } != u64::MAX;
        path_bad |= unsafe { raw_syscall(SYS_SIGACTION, SIGUSR1, 0x40_0000, ptr) } != u64::MAX;
    }
    if path_bad {
        puts("probe: path FAIL\n");
        exit(1);
    }
    // `ioctl` termios/pgrp/winsize requests validate their user pointer before
    // any state change (fd 0 is the console input).
    let mut ioctl_bad = false;
    for &ptr in &bad {
        ioctl_bad |= unsafe { raw_syscall(SYS_IOCTL, 0, TCGETS, ptr) } != u64::MAX;
        ioctl_bad |= unsafe { raw_syscall(SYS_IOCTL, 0, TCSETS, ptr) } != u64::MAX;
        ioctl_bad |= unsafe { raw_syscall(SYS_IOCTL, 0, TIOCGPGRP, ptr) } != u64::MAX;
        ioctl_bad |= unsafe { raw_syscall(SYS_IOCTL, 0, TIOCGWINSZ, ptr) } != u64::MAX;
        ioctl_bad |= unsafe { raw_syscall(SYS_IOCTL, 0, TIOCGKANA, ptr) } != u64::MAX;
        ioctl_bad |= unsafe { raw_syscall(SYS_IOCTL, 0, TIOCSKANA, ptr) } != u64::MAX;
        ioctl_bad |= unsafe { raw_syscall(SYS_IOCTL, 0, TIOCSPGRP, ptr) } != u64::MAX;
    }
    if ioctl_bad {
        puts("probe: ioctl FAIL\n");
        exit(1);
    }
    // `net_config` is scalar-only (no pointers) but validates every argument
    // and must leave the interface unchanged on rejection (invariant 9).
    let ip = ip4(10, 0, 2, 15);
    let mask = ip4(255, 255, 255, 0);
    let gw = ip4(10, 0, 2, 2);
    let mut netcfg_bad = false;
    for &(a, m, g) in &[
        (0u64, mask as u64, 0u64),
        (0, 0, gw as u64),
        (ip as u64, 0, 0),
        (ip as u64, ip4(255, 0, 255, 0) as u64, gw as u64),
        (ip4(255, 255, 255, 255) as u64, mask as u64, 0),
        (ip4(224, 0, 0, 1) as u64, mask as u64, 0),
        (ip4(10, 0, 2, 0) as u64, mask as u64, 0),
        (ip as u64, mask as u64, ip4(10, 0, 3, 2) as u64),
        (1u64 << 32, mask as u64, gw as u64),
    ] {
        netcfg_bad |= unsafe { raw_syscall(SYS_NET_CONFIG, a, m, g) } != u64::MAX;
    }
    // Restoring the boot default is a valid no-op for the network tests.
    netcfg_bad |= unsafe { raw_syscall(SYS_NET_CONFIG, ip as u64, mask as u64, gw as u64) } != 0;
    if netcfg_bad {
        puts("probe: netcfg FAIL\n");
        exit(1);
    }
    // MAC ABI: bad pointers are always rejected; a valid buffer returns 0
    // with a unicast nonzero MAC when a NIC exists (NET=1) and -1 without a
    // NIC (NET=0), never anything else. Read-only user memory is rejected.
    let mut mac_bad = false;
    for &ptr in &bad {
        mac_bad |= unsafe { raw_syscall(SYS_NET_MAC, ptr, 0, 0) } != u64::MAX;
    }
    let mut mac = [0u8; 6];
    match unsafe { raw_syscall(SYS_NET_MAC, mac.as_mut_ptr() as u64, 0, 0) } {
        0 => {
            if mac == [0u8; 6] || mac == [0xffu8; 6] || mac[0] & 1 != 0 {
                mac_bad = true;
            }
        }
        u64::MAX => {}
        _ => mac_bad = true,
    }
    let ro = unsafe { raw_syscall(SYS_MMAP, 0, 4096, PROT_READ) };
    if ro == u64::MAX || ro == 0 {
        mac_bad = true;
    } else {
        mac_bad |= unsafe { raw_syscall(SYS_NET_MAC, ro, 0, 0) } != u64::MAX;
        mac_bad |= unsafe { raw_syscall(SYS_MUNMAP, ro, 4096, 0) } != 0;
    }
    if mac_bad {
        puts("probe: netmac FAIL\n");
        exit(1);
    }
    // Metadata ABI 64-66 and 72: hostile path/output pointers are rejected
    // before any filesystem work; a read-only output page is rejected; valid
    // calls agree with demo.txt (73 bytes, KIND_FILE) and add up.
    let mut meta_bad = false;
    let mut meta = [0u8; 24];
    for &ptr in &bad {
        meta_bad |= unsafe { raw_syscall(SYS_STATX, ptr, meta.as_mut_ptr() as u64, 0) } != u64::MAX;
        meta_bad |=
            unsafe { raw_syscall(SYS_STATX, c"demo.txt".as_ptr() as u64, ptr, 0) } != u64::MAX;
        meta_bad |= unsafe { raw_syscall(SYS_UTIME, ptr, 0, 0) } != u64::MAX;
        meta_bad |= unsafe { raw_syscall(SYS_FS_INFO, ptr, 0, 0) } != u64::MAX;
    }
    let ro = unsafe { raw_syscall(SYS_MMAP, 0, 4096, PROT_READ) };
    if ro == u64::MAX || ro == 0 {
        meta_bad = true;
    } else {
        meta_bad |=
            unsafe { raw_syscall(SYS_STATX, c"demo.txt".as_ptr() as u64, ro, 0) } != u64::MAX;
        meta_bad |= unsafe { raw_syscall(SYS_FS_INFO, ro, 0, 0) } != u64::MAX;
        meta_bad |= unsafe { raw_syscall(SYS_MUNMAP, ro, 4096, 0) } != 0;
    }
    if unsafe {
        raw_syscall(
            SYS_STATX,
            c"demo.txt".as_ptr() as u64,
            meta.as_mut_ptr() as u64,
            0,
        )
    } != 0
    {
        meta_bad = true;
    } else {
        let size = u64::from_le_bytes(meta[0..8].try_into().unwrap());
        let kind = u64::from_le_bytes(meta[8..16].try_into().unwrap());
        if size != 73 || kind != 1 {
            meta_bad = true;
        }
    }
    if unsafe { raw_syscall(SYS_FS_INFO, meta.as_mut_ptr() as u64, 0, 0) } != 0 {
        meta_bad = true;
    } else {
        let total = u64::from_le_bytes(meta[0..8].try_into().unwrap());
        let free = u64::from_le_bytes(meta[8..16].try_into().unwrap());
        let used = u64::from_le_bytes(meta[16..24].try_into().unwrap());
        if total == 0 || free > total || used != total - free {
            meta_bad = true;
        }
    }
    // SYS_FSTATX 72: hostile output pointers, a read-only page and bad fds are
    // rejected before any filesystem work; a valid fd reports demo.txt
    // (73 bytes, KIND_FILE).
    let ffd = unsafe { raw_syscall(SYS_OPEN, c"demo.txt".as_ptr() as u64, O_RDONLY, 0) };
    if ffd == u64::MAX {
        meta_bad = true;
    } else {
        for &ptr in &bad {
            meta_bad |= unsafe { raw_syscall(SYS_FSTATX, ffd, ptr, 0) } != u64::MAX;
        }
        let fro = unsafe { raw_syscall(SYS_MMAP, 0, 4096, PROT_READ) };
        if fro == u64::MAX || fro == 0 {
            meta_bad = true;
        } else {
            meta_bad |= unsafe { raw_syscall(SYS_FSTATX, ffd, fro, 0) } != u64::MAX;
            meta_bad |= unsafe { raw_syscall(SYS_MUNMAP, fro, 4096, 0) } != 0;
        }
        meta_bad |= unsafe { raw_syscall(SYS_FSTATX, 63, meta.as_mut_ptr() as u64, 0) } != u64::MAX;
        if unsafe { raw_syscall(SYS_FSTATX, ffd, meta.as_mut_ptr() as u64, 0) } != 0 {
            meta_bad = true;
        } else {
            let size = u64::from_le_bytes(meta[0..8].try_into().unwrap());
            let kind = u64::from_le_bytes(meta[8..16].try_into().unwrap());
            if size != 73 || kind != 1 {
                meta_bad = true;
            }
        }
        if close(ffd) != 0 {
            meta_bad = true;
        }
    }
    meta_bad |= unsafe { raw_syscall(SYS_UTIME, c"/efi".as_ptr() as u64, 0, 0) } != u64::MAX;
    meta_bad |= unsafe { raw_syscall(SYS_UTIME, c"/tmp".as_ptr() as u64, 0, 0) } != u64::MAX;
    if meta_bad {
        puts("probe: meta FAIL\n");
        exit(1);
    }
    // P13 stream socket ABI: pointer validation, backlog rules, stream vs
    // UDP dispatch, closed/non-socket fds and FD_CLOEXEC behavior.
    let err = u64::MAX;
    let never = 63u64;
    let mut tcp_bad = false;
    for &ptr in &bad {
        tcp_bad |= unsafe { raw_syscall(SYS_CONNECT, never, ptr, 0) } != err;
        tcp_bad |= unsafe { raw_syscall(SYS_ACCEPT, never, ptr, 0) } != err;
    }
    let s = unsafe { raw_syscall(SYS_SOCKET, SOCK_STREAM, 0, 0) } as i64;
    if s < 3 {
        tcp_bad = true;
    } else {
        for &ptr in &bad {
            tcp_bad |= unsafe { raw_syscall(SYS_CONNECT, s as u64, ptr, 0) } != err;
        }
        tcp_bad |= unsafe { raw_syscall(SYS_LISTEN, s as u64, 0, 0) } != err;
        tcp_bad |= unsafe { raw_syscall(SYS_LISTEN, s as u64, 1, 0) } != err; // unbound
        tcp_bad |= lseek(s as u64, 0, 0) != -1;
        let dst = SockAddr {
            ip: ip4(10, 0, 2, 2),
            port: 9001,
            flags: 0,
        };
        tcp_bad |= sendto(s as u64, b"x", &dst) != -1;
        let mut addr = SockAddr {
            ip: 0,
            port: 0,
            flags: MSG_DONTWAIT,
        };
        let mut small = [0u8; 4];
        tcp_bad |= recvfrom(s as u64, &mut small, &mut addr) != -1;
        tcp_bad |= read(s as u64, &mut small) != -1;
        tcp_bad |= write(s as u64, b"x") != -1;
        for &ptr in &bad {
            tcp_bad |= unsafe { raw_syscall(SYS_READ, s as u64, ptr, 1) } != err;
            tcp_bad |= unsafe { raw_syscall(SYS_WRITE, s as u64, ptr, 1) } != err;
        }
        tcp_bad |= bind(s as u64, 45740) != 0;
        tcp_bad |= unsafe { raw_syscall(SYS_LISTEN, s as u64, 0, 0) } != err;
        tcp_bad |= unsafe { raw_syscall(SYS_LISTEN, s as u64, 1, 0) } != 0;
        for &ptr in &bad[..2] {
            tcp_bad |= unsafe { raw_syscall(SYS_ACCEPT, s as u64, ptr, 0) } != err;
        }
        let ro = unsafe { raw_syscall(SYS_MMAP, 0, 4096, PROT_READ) };
        if ro == err || ro == 0 {
            tcp_bad = true;
        } else {
            tcp_bad |= unsafe { raw_syscall(SYS_ACCEPT, s as u64, ro, 0) } != err;
            tcp_bad |= unsafe { raw_syscall(SYS_MUNMAP, ro, 4096, 0) } != 0;
        }
        tcp_bad |= close(s as u64) != 0;
        tcp_bad |= unsafe { raw_syscall(SYS_LISTEN, never, 1, 0) } != err;
        tcp_bad |= unsafe { raw_syscall(SYS_ACCEPT, never, &mut small as *mut _ as u64, 0) } != err;
    }
    let u = unsafe { raw_syscall(SYS_SOCKET, SOCK_DGRAM, 0, 0) } as i64;
    if u < 3 {
        tcp_bad = true;
    } else {
        let dst = SockAddr {
            ip: ip4(10, 0, 2, 2),
            port: 9001,
            flags: 0,
        };
        tcp_bad |= unsafe {
            raw_syscall(SYS_LISTEN, u as u64, 1, 0) != err
                || raw_syscall(SYS_CONNECT, u as u64, &dst as *const SockAddr as u64, 0) != err
                || raw_syscall(SYS_ACCEPT, u as u64, &dst as *const SockAddr as u64, 0) != err
        };
        tcp_bad |= close(u as u64) != 0;
    }
    let cf = unsafe { raw_syscall(SYS_SOCKET, SOCK_STREAM | O_CLOEXEC, 0, 0) } as i64;
    if cf < 3 {
        tcp_bad = true;
    } else {
        tcp_bad |= fcntl_getfd(cf as u64) != FD_CLOEXEC as i64;
        let cd = dup(cf as u64);
        if cd < 3 {
            tcp_bad = true;
        } else {
            tcp_bad |= fcntl_getfd(cd as u64) != 0;
            tcp_bad |= close(cd as u64) != 0;
        }
        let cd2 = dup2(cf as u64, 50);
        if cd2 != 50 {
            tcp_bad = true;
        } else {
            tcp_bad |= fcntl_getfd(50) != 0;
            tcp_bad |= close(50) != 0;
        }
        tcp_bad |= close(cf as u64) != 0;
    }
    if tcp_bad {
        puts("probe: tcp FAIL\n");
        exit(1);
    }
    // Environment ABI 69-71: hostile name/value/output pointers and a
    // read-only page are rejected before the table is touched (the value
    // pointers are rejected by the same translate rule as every syscall).
    let mut env_bad = false;
    let mut buf = [0u8; 16];
    for &ptr in &bad {
        env_bad |= unsafe { raw_syscall(SYS_ENV_SET, ptr, c"x".as_ptr() as u64, 0) } != u64::MAX;
        env_bad |= unsafe { raw_syscall(SYS_ENV_SET, c"X".as_ptr() as u64, ptr, 0) } != u64::MAX;
        env_bad |= unsafe { raw_syscall(SYS_ENV_GET, ptr, buf.as_mut_ptr() as u64, 8) } != u64::MAX;
        env_bad |= unsafe { raw_syscall(SYS_ENV_GET, c"X".as_ptr() as u64, ptr, 8) } != u64::MAX;
        env_bad |= unsafe { raw_syscall(SYS_ENV_DUMP, 0, ptr, 8) } != u64::MAX;
    }
    let ro = unsafe { raw_syscall(SYS_MMAP, 0, 4096, PROT_READ) };
    if ro == u64::MAX || ro == 0 {
        env_bad = true;
    } else {
        env_bad |= unsafe { raw_syscall(SYS_ENV_GET, c"X".as_ptr() as u64, ro, 8) } != u64::MAX;
        env_bad |= unsafe { raw_syscall(SYS_ENV_DUMP, 0, ro, 8) } != u64::MAX;
        env_bad |= unsafe { raw_syscall(SYS_MUNMAP, ro, 4096, 0) } != 0;
    }
    if env_bad {
        puts("probe: env FAIL\n");
        exit(1);
    }

    // ABI extension 73-78: hostile pointers, read-only destinations and bad
    // fds are rejected with -1; valid calls behave as documented.
    let mut abi_bad = false;
    for &ptr in &bad {
        abi_bad |= unsafe { raw_syscall(SYS_TRUNCATE, ptr, 0, 0) } != u64::MAX;
        abi_bad |= unsafe { raw_syscall(SYS_GETRANDOM, ptr, 16, 0) } != u64::MAX;
        abi_bad |= unsafe { raw_syscall(SYS_GETSOCKNAME, 63, ptr, 0) } != u64::MAX;
    }
    abi_bad |= unsafe { raw_syscall(SYS_FTRUNCATE, 63, 0, 0) } != u64::MAX;
    abi_bad |= unsafe { raw_syscall(SYS_FSYNC, 63, 0, 0) } != u64::MAX;
    let mut abi_addr = [0u8; 8];
    abi_bad |=
        unsafe { raw_syscall(SYS_GETSOCKNAME, 63, abi_addr.as_mut_ptr() as u64, 0) } != u64::MAX;
    abi_bad |=
        unsafe { raw_syscall(SYS_GETSOCKNAME, 0, abi_addr.as_mut_ptr() as u64, 0) } != u64::MAX;
    let ro = unsafe { raw_syscall(SYS_MMAP, 0, 4096, PROT_READ) };
    if ro == u64::MAX || ro == 0 {
        abi_bad = true;
    } else {
        let _ = unsafe { core::ptr::read_volatile(ro as *const u8) };
        abi_bad |= unsafe { raw_syscall(SYS_GETRANDOM, ro, 16, 0) } != u64::MAX;
        let s = unsafe { raw_syscall(SYS_SOCKET, SOCK_DGRAM, 0, 0) };
        if s == u64::MAX || s < 3 {
            abi_bad = true;
        } else {
            abi_bad |= unsafe { raw_syscall(SYS_GETSOCKNAME, s, ro, 0) } != u64::MAX;
            let mut addr = [0u8; 8];
            let r = unsafe { raw_syscall(SYS_GETSOCKNAME, s, addr.as_mut_ptr() as u64, 0) };
            if r != 0 || u16::from_le_bytes([addr[4], addr[5]]) != 0 {
                abi_bad = true;
            }
            if close(s) != 0 {
                abi_bad = true;
            }
        }
        abi_bad |= unsafe { raw_syscall(SYS_MUNMAP, ro, 4096, 0) } != 0;
    }
    let mut rnd = [0u8; 16];
    abi_bad |= unsafe { raw_syscall(SYS_GETRANDOM, rnd.as_mut_ptr() as u64, 16, 0) } != 16;
    let ffd = unsafe { raw_syscall(SYS_OPEN, c"demo.txt".as_ptr() as u64, O_RDONLY, 0) };
    if ffd == u64::MAX {
        abi_bad = true;
    } else {
        abi_bad |= unsafe { raw_syscall(SYS_FSYNC, ffd, 0, 0) } != 0;
        abi_bad |= unsafe { raw_syscall(SYS_FTRUNCATE, ffd, 0, 0) } != u64::MAX;
        if close(ffd) != 0 {
            abi_bad = true;
        }
    }
    abi_bad |= unsafe { raw_syscall(SYS_GETPPID, 0, 0, 0) } == u64::MAX;
    abi_bad |=
        unsafe { raw_syscall(SYS_TRUNCATE, c"no-such-file".as_ptr() as u64, 0, 0) } != u64::MAX;
    if abi_bad {
        puts("probe: abi FAIL\n");
        exit(1);
    }
    if leak {
        puts(PROBE_LEAK);
    } else {
        puts(PROBE_OK);
    }
    exit(0)
}
