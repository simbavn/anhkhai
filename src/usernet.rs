//! User-mode networking backend for virtio-net (no TAP/root needed).
//!
//! Guest network follows the emulator convention:
//!   guest 10.0.2.15/24, gateway 10.0.2.2, DNS 10.0.2.3, DHCP server 10.0.2.2
//!
//! Implemented: ARP replies, DHCP offer/ack, ICMP echo, UDP NAT and DNS
//! forwarding through real host sockets, and a minimal TCP proxy
//! (SYN -> host TcpStream, data both ways, FIN). This is the path Clash
//! of Clans traffic would take; it is not a full NAT/firewall stack.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{Ipv4Addr, TcpStream, UdpSocket};
use std::time::Duration;

pub const GUEST_IP: [u8; 4] = [10, 0, 2, 15];
pub const GATEWAY_IP: [u8; 4] = [10, 0, 2, 2];
pub const DNS_IP: [u8; 4] = [10, 0, 2, 3];
pub const GATEWAY_MAC: [u8; 6] = [0x52, 0x55, 0x0A, 0x00, 0x02, 0x02];

fn checksum(data: &[u8]) -> u16 {
    let mut sum: u32 = 0;
    let mut i = 0;
    while i + 1 < data.len() {
        sum += u16::from_be_bytes([data[i], data[i + 1]]) as u32;
        i += 2;
    }
    if i < data.len() {
        sum += (data[i] as u32) << 8;
    }
    while sum >> 16 != 0 {
        sum = (sum & 0xFFFF) + (sum >> 16);
    }
    !(sum as u16)
}

fn eth(dst: [u8; 6], ethertype: u16, payload: &[u8]) -> Vec<u8> {
    let mut f = Vec::with_capacity(14 + payload.len());
    f.extend_from_slice(&dst);
    f.extend_from_slice(&GATEWAY_MAC);
    f.extend_from_slice(&ethertype.to_be_bytes());
    f.extend_from_slice(payload);
    f
}

fn ipv4(src: [u8; 4], dst: [u8; 4], proto: u8, payload: &[u8]) -> Vec<u8> {
    let total = 20 + payload.len();
    let mut p = Vec::with_capacity(total);
    p.push(0x45);
    p.push(0);
    p.extend_from_slice(&(total as u16).to_be_bytes());
    p.extend_from_slice(&0u16.to_be_bytes()); // id
    p.extend_from_slice(&0x4000u16.to_be_bytes()); // DF
    p.push(64); // TTL
    p.push(proto);
    p.extend_from_slice(&0u16.to_be_bytes()); // checksum placeholder
    p.extend_from_slice(&src);
    p.extend_from_slice(&dst);
    let c = checksum(&p);
    p[10..12].copy_from_slice(&c.to_be_bytes());
    p.extend_from_slice(payload);
    p
}

fn udp_packet(
    guest_mac: [u8; 6],
    src_ip: [u8; 4],
    src_port: u16,
    dst_ip: [u8; 4],
    dst_port: u16,
    data: &[u8],
) -> Vec<u8> {
    let mut u = Vec::with_capacity(8 + data.len());
    u.extend_from_slice(&src_port.to_be_bytes());
    u.extend_from_slice(&dst_port.to_be_bytes());
    u.extend_from_slice(&((8 + data.len()) as u16).to_be_bytes());
    u.extend_from_slice(&0u16.to_be_bytes()); // checksum optional for IPv4
    u.extend_from_slice(data);
    eth(guest_mac, 0x0800, &ipv4(src_ip, dst_ip, 17, &u))
}

struct TcpConn {
    stream: TcpStream,
    guest_seq_next: u32, // next seq we expect from guest
    our_seq: u32,        // next seq we send to guest
    established: bool,
}

pub struct UserNet {
    guest_mac: [u8; 6],
    udp_sockets: HashMap<(u16, [u8; 4], u16), UdpSocket>,
    tcp_conns: HashMap<(u16, [u8; 4], u16), TcpConn>,
    pub dhcp_leases: u64,
    pub udp_forwarded: u64,
    pub tcp_connections: u64,
}

impl UserNet {
    pub fn new(guest_mac: [u8; 6]) -> UserNet {
        UserNet {
            guest_mac,
            udp_sockets: HashMap::new(),
            tcp_conns: HashMap::new(),
            dhcp_leases: 0,
            udp_forwarded: 0,
            tcp_connections: 0,
        }
    }

    /// Handle one Ethernet frame from the guest; returns frames to
    /// deliver back into the guest RX queue.
    pub fn handle_frame(&mut self, frame: &[u8]) -> Vec<Vec<u8>> {
        if frame.len() < 14 {
            return Vec::new();
        }
        let ethertype = u16::from_be_bytes([frame[12], frame[13]]);
        match ethertype {
            0x0806 => self.handle_arp(&frame[14..]).into_iter().collect(),
            0x0800 => self.handle_ipv4(&frame[14..]),
            _ => Vec::new(),
        }
    }

    fn handle_arp(&mut self, arp: &[u8]) -> Option<Vec<u8>> {
        if arp.len() < 28 {
            return None;
        }
        let oper = u16::from_be_bytes([arp[6], arp[7]]);
        if oper != 1 {
            return None; // only requests
        }
        let sender_mac: [u8; 6] = arp[8..14].try_into().unwrap();
        let sender_ip: [u8; 4] = arp[14..18].try_into().unwrap();
        let target_ip: [u8; 4] = arp[24..28].try_into().unwrap();
        if target_ip != GATEWAY_IP && target_ip != DNS_IP {
            return None;
        }
        let mut reply = Vec::with_capacity(28);
        reply.extend_from_slice(&1u16.to_be_bytes()); // ethernet
        reply.extend_from_slice(&0x0800u16.to_be_bytes());
        reply.push(6);
        reply.push(4);
        reply.extend_from_slice(&2u16.to_be_bytes()); // reply
        reply.extend_from_slice(&GATEWAY_MAC);
        reply.extend_from_slice(&target_ip);
        reply.extend_from_slice(&sender_mac);
        reply.extend_from_slice(&sender_ip);
        Some(eth(sender_mac, 0x0806, &reply))
    }

    fn handle_ipv4(&mut self, pkt: &[u8]) -> Vec<Vec<u8>> {
        if pkt.len() < 20 {
            return Vec::new();
        }
        let ihl = ((pkt[0] & 0x0F) as usize) * 4;
        if pkt.len() < ihl {
            return Vec::new();
        }
        let proto = pkt[9];
        let src_ip: [u8; 4] = pkt[12..16].try_into().unwrap();
        let dst_ip: [u8; 4] = pkt[16..20].try_into().unwrap();
        let payload = &pkt[ihl..];
        match proto {
            1 => self.handle_icmp(src_ip, dst_ip, payload).into_iter().collect(),
            17 => self.handle_udp(src_ip, dst_ip, payload),
            6 => self.handle_tcp(src_ip, dst_ip, payload),
            _ => Vec::new(),
        }
    }

    fn handle_icmp(&mut self, src_ip: [u8; 4], dst_ip: [u8; 4], icmp: &[u8]) -> Option<Vec<u8>> {
        if icmp.len() < 8 || icmp[0] != 8 {
            return None; // echo request only
        }
        let mut reply = icmp.to_vec();
        reply[0] = 0; // echo reply
        reply[2] = 0;
        reply[3] = 0;
        let c = checksum(&reply);
        reply[2..4].copy_from_slice(&c.to_be_bytes());
        Some(eth(
            self.guest_mac,
            0x0800,
            &ipv4(dst_ip, src_ip, 1, &reply),
        ))
    }

    fn handle_udp(&mut self, src_ip: [u8; 4], dst_ip: [u8; 4], udp: &[u8]) -> Vec<Vec<u8>> {
        if udp.len() < 8 {
            return Vec::new();
        }
        let src_port = u16::from_be_bytes([udp[0], udp[1]]);
        let dst_port = u16::from_be_bytes([udp[2], udp[3]]);
        let data = &udp[8..];

        // DHCP: guest 0.0.0.0:68 -> broadcast:67
        if dst_port == 67 && src_port == 68 {
            return self.handle_dhcp(data).into_iter().collect();
        }

        // DNS to 10.0.2.3:53 forwards to a real resolver; other UDP NATs
        // to the destination as-is.
        let (target_ip, target_port) = if dst_ip == DNS_IP && dst_port == 53 {
            ([8, 8, 8, 8], 53)
        } else {
            (dst_ip, dst_port)
        };
        let key = (src_port, target_ip, target_port);
        if !self.udp_sockets.contains_key(&key) {
            match UdpSocket::bind("0.0.0.0:0") {
                Ok(sock) => {
                    let _ = sock.set_read_timeout(Some(Duration::from_millis(800)));
                    self.udp_sockets.insert(key, sock);
                }
                Err(_) => return Vec::new(),
            }
        }
        let sock = self.udp_sockets.get(&key).unwrap();
        let target = std::net::SocketAddr::from((Ipv4Addr::from(target_ip), target_port));
        if sock.send_to(data, target).is_err() {
            return Vec::new();
        }
        self.udp_forwarded += 1;
        let mut buf = [0u8; 2048];
        match sock.recv_from(&mut buf) {
            Ok((n, _)) => vec![udp_packet(
                self.guest_mac,
                dst_ip,
                dst_port,
                src_ip,
                src_port,
                &buf[..n],
            )],
            Err(_) => Vec::new(),
        }
    }

    fn handle_dhcp(&mut self, dhcp: &[u8]) -> Option<Vec<u8>> {
        if dhcp.len() < 240 || dhcp[0] != 1 {
            return None;
        }
        let xid: [u8; 4] = dhcp[4..8].try_into().unwrap();
        let chaddr: [u8; 6] = dhcp[28..34].try_into().unwrap();
        // Find message type option (53).
        let mut msg_type = 0u8;
        let mut i = 240;
        while i + 1 < dhcp.len() {
            let code = dhcp[i];
            if code == 255 {
                break;
            }
            if code == 0 {
                i += 1;
                continue;
            }
            let len = dhcp[i + 1] as usize;
            if code == 53 && len >= 1 && i + 2 < dhcp.len() {
                msg_type = dhcp[i + 2];
            }
            i += 2 + len;
        }
        let reply_type = match msg_type {
            1 => 2, // DISCOVER -> OFFER
            3 => 5, // REQUEST -> ACK
            _ => return None,
        };
        if reply_type == 5 {
            self.dhcp_leases += 1;
        }
        let mut resp = vec![0u8; 240];
        resp[0] = 2; // BOOTREPLY
        resp[1] = 1; // ethernet
        resp[2] = 6;
        resp[4..8].copy_from_slice(&xid);
        resp[16..20].copy_from_slice(&GUEST_IP); // yiaddr
        resp[20..24].copy_from_slice(&GATEWAY_IP); // siaddr
        resp[28..34].copy_from_slice(&chaddr);
        resp[236..240].copy_from_slice(&[99, 130, 83, 99]); // magic cookie
        let mut opts = Vec::new();
        let mut opt = |code: u8, data: &[u8]| {
            opts.push(code);
            opts.push(data.len() as u8);
            opts.extend_from_slice(data);
        };
        opt(53, &[reply_type]);
        opt(54, &GATEWAY_IP); // server id
        opt(51, &86400u32.to_be_bytes()); // lease 1 day
        opt(1, &[255, 255, 255, 0]); // subnet mask
        opt(3, &GATEWAY_IP); // router
        opt(6, &DNS_IP); // DNS
        opt(28, &[10, 0, 2, 255]); // broadcast
        opts.push(255);
        resp.extend_from_slice(&opts);
        Some(udp_packet(
            [0xFF; 6],
            GATEWAY_IP,
            67,
            [255, 255, 255, 255],
            68,
            &resp,
        ))
    }

    fn tcp_segment(
        guest_mac: [u8; 6],
        src_ip: [u8; 4],
        src_port: u16,
        dst_ip: [u8; 4],
        dst_port: u16,
        seq: u32,
        ack: u32,
        flags: u8,
        data: &[u8],
    ) -> Vec<u8> {
        let mut t = Vec::with_capacity(20 + data.len());
        t.extend_from_slice(&src_port.to_be_bytes());
        t.extend_from_slice(&dst_port.to_be_bytes());
        t.extend_from_slice(&seq.to_be_bytes());
        t.extend_from_slice(&ack.to_be_bytes());
        t.push(5 << 4); // data offset
        t.push(flags);
        t.extend_from_slice(&65535u16.to_be_bytes()); // window
        t.extend_from_slice(&0u16.to_be_bytes()); // checksum placeholder
        t.extend_from_slice(&0u16.to_be_bytes()); // urgent
        t.extend_from_slice(data);
        // pseudo-header checksum
        let mut pseudo = Vec::new();
        pseudo.extend_from_slice(&src_ip);
        pseudo.extend_from_slice(&dst_ip);
        pseudo.push(0);
        pseudo.push(6);
        pseudo.extend_from_slice(&(t.len() as u16).to_be_bytes());
        pseudo.extend_from_slice(&t);
        let c = checksum(&pseudo);
        t[16..18].copy_from_slice(&c.to_be_bytes());
        eth(guest_mac, 0x0800, &ipv4(src_ip, dst_ip, 6, &t))
    }

    fn handle_tcp(&mut self, src_ip: [u8; 4], dst_ip: [u8; 4], tcp: &[u8]) -> Vec<Vec<u8>> {
        if tcp.len() < 20 {
            return Vec::new();
        }
        let src_port = u16::from_be_bytes([tcp[0], tcp[1]]);
        let dst_port = u16::from_be_bytes([tcp[2], tcp[3]]);
        let seq = u32::from_be_bytes(tcp[4..8].try_into().unwrap());
        let data_off = ((tcp[12] >> 4) as usize) * 4;
        let flags = tcp[13];
        let data = if tcp.len() > data_off {
            &tcp[data_off..]
        } else {
            &[]
        };
        const SYN: u8 = 0x02;
        const ACK: u8 = 0x10;
        const FIN: u8 = 0x01;
        const PSH: u8 = 0x08;
        const RST: u8 = 0x04;
        let key = (src_port, dst_ip, dst_port);
        let mut out = Vec::new();

        if flags & SYN != 0 && flags & ACK == 0 {
            // New connection: connect to the real destination.
            let target = std::net::SocketAddr::from((Ipv4Addr::from(dst_ip), dst_port));
            match TcpStream::connect_timeout(&target, Duration::from_secs(3)) {
                Ok(stream) => {
                    let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
                    let _ = stream.set_nodelay(true);
                    self.tcp_connections += 1;
                    self.tcp_conns.insert(
                        key,
                        TcpConn {
                            stream,
                            guest_seq_next: seq.wrapping_add(1),
                            our_seq: 0x1000,
                            established: false,
                        },
                    );
                    out.push(Self::tcp_segment(self.guest_mac, 
                        dst_ip,
                        dst_port,
                        src_ip,
                        src_port,
                        0x1000,
                        seq.wrapping_add(1),
                        SYN | ACK,
                        &[],
                    ));
                    if let Some(conn) = self.tcp_conns.get_mut(&key) {
                        conn.our_seq = 0x1001;
                    }
                }
                Err(_) => {
                    out.push(Self::tcp_segment(self.guest_mac, 
                        dst_ip,
                        dst_port,
                        src_ip,
                        src_port,
                        0,
                        seq.wrapping_add(1),
                        RST | ACK,
                        &[],
                    ));
                }
            }
            return out;
        }

        let Some(conn) = self.tcp_conns.get_mut(&key) else {
            return out;
        };
        if flags & ACK != 0 {
            conn.established = true;
        }
        if !data.is_empty() {
            let _ = conn.stream.write_all(data);
            conn.guest_seq_next = seq.wrapping_add(data.len() as u32);
            out.push(Self::tcp_segment(self.guest_mac, 
                dst_ip,
                dst_port,
                src_ip,
                src_port,
                conn.our_seq,
                conn.guest_seq_next,
                ACK,
                &[],
            ));
        }
        // Drain whatever the server sent back.
        let mut buf = [0u8; 4096];
        match conn.stream.read(&mut buf) {
            Ok(0) => {
                out.push(Self::tcp_segment(self.guest_mac, 
                    dst_ip,
                    dst_port,
                    src_ip,
                    src_port,
                    conn.our_seq,
                    conn.guest_seq_next,
                    FIN | ACK,
                    &[],
                ));
                conn.our_seq = conn.our_seq.wrapping_add(1);
            }
            Ok(n) => {
                out.push(Self::tcp_segment(self.guest_mac, 
                    dst_ip,
                    dst_port,
                    src_ip,
                    src_port,
                    conn.our_seq,
                    conn.guest_seq_next,
                    PSH | ACK,
                    &buf[..n],
                ));
                conn.our_seq = conn.our_seq.wrapping_add(n as u32);
            }
            Err(_) => {}
        }
        if flags & FIN != 0 {
            let _ = conn.stream.shutdown(std::net::Shutdown::Write);
            conn.guest_seq_next = conn.guest_seq_next.wrapping_add(1);
            out.push(Self::tcp_segment(self.guest_mac, 
                dst_ip,
                dst_port,
                src_ip,
                src_port,
                conn.our_seq,
                conn.guest_seq_next,
                ACK,
                &[],
            ));
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const GUEST_MAC: [u8; 6] = [0x52, 0x54, 0x00, 0x12, 0x34, 0x56];

    fn guest_eth(ethertype: u16, payload: &[u8]) -> Vec<u8> {
        let mut f = Vec::new();
        f.extend_from_slice(&GATEWAY_MAC);
        f.extend_from_slice(&GUEST_MAC);
        f.extend_from_slice(&ethertype.to_be_bytes());
        f.extend_from_slice(payload);
        f
    }

    #[test]
    fn arp_and_dhcp_and_icmp() {
        let mut net = UserNet::new(GUEST_MAC);
        // ARP request for gateway
        let mut arp = Vec::new();
        arp.extend_from_slice(&1u16.to_be_bytes());
        arp.extend_from_slice(&0x0800u16.to_be_bytes());
        arp.push(6);
        arp.push(4);
        arp.extend_from_slice(&1u16.to_be_bytes());
        arp.extend_from_slice(&GUEST_MAC);
        arp.extend_from_slice(&GUEST_IP);
        arp.extend_from_slice(&[0; 6]);
        arp.extend_from_slice(&GATEWAY_IP);
        let out = net.handle_frame(&guest_eth(0x0806, &arp));
        assert_eq!(out.len(), 1);
        assert_eq!(&out[0][6..12], &GATEWAY_MAC);
        assert_eq!(u16::from_be_bytes([out[0][20], out[0][21]]), 2); // reply

        // DHCP discover -> offer with guest IP
        let mut dhcp = vec![0u8; 240];
        dhcp[0] = 1;
        dhcp[1] = 1;
        dhcp[2] = 6;
        dhcp[4..8].copy_from_slice(&0x12345678u32.to_be_bytes());
        dhcp[28..34].copy_from_slice(&GUEST_MAC);
        dhcp[236..240].copy_from_slice(&[99, 130, 83, 99]);
        dhcp.extend_from_slice(&[53, 1, 1, 255]);
        let mut udp = Vec::new();
        udp.extend_from_slice(&68u16.to_be_bytes());
        udp.extend_from_slice(&67u16.to_be_bytes());
        udp.extend_from_slice(&((8 + dhcp.len()) as u16).to_be_bytes());
        udp.extend_from_slice(&0u16.to_be_bytes());
        udp.extend_from_slice(&dhcp);
        let frame = guest_eth(0x0800, &ipv4([0; 4], [255; 4], 17, &udp));
        let out = net.handle_frame(&frame);
        assert_eq!(out.len(), 1);
        let payload = &out[0][14 + 20 + 8..];
        assert_eq!(payload[0], 2); // BOOTREPLY
        assert_eq!(&payload[16..20], &GUEST_IP);

        // ICMP echo
        let mut icmp = vec![8u8, 0, 0, 0, 0, 1, 0, 1];
        icmp.extend_from_slice(b"pingdata");
        let frame = guest_eth(0x0800, &ipv4(GUEST_IP, GATEWAY_IP, 1, &icmp));
        let out = net.handle_frame(&frame);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0][14 + 20], 0); // echo reply
    }

    #[test]
    fn udp_nat_and_tcp_proxy_to_local_server() {
        // Local UDP echo server
        let udp_server = UdpSocket::bind("127.0.0.1:0").unwrap();
        let udp_port = udp_server.local_addr().unwrap().port();
        std::thread::spawn(move || {
            let mut buf = [0u8; 512];
            if let Ok((n, from)) = udp_server.recv_from(&mut buf) {
                let _ = udp_server.send_to(&buf[..n], from);
            }
        });
        let mut net = UserNet::new(GUEST_MAC);
        let mut udp = Vec::new();
        udp.extend_from_slice(&12345u16.to_be_bytes());
        udp.extend_from_slice(&udp_port.to_be_bytes());
        udp.extend_from_slice(&12u16.to_be_bytes());
        udp.extend_from_slice(&0u16.to_be_bytes());
        udp.extend_from_slice(b"COC!");
        let frame = guest_eth(0x0800, &ipv4(GUEST_IP, [127, 0, 0, 1], 17, &udp));
        let out = net.handle_frame(&frame);
        assert_eq!(out.len(), 1);
        assert_eq!(&out[0][14 + 20 + 8..], b"COC!");
        assert_eq!(net.udp_forwarded, 1);

        // Local TCP server: reads, replies "hello"
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let tcp_port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut buf = [0u8; 64];
                let _ = stream.read(&mut buf);
                let _ = stream.write_all(b"hello");
            }
        });
        let tcp_seg = |seq: u32, ack: u32, flags: u8, data: &[u8]| {
            let mut t = Vec::new();
            t.extend_from_slice(&40000u16.to_be_bytes());
            t.extend_from_slice(&tcp_port.to_be_bytes());
            t.extend_from_slice(&seq.to_be_bytes());
            t.extend_from_slice(&ack.to_be_bytes());
            t.push(5 << 4);
            t.push(flags);
            t.extend_from_slice(&65535u16.to_be_bytes());
            t.extend_from_slice(&0u16.to_be_bytes());
            t.extend_from_slice(&0u16.to_be_bytes());
            t.extend_from_slice(data);
            guest_eth(0x0800, &ipv4(GUEST_IP, [127, 0, 0, 1], 6, &t))
        };
        // SYN -> SYN-ACK
        let out = net.handle_frame(&tcp_seg(100, 0, 0x02, &[]));
        assert_eq!(out.len(), 1);
        assert_eq!(out[0][14 + 20 + 13], 0x12); // SYN|ACK
        // ACK + data -> ACK + PSH data "hello"
        let out = net.handle_frame(&tcp_seg(101, 0x1001, 0x18, b"hi"));
        assert!(out.len() >= 2);
        let last = out.last().unwrap();
        assert_eq!(&last[14 + 20 + 20..], b"hello");
        assert_eq!(net.tcp_connections, 1);
    }
}
