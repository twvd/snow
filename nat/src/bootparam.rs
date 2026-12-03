//! The BOOTPARAM "whoami" call: a NeXT (and a Sun diskless client) asks for its host name at
//! boot, with a broadcast through the portmapper, and waits for the answer.
//!
//! BOOTPARAM is program 100026, version 1; its WHOAMI procedure (1) takes the client's address
//! and returns its host name, its domain name and a router address (SunOS bootparam_prot.x).

use smoltcp::wire::Ipv4Address;

use crate::rpc::{Refusal, Results, Xdr, push_opaque, push_word};

pub const PROGRAM: u32 = 100026;

/// The port the portmapper says BOOTPARAM is on; nothing listens there, the gateway only
/// answers through the portmapper
pub const PORT: u16 = 1017;

const WHOAMI: u32 = 1;
const IP_ADDR_TYPE: u32 = 1;

/// Answers a call to BOOTPARAM: WHOAMI gets `host_name`, no domain, and `router`
pub fn answer(procedure: u32, mut args: Xdr, host_name: &str, router: Ipv4Address) -> Results {
    if procedure != WHOAMI {
        return Err(Refusal::ProcedureUnavailable);
    }
    if args.word()? != IP_ADDR_TYPE {
        return Err(Refusal::GarbageArguments);
    }
    let mut res = vec![];
    push_opaque(&mut res, host_name.as_bytes());
    push_opaque(&mut res, b"");
    push_word(&mut res, IP_ADDR_TYPE);
    for b in router.octets() {
        push_word(&mut res, u32::from(b));
    }
    log::info!("BOOTPARAM: whoami is {}", host_name);
    Ok(res)
}
