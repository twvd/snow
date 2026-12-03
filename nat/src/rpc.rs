//! Sun RPC (RFC 1057) for the services of the gateway
//!
//! A call is the transaction ID, CALL, the RPC version 2, the program, version and procedure,
//! then the credentials and the verifier (each a flavor and an opaque body) and the arguments.
//! All of it is XDR (RFC 1014): big-endian 32-bit words, strings and opaque data as a length
//! then the bytes padded to 4, and a "char" as a word.

use smoltcp::wire::{
    EthernetAddress, EthernetFrame, EthernetProtocol, IpAddress, IpProtocol, Ipv4Address,
    Ipv4Packet, UdpPacket,
};

const CALL: u32 = 0;
const REPLY: u32 = 1;
const RPC_VERSION: u32 = 2;
const MSG_ACCEPTED: u32 = 0;
const SUCCESS: u32 = 0;
const AUTH_NULL: u32 = 0;

/// Why a call has no results, as RFC 1057's accept_stat
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refusal {
    ProgramUnavailable = 1,
    ProcedureUnavailable = 3,
    GarbageArguments = 4,
}

/// The results of a call, in XDR
pub type Results = Result<Vec<u8>, Refusal>;

/// An XDR reader
pub struct Xdr<'a>(pub &'a [u8]);

impl<'a> Xdr<'a> {
    pub fn word(&mut self) -> Result<u32, Refusal> {
        let (w, rest) = self
            .0
            .split_first_chunk::<4>()
            .ok_or(Refusal::GarbageArguments)?;
        self.0 = rest;
        Ok(u32::from_be_bytes(*w))
    }

    /// Opaque data or a string: its length, then its bytes padded to 4
    pub fn opaque(&mut self) -> Result<&'a [u8], Refusal> {
        let len = self.word()? as usize;
        let (data, rest) = len
            .checked_next_multiple_of(4)
            .and_then(|padded| self.0.split_at_checked(padded))
            .ok_or(Refusal::GarbageArguments)?;
        self.0 = rest;
        Ok(&data[..len])
    }
}

pub fn push_word(out: &mut Vec<u8>, w: u32) {
    out.extend_from_slice(&w.to_be_bytes());
}

pub fn push_opaque(out: &mut Vec<u8>, data: &[u8]) {
    push_word(out, data.len() as u32);
    out.extend_from_slice(data);
    out.resize(out.len().next_multiple_of(4), 0);
}

/// A call message
pub struct Call<'a> {
    xid: u32,
    pub program: u32,
    pub version: u32,
    pub procedure: u32,
    pub args: Xdr<'a>,
}

impl<'a> Call<'a> {
    /// Reads a call message; None for anything else
    pub fn parse(message: &'a [u8]) -> Option<Self> {
        let mut x = Xdr(message);
        let xid = x.word().ok()?;
        if x.word().ok()? != CALL || x.word().ok()? != RPC_VERSION {
            return None;
        }
        let (program, version, procedure) = (x.word().ok()?, x.word().ok()?, x.word().ok()?);
        // Credentials and verifier
        for _ in 0..2 {
            x.word().ok()?;
            x.opaque().ok()?;
        }
        Some(Self {
            xid,
            program,
            version,
            procedure,
            args: x,
        })
    }

    /// Makes the reply message, with the results or why there are none
    pub fn reply(&self, results: Results) -> Vec<u8> {
        let mut out = vec![];
        for w in [self.xid, REPLY, MSG_ACCEPTED, AUTH_NULL, 0] {
            push_word(&mut out, w);
        }
        match results {
            Ok(results) => {
                push_word(&mut out, SUCCESS);
                out.extend(results);
            }
            Err(refusal) => push_word(&mut out, refusal as u32),
        }
        out
    }
}

/// The destination port of a UDP packet in an Ethernet frame; None for any other frame
pub fn udp_port(packet: &[u8]) -> Option<u16> {
    let eth = EthernetFrame::new_checked(packet).ok()?;
    if eth.ethertype() != EthernetProtocol::Ipv4 {
        return None;
    }
    let ip = Ipv4Packet::new_checked(eth.payload()).ok()?;
    if ip.next_header() != IpProtocol::Udp {
        return None;
    }
    Some(UdpPacket::new_checked(ip.payload()).ok()?.dst_port())
}

/// The payload of a UDP packet in an Ethernet frame
pub fn udp_payload(packet: &[u8]) -> Option<&[u8]> {
    let eth = EthernetFrame::new_checked(packet).ok()?;
    let ip = Ipv4Packet::new_checked(eth.payload()).ok()?;
    Some(UdpPacket::new_checked(ip.payload()).ok()?.payload())
}

/// The frame that takes `payload` back to the sender of a UDP packet, from the gateway and the
/// port the packet went to
pub fn udp_answer(
    packet: &[u8],
    gateway_mac: EthernetAddress,
    gateway_ip: Ipv4Address,
    payload: &[u8],
) -> Option<Vec<u8>> {
    let eth = EthernetFrame::new_checked(packet).ok()?;
    let ip = Ipv4Packet::new_checked(eth.payload()).ok()?;
    let udp = UdpPacket::new_checked(ip.payload()).ok()?;
    Some(udp_frame(
        (gateway_mac, gateway_ip, udp.dst_port()),
        (eth.src_addr(), ip.src_addr(), udp.src_port()),
        payload,
    ))
}

/// A UDP packet in an Ethernet frame, between two ends: Ethernet address, IP address and port
fn udp_frame(
    from: (EthernetAddress, Ipv4Address, u16),
    to: (EthernetAddress, Ipv4Address, u16),
    payload: &[u8],
) -> Vec<u8> {
    let udp_len = 8 + payload.len();
    let ip_len = 20 + udp_len;
    let mut buf = vec![0u8; 14 + ip_len];

    let mut eth = EthernetFrame::new_unchecked(&mut buf[..]);
    eth.set_src_addr(from.0);
    eth.set_dst_addr(to.0);
    eth.set_ethertype(EthernetProtocol::Ipv4);

    let mut ip = Ipv4Packet::new_unchecked(&mut buf[14..]);
    ip.set_version(4);
    ip.set_header_len(20);
    ip.set_total_len(ip_len as u16);
    ip.set_hop_limit(64);
    ip.set_next_header(IpProtocol::Udp);
    ip.set_src_addr(from.1);
    ip.set_dst_addr(to.1);
    ip.fill_checksum();

    let mut udp = UdpPacket::new_unchecked(&mut buf[34..]);
    udp.set_src_port(from.2);
    udp.set_dst_port(to.2);
    udp.set_len(udp_len as u16);
    udp.payload_mut().copy_from_slice(payload);
    udp.fill_checksum(&IpAddress::Ipv4(from.1), &IpAddress::Ipv4(to.1));
    buf
}

#[cfg(test)]
pub mod tests {
    use super::*;

    pub const CLIENT_MAC: [u8; 6] = [0x00, 0x00, 0x0F, 0x0E, 0x70, 0xEA];

    /// A call message with AUTH_UNIX credentials
    pub fn call(program: u32, version: u32, procedure: u32, args: &[u8]) -> Vec<u8> {
        let mut out = vec![];
        for w in [0x1234_5678, CALL, RPC_VERSION, program, version, procedure] {
            push_word(&mut out, w);
        }
        // Stamp, machine name, uid, gid, no other gids
        let mut cred = vec![];
        push_word(&mut cred, 0);
        push_opaque(&mut cred, b"next");
        for w in [0, 0, 0] {
            push_word(&mut cred, w);
        }
        push_word(&mut out, 1);
        push_opaque(&mut out, &cred);
        push_word(&mut out, AUTH_NULL);
        push_opaque(&mut out, b"");
        out.extend(args);
        out
    }

    /// The results in a reply message to `call()`
    pub fn results(reply: &[u8]) -> Result<&[u8], u32> {
        let mut x = Xdr(reply);
        let head = [0; 5].map(|_| x.word().unwrap());
        assert_eq!(head, [0x1234_5678, REPLY, MSG_ACCEPTED, AUTH_NULL, 0]);
        match x.word().unwrap() {
            SUCCESS => Ok(x.0),
            refusal => Err(refusal),
        }
    }

    /// A UDP broadcast by CLIENT_MAC, 10.0.0.2:2560
    pub fn broadcast(port: u16, payload: &[u8]) -> Vec<u8> {
        udp_frame(
            (
                EthernetAddress(CLIENT_MAC),
                Ipv4Address::new(10, 0, 0, 2),
                2560,
            ),
            (
                EthernetAddress::BROADCAST,
                Ipv4Address::new(10, 255, 255, 255),
                port,
            ),
            payload,
        )
    }

    #[test]
    fn the_answer_goes_back_to_the_caller() {
        let gateway = (
            EthernetAddress([0xAA, 0x55, 0xAA, 0x55, 0xAA, 0x55]),
            Ipv4Address::new(10, 0, 0, 1),
        );
        let packet = broadcast(111, b"call");
        assert_eq!(udp_port(&packet), Some(111));
        assert_eq!(udp_payload(&packet), Some(&b"call"[..]));
        let answer = udp_answer(&packet, gateway.0, gateway.1, b"answer").unwrap();
        let eth = EthernetFrame::new_checked(&answer[..]).unwrap();
        assert_eq!(eth.dst_addr(), EthernetAddress(CLIENT_MAC));
        let ip = Ipv4Packet::new_checked(eth.payload()).unwrap();
        assert!(ip.verify_checksum());
        assert_eq!(ip.src_addr(), gateway.1);
        assert_eq!(ip.dst_addr(), Ipv4Address::new(10, 0, 0, 2));
        let udp = UdpPacket::new_checked(ip.payload()).unwrap();
        assert_eq!((udp.src_port(), udp.dst_port()), (111, 2560));
        assert_eq!(udp.payload(), b"answer");
    }

    #[test]
    fn a_cut_message_is_no_call() {
        let message = call(1, 2, 3, b"");
        assert!(Call::parse(&message).is_some());
        for len in 0..message.len() {
            assert!(Call::parse(&message[..len]).is_none(), "{}", len);
        }
        // A length that overflows
        assert!(Xdr(&[0xFF; 8]).opaque().is_err());
    }
}
