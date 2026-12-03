//! The gateway's portmapper: RPC program 100000, version 2 (RFC 1057, appendix A)
//!
//! Its CALLIT procedure carries a call to another program: its program, version, procedure and
//! arguments. A client broadcasts it to find a server, and the reply is that program's port and
//! results. A call that a server can't answer gets no reply.

use smoltcp::wire::Ipv4Address;

use crate::bootparam;
use crate::rpc::{Call, Refusal, Results, Xdr, push_opaque, push_word};

/// UDP port of the portmapper
pub const PORT: u16 = 111;

const PROGRAM: u32 = 100000;
const VERSION: u32 = 2;
const CALLIT: u32 = 5;

/// Answers a call to the portmapper from the system named `host_name`. None: no reply.
pub fn answer(message: &[u8], host_name: &str, gateway_ip: Ipv4Address) -> Option<Vec<u8>> {
    let mut call = Call::parse(message)?;
    if (call.program, call.version, call.procedure) != (PROGRAM, VERSION, CALLIT) {
        return None;
    }
    let results = pass_on(&mut call.args, host_name, gateway_ip).ok()?;
    Some(call.reply(Ok(results)))
}

/// Answers the call that CALLIT carries
fn pass_on(args: &mut Xdr, host_name: &str, gateway_ip: Ipv4Address) -> Results {
    let (program, version, procedure) = (args.word()?, args.word()?, args.word()?);
    let args = Xdr(args.opaque()?);
    let (port, results) = match (program, version) {
        (bootparam::PROGRAM, 1) => (
            bootparam::PORT,
            bootparam::answer(procedure, args, host_name, gateway_ip)?,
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

    #[test]
    fn other_calls_get_no_answer() {
        for target in [[bootparam::PROGRAM, 1, 2], [100003, 2, 1]] {
            assert!(answer(&callit(target, &[0; 20]), "snow", GATEWAY).is_none());
        }
    }
}
