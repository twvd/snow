//! The gateway's portmapper: RPC program 100000, version 2 (RFC 1057, appendix A)
//!
//! Its CALLIT procedure carries a call to another program: its program, version, procedure and
//! arguments. A client broadcasts it to find a server, and the reply is that program's port and
//! results. A call that a server can't answer gets no reply. Its GETPORT procedure tells the port
//! of a program.

use smoltcp::wire::Ipv4Address;

use crate::rpc::{Call, Refusal, Results, Xdr, push_opaque, push_word};
use crate::{bootparam, netinfo};

/// UDP port of the portmapper
pub const PORT: u16 = 111;

const PROGRAM: u32 = 100000;
const VERSION: u32 = 2;
const NULL: u32 = 0;
const GETPORT: u32 = 3;
const CALLIT: u32 = 5;
/// GETPORT's number for a program on UDP
const IPPROTO_UDP: u32 = 17;

/// Answers a call to the portmapper from the system named `host_name`. With `netinfo`, NetInfo's
/// binder is a program here. None: no reply.
pub fn answer(
    message: &[u8],
    host_name: &str,
    gateway_ip: Ipv4Address,
    netinfo: bool,
) -> Option<Vec<u8>> {
    let mut call = Call::parse(message)?;
    if (call.program, call.version) != (PROGRAM, VERSION) {
        return None;
    }
    let results = match call.procedure {
        NULL => Ok(vec![]),
        GETPORT => get_port(&mut call.args, netinfo),
        CALLIT => Ok(pass_on(&mut call.args, host_name, gateway_ip, netinfo).ok()?),
        _ => Err(Refusal::ProcedureUnavailable),
    };
    Some(call.reply(results))
}

/// Tells the port of a program, or 0 for one that isn't here
fn get_port(args: &mut Xdr, netinfo: bool) -> Results {
    let binder = [
        netinfo::BINDER_PROGRAM,
        netinfo::BINDER_VERSION,
        IPPROTO_UDP,
    ];
    let asked = [args.word()?, args.word()?, args.word()?];
    let port = if netinfo && asked == binder {
        netinfo::BINDER_PORT
    } else {
        0
    };
    Ok(u32::from(port).to_be_bytes().to_vec())
}

/// Answers the call that CALLIT carries
fn pass_on(args: &mut Xdr, host_name: &str, gateway_ip: Ipv4Address, netinfo: bool) -> Results {
    let (program, version, procedure) = (args.word()?, args.word()?, args.word()?);
    let args = Xdr(args.opaque()?);
    let (port, results) = match (program, version) {
        (bootparam::PROGRAM, 1) => (
            bootparam::PORT,
            bootparam::answer(procedure, args, host_name, gateway_ip)?,
        ),
        (netinfo::BINDER_PROGRAM, netinfo::BINDER_VERSION) if netinfo => (
            netinfo::BINDER_PORT,
            netinfo::answer_binder(procedure, args)?,
        ),
        _ => return Err(Refusal::ProgramUnavailable),
    };
    let mut res = vec![];
    push_word(&mut res, port.into());
    push_opaque(&mut res, &results);
    Ok(res)
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::rpc::tests::{call, results};

    const GATEWAY: Ipv4Address = Ipv4Address::new(10, 0, 0, 1);

    /// The reply of a gateway with NetInfo
    fn answer(message: &[u8], host_name: &str, gateway_ip: Ipv4Address) -> Option<Vec<u8>> {
        super::answer(message, host_name, gateway_ip, true)
    }

    /// A CALLIT of this program, version and procedure
    pub fn callit(target: [u32; 3], args: &[u8]) -> Vec<u8> {
        let mut callit = vec![];
        for w in target {
            push_word(&mut callit, w);
        }
        push_opaque(&mut callit, args);
        call(PROGRAM, VERSION, CALLIT, &callit)
    }

    /// The "whoami" call of 10.0.0.2
    pub fn whoami_call() -> Vec<u8> {
        let mut args = vec![];
        for w in [1, 10, 0, 0, 2] {
            push_word(&mut args, w);
        }
        callit([bootparam::PROGRAM, 1, 1], &args)
    }

    #[test]
    fn whoami_gets_the_host_name_and_the_router() {
        let reply = answer(&whoami_call(), "snow-0e70ea", GATEWAY).unwrap();
        let mut r = Xdr(results(&reply).unwrap());
        assert_eq!(r.word(), Ok(bootparam::PORT.into()));
        let mut res = Xdr(r.opaque().unwrap());
        assert_eq!(res.opaque().unwrap(), b"snow-0e70ea");
        assert_eq!(res.opaque().unwrap(), b"");
        let router = [0; 5].map(|_| res.word().unwrap());
        assert_eq!(router, [1, 10, 0, 0, 1]);
    }

    /// NeXTSTEP's broadcast for the parent of its domain "local"
    #[test]
    fn the_netinfo_binder_answers_for_its_domain_alone() {
        let bind = |wanted: &[u8]| {
            let mut args = vec![10, 0, 0, 2];
            push_opaque(&mut args, b"local");
            push_opaque(&mut args, wanted);
            callit([netinfo::BINDER_PROGRAM, 1, 8], &args)
        };
        let reply = answer(&bind(b"network"), "snow", GATEWAY).unwrap();
        let mut r = Xdr(results(&reply).unwrap());
        assert_eq!(r.word(), Ok(netinfo::BINDER_PORT.into()));
        assert_eq!(r.opaque(), Ok(&b""[..]));
        assert!(answer(&bind(b"other"), "snow", GATEWAY).is_none());
        assert!(super::answer(&bind(b"network"), "snow", GATEWAY, false).is_none());
    }

    #[test]
    fn other_calls_get_no_answer() {
        for target in [[bootparam::PROGRAM, 1, 2], [100003, 2, 1]] {
            assert!(answer(&callit(target, &[0; 20]), "snow", GATEWAY).is_none());
        }
    }

    #[test]
    fn a_program_has_a_port_or_0() {
        for (program, port) in [(netinfo::BINDER_PROGRAM, netinfo::BINDER_PORT), (100003, 0)] {
            let mut args = vec![];
            for w in [program, 1, IPPROTO_UDP, 0] {
                push_word(&mut args, w);
            }
            let reply = answer(&call(PROGRAM, VERSION, GETPORT, &args), "snow", GATEWAY).unwrap();
            assert_eq!(results(&reply), Ok(&u32::from(port).to_be_bytes()[..]));
        }
    }
}
