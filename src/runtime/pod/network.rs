//! `RUN --network=none` in pod mode. The job container cannot create a
//! network namespace, so filter the command instead: IP sockets stay usable
//! on loopback, as in BuildKit's empty namespace, and every other destination
//! gets ENETUNREACH.
//!
//! A pod RUN already has the privileges of the job, so this keeps a build
//! hermetic; it is not a security boundary. The supervisor reads each
//! destination from the caller's memory, which another thread could change
//! after the check.
use anyhow::{Result, ensure};
use serde_json::json;
use std::{
    fs::File,
    io,
    os::{
        fd::{FromRawFd, OwnedFd},
        unix::fs::FileExt,
    },
};

#[cfg(test)]
mod network_tests;

/// Install both filters on the calling thread. Children inherit them.
pub(super) fn restrict() -> Result<()> {
    families()?;
    let listener = notifier()?;
    std::thread::Builder::new()
        .name("pod-network".into())
        .spawn(move || supervise(&listener))?;
    Ok(())
}

// Refuse raw and packet sockets and other families. NETLINK_ROUTE only reads
// interfaces without CAP_NET_ADMIN (`ip addr`, getifaddrs).
fn families() -> Result<()> {
    let arg =
        |index: u8, op: &str, val: i32| json!({"index":index,"type":"dword","op":op,"val":val});
    let mut denied =
        vec![json!({"syscall":"socketpair","args":[arg(0, "ne", nix::libc::AF_UNIX)]})];
    denied.push(json!({"syscall":"socket","args":[
        arg(0, "ne", nix::libc::AF_UNIX), arg(0, "ne", nix::libc::AF_NETLINK),
        arg(0, "ne", nix::libc::AF_INET), arg(0, "ne", nix::libc::AF_INET6),
    ]}));
    denied.push(json!({"syscall":"socket","args":[
        arg(0, "eq", nix::libc::AF_NETLINK), arg(2, "ne", nix::libc::NETLINK_ROUTE),
    ]}));
    for family in [nix::libc::AF_INET, nix::libc::AF_INET6] {
        denied.push(json!({"syscall":"socket","args":[
            arg(0, "eq", family),
            json!({"index":1,"type":"dword","op":{"masked_eq":0xf},"val":nix::libc::SOCK_RAW}),
        ]}));
    }
    let policy = json!({"network":{"mismatch_action":"allow","match_action":{"errno":nix::libc::EAFNOSUPPORT},"filter":denied}});
    let filters = seccompiler::compile_from_json(
        serde_json::to_vec(&policy)?.as_slice(),
        std::env::consts::ARCH.try_into()?,
    )?;
    seccompiler::apply_filter(&filters["network"])?;
    Ok(())
}

#[cfg(target_arch = "x86_64")]
const ARCH: u32 = 0xc000_003e;
#[cfg(target_arch = "aarch64")]
const ARCH: u32 = 0xc000_00b7;

// Classic BPF: report the four calls that name a destination, refuse
// io_uring (it can connect without them), allow the rest.
fn notifier() -> Result<OwnedFd> {
    const LD: u16 = 0x20; // BPF_LD | BPF_W | BPF_ABS
    const JEQ: u16 = 0x15; // BPF_JMP | BPF_JEQ | BPF_K
    const RET: u16 = 0x06; // BPF_RET | BPF_K
    let op = |code, jt, jf, k: u32| nix::libc::sock_filter { code, jt, jf, k };
    let nr = |n: nix::libc::c_long| n as u32;
    let program = [
        op(LD, 0, 0, 4), // seccomp_data.arch
        op(JEQ, 0, 6, ARCH),
        op(LD, 0, 0, 0), // seccomp_data.nr
        op(JEQ, 6, 0, nr(nix::libc::SYS_io_uring_setup)),
        op(JEQ, 4, 0, nr(nix::libc::SYS_connect)),
        op(JEQ, 3, 0, nr(nix::libc::SYS_sendto)),
        op(JEQ, 2, 0, nr(nix::libc::SYS_sendmsg)),
        op(JEQ, 1, 0, nr(nix::libc::SYS_sendmmsg)),
        op(RET, 0, 0, nix::libc::SECCOMP_RET_ALLOW),
        op(RET, 0, 0, nix::libc::SECCOMP_RET_USER_NOTIF),
        op(
            RET,
            0,
            0,
            nix::libc::SECCOMP_RET_ERRNO | nix::libc::ENOSYS as u32,
        ),
    ];
    let prog = nix::libc::sock_fprog {
        len: program.len() as u16,
        filter: program.as_ptr().cast_mut(),
    };
    // SAFETY: the program outlives the call, which copies it.
    let fd = unsafe {
        nix::libc::syscall(
            nix::libc::SYS_seccomp,
            nix::libc::SECCOMP_SET_MODE_FILTER,
            nix::libc::SECCOMP_FILTER_FLAG_NEW_LISTENER,
            &prog,
        )
    };
    ensure!(
        fd >= 0,
        "installing the pod network filter: {}",
        io::Error::last_os_error()
    );
    // SAFETY: the kernel returned a new descriptor that nothing else owns.
    Ok(unsafe { OwnedFd::from_raw_fd(fd as i32) })
}

fn supervise(listener: &OwnedFd) {
    use std::os::fd::AsRawFd;
    let fd = listener.as_raw_fd();
    loop {
        // SAFETY: a zeroed seccomp_notif is the documented RECV input.
        let mut request: nix::libc::seccomp_notif = unsafe { std::mem::zeroed() };
        // SAFETY: the ioctl writes one seccomp_notif.
        if unsafe { nix::libc::ioctl(fd, nix::libc::SECCOMP_IOCTL_NOTIF_RECV, &mut request) } != 0 {
            match io::Error::last_os_error().raw_os_error() {
                Some(nix::libc::EINTR | nix::libc::ENOENT) => continue,
                _ => return,
            }
        }
        let allowed =
            permitted(request.pid, request.data.nr.into(), request.data.args).unwrap_or(false);
        // The memory read is only meaningful if the call is still waiting.
        // SAFETY: the ioctl reads one u64.
        if unsafe { nix::libc::ioctl(fd, nix::libc::SECCOMP_IOCTL_NOTIF_ID_VALID, &request.id) }
            != 0
        {
            continue;
        }
        let response = nix::libc::seccomp_notif_resp {
            id: request.id,
            val: 0,
            error: if allowed { 0 } else { -nix::libc::ENETUNREACH },
            flags: if allowed {
                nix::libc::SECCOMP_USER_NOTIF_FLAG_CONTINUE as u32
            } else {
                0
            },
        };
        // SAFETY: the ioctl reads one seccomp_notif_resp. A caller that was
        // interrupted meanwhile makes it fail with ENOENT, which is harmless.
        unsafe { nix::libc::ioctl(fd, nix::libc::SECCOMP_IOCTL_NOTIF_SEND, &response) };
    }
}

/// Whether the call only reaches loopback or a local socket.
fn permitted(pid: u32, nr: nix::libc::c_long, args: [u64; 6]) -> io::Result<bool> {
    let memory = open_memory(pid)?;
    let read = |address: u64, len: usize| -> io::Result<Vec<u8>> {
        let mut buf = vec![0; len];
        memory.read_exact_at(&mut buf, address)?;
        Ok(buf)
    };
    let mut destinations = Vec::new();
    match nr {
        nix::libc::SYS_connect => destinations.push((args[1], args[2])),
        nix::libc::SYS_sendto => destinations.push((args[4], args[5])),
        nix::libc::SYS_sendmsg => destinations.push(message(&read(args[1], MSGHDR)?)),
        nix::libc::SYS_sendmmsg => {
            let size = std::mem::size_of::<nix::libc::mmsghdr>();
            for i in 0..args[2].min(1024) {
                destinations.push(message(&read(args[1] + i * size as u64, MSGHDR)?));
            }
        }
        _ => return Ok(true),
    }
    for (address, len) in destinations {
        // A connected socket was checked at connect.
        if address == 0 {
            continue;
        }
        let len = (len as usize).min(std::mem::size_of::<nix::libc::sockaddr_storage>());
        if !loopback(&read(address, len)?) {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Open the caller's memory. The job container usually lacks
/// CAP_SYS_PTRACE, so a RUN under another USER is only readable with its own
/// filesystem identity; setfsuid and setfsgid change only this thread.
fn open_memory(pid: u32) -> io::Result<File> {
    let status = std::fs::read_to_string(format!("/proc/{pid}/status"))?;
    let id = |key: &str| {
        status
            .lines()
            .find_map(|l| l.strip_prefix(key))
            .and_then(|ids| ids.split_whitespace().next())
            .and_then(|id| id.parse::<u32>().ok())
            .ok_or_else(|| io::Error::other(format!("no {key} in /proc/{pid}/status")))
    };
    let (uid, gid) = (id("Uid:")?, id("Gid:")?);
    // SAFETY: plain credential syscalls on the calling thread.
    let (old_uid, old_gid) = unsafe { (nix::libc::setfsuid(uid), nix::libc::setfsgid(gid)) };
    let memory = File::open(format!("/proc/{pid}/mem"));
    // SAFETY: as above, back to the previous identity.
    unsafe {
        nix::libc::setfsgid(old_gid as u32);
        nix::libc::setfsuid(old_uid as u32);
    }
    memory
}

const MSGHDR: usize = std::mem::size_of::<nix::libc::msghdr>();

/// The destination of a struct msghdr: msg_name and msg_namelen.
fn message(raw: &[u8]) -> (u64, u64) {
    let name = u64::from_ne_bytes(raw[..8].try_into().unwrap());
    let len = u32::from_ne_bytes(raw[8..12].try_into().unwrap());
    (name, len.into())
}

/// Local sockets and loopback addresses, as an empty network namespace has.
fn loopback(sockaddr: &[u8]) -> bool {
    let Some(family) = sockaddr.get(..2) else {
        return false;
    };
    match i32::from(u16::from_ne_bytes([family[0], family[1]])) {
        nix::libc::AF_UNIX | nix::libc::AF_UNSPEC | nix::libc::AF_NETLINK => true,
        nix::libc::AF_INET => sockaddr.get(4) == Some(&127),
        nix::libc::AF_INET6 => sockaddr.get(8..24).is_some_and(|ip| {
            let ip: [u8; 16] = ip.try_into().unwrap();
            let ip = std::net::Ipv6Addr::from(ip);
            ip.is_loopback() || ip.to_ipv4_mapped().is_some_and(|v4| v4.is_loopback())
        }),
        _ => false,
    }
}
