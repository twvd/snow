//! The BOOTPARAM "whoami" answer: a NeXT (and a Sun diskless client) asks for its host name
//! with an RPC call broadcast to the portmapper, and waits for it at boot.
//!
//! Sun RPC is RFC 1057: a call is the transaction ID, CALL, the RPC version 2, the program,
//! version and procedure, then the credentials and the verifier (each a flavor and an opaque
//! body). The portmapper's CALLIT (program 100000, version 2, procedure 5, RFC 1057 appendix A)
//! carries a call to another program: its program, version, procedure and arguments, and its
//! reply is that program's port and results. BOOTPARAM is program 100026, version 1; its
//! WHOAMI procedure (1) takes the client's address and returns its host name, its domain name
//! and a router address (SunOS bootparam_prot.x). All of it is XDR: big-endian 32-bit words,
//! strings and opaque data as a length then the bytes padded to 4, and a "char" as a word.

use smoltcp::wire::{
    EthernetAddress, EthernetFrame, EthernetProtocol, IpAddress, IpProtocol, Ipv4Address,
    Ipv4Packet, UdpPacket,
};

/// UDP port of the portmapper
pub const PORTMAP_PORT: u16 = 111;

const CALL: u32 = 0;
const REPLY: u32 = 1;
const RPC_VERSION: u32 = 2;
const MSG_ACCEPTED: u32 = 0;
const SUCCESS: u32 = 0;
const AUTH_NULL: u32 = 0;

const PORTMAP_PROG: u32 = 100000;
const PORTMAP_VERS: u32 = 2;
const PMAPPROC_CALLIT: u32 = 5;

const BOOTPARAM_PROG: u32 = 100026;
const BOOTPARAM_VERS: u32 = 1;
const BOOTPARAMPROC_WHOAMI: u32 = 1;
const IP_ADDR_TYPE: u32 = 1;

/// The port the answer says BOOTPARAM is on; nothing listens there, the gateway only answers
/// through the portmapper
const BOOTPARAM_PORT: u32 = 1017;

/// What the answer says
pub struct Whoami<'a> {
    pub host_name: &'a str,
    pub router: Ipv4Address,
    pub gateway_ip: Ipv4Address,
    pub gateway_mac: EthernetAddress,
}

/// An XDR reader
struct Xdr<'a>(&'a [u8]);

impl Xdr<'_> {
    fn word(&mut self) -> Option<u32> {
        let (w, rest) = self.0.split_first_chunk::<4>()?;
        self.0 = rest;
        Some(u32::from_be_bytes(*w))
    }

    /// Opaque data or a string: its length, then its bytes padded to 4
    fn opaque(&mut self) -> Option<&[u8]> {
        let len = self.word()? as usize;
        let padded = len.checked_add(3)? & !3;
        if self.0.len() < padded {
            return None;
        }
        let (data, rest) = self.0.split_at(padded);
        self.0 = rest;
        Some(&data[..len])
    }
}

fn push_word(out: &mut Vec<u8>, w: u32) {
    out.extend_from_slice(&w.to_be_bytes());
}

fn push_opaque(out: &mut Vec<u8>, data: &[u8]) {
    push_word(out, data.len() as u32);
    out.extend_from_slice(data);
    out.resize(out.len().next_multiple_of(4), 0);
}

/// Whether a frame is a UDP packet to the portmapper port
pub fn is_portmap(packet: &[u8]) -> bool {
    let Ok(eth) = EthernetFrame::new_checked(packet) else {
        return false;
    };
    if eth.ethertype() != EthernetProtocol::Ipv4 {
        return false;
    }
    let Ok(ip) = Ipv4Packet::new_checked(eth.payload()) else {
        return false;
    };
    ip.next_header() == IpProtocol::Udp
        && UdpPacket::new_checked(ip.payload()).is_ok_and(|udp| udp.dst_port() == PORTMAP_PORT)
}

/// The answer to a CALLIT of BOOTPARAM WHOAMI, as an Ethernet frame; None for any other call
pub fn reply(packet: &[u8], whoami: &Whoami) -> Option<Vec<u8>> {
    let eth = EthernetFrame::new_checked(packet).ok()?;
    let ip = Ipv4Packet::new_checked(eth.payload()).ok()?;
    let udp = UdpPacket::new_checked(ip.payload()).ok()?;

    let mut call = Xdr(udp.payload());
    let xid = call.word()?;
    let header = [
        call.word()?,
        call.word()?,
        call.word()?,
        call.word()?,
        call.word()?,
    ];
    if header
        != [
            CALL,
            RPC_VERSION,
            PORTMAP_PROG,
            PORTMAP_VERS,
            PMAPPROC_CALLIT,
        ]
    {
        return None;
    }
    // Credentials and verifier
    for _ in 0..2 {
        call.word()?;
        call.opaque()?;
    }
    // The call CALLIT carries
    if [call.word()?, call.word()?, call.word()?]
        != [BOOTPARAM_PROG, BOOTPARAM_VERS, BOOTPARAMPROC_WHOAMI]
    {
        return None;
    }
    let mut args = Xdr(call.opaque()?);
    if args.word()? != IP_ADDR_TYPE {
        return None;
    }

    // bp_whoami_res: client name, domain name, router address
    let mut res = vec![];
    push_opaque(&mut res, whoami.host_name.as_bytes());
    push_opaque(&mut res, b"");
    push_word(&mut res, IP_ADDR_TYPE);
    for b in whoami.router.octets() {
        push_word(&mut res, u32::from(b));
    }

    let mut rpc = vec![];
    for w in [
        xid,
        REPLY,
        MSG_ACCEPTED,
        AUTH_NULL,
        0,
        SUCCESS,
        BOOTPARAM_PORT,
    ] {
        push_word(&mut rpc, w);
    }
    push_opaque(&mut rpc, &res);

    Some(frame(
        whoami,
        eth.src_addr(),
        ip.src_addr(),
        udp.src_port(),
        &rpc,
    ))
}

/// A UDP frame from the gateway's portmapper port to the caller
fn frame(
    whoami: &Whoami,
    dst_mac: EthernetAddress,
    dst_ip: Ipv4Address,
    dst_port: u16,
    payload: &[u8],
) -> Vec<u8> {
    let udp_len = 8 + payload.len();
    let ip_len = 20 + udp_len;
    let mut buf = vec![0u8; 14 + ip_len];

    let mut eth = EthernetFrame::new_unchecked(&mut buf[..]);
    eth.set_dst_addr(dst_mac);
    eth.set_src_addr(whoami.gateway_mac);
    eth.set_ethertype(EthernetProtocol::Ipv4);

    let mut ip = Ipv4Packet::new_unchecked(&mut buf[14..]);
    ip.set_version(4);
    ip.set_header_len(20);
    ip.set_total_len(ip_len as u16);
    ip.set_hop_limit(64);
    ip.set_next_header(IpProtocol::Udp);
    ip.set_src_addr(whoami.gateway_ip);
    ip.set_dst_addr(dst_ip);
    ip.fill_checksum();

    let mut udp = UdpPacket::new_unchecked(&mut buf[34..]);
    udp.set_src_port(PORTMAP_PORT);
    udp.set_dst_port(dst_port);
    udp.set_len(udp_len as u16);
    udp.payload_mut().copy_from_slice(payload);
    udp.fill_checksum(
        &IpAddress::Ipv4(whoami.gateway_ip),
        &IpAddress::Ipv4(dst_ip),
    );
    buf
}

#[cfg(test)]
mod tests {
    use super::*;

    const CLIENT_MAC: EthernetAddress = EthernetAddress([0x00, 0x00, 0x0F, 0x0E, 0x70, 0xEA]);

    fn whoami() -> Whoami<'static> {
        Whoami {
            host_name: "snow-0e70ea",
            router: Ipv4Address::new(10, 0, 0, 1),
            gateway_ip: Ipv4Address::new(10, 0, 0, 1),
            gateway_mac: EthernetAddress([0xAA, 0x55, 0xAA, 0x55, 0xAA, 0x55]),
        }
    }

    /// A CALLIT broadcast by 10.0.0.2:2560, of this program and procedure
    fn callit(prog: u32, proc_: u32) -> Vec<u8> {
        let mut rpc = vec![];
        for w in [
            0x1234_5678,
            CALL,
            RPC_VERSION,
            PORTMAP_PROG,
            PORTMAP_VERS,
            PMAPPROC_CALLIT,
        ] {
            push_word(&mut rpc, w);
        }
        // AUTH_UNIX credentials: stamp, machine name, uid, gid, no other gids
        let mut cred = vec![];
        push_word(&mut cred, 0);
        push_opaque(&mut cred, b"");
        for w in [0, 0, 0] {
            push_word(&mut cred, w);
        }
        push_word(&mut rpc, 1);
        push_opaque(&mut rpc, &cred);
        push_word(&mut rpc, AUTH_NULL);
        push_opaque(&mut rpc, b"");
        for w in [prog, BOOTPARAM_VERS, proc_] {
            push_word(&mut rpc, w);
        }
        let mut args = vec![];
        for w in [IP_ADDR_TYPE, 10, 0, 0, 2] {
            push_word(&mut args, w);
        }
        push_opaque(&mut rpc, &args);
        let client = Whoami {
            gateway_ip: Ipv4Address::new(10, 0, 0, 2),
            gateway_mac: CLIENT_MAC,
            ..whoami()
        };
        let mut f = frame(
            &client,
            EthernetAddress::BROADCAST,
            Ipv4Address::new(10, 255, 255, 255),
            PORTMAP_PORT,
            &rpc,
        );
        UdpPacket::new_unchecked(&mut f[34..]).set_src_port(2560);
        f
    }

    #[test]
    fn whoami_gets_the_host_name_and_the_router() {
        let call = callit(BOOTPARAM_PROG, BOOTPARAMPROC_WHOAMI);
        assert!(is_portmap(&call));
        let reply = reply(&call, &whoami()).unwrap();
        let eth = EthernetFrame::new_checked(&reply[..]).unwrap();
        assert_eq!(eth.dst_addr(), CLIENT_MAC);
        let ip = Ipv4Packet::new_checked(eth.payload()).unwrap();
        assert!(ip.verify_checksum());
        assert_eq!(ip.dst_addr(), Ipv4Address::new(10, 0, 0, 2));
        let udp = UdpPacket::new_checked(ip.payload()).unwrap();
        assert_eq!((udp.src_port(), udp.dst_port()), (PORTMAP_PORT, 2560));

        let mut r = Xdr(udp.payload());
        let words: Vec<u32> = (0..7).map(|_| r.word().unwrap()).collect();
        assert_eq!(
            words,
            [
                0x1234_5678,
                REPLY,
                MSG_ACCEPTED,
                AUTH_NULL,
                0,
                SUCCESS,
                BOOTPARAM_PORT
            ]
        );
        let mut res = Xdr(r.opaque().unwrap());
        assert_eq!(res.opaque().unwrap(), b"snow-0e70ea");
        assert_eq!(res.opaque().unwrap(), b"");
        let router: Vec<u32> = (0..5).map(|_| res.word().unwrap()).collect();
        assert_eq!(router, [IP_ADDR_TYPE, 10, 0, 0, 1]);
    }

    #[test]
    fn other_calls_get_no_answer() {
        assert!(reply(&callit(BOOTPARAM_PROG, 2), &whoami()).is_none());
        assert!(reply(&callit(100003, BOOTPARAMPROC_WHOAMI), &whoami()).is_none());
    }
}
