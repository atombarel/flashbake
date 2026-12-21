use super::*;

fn v4(ip: [u8; 4]) -> Vec<u8> {
    let mut raw = vec![0; std::mem::size_of::<nix::libc::sockaddr_in>()];
    raw[..2].copy_from_slice(&(nix::libc::AF_INET as u16).to_ne_bytes());
    raw[2..4].copy_from_slice(&53u16.to_be_bytes());
    raw[4..8].copy_from_slice(&ip);
    raw
}

fn v6(ip: std::net::Ipv6Addr) -> Vec<u8> {
    let mut raw = vec![0; std::mem::size_of::<nix::libc::sockaddr_in6>()];
    raw[..2].copy_from_slice(&(nix::libc::AF_INET6 as u16).to_ne_bytes());
    raw[8..24].copy_from_slice(&ip.octets());
    raw
}

#[test]
fn only_loopback_and_local_sockets_are_reachable() {
    assert!(loopback(&v4([127, 0, 0, 1])));
    assert!(loopback(&v4([127, 1, 2, 3])));
    assert!(!loopback(&v4([1, 1, 1, 1])));
    assert!(!loopback(&v4([10, 0, 0, 1])));
    assert!(loopback(&v6(std::net::Ipv6Addr::LOCALHOST)));
    assert!(loopback(&v6("::ffff:127.0.0.1".parse().unwrap())));
    assert!(!loopback(&v6("::ffff:8.8.8.8".parse().unwrap())));
    assert!(!loopback(&v6("2001:db8::1".parse().unwrap())));
    for family in [
        nix::libc::AF_UNIX,
        nix::libc::AF_UNSPEC,
        nix::libc::AF_NETLINK,
    ] {
        assert!(loopback(&(family as u16).to_ne_bytes()), "{family}");
    }
    assert!(!loopback(&(nix::libc::AF_PACKET as u16).to_ne_bytes()));
    // A truncated address never passes.
    assert!(!loopback(&v4([127, 0, 0, 1])[..4]));
    assert!(!loopback(&[]));
}

#[test]
fn message_headers_give_their_destination() {
    let mut header: nix::libc::msghdr = unsafe { std::mem::zeroed() };
    let name = [0u8; 16];
    header.msg_name = name.as_ptr().cast_mut().cast();
    header.msg_namelen = 16;
    // SAFETY: msghdr is plain data.
    let raw = unsafe { std::slice::from_raw_parts((&raw const header).cast::<u8>(), MSGHDR) };
    assert_eq!(message(raw), (name.as_ptr() as u64, 16));
}

/// The filters stay on the calling thread and its children, so run them in
/// a separate test process.
#[test]
fn a_filtered_command_reaches_loopback_but_not_other_addresses() {
    const CHILD: &str = "FLASHBAKE_POD_NETWORK_TEST";
    if std::env::var_os(CHILD).is_none() {
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "runtime::pod::network::network_tests::a_filtered_command_reaches_loopback_but_not_other_addresses",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .status()
            .unwrap();
        assert!(status.success(), "{status}");
        return;
    }
    restrict().unwrap();
    let errno = |r: std::io::Result<()>| r.err().and_then(|e| e.raw_os_error());
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    std::net::TcpStream::connect(listener.local_addr().unwrap()).unwrap();
    let remote = std::net::TcpStream::connect_timeout(
        &"192.0.2.1:9".parse().unwrap(),
        std::time::Duration::from_secs(2),
    );
    assert_eq!(errno(remote.map(drop)), Some(nix::libc::ENETUNREACH));
    let udp = std::net::UdpSocket::bind("0.0.0.0:0").unwrap();
    udp.send_to(b"x", "127.0.0.1:9").unwrap();
    assert_eq!(
        errno(udp.send_to(b"x", "192.0.2.1:9").map(drop)),
        Some(nix::libc::ENETUNREACH)
    );
    // SAFETY: plain socket calls.
    let raw = unsafe {
        nix::libc::socket(
            nix::libc::AF_INET,
            nix::libc::SOCK_RAW,
            nix::libc::IPPROTO_ICMP,
        )
    };
    assert!(raw < 0);
    let route = unsafe {
        nix::libc::socket(
            nix::libc::AF_NETLINK,
            nix::libc::SOCK_RAW,
            nix::libc::NETLINK_ROUTE,
        )
    };
    assert!(route >= 0);
    let audit = unsafe {
        nix::libc::socket(
            nix::libc::AF_NETLINK,
            nix::libc::SOCK_RAW,
            nix::libc::NETLINK_AUDIT,
        )
    };
    assert!(audit < 0);
}
