//! A NetInfo parent domain for the NeXTs on the emulated network
//!
//! NetInfo is the directory service of NeXTSTEP: a tree of domains, each a tree of directories
//! with properties. A NeXT serves its own domain, "local". At boot it broadcasts a call to find
//! the server of the domain above, "network", and waits until one answers or the user presses a
//! key. The gateway answers as the server of a "network" domain which is the root of the domain
//! tree and has nothing in it but what a NeXT needs to accept the server: a /machines directory
//! with the server's own entry.
//!
//! Two RPC programs make the service, as NeXTSTEP's /usr/include/netinfo describes them: the
//! binder, which finds a domain's server and tells its ports (nibind_prot.x), and the domain's
//! server (ni_prot.x), which a NeXT calls over TCP.

use smoltcp::wire::Ipv4Address;

use crate::rpc::{Call, Refusal, Results, Xdr, push_opaque, push_word};

pub const BINDER_PROGRAM: u32 = 200100001;
pub const BINDER_VERSION: u32 = 1;
/// UDP port of the binder on the gateway; NeXTSTEP asks the portmapper for it
pub const BINDER_PORT: u16 = 1018;

const DOMAIN_PROGRAM: u32 = 200100000;
const DOMAIN_VERSION: u32 = 2;
/// UDP and TCP port of the domain's server on the gateway; NeXTSTEP asks the binder for it
pub const DOMAIN_PORT: u16 = 1019;

/// The domain's name, as the binder knows it
const TAG: &[u8] = b"network";

/// The longest call the server takes over TCP
pub const MAX_CALL: usize = 8192;
/// No reply is longer: the whole domain takes a few hundred bytes
pub const MAX_REPLY: usize = 2048;

/// ni_status
const NI_OK: u32 = 0;
const NI_BADID: u32 = 1;
const NI_NODIR: u32 = 5;
const NI_NOPROP: u32 = 6;
const NI_NONAME: u32 = 7;
const NI_NETROOT: u32 = 11;
const NI_RDONLY: u32 = 13;
const NI_NOTAG: u32 = 19;

/// Answers a call to the binder
pub fn answer_binder(procedure: u32, mut args: Xdr) -> Results {
    let mut res = vec![];
    match procedure {
        // PING
        0 => (),
        // GETREGISTER: the ports of a domain's server
        3 => {
            if args.opaque()? == TAG {
                for w in [NI_OK, DOMAIN_PORT.into(), DOMAIN_PORT.into()] {
                    push_word(&mut res, w);
                }
            } else {
                push_word(&mut res, NI_NOTAG);
            }
        }
        // LISTREG: every domain served here
        4 => {
            push_word(&mut res, NI_OK);
            push_word(&mut res, 1);
            push_opaque(&mut res, TAG);
            push_word(&mut res, DOMAIN_PORT.into());
            push_word(&mut res, DOMAIN_PORT.into());
        }
        // BIND: a broadcast that looks for the parent of a client's domain: the client's address
        // and domain, and the domain wanted. Only that domain's server answers.
        8 => {
            args.word()?;
            args.opaque()?;
            if args.opaque()? != TAG {
                return Err(Refusal::ProcedureUnavailable);
            }
            log::info!("NetInfo: a NeXT looks for its parent domain");
        }
        _ => return Err(Refusal::ProcedureUnavailable),
    }
    Ok(res)
}

/// A directory of the domain. Its ID is its place in the list.
struct Directory {
    parent: u32,
    children: &'static [u32],
    /// Names and values: each property here has one value
    properties: Vec<(&'static str, String)>,
}

impl Directory {
    fn has(&self, key: &[u8], value: &[u8]) -> bool {
        self.properties
            .iter()
            .any(|(k, v)| k.as_bytes() == key && v.as_bytes() == value)
    }

    fn push_properties(&self, out: &mut Vec<u8>) {
        push_word(out, self.properties.len() as u32);
        for (key, value) in &self.properties {
            push_opaque(out, key.as_bytes());
            push_values(out, &[value]);
        }
    }
}

/// The whole domain. "serves" tells that the gateway has this domain, "." from the domain's own
/// point of view, under the tag "network".
fn directories(gateway_ip: Ipv4Address) -> [Directory; 3] {
    [
        Directory {
            parent: 0,
            children: &[1],
            properties: vec![("master", "snow/network".into())],
        },
        Directory {
            parent: 0,
            children: &[2],
            properties: vec![("name", "machines".into())],
        },
        Directory {
            parent: 1,
            children: &[],
            properties: vec![
                ("name", "snow".into()),
                ("ip_address", gateway_ip.to_string()),
                ("serves", "./network".into()),
            ],
        },
    ]
}

fn push_values<S: AsRef<str>>(out: &mut Vec<u8>, values: &[S]) {
    push_word(out, values.len() as u32);
    for value in values {
        push_opaque(out, value.as_ref().as_bytes());
    }
}

/// An ni_id: the directory, and an instance number that changes with each write
fn push_id(out: &mut Vec<u8>, id: u32) {
    push_word(out, id);
    push_word(out, 1);
}

fn status(status: u32) -> Results {
    Ok(status.to_be_bytes().to_vec())
}

/// Answers a call to the domain's server
pub fn answer_domain(procedure: u32, mut args: Xdr, gateway_ip: Ipv4Address) -> Results {
    let directories = directories(gateway_ip);
    match procedure {
        // PING, CRASHED (the master server had crashed)
        0 | 26 => return Ok(vec![]),
        // STATISTICS
        1 => {
            let mut res = vec![];
            push_word(&mut res, 2);
            for (key, value) in [("checksum", "1"), ("tag", "network")] {
                push_opaque(&mut res, key.as_bytes());
                push_values(&mut res, &[value]);
            }
            return Ok(res);
        }
        // ROOT
        2 => {
            let mut res = vec![];
            push_word(&mut res, NI_OK);
            push_id(&mut res, 0);
            return Ok(res);
        }
        // CREATE, DESTROY, WRITE, and the writes of properties and names
        5 | 6 | 8 | 12 | 13 | 15 | 16 | 18 | 19 | 21 => return status(NI_RDONLY),
        // RPARENT: the server of the domain above
        22 => return status(NI_NETROOT),
        3 | 4 | 7 | 9 | 10 | 11 | 14 | 17 | 20 | 23 | 28 => (),
        _ => return Err(Refusal::ProcedureUnavailable),
    }

    // The others read a directory: its ID comes first, and goes into the results
    let id = args.word()?;
    args.word()?;
    let Some(dir) = directories.get(id as usize) else {
        return status(NI_BADID);
    };
    let child = |id: u32| &directories[id as usize];

    let mut res = vec![];
    push_word(&mut res, NI_OK);
    match procedure {
        // SELF
        3 => push_id(&mut res, id),
        // PARENT
        4 => {
            push_word(&mut res, dir.parent);
            push_id(&mut res, id);
        }
        // READ: every property
        7 => {
            push_id(&mut res, id);
            dir.push_properties(&mut res);
        }
        // CHILDREN
        9 => {
            push_word(&mut res, dir.children.len() as u32);
            for &c in dir.children {
                push_word(&mut res, c);
            }
            push_id(&mut res, id);
        }
        // LOOKUP: the children with this value of a property. LOOKUPREAD: the first of them, and
        // its properties.
        10 | 28 => {
            let (key, value) = (args.opaque()?, args.opaque()?);
            let found: Vec<u32> = dir
                .children
                .iter()
                .copied()
                .filter(|&c| child(c).has(key, value))
                .collect();
            let Some(&first) = found.first() else {
                return status(NI_NODIR);
            };
            if procedure == 10 {
                push_word(&mut res, found.len() as u32);
                for c in found {
                    push_word(&mut res, c);
                }
                push_id(&mut res, id);
            } else {
                push_id(&mut res, first);
                child(first).push_properties(&mut res);
            }
        }
        // LIST: the values of a property in each child, if the child has it
        11 => {
            let key = args.opaque()?;
            push_word(&mut res, dir.children.len() as u32);
            for &c in dir.children {
                push_word(&mut res, c);
                let property = child(c)
                    .properties
                    .iter()
                    .find(|(k, _)| k.as_bytes() == key);
                push_word(&mut res, property.is_some().into());
                if let Some((_, value)) = property {
                    push_values(&mut res, &[value]);
                }
            }
            push_id(&mut res, id);
        }
        // READPROP: the values of a property, by its place
        14 => {
            let Some((_, value)) = dir.properties.get(args.word()? as usize) else {
                return status(NI_NOPROP);
            };
            push_values(&mut res, &[value]);
            push_id(&mut res, id);
        }
        // LISTPROPS: the names of the properties
        17 => {
            let keys: Vec<&str> = dir.properties.iter().map(|(k, _)| *k).collect();
            push_values(&mut res, &keys);
            push_id(&mut res, id);
        }
        // READNAME: one value of a property
        20 => {
            let Some((_, value)) = dir.properties.get(args.word()? as usize) else {
                return status(NI_NOPROP);
            };
            if args.word()? != 0 {
                return status(NI_NONAME);
            }
            push_id(&mut res, id);
            push_opaque(&mut res, value.as_bytes());
        }
        // LISTALL: every property of each child
        _ => {
            push_id(&mut res, id);
            push_word(&mut res, dir.children.len() as u32);
            for &c in dir.children {
                child(c).push_properties(&mut res);
            }
        }
    }
    Ok(res)
}

/// Answers a call message sent to one of the two ports. None: no reply.
pub fn answer(message: &[u8], port: u16, gateway_ip: Ipv4Address) -> Option<Vec<u8>> {
    let mut call = Call::parse(message)?;
    let args = std::mem::replace(&mut call.args, Xdr(&[]));
    let results = match (port, call.program, call.version) {
        (BINDER_PORT, BINDER_PROGRAM, BINDER_VERSION) => answer_binder(call.procedure, args),
        (DOMAIN_PORT, DOMAIN_PROGRAM, DOMAIN_VERSION) => {
            answer_domain(call.procedure, args, gateway_ip)
        }
        _ => Err(Refusal::ProgramUnavailable),
    };
    Some(call.reply(results))
}

/// Takes the first call off the bytes `received` over TCP. There, a message comes in fragments,
/// each after a word with its length and, in bit 31, whether it is the last (RFC 1057, 10).
/// Ok(None): the rest of the call is still to come. Err: too long.
pub fn take_call(received: &mut Vec<u8>) -> Result<Option<Vec<u8>>, ()> {
    let mut call = vec![];
    let mut rest = &received[..];
    while let Some((head, data)) = rest.split_first_chunk::<4>() {
        let head = u32::from_be_bytes(*head);
        let len = (head & 0x7FFF_FFFF) as usize;
        if call.len() + len > MAX_CALL {
            return Err(());
        }
        let Some((fragment, after)) = data.split_at_checked(len) else {
            return Ok(None);
        };
        call.extend_from_slice(fragment);
        rest = after;
        if head >> 31 != 0 {
            *received = rest.to_vec();
            return Ok(Some(call));
        }
    }
    Ok(None)
}

/// Makes the one fragment that carries a message over TCP
pub fn to_fragment(message: &[u8]) -> Vec<u8> {
    let mut out = vec![];
    push_word(&mut out, 0x8000_0000 | message.len() as u32);
    out.extend_from_slice(message);
    out
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::rpc::tests::{call, results};

    const GATEWAY: Ipv4Address = Ipv4Address::new(10, 0, 0, 1);

    /// A call message to the domain's server about directory `id`
    pub fn domain_call(procedure: u32, id: u32, strings: &[&str], words: &[u32]) -> Vec<u8> {
        let mut args = vec![];
        push_id(&mut args, id);
        for s in strings {
            push_opaque(&mut args, s.as_bytes());
        }
        for &w in words {
            push_word(&mut args, w);
        }
        call(DOMAIN_PROGRAM, DOMAIN_VERSION, procedure, &args)
    }

    fn ask_domain(procedure: u32, id: u32, strings: &[&str], words: &[u32]) -> Vec<u8> {
        let message = domain_call(procedure, id, strings, words);
        let reply = answer(&message, DOMAIN_PORT, GATEWAY).unwrap();
        results(&reply).unwrap().to_vec()
    }

    /// What XDR makes of these words
    fn words(words: &[u32]) -> Vec<u8> {
        words.iter().flat_map(|w| w.to_be_bytes()).collect()
    }

    #[test]
    fn the_binder_tells_the_ports_of_the_domain_alone() {
        for (tag, expected) in [
            (
                "network",
                words(&[NI_OK, DOMAIN_PORT.into(), DOMAIN_PORT.into()]),
            ),
            ("local", words(&[NI_NOTAG])),
        ] {
            let mut args = vec![];
            push_opaque(&mut args, tag.as_bytes());
            let message = call(BINDER_PROGRAM, BINDER_VERSION, 3, &args);
            let reply = answer(&message, BINDER_PORT, GATEWAY).unwrap();
            assert_eq!(results(&reply), Ok(&expected[..]));
        }
    }

    /// The calls of NeXTSTEP 3.3 as it looks for its parent
    #[test]
    fn a_next_finds_the_entry_of_the_server() {
        // LOOKUP of /machines
        assert_eq!(
            ask_domain(10, 0, &["name", "machines"], &[]),
            words(&[NI_OK, 1, 1, 0, 1])
        );
        // LIST: its one machine serves "./network"
        let mut expected = words(&[NI_OK, 1, 2, 1, 1]);
        push_opaque(&mut expected, b"./network");
        push_id(&mut expected, 1);
        assert_eq!(ask_domain(11, 1, &["serves"], &[]), expected);
        // LISTPROPS of it, then READPROP of its address
        let mut expected = words(&[NI_OK, 3]);
        for key in ["name", "ip_address", "serves"] {
            push_opaque(&mut expected, key.as_bytes());
        }
        push_id(&mut expected, 2);
        assert_eq!(ask_domain(17, 2, &[], &[]), expected);
        let mut expected = words(&[NI_OK, 1]);
        push_opaque(&mut expected, b"10.0.0.1");
        push_id(&mut expected, 2);
        assert_eq!(ask_domain(14, 2, &[], &[1]), expected);
        // RPARENT: there is no domain above
        assert_eq!(ask_domain(22, 0, &[], &[]), words(&[NI_NETROOT]));
    }

    #[test]
    fn what_is_not_there_has_a_status() {
        assert_eq!(
            ask_domain(10, 0, &["name", "users"], &[]),
            words(&[NI_NODIR])
        );
        assert_eq!(ask_domain(7, 3, &[], &[]), words(&[NI_BADID]));
        assert_eq!(ask_domain(14, 2, &[], &[3]), words(&[NI_NOPROP]));
        assert_eq!(ask_domain(20, 2, &[], &[0, 1]), words(&[NI_NONAME]));
        assert_eq!(ask_domain(6, 2, &[], &[]), words(&[NI_RDONLY]));
        // Unknown procedure, arguments cut short, unknown program
        for (procedure, port, refusal) in [
            (99, DOMAIN_PORT, Refusal::ProcedureUnavailable),
            (14, DOMAIN_PORT, Refusal::GarbageArguments),
            (14, BINDER_PORT, Refusal::ProgramUnavailable),
        ] {
            let message = domain_call(procedure, 2, &[], &[]);
            let reply = answer(&message, port, GATEWAY).unwrap();
            assert_eq!(results(&reply), Err(refusal as u32));
        }
    }

    #[test]
    fn a_call_over_tcp_may_come_in_pieces() {
        // Two fragments of one call, then the start of the next
        let mut stream = words(&[3]);
        stream.extend(b"abc");
        stream.extend(words(&[0x8000_0002]));
        stream.extend(b"de");
        let end = stream.len();
        stream.extend(words(&[0x8000_0001]));
        for len in 0..end {
            let mut received = stream[..len].to_vec();
            assert_eq!(take_call(&mut received), Ok(None));
            assert_eq!(received.len(), len);
        }
        assert_eq!(take_call(&mut stream), Ok(Some(b"abcde".to_vec())));
        assert_eq!(stream, words(&[0x8000_0001]));
        assert_eq!(take_call(&mut words(&[0xFFFF_FFFF])), Err(()));
    }
}
