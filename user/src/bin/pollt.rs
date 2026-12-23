//! `SYS_POLL` regression: argument validation, regular files/directories,
//! invalid descriptors, pipe read/write readiness (empty, data, full, EOF,
//! no reader), multi-entry partial results, blocking timeout and wake-up via
//! few child writes, UDP/TCP loopback readiness, console stdin where no
//! input is queued, and an O_RDWR descriptor readable and writable at once.
//!
//! Prints `poll: ok` (exit 0), or `poll: FAIL <n>` (exit 1).

#![no_std]
#![no_main]

use ulib::{
    accept, bind, close, connect, exit, fork, getpid, ip4, listen, open_cstr, pipe, poll,
    raw_syscall, read, recvfrom, sendto, sleep_ms, socket, socket_stream, unlink, uptime_ms, wait,
    write, Line, PollFd, SockAddr, MAX_POLL_FDS, O_CREAT, O_RDONLY, O_RDWR, O_TRUNC, O_WRONLY,
    POLLERR, POLLHUP, POLLIN, POLLNVAL, POLLOUT, STDIN_FILENO, SYS_POLL,
};

const KERNEL_PTR: u64 = 0xffff_ffff_8010_0000;

fn fail(n: u32) -> ! {
    Line::new()
        .str("poll: FAIL ")
        .num(n as u64)
        .str("\n")
        .flush();
    exit(1)
}

fn check(ok: bool, n: u32) {
    if !ok {
        fail(n)
    }
}

fn fd(fd: i32, events: i16) -> PollFd {
    PollFd {
        fd,
        events,
        revents: 0,
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn _start() -> ! {
    // 1: nfds/timeout/pointer validation; negative fds are ignored.
    let mut none: [PollFd; 0] = [];
    check(poll(&mut none, 0) == 0, 1);
    let mut many = [PollFd {
        fd: -1,
        events: 0,
        revents: 0,
    }; MAX_POLL_FDS + 1];
    check(poll(&mut many, 0) == -1, 1);
    let mut one = [fd(-1, POLLIN)];
    check(poll(&mut one, -2) == -1, 1);
    check(poll(&mut one, 0) == 0 && one[0].revents == 0, 1);
    check(
        unsafe { raw_syscall(SYS_POLL, KERNEL_PTR, 1, 0) } == u64::MAX,
        1,
    );
    check(unsafe { raw_syscall(SYS_POLL, 0, 1, 0) } == u64::MAX, 1);

    // 2: regular files and directories are always ready by direction.
    let f = open_cstr(c"demo.txt", O_RDONLY);
    check(f >= 3, 2);
    let mut fds = [fd(f as i32, POLLIN | POLLOUT)];
    check(poll(&mut fds, 0) == 1 && fds[0].revents == POLLIN, 2);
    check(close(f as u64) == 0, 2);
    let dw = open_cstr(c"/tmp/poll.tmp", O_WRONLY | O_CREAT | O_TRUNC);
    check(dw >= 3, 2);
    let mut wfds = [fd(dw as i32, POLLIN | POLLOUT)];
    check(poll(&mut wfds, 0) == 1 && wfds[0].revents == POLLOUT, 2);
    check(close(dw as u64) == 0 && unlink(c"/tmp/poll.tmp") == 0, 2);
    let d = open_cstr(c"/", O_RDONLY);
    check(d >= 3, 2);
    let mut dfds = [fd(d as i32, POLLIN | POLLOUT)];
    check(poll(&mut dfds, 0) == 1 && dfds[0].revents == POLLIN, 2);
    check(close(d as u64) == 0, 2);

    // 3: a closed/invalid descriptor reports POLLNVAL.
    let mut bad = [fd(99, POLLIN | POLLOUT)];
    check(poll(&mut bad, 0) == 1 && bad[0].revents & POLLNVAL != 0, 3);

    // 4: pipe readiness: empty -> timeout, data -> POLLIN, write end space,
    // full -> not writable, last reader gone -> POLLERR|POLLHUP.
    let Some((pr, pw)) = pipe() else { fail(4) };
    let mut rp = [fd(pr as i32, POLLIN)];
    check(poll(&mut rp, 0) == 0 && rp[0].revents == 0, 4);
    check(poll(&mut rp, 30) == 0 && rp[0].revents == 0, 4);
    check(write(pw, b"a") == 1, 4);
    check(poll(&mut rp, 0) == 1 && rp[0].revents & POLLIN != 0, 4);
    let mut b = [0u8; 1];
    check(read(pr, &mut b) == 1 && b[0] == b'a', 4);
    let mut wp = [fd(pw as i32, POLLOUT)];
    check(poll(&mut wp, 0) == 1 && wp[0].revents & POLLOUT != 0, 4);
    let data = [7u8; 4096];
    check(write(pw, &data) == 4096, 4);
    check(poll(&mut wp, 0) == 0 && wp[0].revents == 0, 4);
    let mut db = [0u8; 4096];
    check(read(pr, &mut db) == 4096, 4);
    check(poll(&mut wp, 0) == 1 && wp[0].revents & POLLOUT != 0, 4);
    check(close(pr) == 0, 4);
    check(
        poll(&mut wp, 0) == 1
            && wp[0].revents & POLLERR != 0
            && wp[0].revents & POLLHUP != 0
            && wp[0].revents & POLLOUT == 0,
        4,
    );
    check(close(pw) == 0, 4);

    // 5: pipe read end after the last writer closes: EOF readable + POLLHUP.
    let Some((pr2, pw2)) = pipe() else { fail(5) };
    check(close(pw2) == 0, 5);
    let mut ep = [fd(pr2 as i32, POLLIN)];
    check(
        poll(&mut ep, 0) == 1 && ep[0].revents & POLLIN != 0 && ep[0].revents & POLLHUP != 0,
        5,
    );
    let mut eof = [0u8; 1];
    check(read(pr2, &mut eof) == 0, 5);
    check(close(pr2) == 0, 5);

    // 6: multiple entries: two ready plus one invalid count as 2.
    let Some((mr, mw)) = pipe() else { fail(6) };
    let Some((nr, nw)) = pipe() else { fail(6) };
    let mut multi = [
        fd(mr as i32, POLLIN),
        fd(nw as i32, POLLOUT),
        fd(99, POLLIN),
    ];
    check(poll(&mut multi, 0) == 2, 6);
    check(multi[0].revents == 0, 6);
    check(multi[1].revents & POLLOUT != 0, 6);
    check(multi[2].revents & POLLNVAL != 0, 6);
    check(close(mr) == 0 && close(mw) == 0, 6);
    check(close(nr) == 0 && close(nw) == 0, 6);

    // 7: blocking wake-up on a pipe write from a child, plus a measured
    // timeout on an empty pipe with its writer open.
    let Some((br, bw)) = pipe() else { fail(7) };
    let pid = fork();
    check(pid >= 0, 7);
    if pid == 0 {
        check(close(br) == 0, 7);
        sleep_ms(80);
        let n = write(bw, b"z");
        exit(if n == 1 { 0 } else { 1 });
    }
    check(close(bw) == 0, 7);
    let mut bf = [fd(br as i32, POLLIN)];
    let t0 = uptime_ms();
    let r = poll(&mut bf, 2000);
    let t1 = uptime_ms();
    check(r == 1 && bf[0].revents & POLLIN != 0, 7);
    let elapsed = t1.wrapping_sub(t0);
    check((30..2000).contains(&elapsed), 7);
    check(read(br, &mut b) == 1 && b[0] == b'z', 7);
    let mut st = 0u64;
    check(wait(pid as u64, Some(&mut st)) == pid && st == 0, 7);
    check(close(br) == 0, 7);

    let Some((tr, tw)) = pipe() else { fail(7) };
    let mut tf = [fd(tr as i32, POLLIN)];
    let t0 = uptime_ms();
    let r = poll(&mut tf, 50);
    let t1 = uptime_ms();
    check(r == 0 && tf[0].revents == 0, 7);
    check(t1.wrapping_sub(t0) >= 30, 7);
    check(close(tr) == 0 && close(tw) == 0, 7);

    // 8: UDP loopback readiness: writable without data, readable once a
    // datagram is queued, writable again after draining.
    let port = (43000 + (getpid() as u64 % 1000) * 2) as u16;
    let s = socket();
    check(s >= 3, 8);
    check(bind(s as u64, port) == 0, 8);
    let mut uf = [fd(s as i32, POLLIN | POLLOUT)];
    check(poll(&mut uf, 0) == 1 && uf[0].revents == POLLOUT, 8);
    let dst = SockAddr {
        ip: ip4(10, 0, 2, 15),
        port,
        flags: 0,
    };
    check(sendto(s as u64, b"u", &dst) == 1, 8);
    check(
        poll(&mut uf, 0) == 1 && uf[0].revents & POLLIN != 0 && uf[0].revents & POLLOUT != 0,
        8,
    );
    let mut from = SockAddr {
        ip: 0,
        port: 0,
        flags: 0,
    };
    let mut ub = [0u8; 8];
    check(
        recvfrom(s as u64, &mut ub, &mut from) == 1 && ub[0] == b'u',
        8,
    );
    check(poll(&mut uf, 0) == 1 && uf[0].revents == POLLOUT, 8);
    check(close(s as u64) == 0, 8);

    // 9: TCP loopback: listener POLLIN when a connection is queued, stream
    // POLLOUT while connected, POLLIN on data and on peer EOF.
    let tport = (40000 + (getpid() as u64 % 24000)) as u16;
    let lfd = socket_stream();
    check(lfd >= 3, 9);
    check(bind(lfd as u64, tport) == 0, 9);
    check(listen(lfd as u64, 1) == 0, 9);
    let mut lf = [fd(lfd as i32, POLLIN)];
    check(poll(&mut lf, 0) == 0, 9);
    let cfd = socket_stream();
    check(cfd >= 3, 9);
    let to = SockAddr {
        ip: ip4(127, 0, 0, 1),
        port: tport,
        flags: 0,
    };
    check(connect(cfd as u64, &to) == 0, 9);
    let mut cf = [fd(cfd as i32, POLLIN | POLLOUT)];
    check(poll(&mut cf, 0) == 1 && cf[0].revents & POLLOUT != 0, 9);
    check(poll(&mut lf, 0) == 1 && lf[0].revents & POLLIN != 0, 9);
    let mut peer = SockAddr {
        ip: 0,
        port: 0,
        flags: 0,
    };
    let afd = accept(lfd as u64, Some(&mut peer));
    check(afd >= 3, 9);
    let mut af = [fd(afd as i32, POLLIN | POLLOUT)];
    check(
        poll(&mut af, 0) == 1 && af[0].revents & POLLOUT != 0 && af[0].revents & POLLIN == 0,
        9,
    );
    check(write(cfd as u64, b"hi") == 2, 9);
    check(poll(&mut af, 500) == 1 && af[0].revents & POLLIN != 0, 9);
    let mut tb = [0u8; 2];
    check(read(afd as u64, &mut tb) == 2 && &tb == b"hi", 9);
    check(close(cfd as u64) == 0, 9);
    check(poll(&mut af, 500) == 1 && af[0].revents & POLLIN != 0, 9);
    check(read(afd as u64, &mut tb[..1]) == 0, 9);
    check(close(afd as u64) == 0, 9);
    check(close(lfd as u64) == 0, 9);

    // 10: console stdin with nothing queued: no POLLIN and no POLLOUT.
    let mut sf = [fd(STDIN_FILENO as i32, POLLIN | POLLOUT)];
    check(poll(&mut sf, 0) == 0 && sf[0].revents == 0, 10);

    // 11: an O_RDWR descriptor is readable and writable at once.
    let f = open_cstr(c"/tmp/pollrw.tmp", O_RDWR | O_CREAT | O_TRUNC);
    check(f >= 3, 11);
    let mut rfds = [fd(f as i32, POLLIN | POLLOUT)];
    check(
        poll(&mut rfds, 0) == 1 && rfds[0].revents == POLLIN | POLLOUT,
        11,
    );
    check(close(f as u64) == 0 && unlink(c"/tmp/pollrw.tmp") == 0, 11);

    Line::new().str("poll: ok\n").flush();
    exit(0)
}
